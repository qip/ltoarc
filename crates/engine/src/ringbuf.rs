//! Block ring buffer between the producer (record packing) and the tape writer thread.
//!
//! Without pacing the writer starts once the buffer holds `high` bytes (or the producer
//! has finished) and writes each burst at full speed (plain hysteresis, as mbuffer does).
//!
//! With pacing it streams at a steady rate set by a [`Pacer`], within the drive's
//! speed-matching range and out of its gap, so the drive slows down rather than stopping and
//! changes speed seldom. Once the producer fills the buffer it is held until the drive has
//! taken a band of it ([`band`]), and then refills it running free: how fast shows what the
//! source can deliver, which the pacer steps up to. A source slower than the drive is watched
//! while the buffer holds half its fill, and stepped down to only if it stays slower. Only a
//! source slower than the floor empties the buffer; then the drive stops, and starts again
//! once the buffer is nearly full, so each burst is as long as the buffer allows.
//!
//! When a session moves to the next cartridge, the producer drains the ring (everything
//! queued goes to the full cartridge), swaps cartridges while the writer idles, and resizes
//! the ring for the new one.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ltoarc_device::{TapeDrive, WriteStatus};

use crate::pacer::{band, PaceChange, Pacer, Probe, Sight, PROBE_HINT};
use crate::spool::{Spool, SpoolConfig};
pub use crate::pacer::Side;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pace {
    /// Slowest rate the drive streams at without stopping (bytes/s).
    pub floor: f64,
    /// Fastest rate the drive writes at (bytes/s).
    pub max: f64,
    /// Rates between these the drive cannot match (bytes/s, exclusive): fed at them it
    /// stops again and again. An LTO-8 half-height drive writing LTO-7 media streamed at up
    /// to 155 MB/s and from 280 MB/s, and paused 7 to 73 times a minute in between.
    pub gap: Option<(f64, f64)>,
}

impl Pace {
    /// Within `floor..=max`.
    pub fn range(floor: f64, max: f64) -> Pace {
        Pace { floor, max, gap: None }
    }

    /// The rate to pace at for `r`: within the drive's range, never inside its gap (down
    /// to its lower edge: the source waits a little, and the drive does not stop; full speed
    /// with the source unable to keep it fed made a real LTO-8 stall dozens of times a minute).
    /// Above a gap only the top speed is used, at full speed ([`Pace::full_speed`]): an LTO-8
    /// with LTO-7 media spent 25% of its time accelerating, decelerating or backhitching paced
    /// at 280 MB/s, 6% at 300, and 2% written as fast as it would take.
    pub fn snap(&self, r: f64) -> f64 {
        let r = r.clamp(self.floor, self.max);
        match self.gap {
            Some((lo, hi)) if r > lo && r < hi => lo,
            Some((_, hi)) if r >= hi => self.max,
            _ => r,
        }
    }

    /// The fastest rate to pace at that is not above `r` (for a step down): within the drive's
    /// range, below a gap's top speed only up to its lower edge.
    pub fn snap_down(&self, r: f64) -> f64 {
        let r = r.clamp(self.floor, self.max);
        match self.gap {
            Some((lo, _)) if r > lo && r < self.max => lo,
            _ => r,
        }
    }

    /// Whether `r` is the drive's top speed. That is not paced but overfed ([`OVERFEED`]): the
    /// drive takes what it can, holding the host off while its buffer is full (flow control,
    /// the tape keeps moving). Paced at exactly its rated top speed, the LTO-8 above thrashed
    /// three times as much.
    pub fn full_speed(&self, r: f64) -> bool {
        r >= self.max * 0.999
    }
}

/// At its top speed a drive is fed this much faster than its rated speed, so it never waits
/// for data.
pub const OVERFEED: f64 = 1.1;

#[derive(Debug, Clone, Copy)]
pub struct Config {
    /// Most bytes held in memory.
    pub capacity: u64,
    /// Bytes buffered before the writer starts (or restarts after running dry).
    pub high: u64,
    /// Match the drive's speed to the producer instead of writing bursts at full speed.
    pub pace: Option<Pace>,
    /// What the source is expected to deliver (bytes/s, from its benchmark): sizes the first
    /// band the producer is held across, before the source has been measured.
    pub hint: Option<f64>,
    /// What the drive writes at full speed (bytes/s): bursts start again without waiting for a
    /// full buffer when the source alone keeps up with that.
    pub drive_rate: Option<f64>,
}

impl Config {
    pub fn new(capacity: u64) -> Self {
        Config { capacity, high: capacity / 2, pace: None, hint: None, drive_rate: None }
    }

    /// Default: a quarter of available memory, up to 32 GiB (at least 64 MiB). Bursts stop the
    /// drive once per buffer-full, so a larger one wears the tape less.
    pub fn default_for_host() -> Self {
        let avail = meminfo("MemAvailable:").unwrap_or(4 << 30);
        Config::new((avail / 4).clamp(64 << 20, 32 << 30))
    }
}

/// A /proc/meminfo figure in bytes ("MemTotal:", "MemAvailable:").
pub fn meminfo(key: &str) -> Option<u64> {
    let m = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kib: u64 = m.lines().find(|l| l.starts_with(key))?.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}

impl Config {
    /// Where the first burst at full speed starts: once memory and spool (`total`) are nearly
    /// full, or after a short head start when the source is known to outrun the drive.
    pub fn bursts_from(total: u64, source: Option<f64>, drive: f64) -> u64 {
        match source {
            Some(s) if s >= drive => ((2.0 * drive) as u64).min(total),
            _ => (total as f64 * BURST_RESTART) as u64,
        }
    }
}

/// The rates a drive was paced at: what speed it was matched to.
#[derive(Debug, Default, Clone, Copy)]
pub struct Matched {
    pub bytes: u64,
    /// Time those bytes take at the paced rates.
    pub secs: f64,
    pub min: f64,
    pub max: f64,
    /// Times the paced rate was changed.
    pub changes: u64,
}

impl Matched {
    pub fn add(&mut self, len: u64, rate: f64) {
        if self.bytes == 0 {
            (self.min, self.max) = (rate, rate);
        }
        self.bytes += len;
        self.secs += len as f64 / rate;
        self.min = self.min.min(rate);
        self.max = self.max.max(rate);
    }

    pub fn merge(&mut self, o: &Matched) {
        if o.bytes == 0 {
            self.changes += o.changes;
            return;
        }
        if self.bytes == 0 {
            let changes = self.changes;
            *self = *o;
            self.changes += changes;
            return;
        }
        self.changes += o.changes;
        self.bytes += o.bytes;
        self.secs += o.secs;
        self.min = self.min.min(o.min);
        self.max = self.max.max(o.max);
    }

    /// Time-weighted average rate, if anything was paced.
    pub fn average(&self) -> Option<f64> {
        (self.bytes > 0 && self.secs > 0.0).then(|| self.bytes as f64 / self.secs)
    }

    /// "matched at about 152 MB/s (140-171, 3 rate changes)", or None when nothing was paced.
    pub fn describe(&self) -> Option<String> {
        let avg = self.average()?;
        Some(format!("matched at about {:.0} MB/s ({:.0}-{:.0}, {} rate change(s))", avg / 1e6, self.min / 1e6, self.max / 1e6, self.changes))
    }
}

#[derive(Debug, Default, Clone)]
pub struct WriterStats {
    pub blocks: u64,
    pub bytes: u64,
    /// Time spent inside drive writes.
    pub write_time: Duration,
    /// Bursts of continuous writing (each ends with the drive stopping).
    pub bursts: u64,
    /// Bursts that ended because the buffer ran dry while the source was still producing.
    pub underruns: u64,
    pub early_warning: bool,
    /// Rates the drive was paced at (empty when it wrote at full speed).
    pub matched: Matched,
    /// Each change of the paced rate, and why.
    pub pace_log: Vec<PaceChange>,
    /// What the drive reported about its tape motion while writing the session's data.
    pub drive: Option<crate::backup::Motion>,
}

/// A queued block: in memory, or spooled to disk at an offset.
enum Block {
    Mem(Vec<u8>),
    Disk { off: u64, len: u64 },
}

impl Block {
    fn len(&self) -> u64 {
        match self {
            Block::Mem(b) => b.len() as u64,
            Block::Disk { len, .. } => *len,
        }
    }
}

/// Where a pushed block goes.
#[derive(PartialEq)]
enum Room {
    Mem,
    Disk,
}

struct State {
    cfg: Config,
    q: VecDeque<Block>,
    /// Bytes queued, in memory and spooled; `cfg.capacity` bounds those in memory.
    bytes: u64,
    mem_bytes: u64,
    disk_bytes: u64,
    /// Bytes on their way to the spool (room taken, not queued yet).
    disk_pending: u64,
    /// Memory and spool room as configured (`cfg.capacity` and `disk_cap` are for the current
    /// cartridge).
    mem_max: u64,
    disk_max: u64,
    disk_cap: u64,
    /// Memory room for the current cartridge before any limit: `cfg.capacity` is this, or
    /// `mem_limit` when that is lower.
    vol_mem: u64,
    /// Memory the host can spare now ([`crate::memwatch`]); None: no limit.
    mem_limit: Option<u64>,
    /// The spool failed (a full or failing disk): memory only from then on.
    spool_failed: bool,
    /// A burst is under way: new blocks go to memory only, so a source faster than the drive
    /// does not pass through the spool's disk.
    bursting: bool,
    /// The producer waits for room: the buffer is as full as its blocks allow, whatever the
    /// share that is.
    full: bool,
    closed: bool,
    early_warning: bool,
    failed: Option<String>,
    /// (time, total bytes pushed) samples over the last few seconds.
    samples: VecDeque<(Instant, u64)>,
    pushed: u64,
    /// The writer has started its first burst.
    started: bool,
    /// Write out everything queued regardless of the watermark (volume switch).
    draining: bool,
    /// The writer holds a block it has taken off the queue but not yet written.
    writing: bool,
    /// The source's rate while it runs free of the buffer.
    probe: Probe,
    /// The rate the writer paces the burst under way at (None: not paced, or between bursts).
    rate: Option<f64>,
}

impl State {
    /// The source alone keeps up with the drive at full speed: memory is full, and it has been
    /// delivering at least that fast. A burst then need not wait for the spool to fill.
    fn source_keeps_up(&self, now: Instant) -> bool {
        self.mem_bytes + (1 << 20) > self.cfg.capacity && matches!((self.producer_rate(now), self.cfg.drive_rate), (Some(s), Some(d)) if s >= d)
    }

    /// Memory room now: for the current cartridge, within the host's limit (at least a few
    /// blocks).
    fn mem_now(&self) -> u64 {
        match self.mem_limit {
            Some(l) => self.vol_mem.min(l.max(4 << 20)),
            None => self.vol_mem,
        }
    }

    /// Memory and spool room for the current cartridge.
    fn total_cap(&self) -> u64 {
        self.cfg.capacity + if self.spool_failed { 0 } else { self.disk_cap }
    }

    /// Where a block of `len` bytes would fit now.
    fn room(&self, len: u64) -> Option<Room> {
        if self.mem_bytes + len <= self.cfg.capacity {
            Some(Room::Mem)
        } else if self.disk_cap > 0
            && !self.spool_failed
            && !self.bursting
            && self.cfg.pace.is_none()
            && self.disk_bytes + self.disk_pending + len <= self.disk_cap
        {
            Some(Room::Disk)
        } else {
            None
        }
    }

    /// Producer rate over the sample window up to `now` (bytes/s), once there is a meaningful
    /// window (a tenth of a second will do at the start: the writer must not begin far off it).
    fn producer_rate(&self, now: Instant) -> Option<f64> {
        let (t0, b0) = *self.samples.front()?;
        let span = now.saturating_duration_since(t0).as_secs_f64();
        (span >= 0.1).then(|| (self.pushed - b0) as f64 / span)
    }
}

/// Window the other side's rate is measured over: long enough not to follow every hiccup
/// of a filesystem.
const RATE_WINDOW: Duration = Duration::from_secs(8);

/// Writes restart after a stop once the buffer is this full (paced; bursts as long as
/// possible when the source is slower than the drive's slowest speed).
pub const WRITE_RESTART: f64 = 0.9;
/// Bursts at full speed restart after running dry once the buffer, memory and spool, is this
/// full: each stop then carries as much data as the buffer holds.
pub const BURST_RESTART: f64 = 0.95;

/// Spooled data read ahead of the drive.
const READ_AHEAD: u64 = 64 << 20;

/// The writer's side of the spool reader: blocks asked for, in order, and their data.
struct SpoolAhead {
    req: std::sync::mpsc::Sender<(u64, u64)>,
    data: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>,
    /// Asked for and not taken yet: (offset, length), in order.
    inflight: VecDeque<(u64, u64)>,
    /// Offset of the last block asked for: spool offsets grow in queue order.
    last: Option<u64>,
}

impl SpoolAhead {
    fn asked(&self, off: u64) -> bool {
        self.last.is_some_and(|l| off <= l)
    }

    fn ahead(&self) -> u64 {
        self.inflight.iter().map(|b| b.1).sum()
    }

    fn ask(&mut self, off: u64, len: u64) -> std::io::Result<()> {
        self.req.send((off, len)).map_err(|_| std::io::Error::other("the spool reader stopped"))?;
        self.inflight.push_back((off, len));
        self.last = Some(off);
        Ok(())
    }

    /// The block spooled at `off`, which must be the next one asked for.
    fn take(&mut self, off: u64) -> std::io::Result<Vec<u8>> {
        match self.inflight.pop_front() {
            Some((o, _)) if o == off => self.data.recv().map_err(|_| std::io::Error::other("the spool reader stopped"))?,
            other => Err(std::io::Error::other(format!("spool read out of order: wanted {off}, next is {other:?}"))),
        }
    }
}
/// Reads restart after the buffer filled once it is down to this (paced).
pub const READ_RESTART: f64 = 0.1;

pub struct Ring {
    st: Mutex<State>,
    cv: Condvar,
    /// Disk room behind the memory, for bursts.
    spool: Option<Spool>,
    meter: Option<Arc<Meter>>,
    /// Which of the meter's rings this is (in the order they were made).
    lane: usize,
}

/// Counters for showing a session's progress while it writes, summed over its buffers:
/// bytes waiting in them, their size, and bytes the drives have taken; and how the drives
/// are paced.
#[derive(Debug, Default)]
pub struct Meter {
    pub buffered: AtomicU64,
    pub capacity: AtomicU64,
    pub written: AtomicU64,
    /// Rings counting into it.
    pub rings: AtomicU64,
    /// What the source delivered running free, as a ring last measured it (bytes/s; 0: not
    /// yet). With several rings, each sees its share of the source.
    pub free_rate: AtomicU64,
    /// Pace changes not shown yet, with the ring that made them.
    pub events: Mutex<Vec<(usize, PaceChange)>>,
    /// Other things to tell not shown yet (the buffer cut for memory, ...).
    pub notes: Mutex<Vec<String>>,
}

/// The drive a session writes to: the caller's, or one the tape set moved the session to
/// (a cartridge of another generation or in another library).
pub struct DriveSlot<'a> {
    first: &'a mut dyn TapeDrive,
    other: Option<Box<dyn TapeDrive>>,
}

impl<'a> DriveSlot<'a> {
    pub fn new(drive: &'a mut dyn TapeDrive) -> Self {
        DriveSlot { first: drive, other: None }
    }

    pub fn get(&mut self) -> &mut dyn TapeDrive {
        match &mut self.other {
            Some(d) => &mut **d,
            None => &mut *self.first,
        }
    }

    pub fn replace(&mut self, drive: Box<dyn TapeDrive>) {
        self.other = Some(drive);
    }
}

/// The drive, shared between the writer thread and the volume switch.
pub type SharedDrive<'a> = Mutex<DriveSlot<'a>>;

impl Ring {
    pub fn new(cfg: Config) -> Self {
        Ring {
            st: Mutex::new(State {
                cfg,
                q: VecDeque::new(),
                bytes: 0,
                mem_bytes: 0,
                disk_bytes: 0,
                disk_pending: 0,
                mem_max: cfg.capacity,
                disk_max: 0,
                disk_cap: 0,
                vol_mem: cfg.capacity,
                mem_limit: None,
                spool_failed: false,
                bursting: false,
                full: false,
                closed: false,
                early_warning: false,
                failed: None,
                samples: VecDeque::new(),
                pushed: 0,
                started: false,
                draining: false,
                writing: false,
                probe: Probe::new(Side::Write),
                rate: None,
            }),
            cv: Condvar::new(),
            spool: None,
            meter: None,
            lane: 0,
        }
    }

    /// With disk room behind the memory (for bursts): `cfg.size` bytes in a directory of its
    /// own under `cfg.dir`. If it cannot be made, the ring says so and uses memory only.
    pub fn spooled(mut self, cfg: Option<SpoolConfig>) -> Self {
        let Some(c) = cfg.filter(|c| c.size > 0) else { return self };
        match Spool::create(&c.dir) {
            Ok(sp) => {
                let mut st = self.st.lock().unwrap();
                (st.disk_max, st.disk_cap) = (c.size, c.size);
                drop(st);
                self.count(|m| {
                    m.capacity.fetch_add(c.size, Ordering::Relaxed);
                });
                self.spool = Some(sp);
            }
            Err(e) => eprintln!("warning: no spool in {}: {e}; buffering in memory only", c.dir.display()),
        }
        self
    }

    /// A ring that counts into `meter` as well.
    pub fn metered(cfg: Config, meter: Arc<Meter>) -> Self {
        meter.capacity.fetch_add(cfg.capacity, Ordering::Relaxed);
        let lane = meter.rings.fetch_add(1, Ordering::Relaxed) as usize;
        Ring { meter: Some(meter), lane, ..Ring::new(cfg) }
    }

    fn count(&self, f: impl FnOnce(&Meter)) {
        if let Some(m) = &self.meter {
            f(m);
        }
    }

    /// Queue a block; blocks while the buffer is full. Fails if the writer has failed.
    ///
    /// While a paced burst runs, a full buffer holds the producer until the drive has taken a
    /// band of it (sized so that refilling it takes about 15 s at the source's last measured
    /// rate, 5-25% of the buffer); it then refills it running free, which shows what the
    /// source can deliver.
    pub fn push(&self, block: Vec<u8>) -> Result<(), String> {
        let len = block.len() as u64;
        let mut st = self.st.lock().unwrap();
        if st.room(len).is_none() && !st.q.is_empty() && st.failed.is_none() {
            let now = Instant::now();
            st.probe.hold(now);
            let resume = match (st.cfg.pace, st.rate) {
                (Some(p), Some(r)) => {
                    let measured = st.probe.rate(now, PROBE_HINT).map(|m| m.rate).or(st.cfg.hint);
                    st.cfg.capacity.saturating_sub(band(st.cfg.capacity, r, measured, &p))
                }
                _ => u64::MAX,
            };
            // Past the band only while the burst runs (it drains the buffer).
            while (st.room(len).is_none() || (st.bytes > resume && st.rate.is_some())) && !st.q.is_empty() && st.failed.is_none() {
                st.full = st.room(len).is_none();
                self.cv.notify_all();
                st = self.cv.wait(st).unwrap();
            }
            st.full = false;
            let pushed = st.pushed;
            st.probe.release(Instant::now(), pushed);
        }
        if let Some(e) = &st.failed {
            return Err(e.clone());
        }
        // Memory first; the spool while the drive stands between bursts and memory is full.
        let item = if st.room(len) == Some(Room::Disk) {
            st.disk_pending += len;
            drop(st);
            let spooled = self.spool.as_ref().map(|sp| sp.append(&block));
            st = self.st.lock().unwrap();
            st.disk_pending -= len;
            match spooled {
                Some(Ok(off)) => {
                    st.disk_bytes += len;
                    Block::Disk { off, len }
                }
                failed => {
                    if let Some(Err(e)) = failed {
                        eprintln!("warning: spool failed ({e}); buffering in memory only from now on");
                    }
                    st.spool_failed = true;
                    while st.mem_bytes + len > st.cfg.capacity && !st.q.is_empty() && st.failed.is_none() {
                        st = self.cv.wait(st).unwrap();
                    }
                    if let Some(e) = &st.failed {
                        return Err(e.clone());
                    }
                    st.mem_bytes += len;
                    Block::Mem(block)
                }
            }
        } else {
            st.mem_bytes += len;
            Block::Mem(block)
        };
        st.bytes += len;
        st.pushed += len;
        self.count(|m| {
            m.buffered.fetch_add(len, Ordering::Relaxed);
        });
        let now = Instant::now();
        let pushed = st.pushed;
        st.probe.sample(now, pushed);
        if st.samples.back().is_none_or(|(t, _)| now.duration_since(*t) >= Duration::from_millis(50)) {
            st.samples.push_back((now, pushed));
            while st.samples.front().is_some_and(|(t, _)| now.duration_since(*t) > RATE_WINDOW) {
                st.samples.pop_front();
            }
        }
        st.q.push_back(item);
        self.cv.notify_all();
        Ok(())
    }

    /// No more blocks: the writer drains the buffer and returns.
    pub fn close(&self) {
        self.st.lock().unwrap().closed = true;
        self.cv.notify_all();
    }

    pub fn early_warning(&self) -> bool {
        self.st.lock().unwrap().early_warning
    }

    pub fn buffered(&self) -> u64 {
        self.st.lock().unwrap().bytes
    }

    /// (bytes queued in memory, memory room now, within any limit): what is left of the
    /// memory the ring may use, for reading the source ahead during a cartridge change.
    pub fn memory(&self) -> (u64, u64) {
        let st = self.st.lock().unwrap();
        (st.mem_bytes, st.mem_limit.map_or(st.mem_max, |l| l.min(st.mem_max)))
    }

    /// Memory room as configured.
    pub fn memory_configured(&self) -> u64 {
        self.st.lock().unwrap().mem_max
    }

    /// Hold at most `limit` bytes in memory (None: as configured), because the host needs the
    /// rest. Blocks already queued stay; the producer waits until the drive has written the
    /// excess (or uses the spool), and bursts start from the smaller buffer.
    pub fn limit_memory(&self, limit: Option<u64>) {
        let mut st = self.st.lock().unwrap();
        let old = st.total_cap();
        st.mem_limit = limit;
        st.cfg.capacity = st.mem_now();
        let new = st.total_cap();
        self.count(|m| {
            m.capacity.fetch_add(new, Ordering::Relaxed);
            m.capacity.fetch_sub(old, Ordering::Relaxed);
        });
        self.cv.notify_all();
    }

    pub fn started(&self) -> bool {
        self.st.lock().unwrap().started
    }

    pub fn config(&self) -> Config {
        self.st.lock().unwrap().cfg
    }

    /// Have the writer write out everything queued, and wait until it has (and is idle, so
    /// the caller may use the drive). Used before a volume switch.
    pub fn drain(&self) -> Result<(), String> {
        let mut st = self.st.lock().unwrap();
        // The producer waits through the switch: not the source's own pace.
        st.probe.hold(Instant::now());
        st.draining = true;
        self.cv.notify_all();
        while (!st.q.is_empty() || st.writing) && st.failed.is_none() {
            st = self.cv.wait(st).unwrap();
        }
        st.draining = false;
        match &st.failed {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    /// After a drained volume switch: clear early warning, size the ring for the new
    /// cartridge (`capacity`: memory and spool together, memory first), and pace for its drive.
    pub fn new_volume(&self, capacity: u64, high: u64, pace: Option<Pace>) {
        let mut st = self.st.lock().unwrap();
        st.early_warning = false;
        let old = st.total_cap();
        let mem = st.mem_max.min(capacity);
        st.vol_mem = mem;
        st.cfg.capacity = st.mem_now();
        st.disk_cap = st.disk_max.min(capacity - mem);
        let new = st.total_cap();
        self.count(|m| {
            m.capacity.fetch_add(new, Ordering::Relaxed);
            m.capacity.fetch_sub(old, Ordering::Relaxed);
        });
        st.cfg.high = high.min(new);
        st.cfg.pace = pace;
        self.cv.notify_all();
    }

    /// Memory and spool room this ring has for the current cartridge.
    pub fn capacity(&self) -> u64 {
        self.st.lock().unwrap().total_cap()
    }

    /// The writer failed: drop what is queued and let the producer know.
    fn fail(&self, msg: String) -> String {
        let mut st = self.st.lock().unwrap();
        st.failed = Some(msg.clone());
        st.q.clear();
        let dropped = st.bytes;
        self.count(|m| {
            m.buffered.fetch_sub(dropped, Ordering::Relaxed);
        });
        (st.bytes, st.mem_bytes, st.disk_bytes) = (0, 0, 0);
        st.writing = false;
        st.bursting = false;
        self.cv.notify_all();
        msg
    }

    /// Writer thread body: write bursts until the ring is closed and empty. With a spool, a
    /// thread of its own reads spooled blocks ahead of the drive, so the drive keeps its full
    /// speed while the spool's disk reads (read one at a time between writes, an LTO-8 fell to
    /// slower speeds and thrashed).
    pub fn write_to(&self, drive: &SharedDrive<'_>) -> Result<WriterStats, String> {
        let Some(sp) = &self.spool else { return self.write_loop(drive, None) };
        std::thread::scope(|s| {
            let (req, requests) = std::sync::mpsc::channel::<(u64, u64)>();
            let (sent, data) = std::sync::mpsc::channel();
            s.spawn(move || {
                for (off, len) in requests {
                    if sent.send(sp.read(off, len as usize)).is_err() {
                        break;
                    }
                }
            });
            // Dropped when the writer returns, which ends the reader.
            let mut ahead = SpoolAhead { req, data, inflight: VecDeque::new(), last: None };
            self.write_loop(drive, Some(&mut ahead))
        })
    }

    fn write_loop(&self, drive: &SharedDrive<'_>, mut ahead: Option<&mut SpoolAhead>) -> Result<WriterStats, String> {
        let mut stats = WriterStats::default();
        // One pacer for the session: what it learnt about the source carries over the drive's
        // stops and cartridge changes.
        let mut pacer = Pacer::new(Side::Write);
        // The last burst ended with the buffer run dry (not at the end or a cartridge change).
        let mut ran_dry = false;
        loop {
            {
                let mut st = self.st.lock().unwrap();
                loop {
                    let total = st.total_cap();
                    // Paced, a burst starts with the buffer nearly full: as long a burst as it
                    // holds. Bursts at full speed after running dry wait for memory and spool
                    // to fill, unless the source alone keeps up with the drive.
                    let start_at = if st.cfg.pace.is_some() {
                        ((total as f64 * WRITE_RESTART) as u64).max(st.cfg.high.min(total))
                    } else if ran_dry {
                        (total as f64 * BURST_RESTART) as u64
                    } else {
                        st.cfg.high.min(total)
                    };
                    let early = st.cfg.pace.is_none() && ran_dry && st.source_keeps_up(Instant::now());
                    if st.closed || st.bytes >= start_at || st.full || early || (st.draining && !st.q.is_empty()) {
                        break;
                    }
                    st = self.cv.wait(st).unwrap();
                }
                if st.closed && st.q.is_empty() {
                    stats.early_warning = st.early_warning;
                    stats.matched.changes += pacer.changes;
                    return Ok(stats);
                }
                st.started = true;
                st.bursting = true;
            }
            stats.bursts += 1;
            let mut next_due = Instant::now();
            // The drive starts afresh after a stop, at what the source was measured at.
            let mut fresh = true;
            loop {
                let (item, rate, full, upcoming) = {
                    let mut st = self.st.lock().unwrap();
                    match st.q.pop_front() {
                        Some(b) => {
                            let len = b.len();
                            st.bytes -= len;
                            match b {
                                Block::Mem(_) => st.mem_bytes -= len,
                                Block::Disk { .. } => st.disk_bytes -= len,
                            }
                            self.count(|m| {
                                m.buffered.fetch_sub(len, Ordering::Relaxed);
                            });
                            st.writing = true;
                            self.cv.notify_all();
                            let pace = st.cfg.pace;
                            let rate = match pace {
                                None => None,
                                // The producer done, or the buffer draining for a cartridge
                                // change: held while the buffer drains.
                                Some(p) if st.closed || st.draining => Some(pacer.hold(p.max, p)),
                                Some(p) => {
                                    let now = Instant::now();
                                    let sight = Sight {
                                        now,
                                        slack: st.bytes as f64 / st.total_cap().max(1) as f64,
                                        moved: st.pushed,
                                        recent: st.producer_rate(now),
                                        free: st.probe.rate(now, Side::Write.probe_min()),
                                        hint: st.cfg.hint,
                                    };
                                    if let Some(m) = sight.free {
                                        self.count(|mt| mt.free_rate.store(m.rate as u64, Ordering::Relaxed));
                                    }
                                    let r = if std::mem::take(&mut fresh) { pacer.start(&sight, p) } else { pacer.next(&sight, p) };
                                    st.rate = Some(r);
                                    Some(r)
                                }
                            };
                            let full = matches!((pace, rate), (Some(p), Some(r)) if p.full_speed(r));
                            // Spooled blocks coming up, to read ahead of the drive (in batches,
                            // so the queue is not searched at every block).
                            let mut upcoming = Vec::new();
                            if let Some(a) = ahead.as_deref() {
                                let mut room = READ_AHEAD.saturating_sub(a.ahead());
                                if room >= READ_AHEAD / 8 {
                                    for q in st.q.iter() {
                                        if let Block::Disk { off, len } = q {
                                            if room == 0 {
                                                break;
                                            }
                                            if !a.asked(*off) {
                                                upcoming.push((*off, *len));
                                                room = room.saturating_sub(*len);
                                            }
                                        }
                                    }
                                }
                            }
                            (b, rate, full, upcoming)
                        }
                        None => {
                            ran_dry = !st.closed && !st.draining;
                            if ran_dry {
                                stats.underruns += 1;
                            }
                            st.rate = None;
                            st.bursting = false;
                            self.cv.notify_all();
                            break;
                        }
                    }
                };
                for c in pacer.take_log() {
                    self.count(|m| m.events.lock().unwrap().push((self.lane, c.clone())));
                    stats.pace_log.push(c);
                }
                let block = match item {
                    Block::Mem(b) => b,
                    Block::Disk { off, len } => {
                        let read = match ahead.as_deref_mut() {
                            // This block first (if not asked for yet), then those coming up.
                            Some(a) => (|| {
                                if !a.asked(off) {
                                    a.ask(off, len)?;
                                }
                                for (o, l) in upcoming {
                                    a.ask(o, l)?;
                                }
                                a.take(off)
                            })(),
                            None => Err(std::io::Error::other("no spool")),
                        };
                        match read {
                            Ok(b) => b,
                            Err(e) => return Err(self.fail(format!("reading the spool failed: {e}"))),
                        }
                    }
                };
                if let Some(rate) = rate {
                    // The top speed is overfed: the drive takes what it can.
                    let feed = if full { rate * OVERFEED } else { rate };
                    if !full {
                        stats.matched.add(block.len() as u64, rate);
                    }
                    if let Some(wait) = next_due.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    next_due = next_due.max(Instant::now() - Duration::from_millis(200))
                        + Duration::from_secs_f64(block.len() as f64 / feed);
                }
                let t = Instant::now();
                let r = drive.lock().unwrap().get().write_block(&block);
                stats.write_time += t.elapsed();
                {
                    let mut st = self.st.lock().unwrap();
                    st.writing = false;
                    self.cv.notify_all();
                }
                match r {
                    Ok(WriteStatus::EarlyWarning) => {
                        stats.early_warning = true;
                        self.st.lock().unwrap().early_warning = true;
                    }
                    Ok(WriteStatus::Ok) => {}
                    Err(e) => return Err(self.fail(format!("tape write failed: {e}"))),
                }
                stats.blocks += 1;
                stats.bytes += block.len() as u64;
                self.count(|m| {
                    m.written.fetch_add(block.len() as u64, Ordering::Relaxed);
                });
            }
        }
    }
}
