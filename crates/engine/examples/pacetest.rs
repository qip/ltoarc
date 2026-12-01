//! Pacing on a real drive, measured by the drive itself (IBM LP 37h): what a host rate costs in
//! pauses, and how the backup writer (ring buffer and pacer) does against scripted sources.
//! Scratch cartridges only: it writes from the beginning of a blank cartridge and can format it
//! blank again afterwards.
//!
//! `pacetest /dev/sgN [--allow-unwritten] STEP...` with STEP one of
//!   const:MBPS:SECS              write at a constant host rate, from a standstill
//!   full:SECS                    write as fast as the drive takes it (the data is always there)
//!   sweep:MBPS,MBPS,..:SECS      const steps at each rate in turn
//!   steps:MBPS/SECS,MBPS/SECS..  constant rates one after another, without stopping
//!   ring:PROFILE:SECS[:RANGES[:GIB]]  the backup writer fed by a scripted source (GIB ring, 8);
//!                                PROFILE is field, swing or steadyN (N MB/s); RANGES the
//!                                drive's [rates] line (default "66-155, 280-300"), or "off":
//!                                bursts at full speed, from 90% full until the ring is empty
//!   wipe                         FORMAT MEDIUM: the cartridge is blank again
//! With PACETEST_SPOOL=DIR (and PACETEST_SPOOL_GB, default 20), ring steps spool to DIR too.
//! Each step ends with a filemark (the drive writes out its buffer and stops); the drive's
//! counters are read only while it stands, as `calibrate --sweep` does.
//!
//! A never-written LTO-7 cartridge in an LTO-8 drive can still become Type M (M8); its first
//! write decides. It is refused unless --allow-unwritten, and always if the drive would make
//! it M8.
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ltoarc_device::m8::{m8_status, M8Status};
use ltoarc_device::{PartitionLayout, TapeDrive};

use ltoarc_engine::plan::{parse_ranges, DriveRates};
use ltoarc_engine::ringbuf::{Config, DriveSlot, Ring};
use ltoarc_scsi::density::{medium_type, LTO7_M8};

const BLOCK: usize = 1 << 20;

/// Incompressible blocks reused in turn (as `calibrate` writes).
fn blocks() -> Vec<Vec<u8>> {
    let mut x = 0x2545_f491_4f6c_dd1du64;
    (0..16)
        .map(|_| {
            (0..BLOCK)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 24) as u8
                })
                .collect()
        })
        .collect()
}

/// Write at `rate(t)` bytes/s for `secs`, as the backup writer paces: after a slow write it
/// catches up at most 200 ms.
fn write_paced(d: &mut dyn TapeDrive, data: &[Vec<u8>], secs: f64, rate: &dyn Fn(f64) -> f64) -> u64 {
    let t = Instant::now();
    let mut next_due = t;
    let (mut sent, mut n) = (0u64, 0usize);
    while t.elapsed().as_secs_f64() < secs {
        if let Some(w) = next_due.checked_duration_since(Instant::now()) {
            std::thread::sleep(w);
        }
        let b = &data[n % data.len()];
        d.write_block(b).expect("write");
        sent += b.len() as u64;
        n += 1;
        let r = rate(t.elapsed().as_secs_f64());
        next_due = next_due.max(Instant::now() - Duration::from_millis(200)) + Duration::from_secs_f64(b.len() as f64 / r);
    }
    sent
}

/// What a scripted source can deliver at time t (bytes/s).
fn profile(name: &str) -> Box<dyn Fn(f64) -> f64 + Sync> {
    match name {
        // The field log, compressed: small files in the drive's gap, then large files with
        // short small-file dips, a half-minute dip, and large files again.
        "field" => Box::new(|t: f64| {
            if t < 120.0 {
                200e6
            } else if (300.0..330.0).contains(&t) {
                90e6
            } else if t < 300.0 && t % 20.0 < 2.0 {
                40e6
            } else {
                450e6
            }
        }),
        // 280/70 MB/s, 3 s / 5 s: a constant rate wrote this without a pause.
        "swing" => Box::new(|t: f64| if t % 8.0 < 3.0 { 280e6 } else { 70e6 }),
        s if s.starts_with("steady") => {
            let r: f64 = s["steady".len()..].parse().expect("steadyN");
            Box::new(move |_| r * 1e6)
        }
        other => panic!("unknown profile {other}"),
    }
}

/// The backup writer (ring, pacer, writer thread) fed by a source that can deliver
/// `rate(t)`, with what its queues hold (300 MB) moved at once after it waited.
fn ring_run(d: &mut dyn TapeDrive, data: &[Vec<u8>], secs: f64, rate: &(dyn Fn(f64) -> f64 + Sync), ranges: &str, gib: u64) -> (u64, String) {
    let pace = (ranges != "off").then(|| DriveRates::from_ranges(&parse_ranges(ranges).expect("ranges like \"66-155, 280-300\"")).pace());
    let cap = gib << 30;
    let high = if pace.is_some() { cap / 2 } else { cap / 10 * 9 };
    let spool = std::env::var_os("PACETEST_SPOOL").map(|d| ltoarc_engine::spool::SpoolConfig {
        dir: d.into(),
        size: std::env::var("PACETEST_SPOOL_GB").ok().and_then(|g| g.parse::<u64>().ok()).unwrap_or(20) * 1_000_000_000,
    });
    let total = cap + spool.as_ref().map_or(0, |s| s.size);
    let high = if pace.is_some() { high } else { (total as f64 * ltoarc_engine::ringbuf::BURST_RESTART) as u64 };
    let ring = Ring::new(Config { capacity: cap, high, pace, hint: Some(553e6), drive_rate: Some(300e6) }).spooled(spool);
    let shared = Mutex::new(DriveSlot::new(d));
    let backlog = 300e6;
    let (stats, pushed) = std::thread::scope(|s| {
        let w = s.spawn(|| ring.write_to(&shared));
        let start = Instant::now();
        let (mut owed, mut t, mut n, mut pushed) = (0f64, 0f64, 0usize, 0u64);
        while t < secs {
            owed += rate(t) * 0.01;
            while owed >= BLOCK as f64 {
                ring.push(data[n % data.len()].clone()).expect("push");
                n += 1;
                pushed += BLOCK as u64;
                owed -= BLOCK as f64;
            }
            t += 0.01;
            let real = start.elapsed().as_secs_f64();
            if real > t + 0.05 {
                owed += (rate(t) * (real - t)).min(backlog);
                t = real;
            } else if let Some(w) = Duration::from_secs_f64(t).checked_sub(start.elapsed()) {
                std::thread::sleep(w);
            }
        }
        ring.close();
        (w.join().unwrap().expect("writer"), pushed)
    });
    let mut out = format!(
        "  source {:.0} MB/s on average; writer {}; buffer ran dry {} time(s), {} burst(s)\n",
        pushed as f64 / secs / 1e6,
        stats.matched.describe().unwrap_or_else(|| "full speed".into()),
        stats.underruns,
        stats.bursts
    );
    for c in &stats.pace_log {
        out += &format!("    +{:.0} s {c}\n", c.secs);
    }
    (stats.bytes, out)
}

/// LP 37h, subpage 60h (mount values, advanced counters, all groups), as read while the drive
/// stands.
fn snap(d: &mut dyn TapeDrive) -> BTreeMap<u16, u64> {
    let p = d.log_page(0x37, 0x60).expect("the drive reports LP 37h");
    p.params.iter().filter_map(|x| Some((x.code, x.as_u64()?))).collect()
}

/// What happened in the write phase between two snapshots, in IBM's terms (LTO SCSI Reference
/// GA32-0928-08, Table 300): a "write pause" is the write phase "while the host is being held
/// off (buffer full)"; Tape Thrashing (21A7h) is the share of time "accelerating, decelerating
/// or backhitching" with respect to the time in the mode (write without host holdoff, 2010h).
fn motion(a: &BTreeMap<u16, u64>, b: &BTreeMap<u16, u64>, bytes: u64) -> String {
    let d = |c: u16| b.get(&c).copied().unwrap_or(0).saturating_sub(a.get(&c).copied().unwrap_or(0));
    let ratio = |m: &BTreeMap<u16, u64>, c: u16| m.get(&c).map(|v| *v as f64 / 65536.0 / 100.0);
    // Ratios cover the mount: weight them by the time in the mode to get this step's share.
    let share = |c: u16| -> Option<(f64, f64)> {
        let (t0, t1) = (*a.get(&0x2010)? as f64, *b.get(&0x2010)? as f64);
        let (r0, r1) = (ratio(a, c)?, ratio(b, c)?);
        let secs = (r1 * t1 - r0 * t0) / 1e3;
        Some((secs, secs / ((t1 - t0) / 1e3).max(1e-3)))
    };
    let thrash = share(0x21A7).map_or("thrashing n/a".into(), |(s, f)| format!("thrashing {s:.1} s ({:.1}%, {:.2} s/GB)", f * 100.0, s / (bytes as f64 / 1e9).max(1e-3)));
    let eff = share(0x21A8).map_or("efficiency n/a".into(), |(_, f)| format!("tape efficiency {:.0}%", f * 100.0));
    // The drive's own tape rates (bytes/s): average, window and while moving.
    let rates = [(0x21A1u16, "avg"), (0x21A2, "window"), (0x21A3, "moving")]
        .iter()
        .filter_map(|(c, n)| b.get(c).map(|v| format!("{n} {:.0}", *v as f64 / 1e6)))
        .collect::<Vec<_>>()
        .join(", ");
    // Servo speeds (rank 1 = fastest) whose share of time grew in this step.
    let speeds = (1..=0xFu16)
        .filter_map(|s| {
            let c = 0x5F00 | s << 4;
            let (x, y) = (*a.get(&c)? as f64 / 65536.0, *b.get(&c)? as f64 / 65536.0);
            (y > x + 0.05).then(|| format!("{s}:{x:.1}->{y:.1}%"))
        })
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{thrash}, {eff}; tape MB/s {rates}; speeds {speeds}; {} write cycle(s), {} host holdoff(s) ({:.1} s held off), {:.1} s writing unheld, {} wrap change(s), speed changes {} / forced {}",
        d(0x1000),
        d(0x1001),
        d(0x2020) as f64 / 1e3,
        d(0x2010) as f64 / 1e3,
        d(0x2110),
        d(0x21F0),
        d(0x21F1)
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dev = args.first().expect("usage: pacetest /dev/sgN [--allow-unwritten] STEP...");
    let allow_unwritten = args.iter().any(|a| a == "--allow-unwritten");
    let steps: Vec<String> = args[1..]
        .iter()
        .filter(|a| !a.starts_with("--"))
        .flat_map(|a| match a.strip_prefix("sweep:").and_then(|r| r.rsplit_once(':')) {
            Some((rates, secs)) => rates.split(',').map(|r| format!("const:{r}:{secs}")).collect(),
            None => vec![a.clone()],
        })
        .collect();
    let mut drive = ltoarc_device::real::RealDrive::open(dev, None).expect("open drive");
    let d: &mut dyn TapeDrive = &mut drive;
    d.wait_ready(Duration::from_secs(120)).expect("drive ready");
    let data = blocks();
    // Which of the counters used here this drive reports.
    let have = snap(d);
    let wanted = [0x1000u16, 0x1001, 0x2010, 0x2020, 0x2110, 0x21A7, 0x21A8, 0x21F0, 0x21F1, 0x1200, 0x1201, 0x2030, 0x2040, 0x2310, 0x23A7, 0x23A8, 0x23F0, 0x23F1];
    println!("LP 37h reports: {}", wanted.iter().map(|c| format!("{c:04X}h{}", if have.contains_key(c) { "" } else { " (missing)" })).collect::<Vec<_>>().join(" "));
    let mut checked = false;
    for step in steps {
        let f: Vec<&str> = step.split(':').collect();
        // Read-only steps, on any cartridge: how the read-mode counters move.
        if matches!(f[0], "page" | "rewind" | "locate" | "read") {
            let t = Instant::now();
            let what = match f[0] {
                "rewind" => {
                    d.rewind().expect("rewind");
                    String::new()
                }
                "locate" => {
                    d.locate(ltoarc_device::Position { partition: 0, object: f[1].parse().unwrap() }).expect("locate");
                    String::new()
                }
                "read" => {
                    let want: u64 = f[1].parse().unwrap();
                    let mut buf = vec![0u8; d.max_block_size().expect("block limits")];
                    let (mut n, mut bytes) = (0u64, 0u64);
                    while n < want {
                        match d.read_block(&mut buf).expect("read") {
                            ltoarc_scsi::tape::ReadStatus::Data(k) => bytes += k as u64,
                            _ => break,
                        }
                        n += 1;
                    }
                    format!(" {n} blocks, {:.1} GB at {:.0} MB/s", bytes as f64 / 1e9, bytes as f64 / t.elapsed().as_secs_f64() / 1e6)
                }
                _ => String::new(),
            };
            let m = snap(d);
            let g = |c: u16| m.get(&c).copied().unwrap_or(0);
            let r = |c: u16| g(c) as f64 / 65536.0;
            println!(
                "{step}:{what} in {:.1} s; read: cycles {} holdoffs {} unheld {:.1} s held {:.1} s thrashing {:.2}% efficiency {:.2}% | write: unheld {:.1} s thrashing {:.2}% efficiency {:.2}%",
                t.elapsed().as_secs_f64(),
                g(0x1200),
                g(0x1201),
                g(0x2030) as f64 / 1e3,
                g(0x2040) as f64 / 1e3,
                r(0x23A7),
                r(0x23A8),
                g(0x2010) as f64 / 1e3,
                r(0x21A7),
                r(0x21A8)
            );
            continue;
        }
        if f[0] != "wipe" && !checked {
            // Blank only (a leading `wipe` makes it so): everything written here is test data.
            d.rewind().expect("rewind");
            let eod = d.locate_eod(0).map(|p| p.pos.object).unwrap_or(0);
            assert_eq!(eod, 0, "the cartridge is not blank (end of data at block {eod}); refusing");
            d.rewind().expect("rewind");
            match m8_status(d) {
                Ok(M8Status::Eligible) => {
                    let preferred = d.preferred_density(medium_type::LTO7_DATA).ok();
                    assert_ne!(preferred, Some(LTO7_M8), "the drive would make this cartridge M8; refusing");
                    assert!(allow_unwritten, "never-written LTO-7: its first write makes it LTO-7 for good (not M8); pass --allow-unwritten");
                }
                Ok(other) => println!("cartridge: {other:?}"),
                Err(e) => println!("cartridge: M8 status unknown ({e})"),
            }
            d.set_compression(false).expect("compression off");
            checked = true;
        }
        if f[0] == "wipe" {
            let t = Instant::now();
            d.rewind().expect("rewind");
            d.format(PartitionLayout::Single).expect("FORMAT MEDIUM");
            d.rewind().expect("rewind");
            let eod = d.locate_eod(0).map(|p| p.pos.object).unwrap_or(0);
            println!("wipe: formatted in {:.0} s; end of data at block {eod}{}", t.elapsed().as_secs_f64(), if eod == 0 { " (blank)" } else { " (NOT blank)" });
            continue;
        }
        let before = snap(d);
        let t = Instant::now();
        let (bytes, extra) = match f[0] {
            "const" => {
                let (mbps, secs): (f64, f64) = (f[1].parse().unwrap(), f[2].parse().unwrap());
                (write_paced(d, &data, secs, &|_| mbps * 1e6), String::new())
            }
            "full" => {
                let secs: f64 = f[1].parse().unwrap();
                (write_paced(d, &data, secs, &|_| 1e12), String::new())
            }
            "steps" => {
                let plan: Vec<(f64, f64)> = f[1]
                    .split(',')
                    .map(|p| {
                        let (r, s) = p.split_once('/').expect("MBPS/SECS");
                        (r.parse::<f64>().unwrap() * 1e6, s.parse::<f64>().unwrap())
                    })
                    .collect();
                let total: f64 = plan.iter().map(|p| p.1).sum();
                let at = move |t: f64| {
                    let mut end = 0.0;
                    for &(r, s) in &plan {
                        end += s;
                        if t < end {
                            return r;
                        }
                    }
                    plan.last().unwrap().0
                };
                (write_paced(d, &data, total, &at), String::new())
            }
            "ring" => {
                let secs: f64 = f[2].parse().unwrap();
                let ranges = f.get(3).copied().unwrap_or("66-155, 280-300");
                let gib: u64 = f.get(4).map_or(8, |g| g.parse().expect("GiB"));
                ring_run(d, &data, secs, &*profile(f[1]), ranges, gib)
            }
            other => panic!("unknown step {other}"),
        };
        d.write_filemarks(1).expect("filemark");
        let secs = t.elapsed().as_secs_f64();
        let after = snap(d);
        println!("{step}: {:.1} GB in {secs:.0} s = {:.1} MB/s; drive: {}", bytes as f64 / 1e9, bytes as f64 / secs / 1e6, motion(&before, &after, bytes));
        print!("{extra}");
    }
}
