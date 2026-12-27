//! Reading tape ahead of its consumer, so the drive keeps streaming on read-back (restore,
//! verify, tape-to-tape copy).
//!
//! A reader thread owns the drive and reads planned extents (runs of blocks) into a memory
//! buffer with hysteresis: it reads while there is room and, once the buffer is full, waits
//! until it has drained to half before moving the tape again. A consumer slower than the
//! drive then costs one stop per half buffer instead of a stop every few blocks. Between
//! extents the reader locates on its own, while the consumer works through what is buffered.
//!
//! With pacing the reader matches the drive to the consumer instead, the mirror of a paced
//! backup (a [`Pacer`] with `Side::Read`), within the drive's speed-matching range, so the
//! drive slows down rather than stopping and changes speed seldom. Once the consumer empties
//! the buffer it is held until the drive has read a band of it ([`band`]), and then takes it
//! running free: how fast shows what it can do, which the read rate steps up to. A consumer
//! slower than the drive is watched while the buffer keeps half its room, and stepped down to
//! only if it stays slower. What the pacer learnt carries over extents. A tape-to-tape copy
//! paces the faster drive to the slower one this way. Only a consumer slower than the drive's
//! slowest speed fills the buffer; then the drive stops, and reads again once the buffer is
//! nearly empty, so each burst is as long as the buffer allows.
//!
//! A block the drive cannot read (a medium error) is passed on as such, and the reader goes on
//! with the next one: its consumer loses what is in that block, not the rest of the cartridge.
//! Each may take the drive minutes of retries, so a stretch that stays unreadable is skipped,
//! and the cartridge given up when that does not help. Any other error ends the read.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ltoarc_device::{Error as DevError, Position, ReadStatus, TapeDrive};
use ltoarc_format::stream::BlockSource;

use crate::pacer::{band, PaceChange, Pacer, Probe, Side, Sight, PROBE_HINT};
use crate::ringbuf::{Matched, Pace, READ_RESTART};

/// Blocks `start..=end` of a partition (`end` None: up to the next filemark).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    pub partition: u8,
    pub start: u64,
    pub end: Option<u64>,
}

enum Item {
    Block(u64, Vec<u8>),
    Filemark(u64),
    /// The reader moved on to the next extent.
    Jump,
    /// Blocks that could not be read; the reader went on after them.
    Bad(BadBlocks),
    /// The reader stopped before the end of its extents (`State::stopped` says why).
    Stop,
}

/// Blocks `first..=last` of a partition that could not be read, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadBlocks {
    pub partition: u8,
    pub first: u64,
    pub last: u64,
    pub why: String,
}

impl std::fmt::Display for BadBlocks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.first == self.last {
            write!(f, "block {} cannot be read: {}", self.first, self.why)
        } else {
            write!(f, "blocks {}-{} cannot be read: {}", self.first, self.last, self.why)
        }
    }
}

/// After this many unreadable blocks in a row, those after them are skipped `BAD_SKIP` at a
/// time (to the next extent, when the end of this one is not known) ...
const BAD_RUN: u64 = 32;
const BAD_SKIP: u64 = 1024;
/// ... and after this many the cartridge is given up,
const BAD_GIVE_UP: u64 = 64;
/// as it is after this many in all. (Damage across the tape comes back on every wrap, of which
/// a cartridge has some hundreds.)
const BAD_TOTAL: u64 = 2048;

struct State {
    q: VecDeque<Item>,
    bytes: u64,
    done: bool,
    /// The consumer has gone; the reader stops.
    cancelled: bool,
    /// (time, total bytes taken by the consumer) over the last few seconds.
    samples: VecDeque<(Instant, u64)>,
    taken: u64,
    /// The consumer's rate while it runs free of the buffer.
    probe: Probe,
    /// The paced read rate, while it is below the drive's top speed.
    rate: Option<f64>,
    /// The consumer found the buffer empty and waits until it holds this much.
    held: Option<u64>,
    /// Filemarks, extent jumps and errors queued: these release a held consumer.
    marks: usize,
    /// What could not be read so far, in the order it was met, and why the reader stopped
    /// before the end.
    bad: Vec<BadBlocks>,
    stopped: Option<String>,
}

impl State {
    fn consumer_rate(&self) -> Option<f64> {
        let (t0, b0) = *self.samples.front()?;
        let (t1, b1) = *self.samples.back()?;
        let span = t1.duration_since(t0).as_secs_f64();
        (span >= 0.5).then(|| (b1 - b0) as f64 / span)
    }
}

const RATE_WINDOW: Duration = Duration::from_secs(8);

/// After the drive starts streaming (a read, an extent, a restart after the buffer filled), the
/// consumer is not held at first: finding the buffer empty then says nothing about it, and
/// holding it would starve what it feeds (the writing drive of a copy) just as that starts.
const HOLD_GRACE: Duration = Duration::from_secs(2);

/// The buffer between the reader thread and the consumer.
pub struct ReadAhead {
    st: Mutex<State>,
    cv: Condvar,
    capacity: u64,
    pace: Option<Pace>,
    /// Rate to start at before the consumer's is known (default: the drive's maximum).
    start_rate: Option<f64>,
    /// Progress counters: bytes the drive read (`written`), bytes waiting, the buffer's size.
    meter: Option<Arc<crate::ringbuf::Meter>>,
}

#[derive(Debug, Default, Clone)]
pub struct ReadStats {
    pub blocks: u64,
    pub bytes: u64,
    pub locates: u64,
    /// Times the buffer filled up and the drive was stopped until it had drained to half.
    pub pauses: u64,
    /// Rates the reads were paced at.
    pub matched: Matched,
    /// Each change of the paced rate, and why.
    pub pace_log: Vec<PaceChange>,
    /// Time spent reading (from the first read to the last).
    pub secs: f64,
    /// What the drive reported about its tape motion while reading.
    pub drive: Option<crate::backup::Motion>,
    /// Blocks that could not be read.
    pub bad: Vec<BadBlocks>,
}

impl ReadStats {
    pub fn merge(&mut self, o: &ReadStats) {
        self.blocks += o.blocks;
        self.bytes += o.bytes;
        self.locates += o.locates;
        self.pauses += o.pauses;
        self.matched.merge(&o.matched);
        self.pace_log.extend(o.pace_log.iter().cloned());
        self.secs += o.secs;
        if let Some(m) = &o.drive {
            self.drive.get_or_insert_with(Default::default).merge(m);
        }
        self.bad.extend(o.bad.iter().cloned());
    }

    /// For reports, one line per change of the paced rate: "+42 s pace 300 → 120 MB/s:
    /// read-ahead 51% full, the consumer at 118 MB/s since the read-ahead was nearly empty".
    pub fn pace_lines(&self) -> Vec<String> {
        self.pace_log.iter().map(|c| format!("+{:.0} s {c}", c.secs)).collect()
    }

    /// For reports: "301.2 MB/s reading, full speed, 1 locate(s), read-ahead buffer full 0
    /// time(s); drive: tape moving at ...".
    pub fn describe(&self) -> String {
        let bad: u64 = self.bad.iter().map(|b| b.last - b.first + 1).sum();
        format!(
            "{:.1} MB/s reading, {}, {} locate(s), {}read-ahead buffer full {} time(s); drive: {}",
            self.bytes as f64 / self.secs.max(1e-3) / 1e6,
            self.matched.describe().unwrap_or_else(|| "full speed".into()),
            self.locates,
            if bad > 0 { format!("{bad} block(s) unreadable, ") } else { String::new() },
            self.pauses,
            self.drive.map_or_else(|| "no motion counters".into(), |m| m.describe_read(self.bytes, self.locates))
        )
    }
}

impl ReadAhead {
    pub fn new(capacity: u64) -> ReadAhead {
        ReadAhead::paced(capacity, None, None)
    }

    /// Read at the consumer's rate within `pace` (the drive's speed-matching range),
    /// starting at `start_rate`.
    pub fn paced(capacity: u64, pace: Option<Pace>, start_rate: Option<f64>) -> ReadAhead {
        ReadAhead {
            st: Mutex::new(State {
                q: VecDeque::new(),
                bytes: 0,
                done: false,
                cancelled: false,
                samples: VecDeque::new(),
                taken: 0,
                probe: Probe::new(Side::Read),
                rate: None,
                held: None,
                marks: 0,
                bad: Vec::new(),
                stopped: None,
            }),
            cv: Condvar::new(),
            capacity: capacity.max(4 << 20),
            pace,
            start_rate,
            meter: None,
        }
    }

    /// Counting into `meter` as well, for showing progress: what the drive read, and how full
    /// the read-ahead is.
    pub fn metered(mut self, meter: Arc<crate::ringbuf::Meter>) -> ReadAhead {
        meter.capacity.fetch_add(self.capacity, Ordering::Relaxed);
        meter.rings.fetch_add(1, Ordering::Relaxed);
        self.meter = Some(meter);
        self
    }

    /// What the pacer sees: the buffer's free room, and the consumer.
    fn sight(&self, now: Instant) -> Sight {
        let st = self.st.lock().unwrap();
        Sight {
            now,
            slack: 1.0 - st.bytes as f64 / self.capacity as f64,
            moved: st.taken,
            recent: st.consumer_rate(),
            free: st.probe.rate(now, Side::Read.probe_min()),
            hint: self.start_rate,
        }
    }

    /// The paced read rate, below the drive's top speed (None: reading at full speed, or
    /// stopped): only then is the consumer held across a band.
    fn set_rate(&self, rate: Option<f64>) {
        self.st.lock().unwrap().rate = rate;
    }

    fn push(&self, item: Item, len: u64, stats: &mut ReadStats) -> bool {
        let mut st = self.st.lock().unwrap();
        if st.bytes + len > self.capacity && !st.cancelled {
            // Full: let the drive stop, and start again once the buffer is nearly empty when
            // paced (the consumer is slower than the drive's slowest speed: long bursts),
            // half empty otherwise.
            stats.pauses += 1;
            let resume = if self.pace.is_some() { (self.capacity as f64 * READ_RESTART) as u64 } else { self.capacity / 2 };
            while st.bytes > resume && !st.cancelled {
                st = self.cv.wait(st).unwrap();
            }
        }
        if st.cancelled {
            return false;
        }
        if !matches!(item, Item::Block(..)) {
            st.marks += 1;
        }
        if let Some(m) = &self.meter {
            m.written.fetch_add(len, Ordering::Relaxed);
            m.buffered.fetch_add(len, Ordering::Relaxed);
        }
        st.bytes += len;
        st.q.push_back(item);
        self.cv.notify_all();
        true
    }

    fn pop(&self) -> Option<Item> {
        let mut st = self.st.lock().unwrap();
        loop {
            if let Some(until) = st.held {
                // Held: until a band is buffered, or something other than data comes.
                if st.bytes < until && st.marks == 0 && !st.done && !st.cancelled {
                    st = self.cv.wait(st).unwrap();
                    continue;
                }
                st.held = None;
                let taken = st.taken;
                st.probe.release(Instant::now(), taken);
            }
            if let Some(item) = st.q.pop_front() {
                if let Item::Block(_, d) = &item {
                    st.bytes -= d.len() as u64;
                    st.taken += d.len() as u64;
                    let (now, taken) = (Instant::now(), st.taken);
                    if st.samples.back().is_none_or(|(t, _)| now.duration_since(*t) >= Duration::from_millis(50)) {
                        st.samples.push_back((now, taken));
                        while st.samples.front().is_some_and(|(t, _)| now.duration_since(*t) > RATE_WINDOW) {
                            st.samples.pop_front();
                        }
                    }
                    st.probe.sample(now, taken);
                    if let Some(m) = &self.meter {
                        m.buffered.fetch_sub(d.len() as u64, Ordering::Relaxed);
                    }
                } else {
                    st.marks -= 1;
                }
                self.cv.notify_all();
                return Some(item);
            }
            if st.done {
                return None;
            }
            // Empty: the consumer caught up with the drive. Waiting on it, it no longer runs
            // free (its rate would only echo the drive's), so the probe's stretch ends, paced
            // or not. Paced below its top speed, it is held until the drive has read a band
            // (sized so that taking it takes about 15 s at the consumer's last measured rate,
            // 5-25% of the buffer), then takes it running free, which shows what it can do.
            let now = Instant::now();
            st.probe.hold(now);
            if let (Some(r), Some(p)) = (st.rate, self.pace) {
                let measured = st.probe.rate(now, PROBE_HINT).map(|m| m.rate).or(self.start_rate);
                st.held = Some(band(self.capacity, r, measured, &p));
            }
            st = self.cv.wait(st).unwrap();
        }
    }

    fn peek_pos(&self) -> Option<Option<u64>> {
        let mut st = self.st.lock().unwrap();
        loop {
            match st.q.front() {
                Some(Item::Block(p, _)) | Some(Item::Filemark(p)) => return Some(Some(*p)),
                Some(Item::Bad(b)) => return Some(Some(b.first)),
                Some(_) => return Some(None),
                None if st.done => return None,
                None => st = self.cv.wait(st).unwrap(),
            }
        }
    }

    /// Blocks `first..=last` cannot be read. False when the consumer has gone.
    fn push_bad(&self, partition: u8, first: u64, last: u64, why: &str, stats: &mut ReadStats) -> bool {
        let bad = BadBlocks { partition, first, last, why: why.into() };
        // Neighbours with the same fault are one stretch.
        let extend = |v: &mut Vec<BadBlocks>| match v.last_mut() {
            Some(b) if b.partition == partition && b.last + 1 == first && b.why == bad.why => b.last = last,
            _ => v.push(bad.clone()),
        };
        extend(&mut stats.bad);
        extend(&mut self.st.lock().unwrap().bad);
        self.push(Item::Bad(bad), 0, stats)
    }

    /// The reader ends here, before the end of its extents.
    fn stop(&self, why: String, stats: &mut ReadStats) {
        self.st.lock().unwrap().stopped = Some(why);
        self.push(Item::Stop, 0, stats);
    }

    /// Why the reader stopped before the end of its extents, if it did.
    pub fn stopped(&self) -> Option<String> {
        self.st.lock().unwrap().stopped.clone()
    }

    /// The unreadable stretch that block `pos` is in, of those met so far.
    pub fn bad_at(&self, pos: u64) -> Option<BadBlocks> {
        self.st.lock().unwrap().bad.iter().rev().find(|b| (b.first..=b.last).contains(&pos)).cloned()
    }

    /// Stop the reader (the consumer is done or failed).
    pub fn cancel(&self) {
        let mut st = self.st.lock().unwrap();
        st.cancelled = true;
        st.q.clear();
        st.marks = 0;
        if let Some(m) = &self.meter {
            m.buffered.fetch_sub(st.bytes, Ordering::Relaxed);
        }
        st.bytes = 0;
        self.cv.notify_all();
    }

    /// Reader thread body: read `extents` in order into the buffer.
    pub fn read(&self, drive: &mut dyn TapeDrive, block_size: usize, extents: &[Extent]) -> ReadStats {
        let mut stats = ReadStats::default();
        let perf0 = crate::backup::drive_perf(drive);
        let mut buf = vec![0u8; block_size];
        let mut at: Option<(u8, u64)> = None;
        let mut first: Option<Instant> = None;
        // One pacer for the whole read: what it learnt about the consumer carries over extents.
        let mut pacer = Pacer::new(Side::Read);
        // The drive starts afresh (a new extent, or after the buffer filled), at what the
        // consumer was measured at.
        let mut fresh: bool;
        // That start follows a full buffer: the consumer's recent rate is then its own. At a new
        // extent it may only echo the drive (a consumer waiting on it), so it is not used.
        let mut after_full = false;
        // The rate the consumer's hold is based on, as last told to the buffer.
        let mut told: Option<f64> = None;
        // When the drive last started streaming.
        let mut streaming: Instant;
        // Unreadable blocks: in a row (over extents), and in all.
        let (mut bad_run, mut bad_total) = (0u64, 0u64);
        'extents: for (i, e) in extents.iter().enumerate() {
            if i > 0 && !self.push(Item::Jump, 0, &mut stats) {
                break;
            }
            let mut pos = e.start;
            // The tape is not known to stand at `pos`: go there by number. After a failed read
            // where it stands is up to the drive.
            let mut lost = at != Some((e.partition, e.start));
            let mut next_due = Instant::now();
            fresh = true;
            streaming = next_due;
            loop {
                if e.end.is_some_and(|end| pos > end) {
                    break;
                }
                if self.pace.is_some() {
                    let now = Instant::now();
                    if let Some(wait) = next_due.checked_duration_since(now) {
                        std::thread::sleep(wait);
                    }
                }
                let there = if lost { drive.locate(Position { partition: e.partition, object: pos }) } else { Ok(()) };
                if lost && there.is_ok() {
                    stats.locates += 1;
                    lost = false;
                }
                match there.and_then(|()| drive.read_block(&mut buf)) {
                    Ok(ReadStatus::Data(n)) => {
                        first.get_or_insert_with(Instant::now);
                        bad_run = 0;
                        stats.blocks += 1;
                        stats.bytes += n as u64;
                        let pauses = stats.pauses;
                        if !self.push(Item::Block(pos, buf[..n].to_vec()), n as u64, &mut stats) {
                            break 'extents;
                        }
                        if let Some(p) = self.pace {
                            let now = Instant::now();
                            if stats.pauses > pauses {
                                // The drive stopped while the buffer drained; start afresh.
                                next_due = now;
                                fresh = true;
                                after_full = true;
                                streaming = now;
                            } else {
                                let sight = self.sight(now);
                                let rate = if std::mem::take(&mut fresh) {
                                    let recent = if std::mem::take(&mut after_full) { sight.recent } else { None };
                                    pacer.start(&Sight { recent, ..sight }, p)
                                } else {
                                    pacer.next(&sight, p)
                                };
                                stats.pace_log.extend(pacer.take_log());
                                // At the top speed the consumer is not held: there is nothing faster.
                                let below = (rate < p.max && now.saturating_duration_since(streaming) >= HOLD_GRACE).then_some(rate);
                                if below != told {
                                    self.set_rate(below);
                                    told = below;
                                }
                                if rate >= p.max {
                                    // The consumer keeps up: the drive runs at its own speed.
                                    next_due = now;
                                } else {
                                    stats.matched.add(n as u64, rate);
                                    next_due = next_due.max(now - Duration::from_millis(200)) + Duration::from_secs_f64(n as f64 / rate);
                                }
                            }
                        }
                    }
                    Ok(ReadStatus::Filemark) => {
                        if !self.push(Item::Filemark(pos), 0, &mut stats) {
                            break 'extents;
                        }
                        if e.end.is_none() {
                            pos += 1;
                            break;
                        }
                    }
                    Ok(ReadStatus::EndOfData) => break,
                    // (A locate there is an error at the start of an extent only: after an
                    // unreadable block, that one was the last.)
                    Err(DevError::EndOfData) if !lost || pos > e.start => break,
                    // Not to be read, or not to be reached: go on after it.
                    Err(err) if err.is_medium_error() => {
                        bad_run += 1;
                        bad_total += 1;
                        let (skip, note) = match e.end {
                            _ if bad_run < BAD_RUN => (1, ""),
                            Some(end) => (BAD_SKIP.min(end - pos + 1), " (most of these were skipped, after many in a row)"),
                            None => (1, " (what follows it up to the next filemark was not tried, after many in a row)"),
                        };
                        if !self.push_bad(e.partition, pos, pos + skip - 1, &format!("{err}{note}"), &mut stats) {
                            break 'extents;
                        }
                        pos += skip;
                        lost = true;
                        if bad_run >= BAD_GIVE_UP || bad_total >= BAD_TOTAL {
                            let many = if bad_run >= BAD_GIVE_UP { format!("{bad_run} unreadable blocks in a row") } else { format!("{bad_total} unreadable blocks") };
                            self.stop(format!("gave up on the cartridge at block {pos}, after {many}: {err}"), &mut stats);
                            break 'extents;
                        }
                        if bad_run >= BAD_RUN && e.end.is_none() {
                            break;
                        }
                        // The drive starts afresh.
                        next_due = Instant::now();
                        fresh = true;
                        streaming = next_due;
                        continue;
                    }
                    Err(err) => {
                        self.stop(format!("{} block {pos}: {err}", if lost { "locating" } else { "reading" }), &mut stats);
                        break 'extents;
                    }
                }
                pos += 1;
            }
            at = (!lost).then_some((e.partition, pos));
        }
        stats.matched.changes += pacer.changes;
        stats.secs = first.map_or(0.0, |t| t.elapsed().as_secs_f64());
        if let (Some(a), Some(b)) = (perf0, crate::backup::drive_perf(drive)) {
            stats.drive = Some(crate::backup::Motion::between(&a.read, &b.read));
        }
        let mut st = self.st.lock().unwrap();
        st.done = true;
        st.rate = None;
        self.cv.notify_all();
        stats
    }
}

/// The consumer's view: tape blocks in order, as a block source for record streams. A
/// stream ends at a filemark or where the reader moved to the next extent; `skip_to` then
/// positions on the next block wanted.
pub struct Blocks<'a> {
    ra: &'a ReadAhead,
    /// Position of the last block handed out.
    pub last: Option<u64>,
    pub error: Option<String>,
    /// The reader stopped before the end of its extents, and all it read has been taken.
    pub stopped: bool,
}

impl<'a> Blocks<'a> {
    pub fn new(ra: &'a ReadAhead) -> Self {
        Blocks { ra, last: None, error: None, stopped: false }
    }

    /// Drop what comes before block `pos`, so the next block handed out is `pos`. False if
    /// the reader never reaches it (`error` then says why, unless it is not in the extents):
    /// the block cannot be read, or the reader stopped before it. What comes after it is
    /// still to be had, if there is any.
    pub fn skip_to(&mut self, pos: u64) -> bool {
        let there = loop {
            match self.ra.peek_pos() {
                Some(Some(p)) if p > pos => break false,
                Some(Some(p)) if p == pos && self.ra.bad_at(pos).is_none() => break true,
                _ => match self.ra.pop() {
                    Some(Item::Bad(b)) if b.last >= pos => break false,
                    Some(Item::Stop) | None => {
                        self.stopped = self.ra.stopped().is_some();
                        break false;
                    }
                    Some(_) => {}
                },
            }
        };
        if !there {
            self.error = self.ra.bad_at(pos).map(|b| b.to_string()).or_else(|| self.ra.stopped());
        }
        there
    }
}

impl BlockSource for Blocks<'_> {
    fn next_block(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        match self.ra.pop() {
            Some(Item::Block(p, d)) => {
                self.last = Some(p);
                Ok(Some(d))
            }
            Some(Item::Filemark(_)) | Some(Item::Jump) => Ok(None),
            Some(Item::Bad(b)) => {
                self.error = Some(b.to_string());
                Err(std::io::Error::other(b.to_string()))
            }
            // The end of what was read: of all there is, unless the reader stopped before that.
            Some(Item::Stop) | None => match self.ra.stopped() {
                Some(e) => {
                    self.stopped = true;
                    self.error = Some(e.clone());
                    Err(std::io::Error::other(e))
                }
                None => Ok(None),
            },
        }
    }
}

/// Merge block ranges (partition, first, last), sorted by first block, into extents,
/// reading through gaps of up to `gap` blocks (cheaper than a locate).
pub fn extents(ranges: &[(u8, u64, u64)], gap: u64) -> Vec<Extent> {
    let mut out: Vec<Extent> = Vec::new();
    for &(partition, first, last) in ranges {
        match out.last_mut() {
            Some(e) if e.partition == partition && first >= e.start && first <= e.end.unwrap_or(u64::MAX).saturating_add(gap) => {
                e.end = Some(e.end.unwrap_or(last).max(last));
            }
            _ => out.push(Extent { partition, start: first, end: Some(last) }),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_extents() {
        let e = extents(&[(0, 10, 12), (0, 12, 14), (0, 100, 101), (0, 101, 103), (1, 5, 7)], 20);
        assert_eq!(
            e,
            vec![
                Extent { partition: 0, start: 10, end: Some(14) },
                Extent { partition: 0, start: 100, end: Some(103) },
                Extent { partition: 1, start: 5, end: Some(7) }
            ]
        );
    }

    /// Read `extents` of a simulated cartridge of `blocks` numbered blocks, of which `bad`
    /// cannot be read: the blocks that came, and the stats.
    fn read_damaged(blocks: u64, bad: impl IntoIterator<Item = u64>, extents: &[Extent]) -> (Vec<u64>, ReadStats, Option<String>) {
        use ltoarc_device::sim::{DriveSpec, SimWorld, TapeSpec, WorldSpec};
        use ltoarc_device::{Generation, MediaKind};
        let dir = tempfile::tempdir().unwrap();
        let tape = TapeSpec { barcode: Some("AA0001L8".into()), cartridge: Generation::Lto8, kind: MediaKind::Data, capacity: None, slot: None };
        let lib = ltoarc_device::sim::LibrarySpec { name: "lib".into(), slots: 1, ie_slots: 0, drives: vec![DriveSpec::new(Generation::Lto8).serial("D")], tapes: vec![tape] };
        let world = SimWorld::create(&dir.path().join("world"), &WorldSpec { libraries: vec![lib], standalone: vec![] }).unwrap();
        ltoarc_device::Changer::move_medium(&mut world.changers().unwrap()[0], ltoarc_device::sim::ADDR_SLOT, ltoarc_device::sim::ADDR_DRIVE).unwrap();
        let mut drive = world.drive("D").unwrap();
        for b in 0..blocks {
            drive.write_block(&b.to_le_bytes()).unwrap();
        }
        drive.write_filemarks(1).unwrap();
        world.set_bad_blocks("AA0001L8", bad).unwrap();
        let ra = ReadAhead::new(4 << 20);
        let stats = ra.read(&mut drive, 4096, extents);
        let mut got = Vec::new();
        let mut b = Blocks::new(&ra);
        loop {
            match b.next_block() {
                Ok(Some(d)) => {
                    // What the block says it is, not only where the reader thinks it was.
                    let n = u64::from_le_bytes(d.try_into().unwrap());
                    assert_eq!(b.last, Some(n));
                    got.push(n);
                }
                Ok(None) if ra.st.lock().unwrap().q.is_empty() => break,
                Ok(None) => {}
                Err(_) if b.stopped => break,
                Err(_) => {}
            }
        }
        (got, stats, ra.stopped())
    }

    fn whole(end: u64) -> [Extent; 1] {
        [Extent { partition: 0, start: 0, end: Some(end) }]
    }

    #[test]
    fn goes_on_after_unreadable_blocks() {
        let (got, stats, stopped) = read_damaged(100, [0, 40, 41, 42, 70, 99], &whole(99));
        assert_eq!(got, (0..100).filter(|b| ![0, 40, 41, 42, 70, 99].contains(b)).collect::<Vec<_>>());
        let bad: Vec<_> = stats.bad.iter().map(|b| (b.first, b.last)).collect();
        assert_eq!(bad, [(0, 0), (40, 42), (70, 70), (99, 99)]);
        assert!(stats.bad[1].to_string().starts_with("blocks 40-42 cannot be read: ") && stats.bad[1].why.contains("unrecovered read error"), "{}", stats.bad[1]);
        assert!(stats.describe().contains("6 block(s) unreadable"));
        assert_eq!(stopped, None);
        // Up to a filemark, and with extents after it.
        let open = [Extent { partition: 0, start: 90, end: None }, Extent { partition: 0, start: 10, end: Some(12) }];
        let (got, _, stopped) = read_damaged(100, [95, 11], &open);
        assert_eq!((got, stopped), (vec![90, 91, 92, 93, 94, 96, 97, 98, 99, 10, 12], None));
    }

    #[test]
    fn skips_a_stretch_that_stays_unreadable() {
        let (got, stats, stopped) = read_damaged(3000, 100..200, &whole(2999));
        // After 32 in a row, the rest is tried 1024 blocks at a time.
        let after = 100 + BAD_RUN - 1 + BAD_SKIP;
        assert_eq!(got, (0..100).chain(after..3000).collect::<Vec<_>>());
        assert_eq!(stats.bad.iter().map(|b| b.last - b.first + 1).sum::<u64>(), after - 100);
        assert_eq!(stopped, None);
    }

    #[test]
    fn gives_a_cartridge_up_in_the_end() {
        let ranges: Vec<Extent> = (0..100).map(|i| Extent { partition: 0, start: i * 10, end: Some(i * 10 + 2) }).collect();
        let (got, stats, stopped) = read_damaged(1000, 20..1000, &ranges);
        assert_eq!(got, [0, 1, 2, 10, 11, 12]);
        assert!(stats.locates < 3 + BAD_GIVE_UP);
        let why = stopped.unwrap();
        assert!(why.contains("gave up on the cartridge") && why.contains("64 unreadable blocks in a row"), "{why}");
    }

    /// Errors other than of the medium end the read: here the cartridge has gone.
    #[test]
    fn other_errors_end_the_read() {
        let (got, _, stopped) = read_damaged(10, [], &[Extent { partition: 3, start: 0, end: Some(5) }, whole(9)[0]]);
        assert!(got.is_empty());
        assert!(stopped.unwrap().starts_with("locating block 0: "));
    }

    #[test]
    fn skip_to_says_why_a_block_is_not_there() {
        let ra = ReadAhead::new(4 << 20);
        let mut stats = ReadStats::default();
        ra.push(Item::Block(5, vec![0; 8]), 8, &mut stats);
        ra.push_bad(0, 6, 7, "no good", &mut stats);
        ra.push(Item::Block(8, vec![0; 8]), 8, &mut stats);
        ra.stop("the drive has gone".into(), &mut stats);
        let mut b = Blocks::new(&ra);
        assert!(!b.skip_to(6));
        assert_eq!(b.error.take().unwrap(), "blocks 6-7 cannot be read: no good");
        assert!(!b.skip_to(7), "passed already, for the same reason");
        assert_eq!(b.error.take().unwrap(), "blocks 6-7 cannot be read: no good");
        assert!(b.skip_to(8));
        assert!(b.next_block().unwrap().is_some());
        assert!(!b.skip_to(9) && b.stopped);
        assert_eq!(b.error.take().unwrap(), "the drive has gone");
    }
}
