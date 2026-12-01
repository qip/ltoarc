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
    Error(String),
}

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
    }

    /// For reports, one line per change of the paced rate: "+42 s pace 300 → 120 MB/s:
    /// read-ahead 51% full, the consumer at 118 MB/s since the read-ahead was nearly empty".
    pub fn pace_lines(&self) -> Vec<String> {
        self.pace_log.iter().map(|c| format!("+{:.0} s {c}", c.secs)).collect()
    }

    /// For reports: "301.2 MB/s reading, full speed, 1 locate(s), read-ahead buffer full 0
    /// time(s); drive: tape moving at ...".
    pub fn describe(&self) -> String {
        format!(
            "{:.1} MB/s reading, {}, {} locate(s), read-ahead buffer full {} time(s); drive: {}",
            self.bytes as f64 / self.secs.max(1e-3) / 1e6,
            self.matched.describe().unwrap_or_else(|| "full speed".into()),
            self.locates,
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
                Some(_) => return Some(None),
                None if st.done => return None,
                None => st = self.cv.wait(st).unwrap(),
            }
        }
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
        'extents: for (i, e) in extents.iter().enumerate() {
            if i > 0 && !self.push(Item::Jump, 0, &mut stats) {
                break;
            }
            if at != Some((e.partition, e.start)) {
                if let Err(err) = drive.locate(Position { partition: e.partition, object: e.start }) {
                    self.push(Item::Error(format!("locating block {}: {err}", e.start)), 0, &mut stats);
                    break;
                }
                stats.locates += 1;
            }
            let mut pos = e.start;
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
                match drive.read_block(&mut buf) {
                    Ok(ReadStatus::Data(n)) => {
                        first.get_or_insert_with(Instant::now);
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
                    Ok(ReadStatus::EndOfData) | Err(DevError::EndOfData) => break,
                    Err(err) => {
                        self.push(Item::Error(format!("reading block {pos}: {err}")), 0, &mut stats);
                        break 'extents;
                    }
                }
                pos += 1;
            }
            at = Some((e.partition, pos));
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
}

impl<'a> Blocks<'a> {
    pub fn new(ra: &'a ReadAhead) -> Self {
        Blocks { ra, last: None, error: None }
    }

    /// Drop what comes before block `pos`, so the next block handed out is `pos`. False if
    /// the reader never reaches it (not in the extents, or it stopped).
    pub fn skip_to(&mut self, pos: u64) -> bool {
        loop {
            match self.ra.peek_pos() {
                None => return false,
                Some(Some(p)) if p == pos => return true,
                Some(Some(p)) if p > pos => return false,
                _ => match self.ra.pop() {
                    Some(Item::Error(e)) => {
                        self.error = Some(e);
                        return false;
                    }
                    Some(_) => {}
                    None => return false,
                },
            }
        }
    }
}

impl BlockSource for Blocks<'_> {
    fn next_block(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        match self.ra.pop() {
            Some(Item::Block(p, d)) => {
                self.last = Some(p);
                Ok(Some(d))
            }
            Some(Item::Filemark(_)) | Some(Item::Jump) | None => Ok(None),
            Some(Item::Error(e)) => {
                self.error = Some(e.clone());
                Err(std::io::Error::other(e))
            }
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
}
