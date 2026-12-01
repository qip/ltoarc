//! The paced rate of a drive, matched to what is on the other side of its buffer: the source
//! a backup reads (writing), or the consumer of what is read back (restore, verify, mount
//! fetch, the reading drive of a copy).
//!
//! The buffer between them absorbs the other side's swings, and measures it:
//!
//! - **Probing.** Once the other side catches up with the drive (fills a paced ring, empties
//!   a read-ahead), it is held while the drive moves a band of the buffer, then let go: it runs
//!   free until it catches up again. How fast it moves while free is what it can do, which a
//!   buffer that only follows the drive never shows ([`Probe`]). The band is sized from the
//!   buffer, the paced rate and the other side's last measurement, so that a free stretch
//!   lasts about [`PROBE_TARGET`], within 5-25% of the buffer ([`band`]).
//! - **Up** only on that measurement (15 s of free running), in one step to just under it
//!   (snapped out of a speed-matching gap), at most every half minute.
//! - **The other side slower:** observe while the buffer keeps half its slack. Below that, if
//!   it has not recovered, step down to just under its average over the dip, not its worst
//!   seconds; further only if the buffer keeps losing slack.
//!
//! On a real LTO-8 a constant rate stayed clean while the source swung between 280 and 70
//! MB/s, while a rate that drifted (into the drive's gap) cost dozens of pauses: so changes
//! are few, and each rests on a measurement.
//!
//! Both sides work in terms of slack, the share of the buffer between the drive and a stop:
//! its fill when writing (the drive stops when it runs dry), its free room when reading (the
//! drive stops when it is full). In those terms they behave alike.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::ringbuf::Pace;

/// Which way a buffer moves data: a writer's buffer drains into the drive (which stops
/// when it runs dry), a reader's fills from it (the drive stops when it is full).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Write,
    Read,
}

/// How much evidence each side asks for.
#[derive(Debug, Clone, Copy)]
struct Tuning {
    /// The first moments of a free stretch left out of it.
    skip: Duration,
    /// Seconds of free running pooled before the rate may go up.
    probe_min: f64,
    /// Time between a change and an up-step.
    up_hold: Duration,
}

impl Side {
    fn tuning(self) -> Tuning {
        match self {
            // Let go, the backup pipeline's queues (chunks read ahead, packed small files)
            // flood in within a moment; on the drives measured a rate change while writing
            // can cost pauses, so it waits for more evidence.
            Side::Write => Tuning { skip: Duration::from_secs(1), probe_min: 15.0, up_hold: Duration::from_secs(30) },
            // A consumer just takes what is buffered, so little is left out. Its free stretches
            // are short (a read-ahead is 2 GiB), but the evidence must still span its swings:
            // 4 s of a consumer swinging 300/120 MB/s every 4 s made the rate swing with it.
            Side::Read => Tuning { skip: Duration::from_millis(200), probe_min: 15.0, up_hold: Duration::from_secs(30) },
        }
    }

    /// Seconds of free running pooled before the rate may go up.
    pub fn probe_min(self) -> f64 {
        self.tuning().probe_min
    }

    fn other(self) -> &'static str {
        match self {
            Side::Write => "the source",
            Side::Read => "the consumer",
        }
    }

    fn buffer(self) -> &'static str {
        match self {
            Side::Write => "buffer",
            Side::Read => "read-ahead",
        }
    }

    /// How full the buffer is at `slack`.
    fn fill(self, slack: f64) -> f64 {
        match self {
            Side::Write => slack,
            Side::Read => 1.0 - slack,
        }
    }

    /// The buffer at its top: where the other side catches up with the drive.
    fn top(self) -> &'static str {
        match self {
            Side::Write => "nearly full",
            Side::Read => "nearly empty",
        }
    }
}

/// A free stretch should last about this long (s): long enough to average over the other
/// side's swings (a disk's speed varies even reading one large file).
pub const PROBE_TARGET: f64 = 15.0;
/// The band the other side is held across, as a share of the buffer: at least (and at the
/// drive's top speed, where there is nothing faster to find), and at most (so the buffer keeps
/// most of its slack while probing, well above where the rate steps down).
pub const BAND_MIN: f64 = 0.05;
pub const BAND_MAX: f64 = 0.25;
/// Free running older than this no longer counts.
const PROBE_KEEP: Duration = Duration::from_secs(120);
/// A free stretch is split into pieces of this much running (s), so pooling can take the
/// newest seconds of a long one.
const PIECE: f64 = 5.0;
/// Seconds of free running enough to size a band (not to change the rate).
pub const PROBE_HINT: f64 = 2.0;
/// An up-step is at least this much faster: a smaller gain is not worth a change (and a step
/// down to 95% of a source that then holds steady is not followed by one back).
const UP_MIN_STEP: f64 = 1.10;
/// Slack at or above which the buffer counts as at its top (the band is at most 25%).
const TOP: f64 = 0.75;
/// Slack below which the rate steps down, if the other side has not recovered.
const DOWN_AT: f64 = 0.50;
/// Slack below which it steps down at once: the drive is about to stop.
const URGENT_AT: f64 = 0.10;
/// A step down is at least this much slower: a smaller one does not keep the drive going.
const DOWN_MIN_STEP: f64 = 0.97;
/// Down to this share of the other side's average over the dip: a little under it, so the
/// buffer recovers; no further, or a reading of a swinging source a little high (a 15 s
/// window over an 8 s swing reads ±6%) would be enough to step up again.
const DOWN_MARGIN: f64 = 0.97;
/// A further step down needs the buffer to have lost this much more slack since the last
/// change: a buffer that only hovers below half is not one the drive is about to run through.
const DOWN_FURTHER: f64 = 0.10;
/// Up to this share of what the other side measured running free: a little under it, so it
/// keeps up on average (pacing at a swinging consumer's full free rate made the buffer creep
/// back toward a stop, and the rate cycle).
const UP_MARGIN: f64 = 0.97;
/// Time between a change and a step down (outside the urgent zone).
const DOWN_DWELL: Duration = Duration::from_secs(8);
const URGENT_DWELL: Duration = Duration::from_millis(500);
/// A dip's average needs this long a span (s).
const DIP_MIN: f64 = 2.0;
/// Without any measurement (a buffer too small for free stretches past their first moments):
/// the buffer near its top (slack above NEAR_TOP) this long steps the rate up by a quarter,
/// and from a gap's lower edge to the top speed after GAP_HOLD.
const NEAR_TOP: f64 = 0.70;
const FULL_HOLD: Duration = Duration::from_secs(60);
const GAP_HOLD: Duration = Duration::from_secs(300);

/// The band (bytes) the other side is held across once it catches up with the drive, so
/// that running free over it takes about [`PROBE_TARGET`]: `rate` is the paced rate, `other`
/// what the other side was last measured at (or is expected to do). Unknown, or no faster
/// than the drive (it caught up all the same, so it changed): the largest band.
pub fn band(capacity: u64, rate: f64, other: Option<f64>, p: &Pace) -> u64 {
    let share = if rate >= p.max * 0.999 {
        BAND_MIN
    } else {
        match other {
            Some(s) if s > rate * 1.01 => (PROBE_TARGET * (s - rate) / capacity.max(1) as f64).clamp(BAND_MIN, BAND_MAX),
            _ => BAND_MAX,
        }
    };
    (capacity as f64 * share) as u64
}

/// A rate measured over `secs` seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    pub rate: f64,
    pub secs: f64,
}

/// The other side's rate while it runs free of the buffer: the source while it refills a
/// paced ring, the consumer while it drains a read-ahead. A free stretch begins when the other
/// side is let go and ends when it is held again; its first moments are left out (queued data
/// flooding in, a consumer starting up), and the newest seconds of recent stretches are pooled.
#[derive(Debug, Clone)]
pub struct Probe {
    skip: Duration,
    open: Option<Stretch>,
    /// Pieces of earlier free running, oldest first: (end, seconds, bytes).
    done: VecDeque<(Instant, f64, u64)>,
}

#[derive(Debug, Clone, Copy)]
struct Stretch {
    began: Instant,
    /// The first sample past the skip (the piece under way starts there), and the latest:
    /// (time, bytes moved so far).
    first: Option<(Instant, u64)>,
    last: (Instant, u64),
}

impl Probe {
    pub fn new(side: Side) -> Probe {
        Probe { skip: side.tuning().skip, open: None, done: VecDeque::new() }
    }

    /// The other side runs free from `now`, having moved `moved` bytes so far.
    pub fn release(&mut self, now: Instant, moved: u64) {
        self.hold(now);
        self.open = Some(Stretch { began: now, first: None, last: (now, moved) });
    }

    /// It moved data: `moved` bytes so far. A stretch starts here if none is under way (it
    /// has never been held).
    pub fn sample(&mut self, now: Instant, moved: u64) {
        let skip = self.skip;
        let s = self.open.get_or_insert(Stretch { began: now, first: None, last: (now, moved) });
        s.last = (now, moved);
        let first = s.first;
        match first {
            None => {
                if now.saturating_duration_since(s.began) >= skip {
                    s.first = Some((now, moved));
                }
            }
            Some((t0, b0)) => {
                let secs = now.saturating_duration_since(t0).as_secs_f64();
                if secs >= PIECE {
                    // A piece done; the next starts here, with nothing to skip.
                    s.first = Some((now, moved));
                    self.done.push_back((now, secs, moved.saturating_sub(b0)));
                }
            }
        }
    }

    /// It waits on the buffer from `now`: the stretch under way ends.
    pub fn hold(&mut self, now: Instant) {
        if let Some(Stretch { first: Some((t0, b0)), last: (t1, b1), .. }) = self.open.take() {
            let secs = t1.saturating_duration_since(t0).as_secs_f64();
            if secs > 0.0 {
                self.done.push_back((t1, secs, b1.saturating_sub(b0)));
            }
        }
        while self.done.front().is_some_and(|(t, _, _)| now.saturating_duration_since(*t) > PROBE_KEEP) {
            self.done.pop_front();
        }
    }

    /// The free rate over the newest `min` seconds of free running, once there are as many.
    pub fn rate(&self, now: Instant, min: f64) -> Option<Measured> {
        let (mut secs, mut bytes) = (0.0, 0.0);
        if let Some(Stretch { first: Some((t0, b0)), last: (t1, b1), .. }) = self.open {
            secs += t1.saturating_duration_since(t0).as_secs_f64();
            bytes += b1.saturating_sub(b0) as f64;
        }
        for &(t, s, b) in self.done.iter().rev() {
            if secs >= min || now.saturating_duration_since(t) > PROBE_KEEP {
                break;
            }
            // Only what is needed of a piece, taking it as even.
            let take = ((min - secs) / s).min(1.0);
            secs += s * take;
            bytes += b as f64 * take;
        }
        (secs >= min && secs > 0.0).then(|| Measured { rate: bytes / secs, secs })
    }
}

/// One change of a paced rate, for the log.
#[derive(Debug, Clone, PartialEq)]
pub struct PaceChange {
    /// Seconds since pacing began.
    pub secs: f64,
    pub from: f64,
    pub to: f64,
    /// Why, e.g. "the source ran free at 412 MB/s (15 s measured)".
    pub why: String,
}

impl std::fmt::Display for PaceChange {
    /// "pace 155 → 300 MB/s: the source ran free at 412 MB/s (15 s measured)".
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pace {:.0} → {:.0} MB/s: {}", self.from / 1e6, self.to / 1e6, self.why)
    }
}

/// What the pacer sees at a block.
#[derive(Debug, Clone, Copy)]
pub struct Sight {
    pub now: Instant,
    /// Share of the buffer between the drive and a stop (0..1): its fill when writing, its
    /// free room when reading.
    pub slack: f64,
    /// Bytes the other side has moved so far (pushed by the source, taken by the consumer).
    pub moved: u64,
    /// The other side's rate over the last seconds.
    pub recent: Option<f64>,
    /// The other side's rate while running free, over enough seconds to act on.
    pub free: Option<Measured>,
    /// What the other side is expected to do before anything is measured.
    pub hint: Option<f64>,
}

/// The paced rate for one drive and buffer, kept for as long as they are used together, so
/// what it learnt about the other side carries over the drive's stops and a read's extents.
#[derive(Debug, Clone)]
pub struct Pacer {
    side: Side,
    rate: Option<f64>,
    changed: Instant,
    began: Option<Instant>,
    /// When the buffer was last at its top, and what the other side had moved by then.
    top: Option<(Instant, u64)>,
    /// Since when the buffer has stayed near its top (for the rule without a measurement).
    near_top: Option<Instant>,
    /// The slack at the last change (or start).
    slack_then: f64,
    /// Rate changes made (not counting starts).
    pub changes: u64,
    log: Vec<PaceChange>,
}

impl Pacer {
    pub fn new(side: Side) -> Pacer {
        Pacer { side, rate: None, changed: Instant::now(), began: None, top: None, near_top: None, slack_then: 1.0, changes: 0, log: Vec::new() }
    }

    /// The current rate, once started.
    pub fn rate(&self) -> Option<f64> {
        self.rate
    }

    /// Changes made since the last call.
    pub fn take_log(&mut self) -> Vec<PaceChange> {
        std::mem::take(&mut self.log)
    }

    /// The rate the drive starts (again) at: what the other side was measured at running free,
    /// else its recent rate, else what it is expected to do, else the top speed.
    pub fn start(&mut self, s: &Sight, p: Pace) -> f64 {
        let r = p.snap(s.free.map(|m| m.rate).or(s.recent).or(s.hint).unwrap_or(p.max));
        if self.began.is_none() {
            self.began = Some(s.now);
        }
        self.rate = Some(r);
        self.changed = s.now;
        self.top = Some((s.now, s.moved));
        self.near_top = None;
        self.slack_then = s.slack;
        r
    }

    /// The rate while the other side is done (finishing) or the buffer drains for a cartridge
    /// change: held, or `start` if none yet.
    pub fn hold(&mut self, start: f64, p: Pace) -> f64 {
        *self.rate.get_or_insert(p.snap(start))
    }

    /// The rate for the next block.
    pub fn next(&mut self, s: &Sight, p: Pace) -> f64 {
        let Some(r) = self.rate else { return self.start(s, p) };
        let now = s.now;
        if s.slack >= TOP {
            self.top = Some((now, s.moved));
        }
        if s.slack < NEAR_TOP {
            self.near_top = None;
        } else if self.near_top.is_none() {
            self.near_top = Some(now);
        }
        let since = now.saturating_duration_since(self.changed);
        // The other side's average since the buffer was last at its top: over the dip.
        let dip = self.top.and_then(|(t, b)| {
            let secs = now.saturating_duration_since(t).as_secs_f64();
            (secs >= DIP_MIN).then(|| s.moved.saturating_sub(b) as f64 / secs)
        });
        let (side, other, buffer) = (self.side, self.side.other(), self.side.buffer());
        let fill = 100.0 * side.fill(s.slack);
        if s.slack < URGENT_AT {
            // Only if the other side is slower now: else the buffer is already recovering.
            if since >= URGENT_DWELL && s.recent.is_none_or(|o| o < r) {
                let base = [s.recent, dip].into_iter().flatten().reduce(f64::min).unwrap_or(r * 0.8);
                let new = p.snap_down(0.9 * base);
                if new < r * DOWN_MIN_STEP {
                    return self.change(s, r, new, format!("{buffer} {fill:.0}% full, {other} at {:.0} MB/s", base / 1e6));
                }
            }
        } else if s.slack < DOWN_AT {
            // Only once the buffer has lost half its slack, and only if the other side is
            // still slower: until then a dip is the buffer's to absorb.
            if let (Some(o), Some(d)) = (s.recent, dip) {
                if o < r && since >= DOWN_DWELL && s.slack < self.slack_then - DOWN_FURTHER {
                    let new = p.snap_down(DOWN_MARGIN * d);
                    if new < r * DOWN_MIN_STEP {
                        let why = format!("{buffer} {fill:.0}% full, {other} at {:.0} MB/s since the {buffer} was {}", d / 1e6, side.top());
                        return self.change(s, r, new, why);
                    }
                }
            }
        } else if s.slack >= TOP && since >= side.tuning().up_hold {
            match (s.free, self.near_top) {
                (Some(m), _) => {
                    let new = p.snap(UP_MARGIN * m.rate);
                    if new >= r * UP_MIN_STEP {
                        return self.change(s, r, new, format!("{other} ran free at {:.0} MB/s ({:.0} s measured)", m.rate / 1e6, m.secs));
                    }
                }
                (None, Some(t)) => {
                    let held = now.saturating_duration_since(t);
                    if held >= FULL_HOLD && since >= FULL_HOLD {
                        let new = match p.gap {
                            Some((lo, hi)) if r >= lo * 0.999 && r < hi => {
                                if held >= GAP_HOLD {
                                    p.max
                                } else {
                                    r
                                }
                            }
                            _ => p.snap(r * 1.25),
                        };
                        if new > r * 1.005 {
                            let why = format!("{buffer} {} for {:.0} s ({other} not measured)", side.top(), held.as_secs_f64());
                            return self.change(s, r, new, why);
                        }
                    }
                }
                (None, None) => {}
            }
        }
        r
    }

    fn change(&mut self, s: &Sight, from: f64, to: f64, why: String) -> f64 {
        self.rate = Some(to);
        self.changed = s.now;
        self.changes += 1;
        // A further step down measures the dip from here.
        self.top = Some((s.now, s.moved));
        self.near_top = None;
        self.slack_then = s.slack;
        let secs = self.began.map_or(0.0, |b| s.now.saturating_duration_since(b).as_secs_f64());
        self.log.push(PaceChange { secs, from, to, why });
        to
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: f64 = 1073741824.0;

    /// An LTO-8 half-height drive with LTO-7 media, as configured after `calibrate --sweep`.
    fn lto7() -> Pace {
        Pace { floor: 66e6, max: 300e6, gap: Some((155e6, 280e6)) }
    }

    /// The same drive reading (no gap applies).
    fn reading() -> Pace {
        Pace { floor: 66e6, max: 300e6, gap: None }
    }

    #[test]
    fn band_is_sized_for_a_probe_of_about_15_s() {
        let (cap, p) = ((8.0 * GIB) as u64, lto7());
        let share = |rate: f64, other: Option<f64>| band(cap, rate, other, &p) as f64 / cap as f64;
        let near = |a: f64, b: f64| (a - b).abs() < 1e-6;
        // At the top speed there is nothing faster to find: the buffer stays topped up.
        assert!(near(share(300e6, Some(600e6)), BAND_MIN));
        // Nothing known, or the other side not faster: the longest stretch.
        assert!(near(share(155e6, None), BAND_MAX));
        assert!(near(share(155e6, Some(150e6)), BAND_MAX));
        // 200 against 155: 15 s × 45 MB/s = 675 MB.
        assert!(near(share(155e6, Some(200e6)), 675e6 / cap as f64));
        // Far faster: capped; barely faster: the least.
        assert!(near(share(155e6, Some(550e6)), BAND_MAX));
        assert!(near(share(155e6, Some(160e6)), BAND_MIN));
    }

    #[test]
    fn probe_leaves_out_the_flood_and_pools_the_newest_seconds() {
        let t0 = Instant::now();
        let at = |s: f64| t0 + Duration::from_secs_f64(s);
        let mut p = Probe::new(Side::Write);
        p.release(at(0.0), 0);
        // 300 MB of queued data at once, then 100 MB/s for 11 s.
        p.sample(at(0.05), 300_000_000);
        for i in 1..=110 {
            p.sample(at(0.05 + i as f64 * 0.1), 300_000_000 + i * 10_000_000);
        }
        let m = p.rate(at(11.1), 5.0).unwrap();
        assert!((m.rate - 100e6).abs() < 1e6, "{m:?}");
        assert!(p.rate(at(11.1), 15.0).is_none(), "only 10 s past the skip");
        // Held, then a second stretch at 300 MB/s: the newest 5 s are all of it, 15 s mix both.
        p.hold(at(11.1));
        p.release(at(20.0), 1_400_000_000);
        for i in 0..=60 {
            p.sample(at(20.0 + i as f64 * 0.1), 1_400_000_000 + i * 30_000_000);
        }
        let new = p.rate(at(26.0), 5.0).unwrap();
        assert!((new.rate - 300e6).abs() < 3e6, "{new:?}");
        let both = p.rate(at(26.0), 15.0).unwrap();
        assert!(both.rate > 120e6 && both.rate < 220e6, "{both:?}");
        // Two minutes on, the first stretch no longer counts.
        p.hold(at(26.0));
        assert!(p.rate(at(140.0), 15.0).is_none());
    }

    #[test]
    fn change_log_reads_well() {
        let c = PaceChange { secs: 12.0, from: 155e6, to: 300e6, why: "the source ran free at 412 MB/s (15 s measured)".into() };
        assert_eq!(c.to_string(), "pace 155 → 300 MB/s: the source ran free at 412 MB/s (15 s measured)");
    }

    /// A scripted run in steps of [`DT`] s: the other side can move `other(t)` bytes/s, the
    /// drive moves the paced rate, and the other side is held across the band once it catches
    /// up, as `Ring::push` and `ReadAhead::pop` do. In slack terms both sides are the same: the
    /// other side adds slack, the drive takes it, and the drive stops at none and starts again
    /// at 90% (a paced ring 90% full, a read-ahead down to 10%).
    struct Script<'a> {
        side: Side,
        pace: Pace,
        capacity: f64,
        other: &'a dyn Fn(f64) -> f64,
        secs: f64,
        /// What the other side queues while held and moves at once when let go (the backup
        /// pipeline's queues).
        backlog: f64,
        /// The drive stands still `.1` s every `.0` bytes (end-of-wrap turnarounds).
        stall: Option<(f64, f64)>,
        hint: Option<f64>,
    }

    #[derive(Debug, Default)]
    struct Run {
        moved: f64,
        /// Times the drive stopped: the buffer ran dry (writing) or filled (reading).
        stops: u64,
        changes: u64,
        /// (t, paced rate) while the drive streams.
        rates: Vec<(f64, f64)>,
        log: Vec<PaceChange>,
    }

    impl Run {
        fn rate_at(&self, t: f64) -> f64 {
            self.rates.iter().take_while(|(u, _)| *u <= t).last().map_or(0.0, |x| x.1)
        }

        fn highest(&self, from: f64, to: f64) -> f64 {
            self.rates.iter().filter(|(u, _)| *u >= from && *u < to).map(|x| x.1).fold(0.0, f64::max)
        }

        /// Share of the time in `from..to` paced at `rate` or faster.
        fn share_at_least(&self, rate: f64, from: f64, to: f64) -> f64 {
            let span: Vec<_> = self.rates.iter().filter(|(u, _)| *u >= from && *u < to).collect();
            span.iter().filter(|(_, x)| *x >= rate).count() as f64 / span.len().max(1) as f64
        }

        fn describe(&self) -> String {
            let log: Vec<String> = self.log.iter().map(|c| format!("+{:.0} s {c}", c.secs)).collect();
            format!("{:.1} GB, {} stop(s), {} change(s): {}", self.moved / 1e9, self.stops, self.changes, log.join("; "))
        }
    }

    const DT: f64 = 0.05;

    fn run(s: &Script) -> Run {
        let t0 = Instant::now();
        let cap = s.capacity;
        let mut probe = Probe::new(s.side);
        let mut pacer = Pacer::new(s.side);
        let mut out = Run::default();
        let mut slack: f64 = if s.side == Side::Write { 0.0 } else { 1.0 };
        let mut running = s.side == Side::Read;
        let mut fresh = true;
        let mut moved = 0.0f64;
        let mut held: Option<f64> = None;
        let mut queued = 0.0f64;
        let mut recent: VecDeque<(f64, f64)> = VecDeque::new();
        let mut next_stall = s.stall.map_or(f64::MAX, |(every, _)| every);
        let mut stalled_until = 0.0f64;
        let mut t = 0.0f64;
        while t < s.secs {
            let now = t0 + Duration::from_secs_f64(t);
            // The drive.
            if !running && slack >= 0.9 {
                running = true;
                fresh = true;
            }
            if running {
                let rec = match (recent.front(), recent.back()) {
                    (Some(a), Some(b)) if b.0 - a.0 >= 0.5 => Some((b.1 - a.1) / (b.0 - a.0)),
                    _ => None,
                };
                let sight = Sight { now, slack, moved: moved as u64, recent: rec, free: probe.rate(now, s.side.probe_min()), hint: s.hint };
                let rate = if std::mem::take(&mut fresh) { pacer.start(&sight, s.pace) } else { pacer.next(&sight, s.pace) };
                out.log.extend(pacer.take_log());
                out.rates.push((t, rate));
                let step = if t < stalled_until { 0.0 } else { rate * DT };
                if step > slack * cap {
                    out.moved += slack * cap;
                    slack = 0.0;
                    running = false;
                    out.stops += 1;
                } else {
                    slack -= step / cap;
                    out.moved += step;
                }
                if out.moved >= next_stall {
                    let (every, secs) = s.stall.unwrap();
                    stalled_until = t + secs;
                    next_stall += every;
                }
            }
            // The other side.
            let can = (s.other)(t) * DT;
            if let Some(until) = held {
                queued = (queued + can).min(s.backlog);
                if slack <= until {
                    held = None;
                    probe.release(now, moved as u64);
                }
            }
            if held.is_none() {
                let room = (1.0 - slack) * cap;
                let want = can + std::mem::take(&mut queued);
                let n = want.min(room);
                moved += n;
                slack = (slack + n / cap).min(1.0);
                recent.push_back((t, moved));
                while recent.front().is_some_and(|(u, _)| t - u > 8.0) {
                    recent.pop_front();
                }
                probe.sample(now, moved as u64);
                // Caught up with the drive: held across a band while it is paced (reading, below
                // its top speed), else it just waits for room.
                if want >= room {
                    if let Some(rate) = pacer.rate().filter(|r| running && (s.side == Side::Write || *r < s.pace.max)) {
                        probe.hold(now);
                        let est = probe.rate(now, PROBE_HINT).map(|m| m.rate).or(s.hint);
                        held = Some(1.0 - band(cap as u64, rate, est, &s.pace) as f64 / cap);
                        queued = (want - n).min(s.backlog);
                    }
                }
            }
            t += DT;
        }
        out.changes = pacer.changes;
        out
    }

    fn backup<'a>(other: &'a dyn Fn(f64) -> f64, secs: f64) -> Script<'a> {
        Script { side: Side::Write, pace: lto7(), capacity: 8.0 * GIB, other, secs, backlog: 300e6, stall: None, hint: Some(553e6) }
    }

    fn restore<'a>(other: &'a dyn Fn(f64) -> f64, secs: f64) -> Script<'a> {
        Script { side: Side::Read, pace: reading(), capacity: 2.0 * GIB, other, secs, backlog: 0.0, stall: None, hint: None }
    }

    /// The run in the field: small files first (200 MB/s, in the drive's gap), then large ones
    /// at 550 MB/s with short small-file dips. It used to stay at 155 MB/s with the buffer full.
    #[test]
    fn a_source_faster_than_the_gap_is_written_at_full_speed() {
        let src = |t: f64| if t < 120.0 { 200e6 } else if (t % 20.0) < 2.0 { 30e6 } else { 550e6 };
        let r = run(&backup(&src, 600.0));
        let d = r.describe();
        assert!(r.highest(0.0, 120.0) <= 155e6, "no evidence yet: {d}");
        assert!(r.rate_at(260.0) >= 280e6, "{d}");
        assert!(r.share_at_least(280e6, 260.0, 600.0) > 0.95, "{d}");
        assert_eq!(r.stops, 0, "{d}");
        assert!(r.changes <= 2, "{d}");
    }

    /// A source that dips for half a minute and comes back: one step down at most, and back at
    /// full speed within about a minute of its recovery (it used to take minutes).
    #[test]
    fn a_dip_costs_one_step_down_and_back() {
        let src = |t: f64| if (100.0..130.0).contains(&t) { 90e6 } else { 550e6 };
        let r = run(&backup(&src, 400.0));
        let d = r.describe();
        assert!(r.rate_at(99.0) >= 280e6, "{d}");
        assert!(r.highest(0.0, 400.0) <= 300e6 && r.rates.iter().all(|x| x.1 >= 66e6), "{d}");
        assert!(r.rate_at(200.0) >= 280e6, "back at full speed: {d}");
        assert_eq!(r.stops, 0, "{d}");
        assert!(r.changes <= 2, "{d}");
    }

    /// Swinging 280/70 MB/s (3 s / 5 s), about 149 on average: on a real LTO-8 a constant rate
    /// wrote this without a pause. Free stretches average over the swings, so nothing moves.
    #[test]
    fn a_swinging_source_keeps_one_rate() {
        let src = |t: f64| if (t % 8.0) < 3.0 { 280e6 } else { 70e6 };
        let r = run(&backup(&src, 600.0));
        let d = r.describe();
        assert!(r.highest(0.0, 600.0) <= 155e6, "{d}");
        assert!(r.changes <= 1, "{d}");
        assert_eq!(r.stops, 0, "{d}");
    }

    /// A source in the gap is written at its lower edge, without a change.
    #[test]
    fn a_source_in_the_gap_stays_at_its_lower_edge() {
        let src = |_: f64| 200e6;
        let r = run(&backup(&src, 600.0));
        let d = r.describe();
        assert_eq!((r.highest(0.0, 600.0), r.changes, r.stops), (155e6, 0, 0), "{d}");
    }

    /// A source that slows for good: one step, to its rate.
    #[test]
    fn a_source_that_slows_for_good_settles_in_one_step() {
        let src = |t: f64| if t < 60.0 { 550e6 } else { 120e6 };
        let r = run(&backup(&src, 600.0));
        let d = r.describe();
        assert_eq!((r.changes, r.stops), (1, 0), "{d}");
        let last = r.rate_at(600.0);
        assert!((100e6..=125e6).contains(&last), "{d}");
    }

    /// Below the drive's slowest speed the buffer runs dry now and then; the rate stays at the
    /// floor.
    #[test]
    fn a_source_below_the_floor_runs_in_bursts() {
        let src = |_: f64| 40e6;
        let r = run(&Script { capacity: 2.0 * GIB, ..backup(&src, 600.0) });
        let d = r.describe();
        assert!(r.stops >= 1, "{d}");
        assert_eq!((r.changes, r.highest(0.0, 600.0)), (0, 66e6), "{d}");
    }

    /// The drive standing still at the end of each wrap (about 54 GB on LTO-7 media) only fills
    /// the buffer: nothing changes.
    #[test]
    fn wrap_turnarounds_change_nothing() {
        let src = |_: f64| 550e6;
        let r = run(&Script { stall: Some((54e9, 3.0)), ..backup(&src, 900.0) });
        let d = r.describe();
        assert!(r.moved > 200e9, "{d}");
        assert_eq!((r.changes, r.stops, r.highest(0.0, 900.0)), (0, 0, 300e6), "{d}");
    }

    /// A restore to a disk slower than the drive: down to its rate once, then held there (up to
    /// it exactly once it is measured running free).
    #[test]
    fn a_slow_consumer_is_matched() {
        let con = |_: f64| 120e6;
        let r = run(&restore(&con, 600.0));
        let d = r.describe();
        assert_eq!(r.stops, 0, "{d}");
        assert!(r.changes <= 2, "{d}");
        assert!((110e6..=125e6).contains(&r.rate_at(600.0)), "{d}");
    }

    /// A consumer swinging 300/120 MB/s every 4 s (210 on average): the read-ahead nearly fills
    /// in its slow spells, but the rate is not nudged down while the consumer is faster.
    #[test]
    fn a_swinging_consumer_gets_no_small_steps() {
        let con = |t: f64| if (t / 4.0) as u64 % 2 == 0 { 300e6 } else { 120e6 };
        let r = run(&restore(&con, 300.0));
        let d = r.describe();
        assert!(r.log.iter().all(|c| c.to < c.from * DOWN_MIN_STEP || c.to >= c.from * UP_MIN_STEP), "{d}");
        // From the top speed it settles near the average, and stays.
        assert!(r.changes <= 3 && r.log.iter().all(|c| c.secs < 120.0), "{d}");
        assert!((190e6..=215e6).contains(&r.rate_at(300.0)), "{d}");
        assert_eq!(r.stops, 0, "{d}");
    }

    /// A consumer faster than the drive that slows for 20 s (a directory of small files): down
    /// once, and back near full speed within a minute of its recovery.
    #[test]
    fn a_consumer_dip_costs_one_step_down_and_back() {
        let con = |t: f64| if (100.0..120.0).contains(&t) { 60e6 } else { 400e6 };
        let r = run(&restore(&con, 300.0));
        let d = r.describe();
        assert!(r.rate_at(99.0) >= 300e6, "{d}");
        // Up in at most two steps (the first measurement still holds some of the dip), each
        // after 15 s of evidence: back near full speed within a minute of the recovery.
        assert!(r.rate_at(180.0) >= 280e6, "{d}");
        assert_eq!(r.stops, 0, "{d}");
        assert!(r.changes <= 3, "{d}");
    }
}
