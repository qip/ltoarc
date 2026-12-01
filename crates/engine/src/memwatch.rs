//! Giving memory back when the host runs short of it.
//!
//! The backup buffer is sized when the session starts, from what is free then. Services on the
//! same host may want that memory later. The kernel then swaps, the buffer's own blocks among
//! others, and both the session and those services spend their time in iowait. So a watcher
//! samples `/proc/meminfo` and `/proc/vmstat` every second and lowers the memory the session's
//! buffers may use ([`Ring::limit_memory`]):
//!
//! - never so far that the buffer could take MemAvailable below a floor (3% of MemTotal, 512
//!   MiB to 4 GiB): the limit is what the buffer holds plus what is available above the floor;
//! - by a quarter of what it holds while the host swaps out (over 4 MiB/s for 2 s).
//!
//! It is never lowered below 256 MiB in all (or the configured size, if smaller). The producer
//! then waits until the drive has written the excess. The drive keeps writing what is buffered,
//! so a smaller buffer means shorter bursts, not a stall. While memory is tight, blocks the
//! drive has written are handed back to the kernel (`malloc_trim`), not kept by the allocator
//! where they would count as used and could be swapped. Once memory has been plentiful for a minute (no swapping, and
//! MemAvailable above twice the floor), the limit grows back by an eighth of the configured
//! size every 30 s, up to the configured size.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::ringbuf::{meminfo, Meter, Ring};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// The smallest buffer limit in all.
const MIN_LIMIT: u64 = 256 * MIB;
/// Swapping out faster than this (bytes/s) counts as swapping.
const SWAP_RATE: f64 = 4.0 * MIB as f64;
/// For this long, before the buffer is cut for it.
const SWAP_FOR: Duration = Duration::from_secs(2);
/// No swapping and memory plentiful for this long before the limit grows back.
const CALM_FOR: Duration = Duration::from_secs(60);
const GROW_EVERY: Duration = Duration::from_secs(30);
/// Changes smaller than this are not made.
const MIN_CHANGE: u64 = 64 * MIB;
/// Written-out memory handed back to the kernel once this much has been freed.
const TRIM_AFTER: u64 = 512 * MIB;

/// What the host looks like at one moment.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub total: u64,
    pub available: u64,
    /// Bytes per second swapped out since the last sample.
    pub swap_out: f64,
}

/// MemAvailable is kept above this.
pub fn floor(total: u64) -> u64 {
    (total * 3 / 100).clamp(512 * MIB, 4 * GIB)
}

/// Why the limit changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Short,
    Swapping,
    Plentiful,
}

/// The limit on the buffers' memory, and how it moves (see the module documentation).
#[derive(Debug, Clone)]
pub struct Policy {
    configured: u64,
    limit: u64,
    swapping_since: Option<Instant>,
    calm_since: Instant,
    last_cut: Option<Instant>,
    last_grow: Instant,
}

impl Policy {
    pub fn new(configured: u64, now: Instant) -> Self {
        Policy { configured, limit: configured, swapping_since: None, calm_since: now, last_cut: None, last_grow: now }
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// Memory is tight: the limit is in force, MemAvailable is under twice the floor, or the
    /// host swaps. Only then is freed memory handed back at once (re-faulting it costs time).
    pub fn tight(&self, s: &Sample) -> bool {
        self.limit < self.configured || s.available < 2 * floor(s.total) || s.swap_out > SWAP_RATE
    }

    fn lowest(&self) -> u64 {
        self.configured.min(MIN_LIMIT)
    }

    /// Take a sample, with `used` the bytes the buffers hold in memory now. Returns the new
    /// limit when it changes.
    pub fn step(&mut self, s: &Sample, used: u64, now: Instant) -> Option<(u64, Why)> {
        let floor = floor(s.total);
        let swapping = s.swap_out > SWAP_RATE;
        if swapping {
            self.swapping_since.get_or_insert(now);
        } else {
            self.swapping_since = None;
        }
        if swapping || s.available < 2 * floor {
            self.calm_since = now;
        }
        // Short of memory: what the buffer holds plus what is available above the floor.
        let mut target = self.limit;
        let mut why = Why::Short;
        let fits = (used + s.available).saturating_sub(floor);
        if fits < target {
            target = fits;
        }
        // Swapping for a while: a quarter less than the buffer holds, at most every SWAP_FOR.
        let swap_cut = self.swapping_since.is_some_and(|t| now.duration_since(t) >= SWAP_FOR)
            && self.last_cut.is_none_or(|t| now.duration_since(t) >= SWAP_FOR);
        if swap_cut {
            let cut = used.min(self.limit) / 4 * 3;
            if cut < target {
                target = cut;
                why = Why::Swapping;
            }
        }
        let target = target.max(self.lowest());
        if target + MIN_CHANGE <= self.limit {
            self.limit = target;
            self.last_cut = Some(now);
            self.calm_since = now;
            return Some((target, why));
        }
        // Plentiful for a while: grow back a step at a time.
        if self.limit < self.configured && now.duration_since(self.calm_since) >= CALM_FOR && now.duration_since(self.last_grow) >= GROW_EVERY {
            let room = s.available.saturating_sub(2 * floor);
            let step = (self.configured / 8).min(room / 2).min(self.configured - self.limit);
            if step >= MIN_CHANGE || (step > 0 && self.limit + step == self.configured) {
                self.limit += step;
                self.last_grow = now;
                return Some((self.limit, Why::Plentiful));
            }
        }
        None
    }
}

/// Bytes swapped out so far (`/proc/vmstat` pswpout, in pages).
fn swapped_out() -> Option<u64> {
    let v = std::fs::read_to_string("/proc/vmstat").ok()?;
    let pages: u64 = v.lines().find_map(|l| l.strip_prefix("pswpout "))?.trim().parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    Some(pages * if page > 0 { page as u64 } else { 4096 })
}

/// Hand memory the allocator holds but no longer uses back to the kernel.
fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free memory.
    unsafe {
        libc::malloc_trim(0);
    }
}

fn gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / 1e9)
}

/// What the watcher did over a session, for its report.
#[derive(Debug, Default, Clone)]
pub struct Summary {
    pub cuts: u32,
    /// The lowest limit set, when it was cut.
    pub lowest: Option<u64>,
    pub configured: u64,
}

impl Summary {
    pub fn describe(&self) -> Option<String> {
        let lowest = self.lowest?;
        Some(format!(
            "memory ran short: the buffer was cut {} time(s), to {} at the least (of {}), so other programs did not have to swap",
            self.cuts,
            gb(lowest),
            gb(self.configured)
        ))
    }
}

/// Watch the host's memory until `done`, limiting what `rings` may hold in memory.
/// Changes are told through `meter` (or standard error without one).
pub fn watch(rings: &[Ring], done: &AtomicBool, meter: Option<&Meter>) -> Summary {
    let bases: Vec<u64> = rings.iter().map(|r| r.memory_configured()).collect();
    let configured: u64 = bases.iter().sum();
    let mut sum = Summary { configured, ..Default::default() };
    let total = meminfo("MemTotal:");
    if configured == 0 || total.is_none() {
        return sum;
    }
    let tell = |msg: String| match meter {
        Some(m) => m.notes.lock().unwrap_or_else(|e| e.into_inner()).push(msg),
        None => eprintln!("  {msg}"),
    };
    let mut policy = Policy::new(configured, Instant::now());
    let mut last = (Instant::now(), swapped_out());
    // What the buffers held at the last trim, or their peak since.
    let mut held_at_trim = 0u64;
    while !done.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        let now = Instant::now();
        if now.duration_since(last.0) < Duration::from_secs(1) {
            continue;
        }
        let (Some(total), Some(available)) = (meminfo("MemTotal:"), meminfo("MemAvailable:")) else { continue };
        let out = swapped_out();
        let swap_out = match (last.1, out) {
            (Some(a), Some(b)) => b.saturating_sub(a) as f64 / now.duration_since(last.0).as_secs_f64(),
            _ => 0.0,
        };
        last = (now, out);
        let used: u64 = rings.iter().map(|r| r.memory().0).sum();
        let sample = Sample { total, available, swap_out };
        let changed = policy.step(&sample, used, now);
        if let Some((limit, why)) = changed {
            for (r, base) in rings.iter().zip(&bases) {
                let share = (*base as u128 * limit as u128 / configured as u128) as u64;
                r.limit_memory((limit < configured).then_some(share));
            }
            match why {
                Why::Short => tell(format!("buffer cut to {}: memory is short ({} available)", gb(limit), gb(available))),
                Why::Swapping => tell(format!("buffer cut to {}: the host is swapping ({:.0} MB/s out)", gb(limit), swap_out / 1e6)),
                Why::Plentiful if limit >= configured => tell(format!("buffer back to its full {}", gb(limit))),
                Why::Plentiful => tell(format!("buffer grown back to {} (of {})", gb(limit), gb(configured))),
            }
            if why != Why::Plentiful {
                sum.cuts += 1;
                sum.lowest = Some(sum.lowest.map_or(limit, |l| l.min(limit)));
            }
        }
        // While memory is tight, hand written-out blocks back to the kernel (at once when the
        // buffer was just cut) instead of the allocator keeping them for the next refill.
        let cut = matches!(changed, Some((_, Why::Short | Why::Swapping)));
        if cut || (policy.tight(&sample) && used + TRIM_AFTER <= held_at_trim) {
            trim();
            held_at_trim = used;
        } else {
            held_at_trim = held_at_trim.max(used);
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 64 * GIB;

    fn s(available: u64, swap_out: f64) -> Sample {
        Sample { total: T, available, swap_out }
    }

    #[test]
    fn plenty_of_memory_leaves_the_buffer_alone() {
        let t0 = Instant::now();
        let mut p = Policy::new(35 * GIB, t0);
        // Filling: what it holds goes up as much as what is available goes down.
        for i in 0..36u64 {
            assert_eq!(p.step(&s(40 * GIB - i * GIB, 0.0), i * GIB, t0 + Duration::from_secs(i)), None);
        }
        assert_eq!(p.limit(), 35 * GIB);
    }

    #[test]
    fn another_program_taking_memory_cuts_the_buffer_by_what_it_takes() {
        let t0 = Instant::now();
        let mut p = Policy::new(35 * GIB, t0);
        // The buffer holds 30 GiB; another program takes memory until 1 GiB is available.
        let (limit, why) = p.step(&s(GIB, 0.0), 30 * GIB, t0).unwrap();
        assert_eq!(why, Why::Short);
        assert_eq!(limit, 31 * GIB - floor(T));
        assert!(limit < 30 * GIB);
    }

    #[test]
    fn swapping_cuts_a_quarter_at_a_time_after_two_seconds() {
        let t0 = Instant::now();
        let mut p = Policy::new(32 * GIB, t0);
        let swap = 50.0 * MIB as f64;
        assert_eq!(p.step(&s(10 * GIB, swap), 32 * GIB, t0), None);
        assert_eq!(p.step(&s(10 * GIB, swap), 32 * GIB, t0 + Duration::from_secs(1)), None);
        assert_eq!(p.step(&s(10 * GIB, swap), 32 * GIB, t0 + Duration::from_secs(2)), Some((24 * GIB, Why::Swapping)));
        // Not again at once.
        assert_eq!(p.step(&s(10 * GIB, swap), 24 * GIB, t0 + Duration::from_secs(3)), None);
        assert_eq!(p.step(&s(10 * GIB, swap), 24 * GIB, t0 + Duration::from_secs(4)), Some((18 * GIB, Why::Swapping)));
    }

    #[test]
    fn never_below_the_minimum() {
        let t0 = Instant::now();
        let mut p = Policy::new(8 * GIB, t0);
        assert_eq!(p.step(&s(0, 0.0), 0, t0), Some((MIN_LIMIT, Why::Short)));
        assert_eq!(p.step(&s(0, 0.0), 0, t0 + Duration::from_secs(1)), None);
        // A small configured buffer is left as it is.
        let mut small = Policy::new(100 * MIB, t0);
        assert_eq!(small.step(&s(0, 0.0), 0, t0), None);
    }

    #[test]
    fn grows_back_slowly_once_memory_is_plentiful() {
        let t0 = Instant::now();
        let mut p = Policy::new(32 * GIB, t0);
        p.step(&s(GIB, 0.0), 0, t0).unwrap();
        let low = p.limit();
        // Plentiful again, but not for a minute yet.
        assert_eq!(p.step(&s(50 * GIB, 0.0), 0, t0 + Duration::from_secs(30)), None);
        let (l, why) = p.step(&s(50 * GIB, 0.0), 0, t0 + Duration::from_secs(61)).unwrap();
        assert_eq!((l, why), (low + 4 * GIB, Why::Plentiful));
        // Next step only 30 s later.
        assert_eq!(p.step(&s(50 * GIB, 0.0), 0, t0 + Duration::from_secs(70)), None);
        let mut t = t0 + Duration::from_secs(91);
        while p.limit() < 32 * GIB {
            assert!(p.step(&s(50 * GIB, 0.0), 0, t).is_some());
            t += GROW_EVERY;
        }
        assert_eq!(p.limit(), 32 * GIB);
    }

    #[test]
    fn swapping_again_restarts_the_wait_to_grow() {
        let t0 = Instant::now();
        let mut p = Policy::new(32 * GIB, t0);
        p.step(&s(GIB, 0.0), 0, t0).unwrap();
        assert!(p.step(&s(50 * GIB, 1e9), 0, t0 + Duration::from_secs(50)).is_none());
        assert!(p.step(&s(50 * GIB, 0.0), 0, t0 + Duration::from_secs(70)).is_none());
        assert!(p.step(&s(50 * GIB, 0.0), 0, t0 + Duration::from_secs(111)).is_some());
    }
}
