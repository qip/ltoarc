//! Backup -> verify -> restore -> scan round trips on a simulated library.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ltoarc_catalog::{Catalog, LibraryRow, ObjectRow, VolumeRow, View};
use ltoarc_device::sim::{DriveSpec, LibrarySpec, SimWorld, TapeSpec, WorldSpec, ADDR_DRIVE, ADDR_SLOT};
use ltoarc_device::{Changer, Generation, MediaKind, Position, ReadStatus, TapeDrive};
use ltoarc_engine::backup::{self, NoProgress, Options};
use ltoarc_engine::hash::{self, Mode, Policy};
use ltoarc_engine::meta;
use ltoarc_engine::restore::{self, Restorer};
use ltoarc_engine::{scan, verify};
use ltoarc_format::VolumeLabel;

/// Tests that measure simulated tape motion against wall-clock time run alone; the others
/// share the CPUs freely.
static TIMING: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn alone() -> std::sync::RwLockWriteGuard<'static, ()> {
    TIMING.write().unwrap_or_else(|e| e.into_inner())
}

fn shared() -> std::sync::RwLockReadGuard<'static, ()> {
    TIMING.read().unwrap_or_else(|e| e.into_inner())
}

struct Rig {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    world: SimWorld,
}

impl Rig {
    fn new(capacity: u64) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let world = SimWorld::create(
            &root.join("world"),
            &WorldSpec {
                libraries: vec![LibrarySpec {
                    name: "lib".into(),
                    slots: 4,
                    ie_slots: 0,
                    drives: vec![DriveSpec::new(Generation::Lto8).serial("D")],
                    tapes: vec![TapeSpec {
                        barcode: Some("AA0001L8".into()),
                        cartridge: Generation::Lto8,
                        kind: MediaKind::Data,
                        capacity: Some(capacity),
                        slot: None,
                    }],
                }],
                standalone: vec![],
            },
        )
        .unwrap();
        let mut c = world.changers().unwrap().remove(0);
        c.move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
        Rig { _tmp: tmp, root, world }
    }

    fn drive(&self) -> Box<dyn TapeDrive> {
        Box::new(self.world.drive("D").unwrap())
    }

    /// Catalog with the cartridge registered and labelled (64 KiB blocks to exercise spanning).
    fn catalog(&self, name: &str, write_label: bool) -> (Catalog, VolumeRow) {
        let cat = Catalog::open(&self.root.join(name)).unwrap();
        let lib = cat
            .upsert_library(
                &LibraryRow {
                    id: 0,
                    name: String::new(),
                    serial: "SIMLIB0001".into(),
                    backend: "sim".into(),
                    location: self.root.join("world").display().to_string(),
                    vendor: "IBM".into(),
                    product: "3573-TL".into(),
                    revision: "x".into(),
                    slots: 4,
                    ie_slots: 0,
                    bays: 1,
                    slot_base: Some(ADDR_SLOT as i64),
                    ie_base: None,
                    bay_base: Some(ADDR_DRIVE as i64),
                    last_seen: 0,
                },
                "lib1",
            )
            .unwrap();
        let (mut v, _) = cat.volume_seen("AA0001L8", Some("LTO-8"), "data", lib.id, ADDR_DRIVE as i64).unwrap();
        if write_label {
            let mut label = VolumeLabel::new("AA0001L8", "LTO-8", Some("test".into()), "now".into());
            label.block_size = 64 << 10;
            let mut d = self.drive();
            d.rewind().unwrap();
            d.write_block(&label.to_block()).unwrap();
            d.write_filemarks(1).unwrap();
            v.uuid = Some(label.volume_uuid.to_string());
            v.state = "scratch".into();
            cat.update_volume(&v).unwrap();
        }
        (cat, v)
    }
}

fn write(p: &Path, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// Source tree with the interesting cases. Returns its root.
fn source_tree(root: &Path) -> PathBuf {
    let src = root.join("src");
    write(&src.join("docs/readme.txt"), b"hello tape\n");
    write(&src.join("docs/deep/nested/file.bin"), &(0..200_000u32).flat_map(|i| i.to_le_bytes()).collect::<Vec<_>>());
    // Several chunks at the 256 KiB chunk size used below, and compressible.
    write(&src.join("big/log.txt"), "the quick brown fox jumps over the lazy dog\n".repeat(30_000).as_bytes());
    write(&src.join("empty"), b"");
    // Sparse: data, 8 MiB hole, data, trailing hole.
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut f = fs::File::create(src.join("sparse.img")).unwrap();
        f.write_all(b"start").unwrap();
        f.seek(SeekFrom::Start(8 << 20)).unwrap();
        f.write_all(b"middle").unwrap();
        f.set_len(16 << 20).unwrap();
    }
    std::os::unix::fs::symlink("docs/readme.txt", src.join("link")).unwrap();
    fs::hard_link(src.join("docs/readme.txt"), src.join("hard")).unwrap();
    write(&src.join("non-utf8-\u{fffd}"), b"x");
    let mut raw = std::os::unix::ffi::OsStrExt::as_bytes(src.as_os_str()).to_vec();
    raw.extend_from_slice(b"/raw-\xff\xfe");
    fs::write(PathBuf::from(std::ffi::OsString::from_vec(raw)), b"y").unwrap();
    let _ = meta::set_xattr(&src.join("docs/readme.txt"), b"user.tag", b"important");
    unsafe {
        let c = std::ffi::CString::new(src.join("fifo").into_os_string().into_vec()).unwrap();
        libc::mkfifo(c.as_ptr(), 0o640);
    }
    fs::set_permissions(src.join("docs/readme.txt"), fs::Permissions::from_mode(0o640)).unwrap();
    meta::set_times(&src.join("big/log.txt"), 1_000_000_000_123_456_789, 1_600_000_000_987_654_321).unwrap();
    src
}

use std::os::unix::ffi::OsStringExt;

/// Everything comparable about a tree: relative path -> description.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, String> {
    let mut out = BTreeMap::new();
    fn rec(base: &Path, p: &Path, out: &mut BTreeMap<PathBuf, String>) {
        let md = fs::symlink_metadata(p).unwrap();
        let rel = p.strip_prefix(base).unwrap().to_path_buf();
        let xattrs: Vec<_> = meta::list_xattrs(p).unwrap_or_default().into_iter().filter(|(n, _)| n.starts_with(b"user.")).collect();
        let kind = meta::kind_of(&md);
        let content = match kind.as_str() {
            "file" => blake3::hash(&fs::read(p).unwrap()).to_hex().to_string(),
            "symlink" => fs::read_link(p).unwrap().display().to_string(),
            _ => String::new(),
        };
        let mtime = if kind.as_str() == "symlink" || kind.as_str() == "dir" { 0 } else { meta::mtime_ns(&md) };
        out.insert(rel, format!("{} {:o} {} {} {} {:?}", kind.as_str(), md.mode() & 0o7777, md.len(), mtime, content, xattrs));
        if md.is_dir() {
            let mut kids: Vec<_> = fs::read_dir(p).unwrap().map(|e| e.unwrap().path()).collect();
            kids.sort();
            for k in kids {
                rec(base, &k, out);
            }
        }
    }
    rec(root, root, &mut out);
    out
}

fn opts(src: &Path) -> Options {
    let mut o = Options::new(vec![src.to_path_buf()]);
    o.chunk_size = 256 << 10;
    o.ring = ltoarc_engine::ringbuf::Config::new(4 << 20);
    o.pack_max = 64 << 10;
    o.pack_target = 256 << 10;
    o.hash = Policy {
        profiles: hash::resolve_profiles(&["blake3".into(), "sha256".into(), "md5".into()], &Default::default()).unwrap(),
        mode: Mode::UseExisting,
        write_back: false,
        extra_xattrs: vec![],
    };
    o
}

fn restore_all(cat: &Catalog, drive: &mut dyn TapeDrive, src: &Path, dest: &Path, view: View) -> restore::Report {
    let o = restore::Options { dest: dest.to_path_buf(), strip_prefix: Some(src.to_path_buf()), view, ..Default::default() };
    let plan = restore::plan(cat, &[src.to_path_buf()], &o).unwrap();
    let barcodes = plan.barcodes();
    let mut r = Restorer::new(plan, o).unwrap();
    for b in barcodes {
        r.volume(&b, drive).unwrap();
    }
    r.finish().unwrap()
}

#[test]
fn backup_verify_restore_scan() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = source_tree(&rig.root);
    let before = snapshot(&src);
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();

    let rep = backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete", "{:?}", rep.warnings);
    assert!(rep.volumes[0].catalog_object.is_some(), "{:?}", rep.warnings);
    assert_eq!(rep.volumes[0].start_object, 2);
    assert_eq!((rep.files, rep.others), (7, 3), "7 files; symlink, hard link, fifo");

    let v = verify::verify_volume(&cat, &mut *drive, &cat.volume("AA0001L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
    assert_eq!(v.missing, 0);
    assert_eq!(v.catalogs, 1);
    assert!(v.file_hashes >= 3 * 7);

    let dest = rig.root.join("restored");
    let rr = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert!(rr.verified_hashes > 0);
    assert_eq!(snapshot(&dest), before);
    let a = fs::metadata(dest.join("docs/readme.txt")).unwrap();
    let b = fs::metadata(dest.join("hard")).unwrap();
    assert_eq!(a.ino(), b.ino(), "hard link preserved");
    let sparse = fs::metadata(dest.join("sparse.img")).unwrap();
    assert!(sparse.blocks() * 512 < sparse.len(), "holes preserved");

    // Second session with a modified file, compressed; restore the first via as_of.
    let first_started = cat.sessions().unwrap()[0].started;
    std::thread::sleep(std::time::Duration::from_millis(1100));
    write(&src.join("docs/readme.txt"), b"changed!\n");
    let mut o2 = opts(&src);
    o2.compression = ltoarc_engine::compress::Policy::new(Some(3), &[], &[]).unwrap();
    let rep2 = backup::backup(&cat, &mut *drive, &cat.volume("AA0001L8").unwrap().unwrap(), &o2, &mut NoProgress).unwrap();
    assert!(rep2.stored < rep2.bytes, "compression used");
    assert_eq!(rep2.volumes[0].start_object, rep.volumes[0].catalog_object.unwrap() + 2);
    let v2 = verify::verify_volume(&cat, &mut *drive, &cat.volume("AA0001L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v2.errors.is_empty(), "{:?}", v2.errors);
    assert_eq!((v2.sessions, v2.catalogs), (2, 2));

    let latest = rig.root.join("latest");
    restore_all(&cat, &mut *drive, &src, &latest, View::default());
    assert_eq!(fs::read(latest.join("docs/readme.txt")).unwrap(), b"changed!\n");
    let old = rig.root.join("old");
    restore_all(&cat, &mut *drive, &src, &old, View { as_of: Some(first_started), session: None });
    assert_eq!(fs::read(old.join("docs/readme.txt")).unwrap(), b"hello tape\n");

    // Rebuild a catalog from the tape alone and restore from it.
    let (cat2, vol2) = rig.catalog("rebuilt.db", false);
    let s = scan::scan_volume(&cat2, &mut *drive, &vol2, false, &[]).unwrap();
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    assert_eq!((s.added.len(), s.catalogs), (2, 2));
    assert_eq!(cat2.volume_sessions(vol2.id).unwrap().iter().filter(|sv| sv.catalog_object.is_some()).count(), 2);
    let again = scan::scan_volume(&cat2, &mut *drive, &cat2.volume("AA0001L8").unwrap().unwrap(), false, &[]).unwrap();
    assert_eq!(again.skipped.len(), 2);
    let from_scan = rig.root.join("from-scan");
    let rr = restore_all(&cat2, &mut *drive, &src, &from_scan, View::default());
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&from_scan), snapshot(&latest));
    let v3 = verify::verify_volume(&cat2, &mut *drive, &cat2.volume("AA0001L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v3.errors.is_empty(), "{:?}", v3.errors);
}

/// Bursts through a disk spool: what does not fit in memory while the drive stands goes to
/// disk, comes back in order, and is gone afterwards. Each stop carries memory and spool.
#[test]
fn bursts_through_a_disk_spool() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    for i in 0..6u64 {
        write(&src.join(format!("f{i}.bin")), &noise(i, 9 << 20));
    }
    let before = snapshot(&src);
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let spool_root = rig.root.join("spool");
    let mut o = opts(&src);
    // 4 MiB of memory and 16 MiB of spool; the source is slower than the drive.
    o.spool = Some(ltoarc_engine::spool::SpoolConfig { dir: spool_root.clone(), size: 16 << 20 });
    o.read_limit = Some(60_000_000);
    let rep = backup::backup(&cat, &mut *drive, &vol, &o, &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete", "{:?}", rep.warnings);
    // 54 MiB of data: after the first start, a stop only every 19 MiB or so.
    let w = &rep.writer;
    assert!((2..=6).contains(&w.bursts), "{} bursts, {} ran dry", w.bursts, w.underruns);
    assert_eq!(fs::read_dir(&spool_root).unwrap().count(), 0, "the spool is cleared");
    let dest = rig.root.join("restored");
    let rr = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&dest), before);
}

#[test]
fn early_warning_ends_session_cleanly() {
    let _shared = shared();
    let rig = Rig::new(24 << 20); // early warning at 20 MiB (4 MiB reserve)
    let src = rig.root.join("src");
    for i in 0..12 {
        let data: Vec<u8> = (0..(3 << 20)).map(|j: u32| (j.wrapping_mul(2654435761).wrapping_add(i) >> 13) as u8).collect();
        write(&src.join(format!("f{i:02}.bin")), &data);
    }
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let rep = backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap();
    assert_eq!(rep.status, "partial");
    assert!(rep.early_warning);
    assert!(rep.files < 12);
    assert_eq!(cat.volume("AA0001L8").unwrap().unwrap().state, "full");
    let v = verify::verify_volume(&cat, &mut *drive, &cat.volume("AA0001L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
}

/// A slow source: without buffering the drive keeps running dry (shoe-shining); with the
/// hysteresis ring buffer it writes long bursts and stops once per burst.
#[test]
fn ring_buffer_prevents_shoe_shining() {
    let _alone = alone();
    use ltoarc_device::sim::{DriveSpec, LibrarySpec, TapeSpec, WorldSpec};
    let run = |ring: u64| -> (u64, u64) {
        let tmp = tempfile::tempdir().unwrap();
        let world = SimWorld::create(
            &tmp.path().join("world"),
            &WorldSpec {
                libraries: vec![LibrarySpec {
                    name: "lib".into(),
                    slots: 2,
                    ie_slots: 0,
                    drives: vec![DriveSpec { native_mbps: Some(90.0), buffer_mib: Some(1), ..DriveSpec::new(Generation::Lto8).serial("D") }],
                    tapes: vec![TapeSpec {
                        barcode: Some("AA0001L8".into()),
                        cartridge: Generation::Lto8,
                        kind: MediaKind::Data,
                        capacity: Some(1 << 30),
                        slot: None,
                    }],
                }],
                standalone: vec![],
            },
        )
        .unwrap();
        world.changers().unwrap().remove(0).move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
        let rig = Rig { _tmp: tmp, root: PathBuf::new(), world };
        let root = rig._tmp.path().to_path_buf();
        let rig = Rig { root, ..rig };
        let src = rig.root.join("src");
        for i in 0..6u8 {
            write(&src.join(format!("f{i}")), &vec![i; 4 << 20]);
        }
        let (cat, vol) = rig.catalog("cat.db", true);
        let mut drive = rig.drive();
        let mut o = opts(&src);
        o.ring = ltoarc_engine::ringbuf::Config::new(ring);
        o.read_limit = Some(12_000_000); // 12 MB/s against a 30 MB/s speed-matching floor
        let rep = backup::backup(&cat, &mut *drive, &vol, &o, &mut NoProgress).unwrap();
        assert_eq!(rep.status, "complete");
        // Each write cycle is the tape starting after a stop (what IBM LP 37h counts).
        (rep.drive_write_cycles.unwrap(), rep.writer.bursts)
    };
    let (pauses_unbuffered, _) = run(128 << 10);
    let (pauses_buffered, bursts) = run(16 << 20);
    eprintln!("tape start/stop cycles: {pauses_unbuffered} unbuffered; {pauses_buffered} with a 16 MiB ring ({bursts} bursts)");
    // (Bursts restart once a buffer is nearly full, so even two blocks' worth stops a little
    // less often than it used to.)
    assert!(pauses_unbuffered >= 6, "expected shoe-shining without a buffer, got {pauses_unbuffered} pauses");
    assert!(pauses_buffered <= bursts + 1 && pauses_buffered * 3 <= pauses_unbuffered,
        "buffered run paused {pauses_buffered} times in {bursts} bursts vs {pauses_unbuffered} unbuffered");
}

/// Simulated LTO-8 rig with a given native rate and an 8 MiB drive buffer (enough to ride
/// out a speed change, as a real drive's gigabyte is).
fn speed_rig(native_mbps: f64) -> Rig {
    use ltoarc_device::sim::{DriveSpec, LibrarySpec, TapeSpec, WorldSpec};
    let tmp = tempfile::tempdir().unwrap();
    let world = SimWorld::create(
        &tmp.path().join("world"),
        &WorldSpec {
            libraries: vec![LibrarySpec {
                name: "lib".into(),
                slots: 2,
                ie_slots: 0,
                drives: vec![DriveSpec { native_mbps: Some(native_mbps), buffer_mib: Some(8), ..DriveSpec::new(Generation::Lto8).serial("D") }],
                tapes: vec![TapeSpec {
                    barcode: Some("AA0001L8".into()),
                    cartridge: Generation::Lto8,
                    kind: MediaKind::Data,
                    capacity: Some(1 << 30),
                    slot: None,
                }],
            }],
            standalone: vec![],
        },
    )
    .unwrap();
    world.changers().unwrap().remove(0).move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
    let root = tmp.path().to_path_buf();
    Rig { _tmp: tmp, root, world }
}

/// The host needs memory back mid-session: with its memory limited the ring holds no more
/// than the limit once the excess is written, keeps the drive writing (no deadlock between a
/// waiting producer and a writer waiting for a fuller buffer), and takes its full size again
/// once the limit is lifted.
#[test]
fn ring_memory_limit_takes_effect_mid_session() {
    let _shared = shared();
    use ltoarc_engine::ringbuf::{Config, DriveSlot, Ring};
    let rig = speed_rig(200.0);
    let mut drive = rig.drive();
    const MIB: u64 = 1 << 20;
    let ring = Ring::new(Config { capacity: 64 * MIB, high: 60 * MIB, pace: None, hint: None, drive_rate: None });
    let shared = std::sync::Mutex::new(DriveSlot::new(&mut *drive));
    let stats = std::thread::scope(|s| {
        let w = s.spawn(|| ring.write_to(&shared));
        for _ in 0..48 {
            ring.push(vec![1u8; MIB as usize]).unwrap();
        }
        ring.limit_memory(Some(8 * MIB));
        assert_eq!(ring.memory().1, 8 * MIB);
        let mut most = 0;
        for _ in 0..96 {
            ring.push(vec![2u8; MIB as usize]).unwrap();
            most = most.max(ring.memory().0);
        }
        assert!(most <= 8 * MIB, "held {most} bytes under an 8 MiB limit");
        ring.limit_memory(None);
        assert_eq!(ring.memory().1, 64 * MIB);
        for _ in 0..32 {
            ring.push(vec![3u8; MIB as usize]).unwrap();
        }
        ring.close();
        w.join().unwrap().unwrap()
    });
    assert_eq!(stats.bytes, 176 * MIB);
}

/// A source slower than the drive but above its floor: bursts stop the tape after each one;
/// pacing lets the drive slow down and keep moving.
#[test]
fn pacing_matches_speed_instead_of_stopping() {
    let _alone = alone();
    let run = |pace: Option<ltoarc_engine::ringbuf::Pace>| -> u64 {
        let rig = speed_rig(60.0); // floor 20 MB/s in the simulator
        let src = rig.root.join("src");
        for i in 0..6u8 {
            write(&src.join(format!("f{i}")), &vec![i; 6 << 20]);
        }
        let (cat, vol) = rig.catalog("cat.db", true);
        let mut drive = rig.drive();
        let mut o = opts(&src);
        o.ring = ltoarc_engine::ringbuf::Config { pace, ..ltoarc_engine::ringbuf::Config::new(8 << 20) };
        o.read_limit = Some(35_000_000);
        let rep = backup::backup(&cat, &mut *drive, &vol, &o, &mut NoProgress).unwrap();
        assert_eq!(rep.status, "complete");
        rep.drive_write_cycles.unwrap()
    };
    let bursts = run(None);
    let paced = run(Some(ltoarc_engine::ringbuf::Pace { floor: 20e6, max: 60e6, gap: None }));
    eprintln!("tape start/stop cycles at 35 MB/s: {bursts} in burst mode, {paced} paced");
    assert!(paced <= 1, "paced run stopped {paced} times");
    assert!(bursts >= paced + 3, "burst mode stopped only {bursts} times");
}

/// Large files go to tape first and whole; small files are stacked and written after them.
#[test]
fn large_files_first_small_files_stacked() {
    let _shared = shared();
    let rig = speed_rig(300.0);
    let src = rig.root.join("src");
    for i in 0..200u32 {
        write(&src.join(format!("a-small/{i:03}.txt")), format!("small file {i}\n").repeat(40).as_bytes());
    }
    for i in 0..3u8 {
        write(&src.join(format!("z-large/{i}.bin")), &vec![i; 3 << 20]);
    }
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let mut o = opts(&src);
    o.startup_window = Duration::from_secs(5);
    let rep = backup::backup(&cat, &mut *drive, &vol, &o, &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete");
    assert!(rep.packs >= 1);
    let placements = cat.volume_placements(vol.id).unwrap();
    let last_large = placements.iter().filter(|(_, c, _)| c.pack_offset.is_none()).map(|(p, _, _)| (p.block, p.offset)).max().unwrap();
    let first_pack = placements.iter().filter(|(_, c, _)| c.pack_offset.is_some()).map(|(p, _, _)| (p.block, p.offset)).min().unwrap();
    assert!(last_large < first_pack, "large data ends at {last_large:?}, packs start at {first_pack:?}");
    let v = verify::verify_volume(&cat, &mut *drive, &cat.volume("AA0001L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
}

// ---------------------------------------------------------------------------------------
// Spanning and crash recovery

/// Library with `n` small cartridges AA0001L8.. ; the first is loaded.
fn set_rig(capacity: u64, n: usize) -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let tapes = (1..=n)
        .map(|i| TapeSpec {
            barcode: Some(format!("AA{i:04}L8")),
            cartridge: Generation::Lto8,
            kind: MediaKind::Data,
            capacity: Some(capacity),
            slot: None,
        })
        .collect();
    let world = SimWorld::create(
        &tmp.path().join("world"),
        &WorldSpec {
            libraries: vec![LibrarySpec {
                name: "lib".into(),
                slots: 4,
                ie_slots: 0,
                drives: vec![DriveSpec::new(Generation::Lto8).serial("D")],
                tapes,
            }],
            standalone: vec![],
        },
    )
    .unwrap();
    world.changers().unwrap().remove(0).move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
    let root = tmp.path().to_path_buf();
    Rig { _tmp: tmp, root, world }
}

/// Put `barcode` into the drive (returning whatever is there to its slot).
fn load_tape(rig: &Rig, drive: &mut dyn TapeDrive, barcode: &str) {
    load_tape_at(rig, drive, barcode, ADDR_DRIVE)
}

/// Put `barcode` into the drive in bay `bay`.
fn load_tape_at(rig: &Rig, drive: &mut dyn TapeDrive, barcode: &str, bay: u16) {
    let mut c = rig.world.changers().unwrap().remove(0);
    let inv = c.inventory().unwrap();
    let held = inv.element(bay).unwrap().clone();
    if held.barcode.as_deref() == Some(barcode) {
        return;
    }
    if held.full {
        drive.unload().unwrap();
        let home = held.source.filter(|s| inv.element(*s).is_some_and(|e| !e.full)).or_else(|| inv.first_empty_slot().map(|e| e.address));
        c.move_medium(bay, home.unwrap()).unwrap();
    }
    let el = c.inventory().unwrap().find_barcode(barcode).unwrap().address;
    c.move_medium(el, bay).unwrap();
    drive.wait_ready(Duration::from_secs(5)).unwrap();
}

/// The rest of a simulated tape set; blank cartridges are labelled as they come up.
struct SimSet<'a> {
    rig: &'a Rig,
    cat: &'a Catalog,
    rest: std::collections::VecDeque<String>,
    bay: u16,
}

impl backup::NextVolume for SimSet<'_> {
    fn available(&mut self, _lane: usize) -> bool {
        !self.rest.is_empty()
    }

    fn next(&mut self, _lane: usize, drive: &mut dyn TapeDrive, _full: &VolumeRow) -> anyhow::Result<backup::Next> {
        let bc = self.rest.pop_front().unwrap();
        load_tape_at(self.rig, drive, &bc, self.bay);
        let generation = ltoarc_device::parse_barcode(&bc).generation.unwrap().name();
        let mut label = VolumeLabel::new(&bc, generation, Some("test".into()), "now".into());
        label.block_size = 64 << 10;
        ltoarc_engine::tapeio::write_label(drive, &label)?;
        let lib = self.cat.libraries()?.remove(0);
        let (mut v, _) = self.cat.volume_seen(&bc, Some(generation), "data", lib.id, self.bay as i64)?;
        v.uuid = Some(label.volume_uuid.to_string());
        v.state = "scratch".into();
        self.cat.update_volume(&v)?;
        Ok(backup::Next { volume: v, drive: None, pace: None })
    }
}

fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn restore_set(rig: &Rig, cat: &Catalog, drive: &mut dyn TapeDrive, src: &Path, dest: &Path) -> restore::Report {
    let o = restore::Options { dest: dest.to_path_buf(), strip_prefix: Some(src.to_path_buf()), ..Default::default() };
    let plan = restore::plan(cat, &[src.to_path_buf()], &o).unwrap();
    let barcodes = plan.barcodes();
    let mut r = Restorer::new(plan, o).unwrap();
    for b in barcodes {
        load_tape(rig, drive, &b);
        r.volume(&b, drive).unwrap();
    }
    r.finish().unwrap()
}

#[test]
fn session_spans_tape_set() {
    let _shared = shared();
    let rig = set_rig(40 << 20, 4); // about 35 MiB of session data per cartridge
    let src = rig.root.join("src");
    write(&src.join("a/first.bin"), &noise(1, 30 << 20));
    write(&src.join("a/second.bin"), &noise(2, 45 << 20)); // cut across a cartridge boundary
    for i in 0..300u64 {
        write(&src.join(format!("small/{:03}/f{i}.dat", i % 7)), &noise(100 + i, 1000 + (i as usize * 37) % 30_000));
    }
    let before = snapshot(&src);
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let mut set = SimSet { rig: &rig, cat: &cat, rest: ["AA0002L8", "AA0003L8", "AA0004L8"].map(String::from).into(), bay: ADDR_DRIVE };
    let rep = backup::backup_spanning(&cat, &mut *drive, &vol, &opts(&src), &mut set, &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete", "{:?}", rep.warnings);
    assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);
    let used: Vec<&str> = rep.volumes.iter().map(|v| v.barcode.as_str()).collect();
    assert_eq!(used, ["AA0001L8", "AA0002L8", "AA0003L8"]);
    assert!(rep.volumes.iter().all(|v| v.catalog_object.is_some()));
    assert_eq!(set.rest.len(), 1, "fourth cartridge untouched");
    let svs = cat.session_volumes(rep.session_id).unwrap();
    assert_eq!(svs.iter().map(|s| s.seq).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(cat.volume("AA0001L8").unwrap().unwrap().state, "full");
    assert_eq!(cat.volume("AA0003L8").unwrap().unwrap().state, "filling");
    // Some file has chunks on two cartridges.
    let root_id = cat.lookup_path(src.as_os_str().as_encoded_bytes()).unwrap().unwrap();
    let mut split = 0;
    for (_, o) in cat.resolve(root_id, View::default()).unwrap() {
        let mut vols: Vec<i64> = cat.chunk_placements(o.id).unwrap().iter().map(|c| c.placement.volume_id).collect();
        vols.sort();
        vols.dedup();
        if vols.len() > 1 {
            split += 1;
        }
    }
    assert!(split >= 1, "a file is cut across cartridges");

    // Every cartridge verifies on its own, with a coherent cartridge memory record.
    for bc in used.iter() {
        load_tape(&rig, &mut *drive, bc);
        let v = verify::verify_volume(&cat, &mut *drive, &cat.volume(bc).unwrap().unwrap(), &[]).unwrap();
        assert!(v.errors.is_empty(), "{bc}: {:?}", v.errors);
        assert_eq!(v.missing, 0, "{bc}");
        assert!(matches!(ltoarc_engine::vci::state(&mut *drive).unwrap(), ltoarc_engine::vci::State::Clean(_)), "{bc}");
    }
    let dest = rig.root.join("restored");
    let rr = restore_set(&rig, &cat, &mut *drive, &src, &dest);
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&dest), before);

    // A catalog rebuilt from the cartridges alone, read in reverse order.
    let cat2 = Catalog::open(&rig.root.join("rebuilt.db")).unwrap();
    let lib = cat.libraries().unwrap().remove(0);
    let lib2 = cat2.upsert_library(&lib, "lib1").unwrap();
    for bc in used.iter().rev() {
        let (v2, _) = cat2.volume_seen(bc, Some("LTO-8"), "data", lib2.id, ADDR_DRIVE as i64).unwrap();
        load_tape(&rig, &mut *drive, bc);
        let s = scan::scan_volume(&cat2, &mut *drive, &v2, false, &[]).unwrap();
        assert!(s.errors.is_empty(), "{bc}: {:?}", s.errors);
        assert_eq!(s.added.len(), 1, "{bc}");
    }
    let sessions = cat2.sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].status, "complete");
    assert_eq!(sessions[0].files, rep.files as i64);
    let from_scan = rig.root.join("from-scan");
    let rr = restore_set(&rig, &cat2, &mut *drive, &src, &from_scan);
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&from_scan), before);
}

#[test]
fn crash_mid_session_is_recovered() {
    let _shared = shared();
    use ltoarc_engine::recover::recover_volume;
    use ltoarc_engine::vci::{state, State};
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    for i in 0..6u64 {
        write(&src.join(format!("f{i}.bin")), &noise(i, 2 << 20));
    }
    for i in 0..40u64 {
        write(&src.join(format!("small/s{i}")), &noise(50 + i, 4000));
    }
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap();
    assert!(matches!(state(&mut *drive).unwrap(), State::Clean(_)));

    // The drive dies before the first block: nothing to recover but the open mark.
    rig.world.fail_writes_after("D", Some(0)).unwrap();
    assert!(backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).is_err());
    rig.world.fail_writes_after("D", None).unwrap();
    assert!(matches!(state(&mut *drive).unwrap(), State::Open(_)));
    assert_eq!(recover_volume(&cat, &mut *drive, &vol, &[]).unwrap().state, "nothing written");
    assert!(matches!(state(&mut *drive).unwrap(), State::Clean(_)));

    // The drive dies 100 blocks (6.25 MiB) into a session.
    rig.world.fail_writes_after("D", Some(100)).unwrap();
    let err = backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap_err();
    assert!(format!("{err:#}").contains("simulated failure"), "{err:#}");
    rig.world.fail_writes_after("D", None).unwrap();
    assert_eq!(cat.sessions().unwrap().len(), 1, "the failed session was rolled back");
    let refused = backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap_err();
    assert!(format!("{refused:#}").contains("unfinished session"), "{refused:#}");

    let r = recover_volume(&cat, &mut *drive, &vol, &[]).unwrap();
    assert_eq!(r.state, "recovered");
    assert!(!r.already_known);
    let sessions = cat.sessions().unwrap();
    assert_eq!(sessions.len(), 2);
    let recovered = &sessions[1];
    assert_eq!(recovered.status, "partial");
    // What reached the tape is there: some complete files, the one being written truncated.
    let root_id = cat.lookup_path(src.as_os_str().as_encoded_bytes()).unwrap().unwrap();
    let objs: Vec<_> = cat.resolve(root_id, View { as_of: None, session: Some(recovered.id) }).unwrap();
    assert!(objs.iter().any(|(_, o)| o.kind == "file" && o.status == "ok"));
    assert!(objs.iter().any(|(_, o)| o.status == "truncated"), "{:?}", objs.iter().map(|(_, o)| &o.status).collect::<Vec<_>>());
    assert!(matches!(state(&mut *drive).unwrap(), State::Clean(_)));
    // The latest view keeps the complete earlier version of the file that was cut.
    let cut = objs.iter().find(|(_, o)| o.status == "truncated").unwrap().0.clone();
    let shown = cat.latest(cat.lookup_path(&cut).unwrap().unwrap(), View::default()).unwrap().unwrap();
    assert_eq!((shown.session_id, shown.status.as_str()), (sessions[0].id, "ok"));

    // The cartridge is usable again and verifies, recovered session included.
    let rep = backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete");
    assert_eq!(rep.volumes[0].start_object, r.catalog_object.unwrap() + 2);
    let v = verify::verify_volume(&cat, &mut *drive, &cat.volume("AA0001L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
    assert_eq!((v.sessions, v.catalogs), (3, 3));
    let dest = rig.root.join("restored");
    let rr = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&dest), snapshot(&src));
}

#[test]
fn encrypted_session_hides_names_and_data() {
    let _shared = shared();
    use ltoarc_engine::crypt::Key;
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("secret-plans/needle-name.txt"), b"needle-content needle-content");
    write(&src.join("big.bin"), &"needle-content ".repeat(100_000).into_bytes());
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let key = Key::generate();
    let mut o = opts(&src);
    o.encrypt = Some(key.clone());
    let rep = backup::backup(&cat, &mut *drive, &vol, &o, &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete");
    assert!(cat.sessions().unwrap()[0].encryption.is_some());
    // Nothing readable on tape: no names, no data, not even in the volume catalog.
    rig.world.flush().unwrap();
    let mut raw = Vec::new();
    for e in walkdir(&rig.root.join("world")) {
        raw.extend(fs::read(e).unwrap());
    }
    let find = |needle: &[u8]| raw.windows(needle.len()).any(|w| w == needle);
    assert!(!find(b"needle-name"), "file name on tape");
    assert!(!find(b"needle-content"), "file data on tape");
    assert!(!find(b"secret-plans"));

    // The key is needed to read it back, and enough.
    assert!(verify::verify_volume(&cat, &mut *drive, &vol, &[]).is_err());
    let v = verify::verify_volume(&cat, &mut *drive, &vol, std::slice::from_ref(&key)).unwrap();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
    assert_eq!((v.catalogs, v.missing), (1, 0));
    let dest = rig.root.join("restored");
    let ro = |keys: Vec<Key>| restore::Options { dest: dest.clone(), strip_prefix: Some(src.clone()), keys, ..Default::default() };
    let plan = restore::plan(&cat, std::slice::from_ref(&src), &ro(vec![])).unwrap();
    assert!(Restorer::new(plan, ro(vec![Key::generate()])).is_err(), "wrong key refused before reading");
    let plan = restore::plan(&cat, std::slice::from_ref(&src), &ro(vec![key.clone()])).unwrap();
    let mut r = Restorer::new(plan, ro(vec![key.clone()])).unwrap();
    r.volume("AA0001L8", &mut *drive).unwrap();
    let rr = r.finish().unwrap();
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&dest), snapshot(&src));

    // A plaintext session cannot join the encrypted cartridge.
    let e = backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap_err();
    assert!(format!("{e:#}").contains("encrypted (key"), "{e:#}");

    // Scan needs the key, then rebuilds the session with its wrapped key.
    let (cat2, vol2) = rig.catalog("rebuilt.db", false);
    let s = scan::scan_volume(&cat2, &mut *drive, &vol2, false, &[]).unwrap();
    assert!(s.added.is_empty() && !s.errors.is_empty());
    let vol2 = cat2.volume("AA0001L8").unwrap().unwrap();
    let s = scan::scan_volume(&cat2, &mut *drive, &vol2, false, std::slice::from_ref(&key)).unwrap();
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    assert_eq!(s.added.len(), 1);
    assert!(cat2.sessions().unwrap()[0].encryption.is_some());
}

fn walkdir(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            out.extend(walkdir(&p));
        } else {
            out.push(p);
        }
    }
    out
}

#[test]
fn written_xattrs_reach_source_and_archive() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("doc.txt"), b"hello xattrs");
    write(&src.join("big.bin"), &noise(9, 3 << 20));
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let mut o = opts(&src);
    o.hash.profiles = hash::resolve_profiles(&["blake3".into()], &Default::default()).unwrap();
    o.hash.write_back = true;
    o.hash.extra_xattrs = vec![("user.backup.tapes".into(), "{barcodes}".into()), ("user.backup.b3".into(), "{blake3}".into())];
    let rep = backup::backup(&cat, &mut *drive, &vol, &o, &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete");
    let b3 = blake3::hash(b"hello xattrs").to_hex().to_string();
    let get = |p: &Path, n: &str| meta::list_xattrs(p).unwrap().into_iter().find(|(k, _)| k == n.as_bytes()).map(|(_, v)| String::from_utf8(v).unwrap());
    let profile = &o.hash.profiles[0];
    let hash_x = profile.xattr.clone().expect("blake3 profile has an xattr");
    // On the source ...
    assert_eq!(get(&src.join("doc.txt"), &hash_x).as_deref(), Some(b3.as_str()));
    assert_eq!(get(&src.join("doc.txt"), "user.backup.tapes").as_deref(), Some("AA0001L8"));
    assert_eq!(get(&src.join("doc.txt"), "user.backup.b3").as_deref(), Some(b3.as_str()));
    // ... and on what a restore brings back (from the catalog, and from a catalog rebuilt from tape).
    let dest = rig.root.join("restored");
    let rr = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(get(&dest.join("doc.txt"), &hash_x).as_deref(), Some(b3.as_str()));
    assert_eq!(get(&dest.join("big.bin"), "user.backup.tapes").as_deref(), Some("AA0001L8"));
    let (cat2, vol2) = rig.catalog("rebuilt.db", false);
    scan::scan_volume(&cat2, &mut *drive, &vol2, false, &[]).unwrap();
    let dest2 = rig.root.join("from-scan");
    restore_all(&cat2, &mut *drive, &src, &dest2, View::default());
    assert_eq!(get(&dest2.join("doc.txt"), "user.backup.b3").as_deref(), Some(b3.as_str()));
}

/// Two drives write one session at once; files are spread by size and every cartridge
/// carries the directory tree.
#[test]
fn parallel_drives_split_by_size() {
    let _shared = shared();
    let tmp = tempfile::tempdir().unwrap();
    let tapes = (1..=2)
        .map(|i| TapeSpec { barcode: Some(format!("AA{i:04}L8")), cartridge: Generation::Lto8, kind: MediaKind::Data, capacity: Some(256 << 20), slot: None })
        .collect();
    let world = SimWorld::create(
        &tmp.path().join("world"),
        &WorldSpec {
            libraries: vec![LibrarySpec {
                name: "lib".into(),
                slots: 4,
                ie_slots: 0,
                drives: vec![DriveSpec::new(Generation::Lto8).serial("D"), DriveSpec::new(Generation::Lto8).serial("E")],
                tapes,
            }],
            standalone: vec![],
        },
    )
    .unwrap();
    let mut c = world.changers().unwrap().remove(0);
    c.move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
    c.move_medium(ADDR_SLOT + 1, ADDR_DRIVE + 1).unwrap();
    let rig = Rig { root: tmp.path().to_path_buf(), _tmp: tmp, world };
    let src = rig.root.join("src");
    for (i, mb) in [9usize, 7, 6, 5, 4, 3, 2, 2].iter().enumerate() {
        write(&src.join(format!("large/f{i}.bin")), &noise(i as u64, mb << 20));
    }
    for i in 0..200u64 {
        write(&src.join(format!("small/d{}/s{i}", i % 5)), &noise(1000 + i, 3000 + (i as usize * 13) % 20_000));
    }
    let before = snapshot(&src);
    let (cat, v1) = rig.catalog("cat.db", true);
    let lib = cat.libraries().unwrap().remove(0);
    let mut d1: Box<dyn TapeDrive> = Box::new(rig.world.drive("D").unwrap());
    let mut d2: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
    let mut label = VolumeLabel::new("AA0002L8", "LTO-8", None, "now".into());
    label.block_size = 64 << 10;
    ltoarc_engine::tapeio::write_label(&mut *d2, &label).unwrap();
    let (mut v2, _) = cat.volume_seen("AA0002L8", Some("LTO-8"), "data", lib.id, ADDR_DRIVE as i64 + 1).unwrap();
    v2.uuid = Some(label.volume_uuid.to_string());
    cat.update_volume(&v2).unwrap();
    let lanes = vec![
        backup::LaneStart { drive: &mut *d1, volume: v1.clone(), pace: None },
        backup::LaneStart { drive: &mut *d2, volume: v2.clone(), pace: None },
    ];
    let rep = backup::backup_parallel(&cat, lanes, &opts(&src), &mut backup::SingleVolume, &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete", "{:?}", rep.warnings);
    assert_eq!(rep.writers.len(), 2);
    let (a, b) = (rep.writers[0].bytes as f64, rep.writers[1].bytes as f64);
    assert!(a.min(b) / (a + b) > 0.3, "lanes balanced by size: {a} vs {b}");

    for (bc, drive) in [("AA0001L8", &mut d1), ("AA0002L8", &mut d2)] {
        let v = verify::verify_volume(&cat, &mut **drive, &cat.volume(bc).unwrap().unwrap(), &[]).unwrap();
        assert!(v.errors.is_empty(), "{bc}: {:?}", v.errors);
        assert_eq!(v.missing, 0);
    }
    let dest = rig.root.join("restored");
    let o = restore::Options { dest: dest.clone(), strip_prefix: Some(src.clone()), ..Default::default() };
    let plan = restore::plan(&cat, std::slice::from_ref(&src), &o).unwrap();
    assert_eq!(plan.barcodes(), ["AA0001L8", "AA0002L8"]);
    let mut r = Restorer::new(plan, o).unwrap();
    r.volume("AA0001L8", &mut *d1).unwrap();
    r.volume("AA0002L8", &mut *d2).unwrap();
    let rr = r.finish().unwrap();
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&dest), before);

    // Each cartridge alone knows the whole directory tree.
    let (cat2, _) = rig.catalog("only-second.db", false);
    let (v2b, _) = cat2.volume_seen("AA0002L8", Some("LTO-8"), "data", cat2.libraries().unwrap()[0].id, ADDR_DRIVE as i64 + 1).unwrap();
    let s = scan::scan_volume(&cat2, &mut *d2, &v2b, false, &[]).unwrap();
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    let dirs: Vec<String> = cat2
        .resolve(cat2.lookup_path(src.as_os_str().as_encoded_bytes()).unwrap().unwrap(), View::default())
        .unwrap()
        .into_iter()
        .filter(|(_, o)| o.kind == "dir")
        .map(|(p, _)| String::from_utf8_lossy(&p).into_owned())
        .collect();
    assert!(dirs.iter().any(|d| d.ends_with("small/d3")) && dirs.iter().any(|d| d.ends_with("/large")), "{dirs:?}");
}

/// The source copy's cartridges, loaded one after another into one drive.
struct SimSource<'a> {
    rig: &'a Rig,
    drive: Box<dyn TapeDrive>,
}

impl backup::copy::SourceVolumes for SimSource<'_> {
    fn load(&mut self, volume: &VolumeRow) -> anyhow::Result<&mut dyn TapeDrive> {
        load_tape_at(self.rig, &mut *self.drive, &volume.barcode, ADDR_DRIVE);
        Ok(&mut *self.drive)
    }
}

/// A session spanning two LTO-8 cartridges is copied, in an LTO-6 drive, onto LTO-5
/// cartridges of a third the size; the copy alone restores everything.
#[test]
fn tape_to_tape_copy_spans_both_sides() {
    let _shared = shared();
    let tmp = tempfile::tempdir().unwrap();
    let mut tapes: Vec<TapeSpec> = (1..=2)
        .map(|i| TapeSpec { barcode: Some(format!("AA{i:04}L8")), cartridge: Generation::Lto8, kind: MediaKind::Data, capacity: Some(40 << 20), slot: None })
        .collect();
    tapes.extend((1..=4).map(|i| TapeSpec {
        barcode: Some(format!("BB{i:04}L5")),
        cartridge: Generation::Lto5,
        kind: MediaKind::Data,
        capacity: Some(24 << 20),
        slot: None,
    }));
    let world = SimWorld::create(
        &tmp.path().join("world"),
        &WorldSpec {
            libraries: vec![LibrarySpec {
                name: "lib".into(),
                slots: 8,
                ie_slots: 0,
                drives: vec![DriveSpec::new(Generation::Lto8).serial("D"), DriveSpec::new(Generation::Lto6).serial("E")],
                tapes,
            }],
            standalone: vec![],
        },
    )
    .unwrap();
    world.changers().unwrap().remove(0).move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
    let rig = Rig { root: tmp.path().to_path_buf(), _tmp: tmp, world };
    let src = rig.root.join("src");
    write(&src.join("a.bin"), &noise(1, 20 << 20));
    write(&src.join("b.bin"), &noise(2, 25 << 20));
    for i in 0..80u64 {
        write(&src.join(format!("small/{i}")), &noise(10 + i, 5000));
    }
    let before = snapshot(&src);
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let mut set = SimSet { rig: &rig, cat: &cat, rest: ["AA0002L8"].map(String::from).into(), bay: ADDR_DRIVE };
    let rep = backup::backup_spanning(&cat, &mut *drive, &vol, &opts(&src), &mut set, &mut NoProgress).unwrap();
    assert_eq!((rep.status.as_str(), rep.volumes.len()), ("complete", 2), "{:?}", rep.warnings);

    // Destination: the first LTO-5 cartridge in the LTO-6 drive, the rest as they fill.
    let mut dest: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
    let mut dset = SimSet { rig: &rig, cat: &cat, rest: ["BB0001L5", "BB0002L5", "BB0003L5", "BB0004L5"].map(String::from).into(), bay: ADDR_DRIVE + 1 };
    let first = backup::NextVolume::next(&mut dset, 0, &mut *dest, &vol).unwrap().volume;
    let mut source = SimSource { rig: &rig, drive };
    let copts = backup::copy::CopyOptions { ring: ltoarc_engine::ringbuf::Config::new(4 << 20), read_buffer: 8 << 20, keys: vec![], source_pace: None, match_rate: None };
    let c = backup::copy::copy_session(
        &cat,
        rep.session_id,
        1,
        2,
        &mut source,
        backup::LaneStart { drive: &mut *dest, volume: first, pace: None },
        &copts,
        &mut dset,
        &mut NoProgress,
    )
    .unwrap();
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    assert!(c.volumes.len() >= 3, "spans the small cartridges: {:?}", c.volumes.iter().map(|v| &v.barcode).collect::<Vec<_>>());
    assert!(c.verified > 0 && c.verified == c.chunks);
    let copy2: Vec<_> = cat.session_volumes(rep.session_id).unwrap().into_iter().filter(|sv| sv.copy == 2).collect();
    assert_eq!(copy2.len(), c.volumes.len());
    assert!(copy2.iter().all(|sv| sv.catalog_object.is_some()));

    // Every new cartridge verifies on its own.
    for v in &c.volumes {
        load_tape_at(&rig, &mut *dest, &v.barcode, ADDR_DRIVE + 1);
        let r = verify::verify_volume(&cat, &mut *dest, &cat.volume(&v.barcode).unwrap().unwrap(), &[]).unwrap();
        assert!(r.errors.is_empty(), "{}: {:?}", v.barcode, r.errors);
        assert_eq!(r.missing, 0);
    }
    // Copy 2 alone restores everything, reading only the LTO-5 cartridges.
    let dest_dir = rig.root.join("restored");
    let o = restore::Options { dest: dest_dir.clone(), strip_prefix: Some(src.clone()), copy: Some(2), ..Default::default() };
    let plan = restore::plan(&cat, std::slice::from_ref(&src), &o).unwrap();
    assert!(plan.barcodes().iter().all(|b| b.starts_with("BB")), "{:?}", plan.barcodes());
    let barcodes = plan.barcodes();
    let mut r = Restorer::new(plan, o).unwrap();
    for b in barcodes {
        load_tape_at(&rig, &mut *dest, &b, ADDR_DRIVE + 1);
        r.volume(&b, &mut *dest).unwrap();
    }
    let rr = r.finish().unwrap();
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&dest_dir), before);
}

/// Copying from a fast drive to a slow one: paced, the source drive slows to the
/// destination's speed and streams; reading at full speed instead, it fills the buffer and
/// has to stop again and again.
#[test]
fn copy_matches_the_source_to_the_destination() {
    let _alone = alone();
    let tmp = tempfile::tempdir().unwrap();
    let mut tapes: Vec<TapeSpec> = vec![TapeSpec { barcode: Some("AA0001L8".into()), cartridge: Generation::Lto8, kind: MediaKind::Data, capacity: Some(400 << 20), slot: None }];
    tapes.extend((1..=2).map(|i| TapeSpec { barcode: Some(format!("BB{i:04}L5")), cartridge: Generation::Lto5, kind: MediaKind::Data, capacity: Some(400 << 20), slot: None }));
    // The source reads up to 90 MB/s and can slow down to 30 MB/s; its buffer is small.
    let fast = DriveSpec { native_mbps: Some(90.0), buffer_mib: Some(4), ..DriveSpec::new(Generation::Lto8).serial("D") };
    let world = SimWorld::create(
        &tmp.path().join("world"),
        &WorldSpec {
            libraries: vec![LibrarySpec { name: "lib".into(), slots: 8, ie_slots: 0, drives: vec![fast, DriveSpec::new(Generation::Lto6).serial("E")], tapes }],
            standalone: vec![],
        },
    )
    .unwrap();
    world.changers().unwrap().remove(0).move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
    let rig = Rig { root: tmp.path().to_path_buf(), _tmp: tmp, world };
    let src = rig.root.join("src");
    for i in 0..4u64 {
        write(&src.join(format!("f{i}.bin")), &noise(i, 12 << 20));
    }
    let (cat, vol) = rig.catalog("cat.db", true);
    let drive = rig.drive();
    let mut o = opts(&src);
    o.ring = ltoarc_engine::ringbuf::Config::new(16 << 20);
    let mut drive = drive;
    let rep = backup::backup(&cat, &mut *drive, &vol, &o, &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete");
    let mut dest: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
    let mut source = SimSource { rig: &rig, drive };
    // The destination writes at most 40 MB/s.
    let slow = ltoarc_engine::ringbuf::Pace { floor: 13e6, max: 40e6, gap: None };
    let mut run = |copy: i64, bc: &str, source_pace: Option<ltoarc_engine::ringbuf::Pace>| {
        let mut dset = SimSet { rig: &rig, cat: &cat, rest: [bc].map(String::from).into(), bay: ADDR_DRIVE + 1 };
        let first = backup::NextVolume::next(&mut dset, 0, &mut *dest, &vol).unwrap().volume;
        let copts = backup::copy::CopyOptions {
            ring: ltoarc_engine::ringbuf::Config::new(4 << 20),
            read_buffer: 16 << 20,
            keys: vec![],
            source_pace,
            match_rate: Some(36e6),
        };
        let c = backup::copy::copy_session(&cat, rep.session_id, 1, copy, &mut source, backup::LaneStart { drive: &mut *dest, volume: first, pace: Some(slow) }, &copts, &mut dset, &mut NoProgress).unwrap();
        assert!(c.errors.is_empty(), "{:?}", c.errors);
        c
    };
    let paced = run(2, "BB0001L5", Some(ltoarc_engine::ringbuf::Pace { floor: 30e6, max: 90e6, gap: None }));
    let burst = run(3, "BB0002L5", None);
    // Stops show as the drive's thrashing: time stopping and backhitching.
    let pauses = |c: &backup::copy::CopyReport| c.read.drive.expect("the sim reports motion").thrash_secs.expect("the sim reports thrashing");
    for (name, c) in [("paced", &paced), ("bursts", &burst)] {
        eprintln!("{name}: source {}", c.read.describe());
        for l in c.read.pace_lines() {
            eprintln!("    {l}");
        }
        eprintln!("{name}: dest {:?}, {} underrun(s)", c.writer.matched.describe(), c.writer.underruns);
        for p in &c.writer.pace_log {
            eprintln!("    +{:.1} s {p}", p.secs);
        }
    }
    let matched = paced.read.matched.average().expect("the source was paced");
    assert!((30e6..=60e6).contains(&matched), "source matched at {:.1} MB/s", matched / 1e6);
    assert!(burst.read.matched.average().is_none());
    assert_eq!(pauses(&paced), 0.0, "paced: {}", paced.read.describe());
    assert!(pauses(&burst) > 0.0, "bursts: {}", burst.read.describe());
    eprintln!("paced:  {}\nbursts: {}", paced.read.describe(), burst.read.describe());
}

// ---------------------------------------------------------------------------------------
// Phase 5: incremental sessions, deletions, references, append-only

use ltoarc_engine::incr::{Dedup, Level};

/// One session of job `job` at `level` onto the cartridge in the drive.
fn session(cat: &Catalog, drive: &mut dyn TapeDrive, src: &Path, job: &str, level: Level, tweak: impl FnOnce(&mut Options)) -> backup::Report {
    let mut o = opts(src);
    o.job = Some(job.into());
    o.level = level;
    tweak(&mut o);
    let vol = cat.volume("AA0001L8").unwrap().unwrap();
    let r = backup::backup(cat, drive, &vol, &o, &mut NoProgress).unwrap();
    assert_eq!(r.status, "complete", "{:?}", r.warnings);
    r
}

fn started(cat: &Catalog, r: &backup::Report) -> i64 {
    cat.session(&r.session_uuid.to_string()).unwrap().unwrap().started
}

/// Sessions start on whole seconds; views by time need them apart.
fn next_second() {
    std::thread::sleep(Duration::from_millis(1100));
}

/// A full session, then incremental and differential ones: unchanged files are neither read
/// nor written again, deletions are recorded, and every earlier state restores exactly.
#[test]
fn incremental_chain_restores_any_point() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("keep.txt"), b"unchanged");
    write(&src.join("edit.txt"), b"version 1");
    write(&src.join("gone/a.bin"), &noise(1, 100_000));
    write(&src.join("big.bin"), &noise(2, 2 << 20));
    let (cat, _) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let full = session(&cat, &mut *drive, &src, "j", Level::Full, |_| {});
    assert_eq!((full.level.as_str(), full.files), ("full", 4));
    let t_full = snapshot(&src);
    next_second();

    write(&src.join("edit.txt"), b"version 2, longer");
    fs::remove_dir_all(src.join("gone")).unwrap();
    write(&src.join("new.txt"), b"added");
    let inc = session(&cat, &mut *drive, &src, "j", Level::Incremental, |_| {});
    assert_eq!(inc.parent, Some(full.session_uuid));
    assert_eq!(inc.files, 2, "edit.txt and new.txt");
    assert_eq!(inc.whiteouts, 2, "gone/ and gone/a.bin");
    assert!(inc.unchanged >= 2, "keep.txt and big.bin are not read: {}", inc.unchanged);
    assert!(inc.stored < 64 << 10, "only the small changes are written: {}", inc.stored);
    let t_inc = snapshot(&src);
    next_second();

    write(&src.join("edit.txt"), b"version 3");
    let diff = session(&cat, &mut *drive, &src, "j", Level::Differential, |_| {});
    assert_eq!(diff.parent, Some(full.session_uuid), "a differential session builds on the full one");
    assert_eq!(diff.files, 2, "everything changed since the full session");
    assert_eq!(diff.whiteouts, 2);
    let t_diff = snapshot(&src);

    let check = |name: &str, view: View, want: &BTreeMap<PathBuf, String>| {
        let dest = rig.root.join(name);
        let mut d = rig.drive();
        let r = restore_all(&cat, &mut *d, &src, &dest, view);
        assert!(r.errors.is_empty(), "{name}: {:?}", r.errors);
        assert_eq!(&snapshot(&dest), want, "{name}");
    };
    check("latest", View::default(), &t_diff);
    check("as-of-inc", View { as_of: Some(started(&cat, &inc)), session: None }, &t_inc);
    check("as-of-full", View { as_of: Some(started(&cat, &full)), session: None }, &t_full);
    let v = verify::verify_volume(&cat, &mut *drive, &cat.volume("AA0001L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
}

/// A directory moved between sessions: the incremental session stores its files by
/// reference to the data already on tape, writes no data, and restores them, also from a
/// catalog rebuilt from the tape alone.
#[test]
fn moved_files_are_stored_by_reference() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("photos/2024/big.raw"), &noise(3, 3 << 20));
    write(&src.join("photos/2024/a.jpg"), &noise(4, 20_000));
    write(&src.join("photos/2024/b.jpg"), &noise(5, 30_000));
    let (cat, _) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    session(&cat, &mut *drive, &src, "j", Level::Full, |_| {});
    next_second();
    fs::create_dir_all(src.join("archive")).unwrap();
    fs::rename(src.join("photos/2024"), src.join("archive/2024")).unwrap();
    let inc = session(&cat, &mut *drive, &src, "j", Level::Incremental, |_| {});
    assert_eq!(inc.referenced, 3, "all three moved files");
    assert_eq!(inc.referenced_bytes, (3 << 20) + 50_000);
    assert!(inc.stored < 64 << 10, "no data written again: {}", inc.stored);
    assert_eq!(inc.whiteouts, 4, "photos/2024 and its three files");
    let want = snapshot(&src);
    let dest = rig.root.join("restored");
    let r = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(snapshot(&dest), want);
    let v = verify::verify_volume(&cat, &mut *drive, &cat.volume("AA0001L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
    // From the tape alone: the reference names the earlier session and file.
    let (cat2, vol2) = rig.catalog("rebuilt.db", false);
    let s = scan::scan_volume(&cat2, &mut *drive, &vol2, false, &[]).unwrap();
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    let dest2 = rig.root.join("from-scan");
    let r2 = restore_all(&cat2, &mut *drive, &src, &dest2, View::default());
    assert!(r2.errors.is_empty(), "{:?}", r2.errors);
    assert_eq!(snapshot(&dest2), want);
    // Self-contained sessions write the data instead.
    next_second();
    fs::rename(src.join("archive/2024"), src.join("photos/2024")).unwrap();
    let sc = session(&cat, &mut *drive, &src, "j", Level::Incremental, |o| o.self_contained = true);
    assert_eq!(sc.referenced, 0);
    assert!(sc.stored > 3 << 20);
}

/// Hash digests written back to the sources change their ctime; the next incremental
/// session still sees the files as unchanged.
#[test]
fn write_back_does_not_trigger_a_new_copy() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("a.txt"), b"tagged");
    write(&src.join("b.bin"), &noise(6, 1 << 20));
    let (cat, _) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    session(&cat, &mut *drive, &src, "j", Level::Full, |o| o.hash.write_back = true);
    next_second();
    let inc = session(&cat, &mut *drive, &src, "j", Level::Incremental, |o| o.hash.write_back = true);
    assert_eq!((inc.files, inc.stored), (0, 0), "nothing changed but the xattrs ltoarc wrote");
    assert_eq!(inc.unchanged, 3);
}

/// Append-only: new files only; a file still being written waits; a changed archived file
/// is reported, not saved; deletions are not recorded.
#[test]
fn append_only_takes_new_settled_files() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    let old = (std::time::SystemTime::now() - Duration::from_secs(7200)).duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
    let aged = |p: &Path, data: &[u8]| {
        write(p, data);
        meta::set_times(p, old, old).unwrap();
    };
    aged(&src.join("cam/0001.mp4"), &noise(7, 300_000));
    aged(&src.join("cam/0002.mp4"), &noise(8, 300_000));
    let (cat, _) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let first = session(&cat, &mut *drive, &src, "cam", Level::Append, |o| o.settle = Some(Duration::from_secs(600)));
    assert_eq!((first.level.as_str(), first.files), ("append", 2));
    next_second();
    aged(&src.join("cam/0003.mp4"), &noise(9, 300_000));
    write(&src.join("cam/0004.mp4"), &noise(10, 300_000)); // being written right now
    aged(&src.join("cam/0001.mp4"), &noise(11, 300_000)); // changed after archiving
    fs::remove_file(src.join("cam/0002.mp4")).unwrap(); // pruned by the user
    let second = session(&cat, &mut *drive, &src, "cam", Level::Append, |o| o.settle = Some(Duration::from_secs(600)));
    assert_eq!(second.files, 1, "0003 only");
    assert_eq!(second.settling, 1, "0004 waits for the next session");
    assert_eq!(second.whiteouts, 0);
    assert_eq!(second.changed_archived.len(), 1);
    assert!(second.changed_archived[0].ends_with("cam/0001.mp4"));
    // The archive keeps everything ever saved.
    let cam = cat.lookup_path(src.join("cam").as_os_str().as_encoded_bytes()).unwrap().unwrap();
    let names: Vec<String> = cat.children(cam, View::default()).unwrap().into_iter().map(|(_, n, _)| String::from_utf8(n).unwrap()).collect();
    assert_eq!(names, ["0001.mp4", "0002.mp4", "0003.mp4"]);
}

/// Paths on a cartridge someone else wrote, and symbolic links in the destination, do not take
/// a restore out of it: what they lead to is left out and named, the rest is restored.
#[test]
fn restore_stays_in_its_destination() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let real = |n: &str| fs::canonicalize(rig.root.join(n)).unwrap();
    write(&rig.root.join("good/in.txt"), b"in");
    write(&rig.root.join("good/dir/linked.txt"), b"linked");
    write(&rig.root.join("good/dir/empty"), b"");
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let mut o = opts(&rig.root.join("good"));
    o.map = vec![(real("good"), "/data".into())];
    let rep = backup::backup(&cat, &mut *drive, &vol, &o, &mut NoProgress).unwrap();
    // As a scan of a cartridge that holds such a path leaves it in the catalog.
    let held = cat.resolve(1, View::default()).unwrap().into_iter().find(|(p, _)| p.ends_with(b"/in.txt")).unwrap().1;
    let path_id = cat.intern_path(b"/data/x/../../../escaped.txt").unwrap();
    cat.insert_object(&ObjectRow { id: 0, path_id, seq: 1000, data_from: Some(held.id), session_id: rep.session_id, ..held }).unwrap();
    let dest = rig.root.join("a/b/dest");
    let elsewhere = rig.root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).unwrap();
    let mut restore = |setup: &dyn Fn(&Path)| {
        let _ = fs::remove_dir_all(&dest);
        fs::create_dir_all(dest.join("data")).unwrap();
        setup(&dest);
        let ro = restore::Options { dest: dest.clone(), overwrite: true, ..Default::default() };
        let plan = restore::plan(&cat, &["/".into()], &ro).unwrap();
        let barcodes = plan.barcodes();
        let mut r = Restorer::new(plan, ro).unwrap();
        for b in barcodes {
            r.volume(&b, &mut *drive).unwrap();
        }
        let rep = r.finish().unwrap();
        assert_eq!(fs::read(dest.join("data/in.txt")).unwrap(), b"in");
        for up in [rig.root.join("a/b"), rig.root.join("a"), rig.root.clone()] {
            assert!(!up.join("escaped.txt").exists(), "{}", up.display());
        }
        assert!(rep.errors.iter().any(|e| e.contains("escaped.txt: not restored: \"..\" in its path")), "{:?}", rep.errors);
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0, "nothing is written through a link");
        assert_eq!(fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777, 0o700, "nor are attributes");
        rep.errors.iter().filter(|e| e.contains("a symbolic link in")).count()
    };
    assert_eq!(restore(&|_| {}), 0);
    assert_eq!(fs::read(dest.join("data/dir/linked.txt")).unwrap(), b"linked");
    // A link that leads out: the folder and both files are left out.
    assert_eq!(restore(&|d| std::os::unix::fs::symlink(&elsewhere, d.join("data/dir")).unwrap()), 3);
    assert_eq!(restore(&|d| std::os::unix::fs::symlink("/no/such/place", d.join("data/dir")).unwrap()), 3);
    // One that stays inside is followed, as ever.
    let inside = restore(&|d| {
        fs::create_dir(d.join("other")).unwrap();
        std::os::unix::fs::symlink("../other", d.join("data/dir")).unwrap();
    });
    assert_eq!(inside, 0);
    assert_eq!(fs::read(dest.join("other/linked.txt")).unwrap(), b"linked");
}

/// A read-only file gets its xattrs back, and root gives files their capabilities back after
/// their owner, which costs them those.
#[test]
fn restore_sets_xattrs_around_owner_and_mode() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("tool"), b"#!/bin/sh");
    if meta::set_xattr(&src.join("tool"), b"user.tag", b"kept").is_err() {
        eprintln!("skipping: no user xattrs here");
        return;
    }
    // (cap_net_raw+ep; only root may set it.)
    let cap = [1u8, 0, 0, 2, 0, 0x20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let root = meta::set_xattr(&src.join("tool"), b"security.capability", &cap).is_ok();
    fs::set_permissions(src.join("tool"), fs::Permissions::from_mode(0o555)).unwrap();
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap();
    let dest = rig.root.join("dest");
    let rep = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert!(rep.errors.is_empty() && rep.warnings.is_empty(), "{:?} {:?}", rep.errors, rep.warnings);
    assert_eq!(snapshot(&dest), snapshot(&src));
    if root {
        assert_eq!(meta::get_xattr(&dest.join("tool"), b"security.capability").unwrap().as_deref(), Some(&cap[..]));
    }
}

/// With --dedup all, a file whose fresh sha256 xattr matches an archived file is stored by
/// reference without being read: the stored digest is believed (the restore brings back
/// the archived data, not this file's own bytes, which here differ on purpose).
#[test]
fn dedup_by_xattr_digest_without_reading() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    let data = noise(12, 200_000);
    write(&src.join("one/x.bin"), &data);
    let (cat, _) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let sha = |o: &mut Options| {
        o.hash.profiles = hash::resolve_profiles(&["sha256".into()], &Default::default()).unwrap();
        o.sources = vec![o.sources[0].join("one")];
    };
    session(&cat, &mut *drive, &src, "a", Level::Full, |o| {
        sha(o);
        o.hash.write_back = true;
    });
    let profile = hash::resolve_profiles(&["sha256".into()], &Default::default()).unwrap().remove(0);
    let digest = meta::get_xattr(&src.join("one/x.bin"), profile.xattr.as_ref().unwrap().as_bytes()).unwrap().unwrap();
    // Same size, other bytes, and xattrs saying it is the archived content.
    let copy = src.join("two/x-copy.bin");
    write(&copy, &noise(13, 200_000));
    meta::set_xattr(&copy, profile.xattr.as_ref().unwrap().as_bytes(), &digest).unwrap();
    let md = fs::metadata(&copy).unwrap();
    meta::set_xattr(&copy, profile.meta_xattr.as_ref().unwrap().as_bytes(), hash::meta_value("sha256", meta::mtime_ns(&md), md.len()).as_bytes()).unwrap();
    next_second();
    let r = session(&cat, &mut *drive, &src, "b", Level::Full, |o| {
        sha(o);
        o.sources = vec![src.join("two")];
        o.dedup = Dedup::All;
    });
    assert_eq!(r.referenced, 1);
    let dest = rig.root.join("restored");
    let rr = restore_all(&cat, &mut *drive, &src.join("two"), &dest, View::default());
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(fs::read(dest.join("x-copy.bin")).unwrap(), data);
}

// ---------------------------------------------------------------------------------------
// Phase 6: two copies written at once

/// Tape sets per lane: lane 0 writes copy 1, lane 1 copy 2.
struct PerLane<'a>(Vec<SimSet<'a>>);

impl backup::NextVolume for PerLane<'_> {
    fn available(&mut self, lane: usize) -> bool {
        self.0[lane].available(lane)
    }

    fn next(&mut self, lane: usize, drive: &mut dyn TapeDrive, full: &VolumeRow) -> anyhow::Result<backup::Next> {
        self.0[lane].next(lane, drive, full)
    }
}

/// A library with drives D and E, the first cartridge in D and the second in E, both labelled.
fn pair_rig(capacities: &[u64]) -> (Rig, Catalog, [VolumeRow; 2]) {
    let tmp = tempfile::tempdir().unwrap();
    let tapes = (1..)
        .zip(capacities)
        .map(|(i, c)| TapeSpec { barcode: Some(format!("AA{i:04}L8")), cartridge: Generation::Lto8, kind: MediaKind::Data, capacity: Some(*c), slot: None })
        .collect();
    let world = SimWorld::create(
        &tmp.path().join("world"),
        &WorldSpec {
            libraries: vec![LibrarySpec {
                name: "lib".into(),
                slots: 8,
                ie_slots: 0,
                drives: vec![DriveSpec::new(Generation::Lto8).serial("D"), DriveSpec::new(Generation::Lto8).serial("E")],
                tapes,
            }],
            standalone: vec![],
        },
    )
    .unwrap();
    world.changers().unwrap().remove(0).move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
    let rig = Rig { root: tmp.path().to_path_buf(), _tmp: tmp, world };
    let (cat, v1) = rig.catalog("cat.db", true);
    let mut second = SimSet { rig: &rig, cat: &cat, rest: ["AA0002L8".to_string()].into(), bay: ADDR_DRIVE + 1 };
    let v2 = backup::NextVolume::next(&mut second, 0, &mut rig.world.drive("E").unwrap(), &v1).unwrap().volume;
    (rig, cat, [v1, v2])
}

/// While a session is written, another process uses the catalog: as data goes to tape, and as
/// a cartridge is changed.
#[test]
fn catalog_is_free_while_a_session_is_written() {
    struct Busy {
        other: Catalog,
        writes: u32,
        slowest: Duration,
    }
    impl Busy {
        fn write(&mut self) {
            let t = std::time::Instant::now();
            self.other.begin().unwrap();
            self.other.log_event("move", "V", "slot 1 -> drive 0").unwrap();
            self.other.commit().unwrap();
            self.writes += 1;
            self.slowest = self.slowest.max(t.elapsed());
        }
    }
    impl backup::Progress for Busy {
        fn data(&mut self, _raw: u64, _stored: u64) {
            self.write();
        }
        fn volume(&mut self, _barcode: &str, _copy: u8, _seq: u32) {
            self.write();
        }
    }
    let _shared = shared();
    let rig = set_rig(12 << 20, 3);
    let src = rig.root.join("src");
    for i in 0..10u64 {
        write(&src.join(format!("f{i}.bin")), &noise(i, 2 << 20));
    }
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let mut set = SimSet { rig: &rig, cat: &cat, rest: ["AA0002L8", "AA0003L8"].map(String::from).into(), bay: ADDR_DRIVE };
    let mut busy = Busy { other: Catalog::open(&rig.root.join("cat.db")).unwrap(), writes: 0, slowest: Duration::ZERO };
    let lanes = vec![backup::LaneStart { drive: &mut *drive, volume: vol, pace: None }];
    let rep = backup::backup_parallel(&cat, lanes, &opts(&src), &mut set, &mut busy).unwrap();
    assert_eq!(rep.status, "complete", "{:?}", rep.warnings);
    assert!(rep.volumes.len() >= 2, "the session changes cartridges");
    assert!(busy.writes > 20, "{}", busy.writes);
    assert!(busy.slowest < Duration::from_secs(20), "waited {:?} for the catalog", busy.slowest);
    assert_eq!(busy.other.session(&rep.session_uuid.to_string()).unwrap().unwrap().id, rep.session_id);
    let dest = rig.root.join("restored");
    let rr = restore_set(&rig, &cat, &mut *drive, &src, &dest);
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&dest), snapshot(&src));
}

/// Two drives share a session. One finishes a cartridge, then the other dies: what was only
/// on its unfinished cartridge is not listed as saved.
#[test]
fn drive_failure_leaves_no_file_wrongly_saved() {
    struct Failing<'a>(SimSet<'a>);
    impl backup::NextVolume for Failing<'_> {
        fn available(&mut self, lane: usize) -> bool {
            lane == 0 && self.0.available(lane)
        }
        fn next(&mut self, lane: usize, drive: &mut dyn TapeDrive, full: &VolumeRow) -> anyhow::Result<backup::Next> {
            self.0.rig.world.fail_writes_after("E", Some(0)).unwrap();
            self.0.next(lane, drive, full)
        }
    }
    let _shared = shared();
    let (rig, cat, [v1, v2]) = pair_rig(&[14 << 20, 256 << 20, 256 << 20]);
    let src = rig.root.join("src");
    for i in 0..40u64 {
        write(&src.join(format!("f{i}.bin")), &noise(i, 2 << 20));
    }
    let mut d1 = rig.drive();
    let mut d2: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
    let mut set = Failing(SimSet { rig: &rig, cat: &cat, rest: ["AA0003L8".to_string()].into(), bay: ADDR_DRIVE });
    let lanes = vec![
        backup::LaneStart { drive: &mut *d1, volume: v1, pace: None },
        backup::LaneStart { drive: &mut *d2, volume: v2, pace: None },
    ];
    let err = backup::backup_parallel(&cat, lanes, &opts(&src), &mut set, &mut NoProgress).unwrap_err();
    assert!(format!("{err:#}").contains("simulated failure"), "{err:#}");
    rig.world.fail_writes_after("E", None).unwrap();
    let sessions = cat.sessions().unwrap();
    assert_eq!(sessions.len(), 1, "the finished cartridge keeps its part");
    let root = cat.lookup_path(src.as_os_str().as_encoded_bytes()).unwrap().unwrap();
    let files: Vec<_> = cat.resolve(root, View { as_of: None, session: Some(sessions[0].id) }).unwrap().into_iter().filter(|(_, o)| o.kind == "file").collect();
    let whole = |o: &ltoarc_catalog::ObjectRow| cat.chunk_placements(o.id).unwrap().iter().map(|p| p.chunk.raw_len).sum::<i64>() == 2 << 20;
    assert!(files.iter().any(|(_, o)| o.status == "ok") && files.iter().any(|(_, o)| o.status == "truncated"));
    for (p, o) in &files {
        assert_eq!(o.status == "ok", whole(o), "{}: {}", String::from_utf8_lossy(p), o.status);
    }
    // Recovering its cartridge adds what did reach it.
    let v2 = cat.volume("AA0002L8").unwrap().unwrap();
    let r = ltoarc_engine::recover::recover_volume(&cat, &mut *d2, &v2, &[]).unwrap();
    assert_eq!(r.state, "recovered");
    let ok = |files: &[(Vec<u8>, ltoarc_catalog::ObjectRow)]| files.iter().filter(|(_, o)| o.status == "ok").count();
    let after: Vec<_> = cat.resolve(root, View { as_of: None, session: Some(sessions[0].id) }).unwrap().into_iter().filter(|(_, o)| o.kind == "file").collect();
    assert!(ok(&after) > ok(&files), "{} then {}", ok(&files), ok(&after));
    for (p, o) in &after {
        assert_eq!(o.status == "ok", whole(o), "{}: {}", String::from_utf8_lossy(p), o.status);
    }
}

/// Every file of a session: status, size, and the copies that hold all of it.
fn files_of(cat: &Catalog, src: &Path, session: i64) -> BTreeMap<String, (String, i64, Vec<i64>)> {
    let root = cat.lookup_path(src.as_os_str().as_encoded_bytes()).unwrap().unwrap();
    cat.resolve(root, View { as_of: None, session: Some(session) })
        .unwrap()
        .into_iter()
        .filter(|(_, o)| o.kind == "file")
        .map(|(p, o)| {
            let mut held: BTreeMap<i64, i64> = BTreeMap::new();
            for c in cat.chunk_placements(o.id).unwrap() {
                *held.entry(c.placement.copy).or_default() += c.chunk.raw_len;
            }
            let copies = held.into_iter().filter(|h| h.1 == o.size).map(|h| h.0).collect();
            (String::from_utf8_lossy(&p).into_owned(), (o.status, o.size, copies))
        })
        .collect()
}

/// An empty catalog fed by scanning cartridges, in the order given.
fn scanned(rig: &Rig, name: &str, barcodes: &[&str]) -> (Catalog, Vec<scan::Report>) {
    let (cat, _) = rig.catalog(name, false);
    let lib = cat.libraries().unwrap().remove(0);
    let mut drive = rig.drive();
    let reports = barcodes
        .iter()
        .map(|b| {
            load_tape_at(rig, &mut *drive, b, ADDR_DRIVE);
            let generation = ltoarc_device::parse_barcode(b).generation.unwrap().name();
            let (v, _) = cat.volume_seen(b, Some(generation), "data", lib.id, ADDR_DRIVE as i64).unwrap();
            scan::scan_volume(&cat, &mut *drive, &v, false, &[]).unwrap()
        })
        .collect();
    (cat, reports)
}

/// Put the cartridge in drive E in slot `slot`.
fn empty_e(rig: &Rig, slot: u16) {
    rig.world.drive("E").unwrap().unload().unwrap();
    rig.world.changers().unwrap().remove(0).move_medium(ADDR_DRIVE + 1, ADDR_SLOT + slot).unwrap();
}

/// Restore everything from copy `copy` (None: wherever the data is), changing cartridges in
/// drive D.
fn restore_copy(rig: &Rig, cat: &Catalog, src: &Path, dest: &Path, copy: Option<i64>) -> restore::Report {
    let o = restore::Options { dest: dest.to_path_buf(), strip_prefix: Some(src.to_path_buf()), copy, ..Default::default() };
    let plan = restore::plan(cat, &[src.to_path_buf()], &o).unwrap();
    let barcodes = plan.barcodes();
    let mut r = Restorer::new(plan, o).unwrap();
    let mut drive = rig.drive();
    for b in barcodes {
        load_tape_at(rig, &mut *drive, &b, ADDR_DRIVE);
        r.volume(&b, &mut *drive).unwrap();
    }
    r.finish().unwrap()
}

fn copy_options() -> backup::copy::CopyOptions {
    backup::copy::CopyOptions { ring: ltoarc_engine::ringbuf::Config::new(4 << 20), read_buffer: 8 << 20, keys: vec![], source_pace: None, match_rate: None }
}

/// The catalog is lost: scanning every cartridge of a session, first copy first or last,
/// brings back all copies of it.
#[test]
fn every_copy_can_be_scanned() {
    let _shared = shared();
    // Copy 1 on AA0001L8 and AA0002L8, copy 2 on AA0003L8.
    let (rig, cat, [v1, _]) = pair_rig(&[14 << 20, 256 << 20, 256 << 20]);
    let src = rig.root.join("src");
    write(&src.join("big.bin"), &noise(1, 9 << 20));
    write(&src.join("later.bin"), &noise(2, 8 << 20));
    write(&src.join("empty"), b"");
    for i in 0..40u64 {
        write(&src.join(format!("small/{i}")), &noise(10 + i, 5000));
    }
    let before = snapshot(&src);
    let mut drive = rig.drive();
    let mut set = SimSet { rig: &rig, cat: &cat, rest: ["AA0002L8"].map(String::from).into(), bay: ADDR_DRIVE };
    empty_e(&rig, 6);
    let rep = backup::backup_spanning(&cat, &mut *drive, &v1, &opts(&src), &mut set, &mut NoProgress).unwrap();
    assert_eq!((rep.status.as_str(), rep.volumes.len()), ("complete", 2), "{:?}", rep.warnings);
    let mut dest: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
    let mut dset = SimSet { rig: &rig, cat: &cat, rest: ["AA0003L8"].map(String::from).into(), bay: ADDR_DRIVE + 1 };
    let first = backup::NextVolume::next(&mut dset, 0, &mut *dest, &v1).unwrap().volume;
    let mut source = SimSource { rig: &rig, drive };
    let lane = backup::LaneStart { drive: &mut *dest, volume: first, pace: None };
    let c = backup::copy::copy_session(&cat, rep.session_id, 1, 2, &mut source, lane, &copy_options(), &mut dset, &mut NoProgress).unwrap();
    assert!(c.errors.is_empty(), "{:?}", c.errors);
    assert!(cat.whole_copy(rep.session_id, 1).unwrap() && cat.whole_copy(rep.session_id, 2).unwrap());
    let known = files_of(&cat, &src, rep.session_id);
    assert!(known.values().all(|f| f.0 == "ok" && (f.1 == 0 || f.2 == [1, 2])), "{known:?}");
    let original = cat.session(&rep.session_uuid.to_string()).unwrap().unwrap();
    empty_e(&rig, 5);

    for (n, order) in [["AA0001L8", "AA0002L8", "AA0003L8"], ["AA0003L8", "AA0002L8", "AA0001L8"], ["AA0002L8", "AA0001L8", "AA0003L8"]].iter().enumerate() {
        let (cat2, reports) = scanned(&rig, &format!("scan{n}.db"), order);
        for r in &reports {
            assert!(r.errors.is_empty() && r.notes.is_empty() && r.added.len() == 1, "{order:?}: {:?} {:?}", r.errors, r.notes);
        }
        let s = cat2.sessions().unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].status.as_str(), s[0].files, s[0].bytes), ("complete", original.files, original.bytes), "{order:?}");
        assert_eq!(files_of(&cat2, &src, s[0].id), known, "{order:?}");
        for copy in [1, 2] {
            let dir = rig.root.join(format!("restored-{n}-{copy}"));
            let rr = restore_copy(&rig, &cat2, &src, &dir, Some(copy));
            assert!(rr.errors.is_empty(), "{:?}", rr.errors);
            assert_eq!(snapshot(&dir), before, "{order:?} copy {copy}");
        }
        // Again: nothing new.
        let (v, _) = cat2.volume_seen("AA0003L8", Some("LTO-8"), "data", cat2.libraries().unwrap()[0].id, ADDR_DRIVE as i64).unwrap();
        let mut d = rig.drive();
        load_tape_at(&rig, &mut *d, "AA0003L8", ADDR_DRIVE);
        assert_eq!(scan::scan_volume(&cat2, &mut *d, &v, false, &[]).unwrap().skipped.len(), 1);
    }

    // One cartridge of two: the file that goes on to the other is not listed as whole, and is
    // once that one has been scanned too.
    for (n, order) in [["AA0001L8", "AA0002L8"], ["AA0002L8", "AA0001L8"]].iter().enumerate() {
        let (one, _) = scanned(&rig, &format!("one{n}.db"), &order[..1]);
        let f = files_of(&one, &src, one.sessions().unwrap()[0].id);
        assert_eq!(f.values().filter(|f| f.0 == "truncated").count(), 1, "{order:?}: {f:?}");
        assert!(f.values().all(|f| f.0 == "truncated" || f.1 == 0 || f.2 == [1]), "{order:?}: {f:?}");
        let (both, _) = scanned(&rig, &format!("one{n}.db"), &order[1..]);
        assert!(files_of(&both, &src, both.sessions().unwrap()[0].id).values().all(|f| f.0 == "ok"), "{order:?}");
    }
}

/// A copy made from the source files lacks one that had changed: scanning that copy says
/// nothing against the first one, in either order.
#[test]
fn copy_with_a_file_missing_can_be_scanned() {
    let _shared = shared();
    let (rig, cat, [v1, v2]) = pair_rig(&[256 << 20, 256 << 20]);
    let src = rig.root.join("src");
    write(&src.join("keep.bin"), &noise(1, 3 << 20));
    write(&src.join("later.bin"), &noise(2, 3 << 20));
    for i in 0..20u64 {
        write(&src.join(format!("small/{i}")), &noise(10 + i, 3000));
    }
    let before = snapshot(&src);
    let mut d1 = rig.drive();
    let rep = backup::backup(&cat, &mut *d1, &v1, &opts(&src), &mut NoProgress).unwrap();
    write(&src.join("later.bin"), &noise(4, 3 << 20));
    write(&src.join("small/7"), &noise(400, 3000));
    let mut d2: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
    let fo = backup::from_source::FromSourceOptions { ring: ltoarc_engine::ringbuf::Config::new(4 << 20), keys: vec![], zstd_level: None };
    let lane = backup::LaneStart { drive: &mut *d2, volume: v2, pace: None };
    let c = backup::from_source::copy_from_source(&cat, rep.session_id, 2, lane, &fo, &mut backup::SingleVolume, &mut NoProgress).unwrap();
    assert_eq!(c.errors.len(), 2, "{:?}", c.errors);
    assert!(cat.whole_copy(rep.session_id, 1).unwrap() && !cat.whole_copy(rep.session_id, 2).unwrap());
    let known = files_of(&cat, &src, rep.session_id);
    assert_eq!(known.values().filter(|f| f.0 == "ok" && f.2 == [1]).count(), 2, "{known:?}");
    empty_e(&rig, 5);
    for (n, order) in [["AA0001L8", "AA0002L8"], ["AA0002L8", "AA0001L8"]].iter().enumerate() {
        let (cat2, reports) = scanned(&rig, &format!("scan{n}.db"), order);
        assert!(reports.iter().all(|r| r.errors.is_empty()), "{order:?}: {reports:?}");
        let id = cat2.sessions().unwrap()[0].id;
        assert_eq!(files_of(&cat2, &src, id), known, "{order:?}");
        let dir = rig.root.join(format!("restored-{n}"));
        let rr = restore_copy(&rig, &cat2, &src, &dir, None);
        assert!(rr.errors.is_empty(), "{:?}", rr.errors);
        assert_eq!(snapshot(&dir), before);
    }
}

/// Making a second copy is interrupted: its cartridge is recovered and used again, the
/// session is as complete as before, and the cut copy does not pass for a whole one.
#[test]
fn interrupted_copy_is_recovered() {
    use ltoarc_engine::recover::recover_volume;
    let _shared = shared();
    let (rig, cat, [v1, v2]) = pair_rig(&[256 << 20, 256 << 20, 256 << 20]);
    let src = rig.root.join("src");
    for i in 0..6u64 {
        write(&src.join(format!("f{i}.bin")), &noise(i, 2 << 20));
    }
    for i in 0..40u64 {
        write(&src.join(format!("small/{i}")), &noise(50 + i, 4000));
    }
    let before = snapshot(&src);
    let mut d1 = rig.drive();
    let rep = backup::backup(&cat, &mut *d1, &v1, &opts(&src), &mut NoProgress).unwrap();
    let known = files_of(&cat, &src, rep.session_id);
    let original = cat.session(&rep.session_uuid.to_string()).unwrap().unwrap();
    let mut source = SimSource { rig: &rig, drive: d1 };
    let mut d2: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
    let copy = |to: i64, from: i64, d: &mut dyn TapeDrive, v: &VolumeRow, source: &mut SimSource| {
        let lane = backup::LaneStart { drive: d, volume: v.clone(), pace: None };
        backup::copy::copy_session(&cat, rep.session_id, from, to, source, lane, &copy_options(), &mut backup::SingleVolume, &mut NoProgress)
    };
    rig.world.fail_writes_after("E", Some(100)).unwrap();
    assert!(copy(2, 1, &mut *d2, &v2, &mut source).is_err());
    rig.world.fail_writes_after("E", None).unwrap();
    assert_eq!(files_of(&cat, &src, rep.session_id), known, "a failed copy leaves the catalog as it was");

    // Another cartridge takes copy 2 before the cut one is recovered.
    let other = rig.root.join("other.db");
    cat.copy_to(&other).unwrap();
    let r = recover_volume(&cat, &mut *d2, &v2, &[]).unwrap();
    assert_eq!(r.state, "recovered");
    assert!(r.scan.errors.iter().all(|e| e.contains("stream ended inside")), "{:?}", r.scan.errors);
    assert_eq!(r.scan.notes.len(), 1, "{:?}", r.scan.notes);
    let now = cat.session(&rep.session_uuid.to_string()).unwrap().unwrap();
    assert_eq!((now.status, now.files, now.bytes, now.stats), (original.status, original.files, original.bytes, original.stats));
    let files = files_of(&cat, &src, rep.session_id);
    assert!(files.values().all(|f| f.0 == "ok" && f.2.contains(&1)), "{files:?}");
    assert!(files.values().any(|f| f.2 == [1, 2]) && files.values().any(|f| f.2 == [1]), "{files:?}");
    assert!(!cat.whole_copy(rep.session_id, 2).unwrap());
    // Copying again onto the same cartridge works.
    let v2 = cat.volume("AA0002L8").unwrap().unwrap();
    let c = copy(3, 1, &mut *d2, &v2, &mut source).unwrap();
    assert!(c.errors.is_empty() && c.copy == 3, "{:?}", c.errors);
    assert!(cat.whole_copy(rep.session_id, 3).unwrap());
    let v = verify::verify_volume(&cat, &mut *d2, &cat.volume("AA0002L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v.errors.is_empty() && v.missing == 0, "{:?}", v.errors);

    // Without the first cartridge, the second alone restores everything.
    cat.forget_volume(v1.id).unwrap();
    let dir = rig.root.join("restored");
    empty_e(&rig, 5);
    let rr = restore_copy(&rig, &cat, &src, &dir, None);
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&dir), before);

    // The other catalog: copy 2 was made again on a third cartridge, then the cut one turns up.
    let cat = Catalog::open(&other).unwrap();
    let mut third = SimSet { rig: &rig, cat: &cat, rest: ["AA0003L8".to_string()].into(), bay: ADDR_DRIVE + 1 };
    let v3 = backup::NextVolume::next(&mut third, 0, &mut *d2, &v1).unwrap().volume;
    let lane = backup::LaneStart { drive: &mut *d2, volume: v3, pace: None };
    let c = backup::copy::copy_session(&cat, rep.session_id, 1, 2, &mut source, lane, &copy_options(), &mut backup::SingleVolume, &mut NoProgress).unwrap();
    assert_eq!(c.copy, 2);
    load_tape_at(&rig, &mut *d2, "AA0002L8", ADDR_DRIVE + 1);
    let r = scan::scan_volume(&cat, &mut *d2, &cat.volume("AA0002L8").unwrap().unwrap(), false, &[]).unwrap();
    assert_eq!(r.added.len(), 2, "{:?}", r.errors);
    assert!(cat.whole_copy(rep.session_id, 2).unwrap(), "the copy on the third cartridge is untouched");
    let on = |copy: i64| cat.session_volumes(rep.session_id).unwrap().into_iter().filter(|sv| sv.copy == copy).map(|sv| cat.volume_by_id(sv.volume_id).unwrap().unwrap().barcode).collect::<Vec<_>>();
    assert_eq!((on(1), on(2), on(3).len() + on(4).len()), (vec!["AA0001L8".to_string()], vec!["AA0003L8".to_string()], 2));
    assert!(files_of(&cat, &src, rep.session_id).values().all(|f| f.0 == "ok"));
    // A cut copy is not passed on as if it were whole.
    let cut = if cat.whole_copy(rep.session_id, 3).unwrap() { 4 } else { 3 };
    load_tape_at(&rig, &mut *d2, "AA0003L8", ADDR_DRIVE + 1);
    let lane = backup::LaneStart { drive: &mut *d2, volume: cat.volume("AA0003L8").unwrap().unwrap(), pace: None };
    let err = backup::copy::copy_session(&cat, rep.session_id, cut, 5, &mut source, lane, &copy_options(), &mut backup::SingleVolume, &mut NoProgress).unwrap_err();
    assert!(format!("{err:#}").contains("was interrupted"), "{err:#}");
}

/// A session loses its first or its last cartridge: a copy of what is left can still be made,
/// but not while another copy has all of it. The new copy says what it holds, on its own too.
#[test]
fn copy_of_a_session_that_lost_a_cartridge() {
    let _shared = shared();
    for lost in [0, 1] {
        // Copy 1 on AA0001L8 and AA0002L8 (big.bin on both), copy 2 on AA0003L8.
        let (rig, cat, [v1, v2]) = pair_rig(&[14 << 20, 256 << 20, 256 << 20, 256 << 20]);
        let src = rig.root.join("src");
        write(&src.join("a.bin"), &noise(1, 4 << 20));
        write(&src.join("big.bin"), &noise(2, 14 << 20));
        write(&src.join("later.bin"), &noise(3, 5 << 20));
        empty_e(&rig, 5);
        let mut d1 = rig.drive();
        let mut set = SimSet { rig: &rig, cat: &cat, rest: ["AA0002L8".to_string()].into(), bay: ADDR_DRIVE };
        let mut o = opts(&src);
        o.large_workers = 1;
        let rep = backup::backup_spanning(&cat, &mut *d1, &v1, &o, &mut set, &mut NoProgress).unwrap();
        assert_eq!((rep.status.as_str(), rep.volumes.len()), ("complete", 2));
        let v2 = cat.volume_by_id(v2.id).unwrap().unwrap();
        let mut source = SimSource { rig: &rig, drive: d1 };
        let mut d2: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
        let copy = |bc: &str, from: i64, to: i64, source: &mut SimSource, d: &mut dyn TapeDrive| {
            let mut one = SimSet { rig: &rig, cat: &cat, rest: [bc.to_string()].into(), bay: ADDR_DRIVE + 1 };
            let v = backup::NextVolume::next(&mut one, 0, d, &v1).unwrap().volume;
            let lane = backup::LaneStart { drive: d, volume: v, pace: None };
            backup::copy::copy_session(&cat, rep.session_id, from, to, source, lane, &copy_options(), &mut backup::SingleVolume, &mut NoProgress)
        };
        let c = copy("AA0003L8", 1, 2, &mut source, &mut *d2).unwrap();
        assert!(c.errors.is_empty() && c.warnings.is_empty(), "{:?} {:?}", c.errors, c.warnings);
        let gone = [&v1, &v2][lost];
        cat.forget_volume(gone.id).unwrap();
        assert_eq!(cat.all_parts(rep.session_id, 1).unwrap(), lost == 1, "a missing last part does not show");
        assert!(!cat.lost_data(rep.session_id).unwrap());
        let e = format!("{:#}", copy("AA0004L8", 1, 3, &mut source, &mut *d2).unwrap_err());
        assert!(e.contains(["lacks a cartridge", "ends before the session does"][lost]), "{e}");
        // Nor has any other copy what was on it.
        cat.forget_volume(cat.volume("AA0003L8").unwrap().unwrap().id).unwrap();
        assert!(cat.lost_data(rep.session_id).unwrap());
        let known = files_of(&cat, &src, rep.session_id);
        let whole: Vec<&String> = known.iter().filter(|(_, f)| f.0 == "ok").map(|(p, _)| p).collect();
        assert!(!whole.is_empty() && whole.len() < 3, "{known:?}");
        let c = copy("AA0004L8", 1, 3, &mut source, &mut *d2).unwrap();
        assert!(c.errors.is_empty() && c.warnings.len() == 1 && c.warnings[0].contains("the new copy has what is left"), "{:?} {:?}", c.errors, c.warnings);
        let v4 = cat.volume("AA0004L8").unwrap().unwrap();
        let v = verify::verify_volume(&cat, &mut *d2, &v4, &[]).unwrap();
        assert!(v.errors.is_empty() && v.missing == 0, "{:?}", v.errors);
        // The other cartridge goes too, and with it the catalog: the new one alone tells the
        // same about each file.
        cat.forget_volume([&v2, &v1][lost].id).unwrap();
        let known = files_of(&cat, &src, rep.session_id);
        let (fresh, _) = rig.catalog("fresh.db", false);
        let lib = fresh.libraries().unwrap().remove(0);
        let (v4, _) = fresh.volume_seen("AA0004L8", Some("LTO-8"), "data", lib.id, ADDR_DRIVE as i64 + 1).unwrap();
        let r = scan::scan_volume(&fresh, &mut *d2, &v4, false, &[]).unwrap();
        let sid = fresh.sessions().unwrap()[0].id;
        let scanned = files_of(&fresh, &src, sid);
        for (p, f) in &known {
            assert_eq!(scanned.get(p).is_some_and(|s| s.0 == "ok"), f.0 == "ok", "{p}: {known:?} {scanned:?} {:?}", r.errors);
        }
    }
}

/// A backup writing two copies dies with both cartridges open: each is recovered, a file cut
/// on both keeps as much as the longer part, and both cartridges are usable again.
#[test]
fn interrupted_two_copy_backup_is_recovered() {
    use ltoarc_engine::recover::recover_volume;
    let _shared = shared();
    let (rig, cat, [v1, v2]) = pair_rig(&[256 << 20, 256 << 20]);
    let src = rig.root.join("src");
    for i in 0..8u64 {
        write(&src.join(format!("f{i}.bin")), &noise(i, 2 << 20));
    }
    let (mut d1, mut d2): (Box<dyn TapeDrive>, Box<dyn TapeDrive>) = (rig.drive(), Box::new(rig.world.drive("E").unwrap()));
    let mut o = opts(&src);
    o.copies = 2;
    let mut both = |cat: &Catalog, v1: &VolumeRow, v2: &VolumeRow| {
        let lanes = vec![
            vec![backup::LaneStart { drive: &mut *d1, volume: v1.clone(), pace: None }],
            vec![backup::LaneStart { drive: &mut *d2, volume: v2.clone(), pace: None }],
        ];
        backup::backup_copies(cat, lanes, &o, &mut backup::SingleVolume, &mut NoProgress)
    };
    rig.world.fail_writes_after("D", Some(150)).unwrap();
    rig.world.fail_writes_after("E", Some(60)).unwrap();
    assert!(both(&cat, &v1, &v2).is_err());
    rig.world.fail_writes_after("D", None).unwrap();
    rig.world.fail_writes_after("E", None).unwrap();
    assert!(cat.sessions().unwrap().is_empty());
    let (mut e1, mut e2) = (rig.drive(), rig.world.drive("E").unwrap());
    // Whichever is recovered first says the same in the end.
    let other = rig.root.join("other.db");
    cat.copy_to(&other).unwrap();
    let mut results = Vec::new();
    let other = Catalog::open(&other).unwrap();
    let (s1, s2) = (cat.volume("AA0001L8").unwrap().unwrap(), cat.volume("AA0002L8").unwrap().unwrap());
    let r = [recover_volume(&cat, &mut *e1, &s1, &[]).unwrap(), recover_volume(&cat, &mut e2, &s2, &[]).unwrap()];
    assert!(r.iter().all(|r| r.state == "recovered" || r.state == "nothing written"), "{r:?}");
    scan::scan_volume(&other, &mut e2, &s2, false, &[]).unwrap();
    scan::scan_volume(&other, &mut *e1, &s1, false, &[]).unwrap();
    for c in [&cat, &other] {
        let sessions = c.sessions().unwrap();
        assert_eq!((sessions.len(), sessions[0].status.as_str()), (1, "partial"));
        let f = files_of(c, &src, sessions[0].id);
        assert!(f.values().all(|f| if f.2.is_empty() { f.0 == "truncated" } else { f.0 == "ok" || f.0 == "truncated" }), "{f:?}");
        assert!(f.values().any(|f| f.0 == "ok"), "{f:?}");
        results.push(f);
    }
    assert_eq!(results[0], results[1]);
    let rep = both(&cat, &cat.volume("AA0001L8").unwrap().unwrap(), &cat.volume("AA0002L8").unwrap().unwrap()).unwrap();
    assert_eq!(rep.status, "complete");
    assert!(cat.whole_copy(rep.session_id, 1).unwrap() && cat.whole_copy(rep.session_id, 2).unwrap());
}

/// One read of the source, two copies: copy 1 on LTO-8 cartridges in one drive, copy 2 on
/// smaller LTO-5 cartridges in an LTO-6 drive, each spanning its own tape set. Either copy
/// alone restores everything and verifies.
#[test]
fn tee_writes_two_copies_from_one_read() {
    let _shared = shared();
    let tmp = tempfile::tempdir().unwrap();
    let mut tapes: Vec<TapeSpec> = (1..=2)
        .map(|i| TapeSpec { barcode: Some(format!("AA{i:04}L8")), cartridge: Generation::Lto8, kind: MediaKind::Data, capacity: Some(48 << 20), slot: None })
        .collect();
    tapes.extend((1..=3).map(|i| TapeSpec { barcode: Some(format!("BB{i:04}L5")), cartridge: Generation::Lto5, kind: MediaKind::Data, capacity: Some(28 << 20), slot: None }));
    let world = SimWorld::create(
        &tmp.path().join("world"),
        &WorldSpec {
            libraries: vec![LibrarySpec {
                name: "lib".into(),
                slots: 8,
                ie_slots: 0,
                drives: vec![DriveSpec::new(Generation::Lto8).serial("D"), DriveSpec::new(Generation::Lto6).serial("E")],
                tapes,
            }],
            standalone: vec![],
        },
    )
    .unwrap();
    world.changers().unwrap().remove(0).move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
    let rig = Rig { root: tmp.path().to_path_buf(), _tmp: tmp, world };
    let src = rig.root.join("src");
    write(&src.join("a.bin"), &noise(1, 22 << 20));
    write(&src.join("b.bin"), &noise(2, 15 << 20));
    for i in 0..60u64 {
        write(&src.join(format!("small/{i}")), &noise(10 + i, 6000));
    }
    let before = snapshot(&src);
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut d1 = rig.drive();
    let mut d2: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
    let mut sets = PerLane(vec![
        SimSet { rig: &rig, cat: &cat, rest: ["AA0002L8"].map(String::from).into(), bay: ADDR_DRIVE },
        SimSet { rig: &rig, cat: &cat, rest: ["BB0002L5", "BB0003L5"].map(String::from).into(), bay: ADDR_DRIVE + 1 },
    ]);
    // Copy 2 starts on BB0001L5 in drive E.
    let mut first2 = SimSet { rig: &rig, cat: &cat, rest: ["BB0001L5"].map(String::from).into(), bay: ADDR_DRIVE + 1 };
    let v2 = backup::NextVolume::next(&mut first2, 0, &mut *d2, &vol).unwrap().volume;
    let mut o = opts(&src);
    o.copies = 2;
    let rep = backup::backup_copies(
        &cat,
        vec![
            vec![backup::LaneStart { drive: &mut *d1, volume: vol.clone(), pace: None }],
            vec![backup::LaneStart { drive: &mut *d2, volume: v2, pace: None }],
        ],
        &o,
        &mut sets,
        &mut NoProgress,
    )
    .unwrap();
    assert_eq!(rep.status, "complete", "{:?}", rep.warnings);
    let by_copy = |c: u8| rep.volumes.iter().filter(|v| v.copy == c).map(|v| v.barcode.clone()).collect::<Vec<_>>();
    assert_eq!(by_copy(1), ["AA0001L8"], "copy 1 fits one LTO-8 cartridge");
    assert!(by_copy(2).len() >= 2, "copy 2 spans the small cartridges: {:?}", by_copy(2));
    let data = (22u64 << 20) + (15 << 20) + 60 * 6000;
    assert!(rep.writers.iter().all(|w| w.bytes > data), "both drives wrote everything");
    // Each copy alone: verify every cartridge, restore everything.
    for v in &rep.volumes {
        let mut d: Box<dyn TapeDrive> = if v.copy == 1 { rig.drive() } else { Box::new(rig.world.drive("E").unwrap()) };
        load_tape_at(&rig, &mut *d, &v.barcode, if v.copy == 1 { ADDR_DRIVE } else { ADDR_DRIVE + 1 });
        let r = verify::verify_volume(&cat, &mut *d, &cat.volume(&v.barcode).unwrap().unwrap(), &[]).unwrap();
        assert!(r.errors.is_empty() && r.missing == 0, "{}: {:?}", v.barcode, r.errors);
    }
    for copy in [1i64, 2] {
        let dest = rig.root.join(format!("restored-{copy}"));
        let ro = restore::Options { dest: dest.clone(), strip_prefix: Some(src.clone()), copy: Some(copy), ..Default::default() };
        let plan = restore::plan(&cat, std::slice::from_ref(&src), &ro).unwrap();
        let barcodes = plan.barcodes();
        assert!(barcodes.iter().all(|b| b.starts_with(if copy == 1 { "AA" } else { "BB" })), "{barcodes:?}");
        let mut r = Restorer::new(plan, ro).unwrap();
        let (mut d, bay): (Box<dyn TapeDrive>, u16) = if copy == 1 { (rig.drive(), ADDR_DRIVE) } else { (Box::new(rig.world.drive("E").unwrap()), ADDR_DRIVE + 1) };
        for b in barcodes {
            load_tape_at(&rig, &mut *d, &b, bay);
            r.volume(&b, &mut *d).unwrap();
        }
        let rr = r.finish().unwrap();
        assert!(rr.errors.is_empty(), "copy {copy}: {:?}", rr.errors);
        assert_eq!(snapshot(&dest), before, "copy {copy}");
    }
}

/// A second copy made later from the source disks: every chunk is checked against the
/// session's BLAKE3 as it is read; a file changed since is left out of the copy (and
/// reported), everything else restores from the new copy alone.
#[test]
fn deferred_copy_from_source() {
    let _shared = shared();
    let tmp = tempfile::tempdir().unwrap();
    let mut tapes = vec![TapeSpec { barcode: Some("AA0001L8".into()), cartridge: Generation::Lto8, kind: MediaKind::Data, capacity: Some(64 << 20), slot: None }];
    tapes.extend((1..=2).map(|i| TapeSpec { barcode: Some(format!("BB{i:04}L5")), cartridge: Generation::Lto5, kind: MediaKind::Data, capacity: Some(20 << 20), slot: None }));
    let world = SimWorld::create(
        &tmp.path().join("world"),
        &WorldSpec {
            libraries: vec![LibrarySpec { name: "lib".into(), slots: 8, ie_slots: 0, drives: vec![DriveSpec::new(Generation::Lto8).serial("D"), DriveSpec::new(Generation::Lto6).serial("E")], tapes }],
            standalone: vec![],
        },
    )
    .unwrap();
    world.changers().unwrap().remove(0).move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
    let rig = Rig { root: tmp.path().to_path_buf(), _tmp: tmp, world };
    let src = rig.root.join("src");
    write(&src.join("keep/big.bin"), &noise(1, 6 << 20));
    write(&src.join("keep/empty"), b"");
    for i in 0..30u64 {
        write(&src.join(format!("keep/small/{i}")), &noise(10 + i, 3000));
    }
    std::os::unix::fs::symlink("big.bin", src.join("keep/link")).unwrap();
    write(&src.join("later.bin"), &noise(2, 3 << 20));
    let before = snapshot(&src.join("keep"));
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let rep = backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete");
    // Changed after the session: same size, other bytes (noise seeds 2 and 3 are alike).
    write(&src.join("later.bin"), &noise(4, 3 << 20));

    let mut dest: Box<dyn TapeDrive> = Box::new(rig.world.drive("E").unwrap());
    let mut dset = SimSet { rig: &rig, cat: &cat, rest: ["BB0001L5", "BB0002L5"].map(String::from).into(), bay: ADDR_DRIVE + 1 };
    let first = backup::NextVolume::next(&mut dset, 0, &mut *dest, &vol).unwrap().volume;
    let fo = backup::from_source::FromSourceOptions { ring: ltoarc_engine::ringbuf::Config::new(4 << 20), keys: vec![], zstd_level: None };
    let c = backup::from_source::copy_from_source(&cat, rep.session_id, 2, backup::LaneStart { drive: &mut *dest, volume: first, pace: None }, &fo, &mut dset, &mut NoProgress).unwrap();
    assert_eq!(c.errors.len(), 1, "{:?}", c.errors);
    assert!(c.errors[0].contains("later.bin"), "{:?}", c.errors);
    assert_eq!(c.verified, 24 + 30, "chunks of big.bin and the packed small files");
    for v in &c.volumes {
        load_tape_at(&rig, &mut *dest, &v.barcode, ADDR_DRIVE + 1);
        let r = verify::verify_volume(&cat, &mut *dest, &cat.volume(&v.barcode).unwrap().unwrap(), &[]).unwrap();
        assert!(r.errors.is_empty() && r.missing == 0, "{}: {:?}", v.barcode, r.errors);
    }
    let restore_from = |what: &Path, copy: Option<i64>, dir: &str, d: &mut dyn TapeDrive, bay: u16| -> anyhow::Result<restore::Report> {
        let strip = if what.is_dir() { what } else { what.parent().unwrap() };
        let o = restore::Options { dest: rig.root.join(dir), strip_prefix: Some(strip.to_path_buf()), copy, ..Default::default() };
        let plan = restore::plan(&cat, &[what.to_path_buf()], &o)?;
        let barcodes = plan.barcodes();
        let mut r = Restorer::new(plan, o)?;
        for b in barcodes {
            load_tape_at(&rig, d, &b, bay);
            r.volume(&b, d)?;
        }
        r.finish()
    };
    let rr = restore_from(&src.join("keep"), Some(2), "from-copy2", &mut *dest, ADDR_DRIVE + 1).unwrap();
    assert!(rr.errors.is_empty(), "{:?}", rr.errors);
    assert_eq!(snapshot(&rig.root.join("from-copy2")), before);
    // The changed file has no copy 2; copy 1 still restores it as it was.
    let rr = restore_from(&src.join("later.bin"), Some(2), "later2", &mut *dest, ADDR_DRIVE + 1).unwrap();
    assert!(rr.errors.len() == 1 && rr.errors[0].contains("copy 2 does not hold its data"), "{:?}", rr.errors);
    assert!(!rig.root.join("later2/later.bin").exists());
    let mut d1 = rig.drive();
    restore_from(&src.join("later.bin"), Some(1), "later1", &mut *d1, ADDR_DRIVE).unwrap();
    assert_eq!(fs::read(rig.root.join("later1/later.bin")).unwrap(), noise(2, 3 << 20));
}

// ---------------------------------------------------------------------------------------
// Damaged cartridges

/// Two copies written at once: copy 1 on AA0001L8 in drive D, copy 2 on AA0002L8 in drive E.
fn two_copies(tree: impl FnOnce(&Path)) -> (Rig, Catalog, PathBuf, backup::Report) {
    let (rig, cat, [v1, v2]) = pair_rig(&[256 << 20, 256 << 20]);
    let src = rig.root.join("src");
    tree(&src);
    let (mut d1, mut d2) = (rig.drive(), rig.world.drive("E").unwrap());
    let mut o = opts(&src);
    o.copies = 2;
    let mut none = SimSet { rig: &rig, cat: &cat, rest: Default::default(), bay: ADDR_DRIVE };
    let lane = |drive, volume| vec![backup::LaneStart { drive, volume, pace: None }];
    let rep = backup::backup_copies(&cat, vec![lane(&mut *d1, v1), lane(&mut d2, v2)], &o, &mut none, &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete", "{:?}", rep.warnings);
    (rig, cat, src, rep)
}

/// Restore `what` with the cartridges `there`, each in the drive of that serial, and other
/// copies where those fail, as `ltoarc restore` does.
fn restore_from_drives(rig: &Rig, cat: &Catalog, what: &Path, o: restore::Options, there: &[(&str, &str)]) -> restore::Report {
    let plan = restore::plan(cat, &[what.to_path_buf()], &o).unwrap();
    let mut todo = plan.barcodes();
    let mut r = Restorer::new(plan, o).unwrap();
    while !todo.is_empty() {
        for b in &todo {
            match there.iter().find(|(barcode, _)| barcode == b) {
                Some((_, d)) => r.volume(b, &mut rig.world.drive(d).unwrap()).unwrap(),
                None => r.skip_volume(b, "it is in no library"),
            }
        }
        todo = r.other_copies(cat).unwrap();
    }
    r.finish().unwrap()
}

/// Where each chunk of `file` starts on the cartridge of `copy`: (block, file offset, length).
fn chunk_blocks(cat: &Catalog, file: &Path, copy: i64) -> Vec<(u64, u64, u64)> {
    let id = cat.lookup_path(file.as_os_str().as_encoded_bytes()).unwrap().unwrap();
    let o = cat.latest(id, View::default()).unwrap().unwrap();
    let all = cat.chunk_placements(o.id).unwrap();
    all.iter().filter(|c| c.placement.copy == copy).map(|c| (c.placement.block as u64, c.chunk.offset as u64, c.chunk.raw_len as u64)).collect()
}

/// The parts of two trees that differ: relative paths. (Directories: only by their mode, as
/// their size goes with what is in them.)
fn differences(a: &BTreeMap<PathBuf, String>, b: &BTreeMap<PathBuf, String>) -> Vec<String> {
    let of = |t: &BTreeMap<PathBuf, String>, p: &PathBuf| {
        t.get(p).map(|d| if d.starts_with("dir ") { d.split(' ').take(2).collect::<Vec<_>>().join(" ") } else { d.clone() })
    };
    let mut all: Vec<&PathBuf> = a.keys().chain(b.keys()).filter(|p| of(a, p) != of(b, p)).collect();
    all.sort();
    all.dedup();
    all.into_iter().map(|p| p.display().to_string()).collect()
}

fn damaged_tree(src: &Path) {
    write(&src.join("a.bin"), &noise(1, 3 << 20));
    write(&src.join("b.bin"), &noise(2, 2 << 20));
    write(&src.join("c/deep.bin"), &noise(3, 1 << 20));
    for i in 0..60u64 {
        write(&src.join(format!("small/{i:02}")), &noise(10 + i, 9000));
    }
    fs::hard_link(src.join("a.bin"), src.join("a.link")).unwrap();
    fs::hard_link(src.join("b.bin"), src.join("b.link")).unwrap();
    std::os::unix::fs::symlink("b.bin", src.join("link")).unwrap();
    let _ = meta::set_xattr(&src.join("b.bin"), b"user.tag", b"kept");
    for f in ["b.bin", "c/deep.bin", "c"] {
        fs::set_permissions(src.join(f), fs::Permissions::from_mode(0o750)).unwrap();
        meta::set_times(&src.join(f), 1_000_000_000_000_000_000, 1_500_000_000_000_000_000).unwrap();
    }
}

/// Blocks that cannot be read cost the files they hit, and only those: everything else is
/// restored with its metadata and links, a file that lacks data is an error and never looks
/// like a good one, and what is at its destination stays.
#[test]
fn bad_blocks_cost_only_the_files_they_hit() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    damaged_tree(&src);
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let rep = backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap();
    assert_eq!(rep.status, "complete");
    let good = snapshot(&src);
    // Inside a chunk of a.bin: its 5th; and one of its 9th, where the chunk begins.
    let a = chunk_blocks(&cat, &src.join("a.bin"), 1);
    let bad = [a[4].0 + 2, a[8].0];
    rig.world.set_bad_blocks("AA0001L8", bad).unwrap();
    // What ends or starts in a block next to them is lost with it: the chunk before the 9th
    // ends in the block it begins in.
    let lost: Vec<usize> = vec![4, 7, 8];

    let dest = rig.root.join("restored");
    let r = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    let back = snapshot(&dest);
    assert_eq!(differences(&good, &back), ["a.bin", "a.bin.incomplete", "a.link"]);
    assert!(!dest.join("a.bin").exists() && !dest.join("a.link").exists());
    assert_eq!(r.errors.len(), 2, "{:?}", r.errors);
    let bytes: u64 = lost.iter().map(|&i| a[i].2).sum();
    let e = &r.errors[0];
    assert!(e.contains(&format!("{bytes} of its {} bytes", 3 << 20)) && e.contains("a.bin.incomplete"), "{e}");
    assert!(bad.iter().all(|b| e.contains(&format!("block {b} cannot be read"))) && e.contains("unrecovered read error"), "{e}");
    assert!(r.errors[1].contains("a.link: it is a hard link to"), "{:?}", r.errors);
    assert_eq!(r.read.bad.len(), 2, "{:?}", r.read.bad);
    assert_eq!(fs::metadata(dest.join("b.bin")).unwrap().ino(), fs::metadata(dest.join("b.link")).unwrap().ino());
    assert_eq!(fs::metadata(dest.join("c")).unwrap().mtime(), 1_500_000_000, "folders get their times");
    // All that could be read is in the partial file, at its place.
    let (part, whole) = (fs::read(dest.join("a.bin.incomplete")).unwrap(), noise(1, 3 << 20));
    assert_eq!(part.len(), whole.len());
    for (i, (_, offset, len)) in a.iter().enumerate() {
        let r = *offset as usize..(offset + len) as usize;
        let want = if lost.contains(&i) { vec![0u8; r.len()] } else { whole[r.clone()].to_vec() };
        assert!(part[r] == want[..], "chunk {i}");
    }

    // Over an earlier restore: the older a.bin stays, the rest is replaced.
    fs::write(dest.join("a.bin"), b"an older version").unwrap();
    fs::write(dest.join("b.bin"), b"to be replaced").unwrap();
    let o = restore::Options { dest: dest.clone(), strip_prefix: Some(src.clone()), overwrite: true, ..Default::default() };
    let r = restore_from_drives(&rig, &cat, &src, o, &[("AA0001L8", "D")]);
    assert_eq!(r.errors.len(), 2, "{:?}", r.errors);
    assert_eq!(fs::read(dest.join("a.bin")).unwrap(), b"an older version");
    assert_eq!(fs::read(dest.join("b.bin")).unwrap(), noise(2, 2 << 20));
    assert_eq!(fs::read_dir(&dest).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("incomplete")).count(), 1, "the partial file is replaced");

    // Verify names each block and what it hits, and checks the rest.
    let v = verify::verify_volume(&cat, &mut *drive, &vol, &[]).unwrap();
    assert_eq!((v.errors.len(), v.missing, v.catalogs), (2, 3, 1), "{:?}", v.errors);
    for (e, b) in v.errors.iter().zip(bad) {
        assert!(e.contains(&format!("block {b} cannot be read")) && e.contains("hits") && e.contains("a.bin") && !e.contains("b.bin"), "{e}");
    }
    assert_eq!(v.files as usize, good.len(), "every entry is checked");
    // Also when the first block of the session is one of them, and the volume catalog's.
    let sv = cat.volume_sessions(vol.id).unwrap().remove(0);
    let catalog = sv.catalog_object.unwrap() as u64;
    rig.world.set_bad_blocks("AA0001L8", [sv.start_object as u64, catalog]).unwrap();
    let v = verify::verify_volume(&cat, &mut *drive, &vol, &[]).unwrap();
    assert!(v.errors.iter().any(|e| e.contains(&format!("block {} cannot be read", sv.start_object))), "{:?}", v.errors);
    assert!(v.errors.iter().any(|e| e.contains(&format!("catalog at block {catalog} could not be read"))), "{:?}", v.errors);
    assert!(v.chunks > 20 && v.missing <= 1, "{} chunks, {} missing: {:?}", v.chunks, v.missing, v.errors);
}

/// A block that comes off the tape with other bytes than were written costs what is in it,
/// like one that cannot be read.
#[test]
fn damaged_block_is_treated_as_unreadable() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    damaged_tree(&src);
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    backup::backup(&cat, &mut *drive, &vol, &opts(&src), &mut NoProgress).unwrap();
    rig.world.flush().unwrap();
    // Turn some bytes in the middle of b.bin's third chunk on the simulated tape.
    let data = walkdir(&rig.root.join("world")).into_iter().find(|p| p.ends_with("p0.dat")).unwrap();
    let mut tape = fs::read(&data).unwrap();
    let needle = noise(2, 2 << 20)[(640 << 10)..(640 << 10) + 64].to_vec();
    let at = tape.windows(needle.len()).position(|w| w == needle).unwrap();
    tape[at..at + 8].fill(0xff);
    fs::write(&data, tape).unwrap();

    let dest = rig.root.join("restored");
    let r = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert_eq!(differences(&snapshot(&src), &snapshot(&dest)), ["b.bin", "b.bin.incomplete", "b.link"]);
    assert!(r.errors[0].contains("is damaged: block payload checksum mismatch"), "{:?}", r.errors);
    let v = verify::verify_volume(&cat, &mut *drive, &vol, &[]).unwrap();
    assert_eq!((v.errors.len(), v.missing), (1, 1), "{:?}", v.errors);
    assert!(v.errors[0].contains("is damaged") && v.errors[0].contains("b.bin"), "{:?}", v.errors);
}

/// Blocks that cannot be read, or hold other bytes than were written, cost a scan what is in
/// them, not the session, and never the sessions after it.
#[test]
fn scan_gets_past_unreadable_blocks() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let (one, two) = (rig.root.join("one"), rig.root.join("two"));
    damaged_tree(&one);
    write(&two.join("later.bin"), &noise(9, 1 << 20));
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    for (src, job) in [(&one, "one"), (&two, "two")] {
        session(&cat, &mut *drive, src, job, Level::Full, |_| {});
    }
    let svs = cat.volume_sessions(vol.id).unwrap();
    let (first, catalog, second) = (svs[0].start_object as u64, svs[0].catalog_object.unwrap() as u64, svs[1].start_object as u64);
    let a = chunk_blocks(&cat, &one.join("a.bin"), 1);
    let good = snapshot(&one);
    let n = std::cell::Cell::new(0);
    // A scan into a new catalog, and what a restore of the first session from it lacks.
    let scan = |drive: &mut dyn TapeDrive, bad: &[u64]| {
        n.set(n.get() + 1);
        rig.world.set_bad_blocks("AA0001L8", bad.iter().copied()).unwrap();
        let (cat2, vol2) = rig.catalog(&format!("scan{}.db", n.get()), false);
        let r = scan::scan_volume(&cat2, drive, &vol2, false, &[]).unwrap();
        rig.world.set_bad_blocks("AA0001L8", []).unwrap();
        let has = |p: &Path| cat2.lookup_path(p.as_os_str().as_encoded_bytes()).unwrap().is_some();
        assert!(has(&two.join("later.bin")), "the second session is there: {:?}", r.errors);
        let dest = rig.root.join(format!("restored{}", n.get()));
        restore_all(&cat2, drive, &two, &dest, View::default());
        assert_eq!(snapshot(&dest), snapshot(&two));
        let lacks = has(&one).then(|| {
            let dest = rig.root.join(format!("back{}", n.get()));
            let r = restore_all(&cat2, drive, &one, &dest, View::default());
            let lacks = differences(&good, &snapshot(&dest));
            assert_eq!(r.errors.is_empty(), lacks.is_empty(), "what is missing is named: {:?}", r.errors);
            lacks
        });
        let ends: Vec<i64> = cat2.volume_sessions(vol2.id).unwrap().iter().map(|s| s.end_object.unwrap()).collect();
        (r, lacks, ends)
    };
    let whole: Vec<i64> = svs.iter().map(|s| s.end_object.unwrap()).collect();

    let (r, lacks, ends) = scan(&mut *drive, &[]);
    assert!(r.errors.is_empty() && r.notes.is_empty(), "{:?} {:?}", r.errors, r.notes);
    assert_eq!((lacks.unwrap(), ends, r.catalogs), (vec![], whole.clone(), 2));
    // One, and two in a row.
    let bad = [a[2].0 + 1, a[7].0 + 1, a[7].0 + 2];
    let (r, lacks, ends) = scan(&mut *drive, &bad);
    assert_eq!((r.errors.len(), r.added.len(), r.catalogs), (3, 2, 2), "{:?}", r.errors);
    for (e, b) in r.errors.iter().zip(bad) {
        assert!(e.contains(&format!("block {b} cannot be read")), "{e}");
    }
    assert_eq!(lacks.unwrap(), ["a.bin", "a.link"]);
    assert_eq!(ends, whole);
    // The first block says which session it is; the others are not taken for another's.
    let (r, lacks, _) = scan(&mut *drive, &[first]);
    assert_eq!((r.errors.len(), r.added.len(), lacks), (1, 1, None), "{:?}", r.errors);
    assert!(r.errors[0].contains(&format!("block {first} cannot be read")) && r.errors[0].contains("that session is not added"), "{:?}", r.errors);
    // The volume catalog's: nothing is lost.
    let (r, lacks, _) = scan(&mut *drive, &[catalog]);
    assert_eq!((r.errors.len(), r.added.len(), r.catalogs, lacks), (1, 2, 1, Some(vec![])), "{:?}", r.errors);
    // A long stretch: the session's rest is left, and what came before it is kept.
    let b = chunk_blocks(&cat, &one.join("b.bin"), 1)[3].0;
    let (r, lacks, _) = scan(&mut *drive, &(b..b + 25).collect::<Vec<_>>());
    assert!(r.errors.iter().any(|e| e.contains("16 blocks in a row")) && r.added.len() == 2, "{:?}", r.errors);
    assert!(!lacks.as_ref().unwrap().contains(&"a.bin".to_string()) && lacks.unwrap().contains(&"b.bin".to_string()));
    // The filemark after the session: the catalog that follows is not part of it.
    let (r, lacks, _) = scan(&mut *drive, &[catalog - 1]);
    assert_eq!((r.errors.len(), r.added.len(), lacks), (1, 2, Some(vec![])), "{:?}", r.errors);

    // The last volume catalog cut short by a crash: the tape ends without a filemark.
    let last = svs[1].catalog_object.unwrap() as u64;
    let mut buf = vec![0u8; 8 << 20];
    drive.locate(Position { partition: 0, object: last }).unwrap();
    let ReadStatus::Data(len) = drive.read_block(&mut buf).unwrap() else { panic!("no catalog") };
    drive.locate(Position { partition: 0, object: last }).unwrap();
    drive.write_block(&buf[..len]).unwrap();
    let (r, lacks, _) = scan(&mut *drive, &[]);
    assert_eq!((r.errors.len(), r.added.len(), lacks), (0, 2, Some(vec![])), "{:?}", r.errors);

    // Other bytes in the first block of each session, and in one within the first.
    rig.world.flush().unwrap();
    let data = walkdir(&rig.root.join("world")).into_iter().find(|p| p.ends_with("p0.dat")).unwrap();
    let mut tape = fs::read(&data).unwrap();
    let needle = noise(2, 2 << 20)[(640 << 10)..(640 << 10) + 64].to_vec();
    let at = tape.windows(needle.len()).position(|w| w == needle).unwrap();
    tape[at..at + 8].fill(0xff);
    fs::write(&data, &tape).unwrap();
    let (r, lacks, ends) = scan(&mut *drive, &[]);
    assert_eq!((r.errors.len(), r.added.len(), ends), (1, 2, whole), "{:?}", r.errors);
    assert!(r.errors[0].contains("is damaged"), "{:?}", r.errors);
    assert_eq!(lacks.unwrap(), ["b.bin", "b.link"]);
    let begin = cat.sessions().unwrap().into_iter().find(|s| s.job.as_deref() == Some("one")).unwrap().uuid;
    let id = uuid::Uuid::parse_str(&begin).unwrap();
    // (The session's first block is the first with its id in the header, at 32.)
    let at = tape.windows(8).position(|w| w == &id.as_bytes()[..8]).unwrap() - 32;
    tape[at + 64 + 30] ^= 0xff;
    fs::write(&data, &tape).unwrap();
    let (r, lacks, _) = scan(&mut *drive, &[]);
    assert_eq!((r.errors.len(), r.added.len(), r.foreign_files, lacks), (1, 1, 0, None), "{:?}", r.errors);
    assert!(r.errors[0].contains(&format!("block {first} is damaged")) && r.errors[0].contains("that session is not added"), "{:?} {second}", r.errors);
}

/// What one copy does not give comes from the other: single blocks, a cartridge that is not
/// there, one that cannot be read at all. A copy asked for by number is the only one used.
#[test]
fn unreadable_data_comes_from_another_copy() {
    let _shared = shared();
    let (rig, cat, src, _) = two_copies(damaged_tree);
    let good = snapshot(&src);
    let both = [("AA0001L8", "D"), ("AA0002L8", "E")];
    let options = |dir: &str, copy| restore::Options { dest: rig.root.join(dir), strip_prefix: Some(src.clone()), copy, ..Default::default() };
    let a = chunk_blocks(&cat, &src.join("a.bin"), 1);
    let small = chunk_blocks(&cat, &src.join("small/30"), 1)[0].0;
    rig.world.set_bad_blocks("AA0001L8", [a[3].0 + 1, small]).unwrap();

    let r = restore_from_drives(&rig, &cat, &src, options("r1", None), &both);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(differences(&good, &snapshot(&rig.root.join("r1"))), [""; 0]);
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].starts_with("AA0001L8: ") && r.warnings[0].contains("restored from AA0002L8"), "{:?}", r.warnings);
    assert!(r.verified_hashes > 0);
    // Copy 1 asked for: no other is used.
    let r = restore_from_drives(&rig, &cat, &src, options("r2", Some(1)), &both);
    assert!(r.errors.iter().any(|e| e.contains("a.bin.incomplete")), "{:?}", r.errors);
    assert!(rig.root.join("r2/b.bin").exists() && !rig.root.join("r2/a.bin").exists());
    // Copy 1 is not there at all.
    let r = restore_from_drives(&rig, &cat, &src, options("r3", None), &both[1..]);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(differences(&good, &snapshot(&rig.root.join("r3"))), [""; 0]);
    assert!(r.warnings[0].contains("it is in no library"), "{:?}", r.warnings);

    // The other copy has faults as well, elsewhere: between them they have it all. Where both
    // fail, the file is lost and the rest is not.
    let a2 = chunk_blocks(&cat, &src.join("a.bin"), 2);
    rig.world.set_bad_blocks("AA0002L8", [a2[9].0 + 1]).unwrap();
    let r = restore_from_drives(&rig, &cat, &src, options("r4", None), &both);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(differences(&good, &snapshot(&rig.root.join("r4"))), [""; 0]);
    rig.world.set_bad_blocks("AA0002L8", [a2[3].0 + 1]).unwrap();
    let r = restore_from_drives(&rig, &cat, &src, options("r5", None), &both);
    assert_eq!(differences(&good, &snapshot(&rig.root.join("r5"))), ["a.bin", "a.bin.incomplete", "a.link"]);
    assert!(r.errors[0].contains("copy 1 on AA0001L8: ") && r.errors[0].contains("copy 2 on AA0002L8: "), "{:?}", r.errors);
    // The label of copy 1 is unreadable: nothing of that cartridge can be had.
    rig.world.set_bad_blocks("AA0001L8", [0]).unwrap();
    rig.world.set_bad_blocks("AA0002L8", []).unwrap();
    let o = options("r6", None);
    let plan = restore::plan(&cat, std::slice::from_ref(&src), &o).unwrap();
    let mut rr = Restorer::new(plan, o).unwrap();
    assert!(rr.volume("AA0001L8", &mut *rig.drive()).is_err());
    assert_eq!(rr.other_copies(&cat).unwrap(), ["AA0002L8"]);
    rr.volume("AA0002L8", &mut rig.world.drive("E").unwrap()).unwrap();
    assert!(rr.other_copies(&cat).unwrap().is_empty());
    let r = rr.finish().unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(differences(&good, &snapshot(&rig.root.join("r6"))), [""; 0]);
}

/// A copy from tape to tape does not go on past an unreadable block: a copy with records left
/// out would look whole.
#[test]
fn copy_stops_at_an_unreadable_block() {
    let _shared = shared();
    let (rig, cat, [v1, v2]) = pair_rig(&[256 << 20, 256 << 20]);
    let src = rig.root.join("src");
    damaged_tree(&src);
    let mut drive = rig.drive();
    let rep = backup::backup(&cat, &mut *drive, &v1, &opts(&src), &mut NoProgress).unwrap();
    let bad = chunk_blocks(&cat, &src.join("b.bin"), 1)[2].0;
    rig.world.set_bad_blocks("AA0001L8", [bad]).unwrap();
    let mut dest = rig.world.drive("E").unwrap();
    let mut source = SimSource { rig: &rig, drive };
    let mut none = SimSet { rig: &rig, cat: &cat, rest: Default::default(), bay: ADDR_DRIVE + 1 };
    let copts = backup::copy::CopyOptions { ring: ltoarc_engine::ringbuf::Config::new(4 << 20), read_buffer: 8 << 20, keys: vec![], source_pace: None, match_rate: None };
    let to = backup::LaneStart { drive: &mut dest, volume: v2, pace: None };
    let e = backup::copy::copy_session(&cat, rep.session_id, 1, 2, &mut source, to, &copts, &mut none, &mut NoProgress).map(|_| ()).unwrap_err();
    assert!(format!("{e:#}").contains("AA0001L8 near block") && format!("{e:#}").contains(&format!("block {bad} cannot be read")), "{e:#}");
    assert!(cat.session_volumes(rep.session_id).unwrap().iter().all(|sv| sv.copy == 1), "no copy 2 is recorded");
}

/// A file of which the catalog does not know all the data (here: the cartridge with its end
/// was forgotten) is an error of its own when the restore is planned, not a file with a hole.
/// Such files are lost until that cartridge is scanned again.
#[test]
fn plan_notices_missing_chunks() {
    let _shared = shared();
    let rig = set_rig(40 << 20, 2);
    let src = rig.root.join("src");
    write(&src.join("first.bin"), &noise(1, 30 << 20));
    write(&src.join("second.bin"), &noise(2, 25 << 20));
    write(&src.join("small.txt"), b"on the second cartridge");
    // Sparse files, one of them a single hole: less data than their size, and all there.
    fs::File::create(src.join("hole.img")).unwrap().set_len(5 << 20).unwrap();
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let mut set = SimSet { rig: &rig, cat: &cat, rest: ["AA0002L8".to_string()].into(), bay: ADDR_DRIVE };
    let rep = backup::backup_spanning(&cat, &mut *drive, &vol, &opts(&src), &mut set, &mut NoProgress).unwrap();
    assert_eq!(rep.volumes.len(), 2);
    cat.forget_volume(cat.volume("AA0002L8").unwrap().unwrap().id).unwrap();
    let lost: Vec<String> = files_of(&cat, &src, rep.session_id).into_iter().filter(|(_, f)| f.0 == "lost").map(|(p, _)| p).collect();
    assert_eq!(lost.len(), 2, "{lost:?}");
    let ids: Vec<i64> = lost.iter().map(|p| cat.lookup_path(p.as_bytes()).unwrap().unwrap()).collect();
    assert!(ids.iter().all(|id| cat.latest(*id, View::default()).unwrap().is_none()), "views pass over them");
    let set = |status: &str| {
        for id in &ids {
            let o = cat.latest(*id, View { as_of: None, session: Some(rep.session_id) }).unwrap().unwrap();
            cat.set_object_status(o.id, status, o.size).unwrap();
        }
    };
    // As catalogs written before files were marked so have it.
    set("ok");
    let held: u64 = chunk_blocks(&cat, &src.join("second.bin"), 1).iter().map(|c| c.2).sum();
    let (cut, gone) = if held > 0 && held < 25 << 20 { ("second.bin", "small.txt") } else { ("first.bin", "small.txt") };

    let o = restore::Options { dest: rig.root.join("restored"), strip_prefix: Some(src.clone()), ..Default::default() };
    let plan = restore::plan(&cat, std::slice::from_ref(&src), &o).unwrap();
    let problems = plan.problems();
    assert!(problems.iter().any(|p| p.contains(cut) && p.contains("only")), "{problems:?}");
    assert!(problems.iter().any(|p| p.contains(gone) && p.contains("do not hold its data")), "{problems:?}");
    load_tape(&rig, &mut *drive, "AA0001L8");
    let r = restore_from_drives(&rig, &cat, &src, o, &[("AA0001L8", "D")]);
    assert_eq!(r.errors.len(), 2, "{:?}", r.errors);
    let dest = rig.root.join("restored");
    assert!(!dest.join(cut).exists() && dest.join(format!("{cut}.incomplete")).exists());
    assert!(!dest.join(gone).exists() && !dest.join(format!("{gone}.incomplete")).exists());
    assert_eq!(fs::read(dest.join("first.bin")).unwrap(), noise(1, 30 << 20));
    assert_eq!(fs::metadata(dest.join("hole.img")).unwrap().len(), 5 << 20);

    set("lost");
    load_tape(&rig, &mut *drive, "AA0002L8");
    let r = scan::scan_volume(&cat, &mut *drive, &cat.volume("AA0002L8").unwrap().unwrap(), false, &[]).unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert!(files_of(&cat, &src, rep.session_id).values().all(|f| f.0 == "ok"), "all back");
}

/// Files stored by reference share a chunk: restoring both reads it once and writes it twice.
#[test]
fn files_sharing_a_chunk_restore_together() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("one.bin"), &noise(1, 700_000));
    let (cat, _) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    session(&cat, &mut *drive, &src, "j", Level::Full, |_| {});
    next_second();
    fs::copy(src.join("one.bin"), src.join("two.bin")).unwrap();
    let inc = session(&cat, &mut *drive, &src, "j", Level::Incremental, |o| o.dedup = Dedup::All);
    assert!(inc.stored < 64 << 10, "stored by reference: {}", inc.stored);
    let dest = rig.root.join("restored");
    let r = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(snapshot(&dest), snapshot(&src));
}

// ---------------------------------------------------------------------------------------
// Phase 7: snapshot sources under their live names, stream sources

/// Each run backs up a differently named snapshot directory under the same live name: the
/// archive shows one tree, and an incremental run sees unchanged files as unchanged.
#[test]
fn snapshot_dirs_archived_under_the_live_name() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let snap1 = rig.root.join("snaps/s1");
    write(&snap1.join("keep.bin"), &noise(1, 1 << 20));
    write(&snap1.join("docs/a.txt"), b"one");
    let (cat, _) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let live = PathBuf::from("/data");
    let real1 = fs::canonicalize(&snap1).unwrap();
    session(&cat, &mut *drive, &snap1, "j", Level::Full, |o| o.map = vec![(real1.clone(), live.clone())]);
    next_second();
    // The next snapshot: same files (same inodes, as with ZFS), one changed.
    let snap2 = rig.root.join("snaps/s2");
    fs::rename(&snap1, &snap2).unwrap();
    write(&snap2.join("docs/a.txt"), b"two!");
    let real2 = fs::canonicalize(&snap2).unwrap();
    let inc = session(&cat, &mut *drive, &snap2, "j", Level::Incremental, |o| o.map = vec![(real2.clone(), live.clone())]);
    assert_eq!(inc.files, 1, "only docs/a.txt changed");
    assert!(inc.unchanged >= 2, "keep.bin and the root are unchanged: {}", inc.unchanged);
    assert_eq!(inc.whiteouts, 0);
    // One tree in the archive, under the live name.
    assert!(cat.lookup_path(b"/data/keep.bin").unwrap().is_some());
    assert!(cat.lookup_path(real2.join("keep.bin").as_os_str().as_encoded_bytes()).unwrap().is_none());
    let dest = rig.root.join("restored");
    let r = restore_all(&cat, &mut *drive, &live, &dest, View::default());
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(snapshot(&dest), snapshot(&snap2));
}

/// A command's output archived as a file: restored byte for byte, also from a catalog
/// rebuilt from tape; a failing command leaves the file unreadable and says so.
#[test]
fn stream_source_archives_a_command() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("plain.txt"), b"alongside");
    let dump = rig.root.join("dump.bin");
    fs::write(&dump, noise(5, 3 << 20)).unwrap();
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let mut o = opts(&src);
    o.streams = vec![
        backup::StreamSource { path: "/.ltoarc/streams/db/dump".into(), command: format!("PASSWORD=secret cat {}", dump.display()) },
        backup::StreamSource { path: "/.ltoarc/streams/db/broken".into(), command: "echo partial; echo oops >&2; exit 3".into() },
    ];
    let rep = backup::backup(&cat, &mut *drive, &vol, &o, &mut NoProgress).unwrap();
    assert!(rep.warnings.iter().any(|w| w.contains("broken") && w.contains("oops")), "{:?}", rep.warnings);
    assert_eq!(rep.unread, [PathBuf::from("/.ltoarc/streams/db/broken")]);
    let id = cat.lookup_path(b"/.ltoarc/streams/db/dump").unwrap().unwrap();
    let obj = cat.latest(id, View::default()).unwrap().unwrap();
    assert_eq!((obj.size, obj.status.as_str()), (3 << 20, "ok"));
    let kept = String::from_utf8_lossy(obj.xattrs.as_deref().unwrap_or_default()).into_owned();
    assert!(kept.contains("user.ltoarc.stream") && kept.contains("cat") && !kept.contains("secret"), "{kept}");
    // It shows in the view of its session only: there is no version that has its data.
    let id = cat.lookup_path(b"/.ltoarc/streams/db/broken").unwrap().unwrap();
    assert!(cat.latest(id, View::default()).unwrap().is_none());
    let broken = cat.latest(id, View { as_of: None, session: Some(rep.session_id) }).unwrap().unwrap();
    assert_eq!(broken.status, "unreadable");
    let dest = rig.root.join("restored");
    let ro = restore::Options { dest: dest.clone(), strip_prefix: Some("/.ltoarc/streams/db".into()), ..Default::default() };
    let plan = restore::plan(&cat, &[PathBuf::from("/.ltoarc/streams/db/dump")], &ro).unwrap();
    let mut rr = Restorer::new(plan, ro).unwrap();
    rr.volume("AA0001L8", &mut *drive).unwrap();
    let r = rr.finish().unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let back = fs::read(dest.join("dump")).unwrap_or_default();
    assert!(back == noise(5, 3 << 20), "restored stream differs ({} bytes)", back.len());
    let v = verify::verify_volume(&cat, &mut *drive, &cat.volume("AA0001L8").unwrap().unwrap(), &[]).unwrap();
    assert!(v.errors.is_empty(), "{:?}", v.errors);
    let (cat2, vol2) = rig.catalog("rebuilt.db", false);
    scan::scan_volume(&cat2, &mut *drive, &vol2, false, &[]).unwrap();
    let o2 = cat2.latest(cat2.lookup_path(b"/.ltoarc/streams/db/dump").unwrap().unwrap(), View::default()).unwrap().unwrap();
    assert_eq!(o2.size, 3 << 20);
}

/// A file that cannot be read in one run keeps its last good version: views show that one, a
/// restore says so, and the next run reads the file again. The version without data, asked
/// for by its session, is an error that leaves the destination alone.
#[test]
fn unreadable_file_keeps_its_last_good_version() {
    let _shared = shared();
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipping: root reads files of any mode");
        return;
    }
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("docs/plan.txt"), b"version 1");
    write(&src.join("other.txt"), b"other 1");
    let (cat, _) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let full = session(&cat, &mut *drive, &src, "j", Level::Full, |_| {});
    next_second();
    let lock = |name: &str, mode| fs::set_permissions(src.join(name), fs::Permissions::from_mode(mode)).unwrap();
    write(&src.join("docs/plan.txt"), b"version 2, longer");
    write(&src.join("docs/new.txt"), b"never read");
    write(&src.join("other.txt"), b"other 2");
    lock("docs/plan.txt", 0o000);
    lock("docs/new.txt", 0o000);
    let inc = session(&cat, &mut *drive, &src, "j", Level::Incremental, |_| {});
    assert!(inc.warnings.iter().any(|w| w.contains("plan.txt")), "{:?}", inc.warnings);

    let id = |name: &str| cat.lookup_path(src.join(name).as_os_str().as_encoded_bytes()).unwrap().unwrap();
    let own = View { as_of: None, session: Some(inc.session_id) };
    assert_eq!(cat.latest(id("docs/plan.txt"), own).unwrap().unwrap().status, "unreadable");
    assert_eq!(cat.latest(id("docs/plan.txt"), View::default()).unwrap().unwrap().session_id, full.session_id);

    // The whole tree: the older version with a warning that names both, and an error for the
    // file no session could read.
    let dest = rig.root.join("restored");
    let r = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert_eq!(fs::read(dest.join("docs/plan.txt")).unwrap(), b"version 1");
    assert_eq!(fs::read(dest.join("other.txt")).unwrap(), b"other 2");
    assert!(!dest.join("docs/new.txt").exists());
    let (bad, good) = (&inc.session_uuid.to_string()[..8], &full.session_uuid.to_string()[..8]);
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(r.warnings[0].contains("docs/plan.txt") && r.warnings[0].contains("could not be read"), "{:?}", r.warnings);
    assert!(r.warnings[0].find(bad).unwrap() < r.warnings[0].find(good).unwrap(), "{:?}", r.warnings);
    assert_eq!(r.errors.len(), 1, "{:?}", r.errors);
    assert!(r.errors[0].contains("docs/new.txt") && r.errors[0].contains("no other version"), "{:?}", r.errors);
    // From before that session there is nothing to say.
    let r = restore_all(&cat, &mut *drive, &src, &rig.root.join("before"), View { as_of: Some(started(&cat, &full)), session: None });
    assert!(r.errors.is_empty() && r.warnings.is_empty(), "{:?} {:?}", r.errors, r.warnings);
    // Only the file never read selected: an error of its own, not a plan that fails.
    let one = |name: &str, view, dest: &Path| {
        let o = restore::Options { dest: dest.to_path_buf(), strip_prefix: Some(src.clone()), overwrite: true, view, ..Default::default() };
        let plan = restore::plan(&cat, &[src.join(name)], &o).unwrap();
        assert!(plan.volumes.is_empty());
        Restorer::new(plan, o).unwrap().finish().unwrap()
    };
    let r = one("docs/new.txt", View::default(), &rig.root.join("one"));
    assert_eq!((r.errors.len(), r.files), (1, 0), "{:?}", r.errors);

    // Asked for by its session, that version fails and what is at its destination stays.
    let r = one("docs", own, &dest);
    assert_eq!(r.errors.len(), 2, "{:?}", r.errors);
    assert!(r.errors.iter().all(|e| e.contains("this version could not be read")), "{:?}", r.errors);
    assert_eq!(fs::read(dest.join("docs/plan.txt")).unwrap(), b"version 1");
    assert!(!dest.join("docs/new.txt").exists());

    // Readable again and otherwise untouched, both are read by the next incremental session.
    lock("docs/plan.txt", 0o644);
    lock("docs/new.txt", 0o644);
    next_second();
    let again = session(&cat, &mut *drive, &src, "j", Level::Incremental, |_| {});
    assert_eq!(again.files, 2);
    let r = restore_all(&cat, &mut *drive, &src, &rig.root.join("after"), View::default());
    assert!(r.errors.is_empty() && r.warnings.is_empty(), "{:?} {:?}", r.errors, r.warnings);
    assert_eq!(snapshot(&rig.root.join("after")), snapshot(&src));
}

/// An incremental session compares with the newest version recorded, data or not: a file
/// marked unreadable is read again although nothing about it changed.
#[test]
fn incremental_reads_again_what_was_never_held() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    for name in ["a", "b", "c", "d", "e"] {
        write(&src.join(name), &noise(name.as_bytes()[0] as u64, 5000));
    }
    let (cat, _) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    let full = session(&cat, &mut *drive, &src, "j", Level::Full, |_| {});
    for (name, status) in [("a", "unreadable"), ("b", "truncated"), ("c", "lost"), ("d", "unresolved")] {
        let id = cat.lookup_path(src.join(name).as_os_str().as_encoded_bytes()).unwrap().unwrap();
        let o = cat.latest(id, View { as_of: None, session: Some(full.session_id) }).unwrap().unwrap();
        cat.set_object_status(o.id, status, o.size).unwrap();
    }
    next_second();
    let inc = session(&cat, &mut *drive, &src, "j", Level::Incremental, |_| {});
    assert_eq!(inc.files, 4, "all but e");
}

/// Appending finds which cartridge is loaded, and its block size, from the end of its last
/// volume catalog, so a cartridge left at its end of data is not rewound to the label first.
#[test]
fn append_identifies_the_cartridge_at_its_end() {
    let _shared = shared();
    let rig = Rig::new(256 << 20);
    let src = rig.root.join("src");
    write(&src.join("a.bin"), &noise(7, 300_000));
    let (cat, vol) = rig.catalog("cat.db", true);
    let mut drive = rig.drive();
    // Only a label and its filemark: nothing of ltoarc's at the end yet.
    assert!(ltoarc_engine::tapeio::identify_at_end(&mut *drive).unwrap().is_none());
    session(&cat, &mut *drive, &src, "j", Level::Full, |_| {});
    let (uuid, eod) = ltoarc_engine::tapeio::identify_at_end(&mut *drive).unwrap().expect("a volume catalog ends the cartridge");
    let v = cat.volume("AA0001L8").unwrap().unwrap();
    assert_eq!(Some(uuid.to_string()), v.uuid);
    // Learned from the label on the first append (this catalog did not label it).
    assert_eq!(v.block_size, Some(64 << 10));
    assert_eq!(drive.position().unwrap().pos.object, eod, "left at the end of data");
    // A second session appends from there and both restore.
    write(&src.join("b.bin"), &noise(8, 200_000));
    next_second();
    session(&cat, &mut *drive, &src, "j", Level::Incremental, |_| {});
    let dest = rig.root.join("dest");
    let r = restore_all(&cat, &mut *drive, &src, &dest, View::default());
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(snapshot(&src), snapshot(&dest));
    let _ = vol;
}

/// Simulated drive with a given native rate (floor a third of it), drive buffer and capacity.
fn motion_rig(native_mbps: f64, buffer_mib: u64, capacity: u64) -> Rig {
    motion_rig_gap(native_mbps, buffer_mib, capacity, None)
}

/// The same, with a gap in the speeds it can match (MB/s).
fn motion_rig_gap(native_mbps: f64, buffer_mib: u64, capacity: u64, gap: Option<(f64, f64)>) -> Rig {
    use ltoarc_device::sim::{DriveSpec, LibrarySpec, TapeSpec, WorldSpec};
    let tmp = tempfile::tempdir().unwrap();
    let world = SimWorld::create(
        &tmp.path().join("world"),
        &WorldSpec {
            libraries: vec![LibrarySpec {
                name: "lib".into(),
                slots: 2,
                ie_slots: 0,
                drives: vec![DriveSpec {
                    native_mbps: Some(native_mbps),
                    buffer_mib: Some(buffer_mib),
                    speed_gap_mbps: gap,
                    ..DriveSpec::new(Generation::Lto8).serial("D")
                }],
                tapes: vec![TapeSpec { barcode: Some("AA0001L8".into()), cartridge: Generation::Lto8, kind: MediaKind::Data, capacity: Some(capacity), slot: None }],
            }],
            standalone: vec![],
        },
    )
    .unwrap();
    world.changers().unwrap().remove(0).move_medium(ADDR_SLOT, ADDR_DRIVE).unwrap();
    let root = tmp.path().to_path_buf();
    Rig { _tmp: tmp, root, world }
}

/// What a scripted source has queued when it is let go after waiting on a full buffer (the
/// backup pipeline's queues, at the simulated drive's scale).
const SCRIPT_BACKLOG: f64 = (24 << 20) as f64;

/// Write `secs` seconds of a source whose rate (bytes/s) at time t is `rate(t)` through a
/// paced ring buffer to a simulated drive; the drive's own counters for the run: (cycles,
/// seconds thrashing, i.e. stopping and backhitching, speed changes, writer stats).
fn paced_run(rate: &(dyn Fn(f64) -> f64 + Sync), secs: f64, ring_mib: u64) -> (u64, f64, u64, ltoarc_engine::ringbuf::WriterStats) {
    let pace = ltoarc_engine::ringbuf::Pace { floor: 10e6, max: 30e6, gap: None };
    paced_run_on(motion_rig(30.0, 64, 8 << 30), pace, rate, secs, ring_mib)
}

fn paced_run_on(
    rig: Rig,
    pace: ltoarc_engine::ringbuf::Pace,
    rate: &(dyn Fn(f64) -> f64 + Sync),
    secs: f64,
    ring_mib: u64,
) -> (u64, f64, u64, ltoarc_engine::ringbuf::WriterStats) {
    use ltoarc_engine::ringbuf::{Config, DriveSlot, Ring};
    let mut drive = rig.drive();
    let before = ltoarc_engine::backup::drive_perf(&mut *drive).unwrap().write;
    let ring = Ring::new(Config { capacity: ring_mib << 20, high: ring_mib << 19, pace: Some(pace), hint: None, drive_rate: None });
    let shared = std::sync::Mutex::new(DriveSlot::new(&mut *drive));
    let stats = std::thread::scope(|s| {
        let w = s.spawn(|| ring.write_to(&shared));
        let start = std::time::Instant::now();
        let mut sent = 0f64;
        let mut t = 0f64;
        while t < secs {
            // Keep the cumulative bytes on the scripted curve while the ring takes them.
            sent += rate(t) * 0.01;
            while (sent as u64) >= 1 << 20 {
                ring.push(vec![0u8; 1 << 20]).unwrap();
                sent -= (1 << 20) as f64;
            }
            t += 0.01;
            let real = start.elapsed().as_secs_f64();
            if real > t + 0.05 {
                // It waited on a full buffer: a real source does not owe what it could have
                // read meanwhile, only what its queues hold.
                sent += (rate(t) * (real - t)).min(SCRIPT_BACKLOG);
                t = real;
            } else if let Some(d) = Duration::from_secs_f64(t).checked_sub(start.elapsed()) {
                std::thread::sleep(d);
            }
        }
        ring.close();
        w.join().unwrap().unwrap()
    });
    drop(shared);
    let after = ltoarc_engine::backup::drive_perf(&mut *drive).unwrap().write;
    let m = ltoarc_engine::backup::Motion::between(&before, &after);
    (m.cycles, m.thrash_secs.unwrap_or(0.0), m.speed_changes, stats)
}

/// A rate (bytes/s) by time (s) for the pacing experiments.
type Schedule = Box<dyn Fn(f64) -> f64 + Sync>;

/// Pacing against sources that vary (run with --ignored --nocapture; about 5 minutes).
#[test]
#[ignore]
fn pacing_experiment() {
    let _alone = alone();
    let cases: [(&str, Schedule); 5] = [
        ("alternating 45/18 MB/s every 4 s", Box::new(|t: f64| if (t / 4.0) as u64 % 2 == 0 { 45e6 } else { 18e6 })),
        ("alternating 30/12 MB/s every 4 s", Box::new(|t: f64| if (t / 4.0) as u64 % 2 == 0 { 30e6 } else { 12e6 })),
        ("25 MB/s, then 15 MB/s after 30 s", Box::new(|t: f64| if t < 30.0 { 25e6 } else { 15e6 })),
        ("steady 25 MB/s", Box::new(|_| 25e6)),
        ("8 MB/s, below the 10 MB/s floor", Box::new(|_| 8e6)),
    ];
    for (i, (name, f)) in cases.iter().enumerate() {
        // Below the floor: a smaller buffer and a longer run, so it runs dry now and then.
        let (secs, ring) = if i == 4 { (120.0, 128) } else { (60.0, 512) };
        let (cycles, pauses, changes, w) = paced_run(&**f, secs, ring);
        eprintln!(
            "{name}: drive {cycles} cycle(s), {pauses:.1} s thrashing, {changes} speed change(s); buffer ran dry {} time(s); {}",
            w.underruns,
            w.matched.describe().unwrap_or_default()
        );
        for c in &w.pace_log {
            eprintln!("    +{:.0} s {c}", c.secs);
        }
    }
}

/// The drive of the field log, at a tenth of its speed: matches up to 15.5 MB/s and from 28,
/// tops out at 30; the simulated drive's slowest speed is a third of its top. Its pacing range
/// as `calibrate --sweep` would configure it.
fn gap_pace() -> ltoarc_engine::ringbuf::Pace {
    ltoarc_engine::ringbuf::Pace { floor: 10e6, max: 30e6, gap: Some((15.5e6, 28e6)) }
}

fn gap_run(rate: &(dyn Fn(f64) -> f64 + Sync), secs: f64, ring_mib: u64) -> (u64, f64, u64, ltoarc_engine::ringbuf::WriterStats) {
    paced_run_on(motion_rig_gap(30.0, 16, 8 << 30, Some((16.5, 28.0))), gap_pace(), rate, secs, ring_mib)
}

/// Pacing against sources like the field log's, on a drive with a gap (run with --ignored
/// --nocapture; about 10 minutes).
#[test]
#[ignore]
fn pacing_experiment_gap() {
    let _alone = alone();
    let cases: [(&str, Schedule); 4] = [
        ("small files at 20 MB/s (in the gap) for 40 s, then 55 MB/s with 2 s dips", Box::new(|t: f64| if t < 40.0 { 20e6 } else if t % 20.0 < 2.0 { 3e6 } else { 55e6 })),
        ("55 MB/s, a 30 s dip to 9 MB/s at 40 s", Box::new(|t: f64| if (40.0..70.0).contains(&t) { 9e6 } else { 55e6 })),
        ("swinging 28/7 MB/s (3 s / 5 s)", Box::new(|t: f64| if t % 8.0 < 3.0 { 28e6 } else { 7e6 })),
        ("steady 20 MB/s (in the gap)", Box::new(|_| 20e6)),
    ];
    for (name, f) in cases.iter() {
        let (cycles, pauses, changes, w) = gap_run(&**f, 150.0, 768);
        eprintln!(
            "{name}: {:.1} MB/s overall; drive {cycles} cycle(s), {pauses:.1} s thrashing, {changes} speed change(s); buffer ran dry {} time(s); {}",
            w.bytes as f64 / 150.0 / 1e6,
            w.underruns,
            w.matched.describe().unwrap_or_default()
        );
        for c in &w.pace_log {
            eprintln!("    +{:.0} s {c}", c.secs);
        }
    }
}

/// The field log's case: a source in the drive's gap, then faster than the gap. Measured
/// running free as it refills the buffer, it gets the drive's full speed within about a
/// minute, without a pause (run with --ignored; about 100 s).
#[test]
#[ignore]
fn paced_backup_crosses_the_gap_once_the_source_can() {
    let _alone = alone();
    // The first burst starts at about 33 s, in the gap; the source speeds up at 60 s.
    let source = |t: f64| if t < 60.0 { 22e6 } else { 55e6 };
    let (_, pauses, _, w) = gap_run(&source, 100.0, 768);
    let log: Vec<String> = w.pace_log.iter().map(|c| format!("+{:.0} s {c}", c.secs)).collect();
    eprintln!("{}\n  {}", w.matched.describe().unwrap_or_default(), log.join("\n  "));
    let up = w.pace_log.iter().find(|c| c.to >= 28e6).unwrap_or_else(|| panic!("never up to full speed: {log:?}"));
    // Seconds from the first burst (at about 33 s): not before the source sped up, and within
    // about half a minute of it.
    assert!((25.0..=60.0).contains(&up.secs), "{log:?}");
    // At most one stop (2 s of backhitching in the simulator).
    assert!(pauses <= 2.0, "{pauses:.1} s thrashing: {log:?}");
    assert_eq!(w.underruns, 0, "{log:?}");
}

/// Read `secs` seconds of tape for a consumer whose rate (bytes/s) at time t is `rate(t)`
/// through a paced read-ahead buffer: the drive's counters for the reads (stops beyond the
/// one locate, speed changes) and the read stats.
fn paced_read_run(rate: &(dyn Fn(f64) -> f64 + Sync), secs: f64, buffer_mib: u64) -> (u64, u64, ltoarc_engine::readahead::ReadStats) {
    use ltoarc_engine::readahead::{Blocks, Extent, ReadAhead};
    use ltoarc_engine::ringbuf::Pace;
    use ltoarc_format::stream::BlockSource;
    let rig = motion_rig(30.0, 64, 8 << 30);
    let mut drive = rig.drive();
    // Enough data for the run at the consumer's fastest.
    let blocks = (secs * 32e6 / (1 << 20) as f64) as u64;
    for _ in 0..blocks {
        drive.write_block(&vec![7u8; 1 << 20]).unwrap();
    }
    drive.write_filemarks(1).unwrap();
    drive.rewind().unwrap();
    let before = ltoarc_engine::backup::drive_perf(&mut *drive).unwrap().read;
    // Starting at the consumer's first rate (the simulator reads at once at "full speed").
    let ra = ReadAhead::paced(buffer_mib << 20, Some(Pace { floor: 10e6, max: 30e6, gap: None }), Some(rate(0.0)));
    let stats = std::thread::scope(|s| {
        let r = s.spawn(|| ra.read(&mut *drive, 1 << 20, &[Extent { partition: 0, start: 0, end: Some(blocks - 1) }]));
        let mut b = Blocks::new(&ra);
        let start = std::time::Instant::now();
        let mut owed = 0f64;
        let mut t = 0f64;
        while t < secs {
            owed += rate(t) * 0.01;
            while owed >= (1 << 20) as f64 {
                if b.next_block().unwrap().is_none() {
                    break;
                }
                owed -= (1 << 20) as f64;
            }
            t += 0.01;
            let real = start.elapsed().as_secs_f64();
            if real > t + 0.05 {
                // It waited on an empty buffer: it does not catch up on the time lost.
                owed = owed.min((1 << 20) as f64);
                t = real;
            } else if let Some(d) = Duration::from_secs_f64(t).checked_sub(start.elapsed()) {
                std::thread::sleep(d);
            }
        }
        ra.cancel();
        r.join().unwrap()
    });
    let after = ltoarc_engine::backup::drive_perf(&mut *drive).unwrap().read;
    ((after.cycles - before.cycles).saturating_sub(stats.locates), after.speed_changes - before.speed_changes, stats)
}

/// Read pacing against consumers that vary (run with --ignored --nocapture; about 5 minutes).
#[test]
#[ignore]
fn read_pacing_experiment() {
    let _alone = alone();
    let cases: [(&str, Schedule); 5] = [
        ("consumer alternating 30/12 MB/s every 4 s", Box::new(|t: f64| if (t / 4.0) as u64 % 2 == 0 { 30e6 } else { 12e6 })),
        ("consumer 25 MB/s, then 15 MB/s after 30 s", Box::new(|t: f64| if t < 30.0 { 25e6 } else { 15e6 })),
        ("consumer steady 20 MB/s", Box::new(|_| 20e6)),
        ("consumer 8 MB/s, below the 10 MB/s floor", Box::new(|_| 8e6)),
        ("consumer 40 MB/s, 6 MB/s for 20 s at 20 s", Box::new(|t: f64| if (20.0..40.0).contains(&t) { 6e6 } else { 40e6 })),
    ];
    for (i, (name, f)) in cases.iter().enumerate() {
        let (secs, buf) = if i == 3 { (90.0, 128) } else { (60.0, 512) };
        let (stops, changes, st) = paced_read_run(&**f, secs, buf);
        eprintln!("{name}: drive {stops} stop(s), {changes} speed change(s); read-ahead full {} time(s); {}", st.pauses, st.matched.describe().unwrap_or_else(|| "full speed".into()));
        for l in st.pace_lines() {
            eprintln!("    {l}");
        }
    }
}

/// A drive that cannot match the speeds in a gap (like the LTO-8 with LTO-7 media between 155
/// and 280 MB/s): fed at a rate in there it stops again and again; with the gap configured,
/// a source in it is written at the gap's lower edge and nothing stops.
#[test]
fn pacing_keeps_out_of_the_drive_gap() {
    let _alone = alone();
    use ltoarc_engine::ringbuf::Pace;
    // The drive cannot match 16.5-28 MB/s; the config gives the last rate measured clean
    // below that (as `calibrate --sweep` does).
    let (drive_gap, configured_gap) = ((16.5, 28.0), (15.5e6, 28e6));
    let source = |_: f64| 20e6;
    let run = |configured: bool| {
        let pace = Pace { floor: 10e6, max: 30e6, gap: configured.then_some(configured_gap) };
        paced_run_on(motion_rig_gap(30.0, 16, 8 << 30, Some(drive_gap)), pace, &source, 20.0, 64)
    };
    let (_, unaware, _, w1) = run(false);
    let (_, aware, _, w2) = run(true);
    eprintln!(
        "source at 20 MB/s, drive gap 16.5-28: {unaware:.1} s thrashing paced at {}; {aware:.1} s paced at {}",
        w1.matched.describe().unwrap_or_default(),
        w2.matched.describe().unwrap_or_default()
    );
    // A stop costs the simulated drive 2 s of backhitching: at most one, against several.
    assert!(aware <= 2.0, "paced around the gap, the drive thrashed {aware:.1} s");
    assert!(unaware >= aware + 6.0, "paced in the gap, the drive thrashed only {unaware:.1} s");
    assert!((w2.matched.average().unwrap() - 15.5e6).abs() < 0.5e6);
}
