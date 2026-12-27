//! Read a cartridge back and check it against the catalog: block and record checksums, chunk
//! BLAKE3 hashes, file content hashes, chunk positions, and the volume catalog stream.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use ltoarc_catalog::{Catalog, ChunkRow, ObjectRow, SessionRow, VolumeRow};
use ltoarc_device::TapeDrive;
use ltoarc_format::record::{
    codec, decode_pack, flags, from_cbor, rtype, ChunkHeader, FileEnd, FileMeta, SessionBegin, CHUNK_HEADER_LEN,
};
use ltoarc_format::stream::{Record, StreamReader};
use ltoarc_format::Error;

use crate::backup::{NoProgress, Progress};
use crate::crypt::{self, Key};
use crate::hash::{Algo, HashPool};
use crate::readahead::{Blocks, Extent, ReadAhead, ReadStats};
use crate::restore::record_len;
use crate::ringbuf::{Meter, Pace};
use crate::tapeio::read_label;

#[derive(Debug, Default)]
pub struct Report {
    pub sessions: u64,
    pub files: u64,
    pub chunks: u64,
    pub bytes: u64,
    pub file_hashes: u64,
    pub catalogs: u64,
    pub errors: Vec<String>,
    /// Chunks the catalog places on this volume that were not found where expected.
    pub missing: u64,
    /// How the tape was read: speed, pacing, locates, stops.
    pub read: ReadStats,
}

struct FileState {
    path: String,
    hashed_to: u64,
    /// Content hash algorithms to check, and the file's id in the hash pool.
    algos: Vec<Algo>,
    pid: u64,
    /// Its row in the catalog (0: none).
    object: i64,
}

/// Hash pool, ids for files fed to it, and the digests to compare at the end:
/// (pool id, object, path, (profile, algorithm, digest) recorded on tape).
#[derive(Default)]
struct Hashing {
    pool: HashPool,
    next: u64,
    pending: Vec<(u64, i64, String, Vec<Digest>)>,
}

/// A chunk the catalog places on the cartridge.
struct Want {
    blake3: Vec<u8>,
    object: i64,
    /// The last block its record reaches into.
    last: i64,
}

/// By (block, offset) of the record; several packed files share one.
type Expected = HashMap<(i64, i64), Vec<Want>>;

/// Blocks `first..=last` that could not be read, or came off the tape damaged.
struct Damage {
    first: i64,
    last: i64,
    what: String,
}

/// (profile, algorithm, hex digest).
type Digest = (String, String, String);

/// Encrypted sessions need their key among `keys`. What cannot be read is reported, with the
/// files it hits, and the check goes on after it.
pub fn verify_volume(cat: &Catalog, drive: &mut dyn TapeDrive, volume: &VolumeRow, keys: &[Key]) -> Result<Report> {
    verify_volume_paced(cat, drive, volume, keys, None)
}

/// As `verify_volume`, matching the drive's speed to the checks within `pace` (the drive's
/// speed-matching range) instead of reading at full speed.
pub fn verify_volume_paced(cat: &Catalog, drive: &mut dyn TapeDrive, volume: &VolumeRow, keys: &[Key], pace: Option<Pace>) -> Result<Report> {
    verify_volume_with(cat, drive, volume, keys, pace, &mut NoProgress, None)
}

/// As `verify_volume_paced`, telling `progress` about each file checked and the record bytes
/// read, and counting the drive's reads and the read-ahead into `meter`.
pub fn verify_volume_with(
    cat: &Catalog,
    drive: &mut dyn TapeDrive,
    volume: &VolumeRow,
    keys: &[Key],
    pace: Option<Pace>,
    progress: &mut dyn Progress,
    meter: Option<Arc<Meter>>,
) -> Result<Report> {
    let label = read_label(drive)?;
    crate::backup::check_label(&label, volume)?;
    let mut report = Report::default();
    let bs = label.block_size as usize;
    let payload = (bs as u64).saturating_sub(ltoarc_format::HEADER_LEN as u64).max(1);
    let mut expected = Expected::new();
    for (p, c, _) in cat.volume_placements(volume.id)? {
        let members = c.pack_offset.map(|_| 1);
        let len = record_len(p.stored_len.unwrap_or(c.stored_len), members);
        let last = p.block + ((p.offset as u64 + len - 1) / payload) as i64;
        expected.entry((p.block, p.offset)).or_default().push(Want { blake3: c.blake3, object: c.object_id, last });
    }
    // Read every session stream and its catalog through the read-ahead thread; they lie
    // one after the other, so the drive streams through the cartridge.
    let svs = cat.volume_sessions(volume.id)?;
    let mut extents = Vec::new();
    for sv in &svs {
        let partition = sv.partition as u8;
        extents.push(Extent { partition, start: sv.start_object as u64, end: sv.end_object.map(|e| e as u64) });
        if let Some(c) = sv.catalog_object {
            extents.push(Extent { partition, start: c as u64, end: None });
        }
    }
    // Where the volume catalogs are: up to the next session.
    let next = |c: i64| svs.iter().map(|sv| sv.start_object).filter(|s| *s > c).min().unwrap_or(i64::MAX);
    let catalogs: Vec<std::ops::Range<i64>> = svs.iter().filter_map(|sv| sv.catalog_object).map(|c| c..next(c)).collect();
    let ra = ReadAhead::paced(crate::restore::default_read_buffer(), pace, None);
    let ra = match meter {
        Some(m) => ra.metered(m),
        None => ra,
    };
    let mut hashing = Hashing::default();
    let mut damaged = Vec::new();
    let (stats, result) = std::thread::scope(|s| {
        let reader = s.spawn(|| ra.read(drive, bs, &extents));
        let r = check_sessions(cat, &ra, svs, keys, &mut report, &mut expected, &mut damaged, &mut hashing, progress);
        ra.cancel();
        (reader.join(), r)
    });
    let stats = stats.map_err(|_| anyhow!("tape reader thread panicked"))?;
    result?;
    damaged.extend(stats.bad.iter().map(|b| Damage { first: b.first as i64, last: b.last as i64, what: b.to_string() }));
    report.read = stats;
    let digests = hashing.pool.finish();
    // A file with a chunk missing is reported for that.
    let incomplete: HashSet<i64> = expected.values().flatten().map(|w| w.object).collect();
    for (pid, object, path, hashes) in hashing.pending {
        let got = digests.get(&pid).cloned().unwrap_or_default();
        for (profile, algo, digest) in &hashes {
            if let Some((_, g)) = got.iter().find(|(a, _)| a == algo) {
                if g == digest {
                    report.file_hashes += 1;
                } else if !incomplete.contains(&object) {
                    report.errors.push(format!("{path}: {profile} hash mismatch on tape"));
                }
            }
        }
    }
    report.missing = expected.values().map(|v| v.len() as u64).sum();
    // (A volume catalog that cannot be read was reported as such.)
    damaged.retain(|d| !catalogs.iter().any(|c| c.contains(&d.first)));
    report_missing(cat, expected, damaged, ra.stopped(), &mut report)?;
    Ok(report)
}

/// Report the damaged blocks, each with the files whose data was lost to it, and then what else
/// the catalog places on the cartridge that was not found.
fn report_missing(cat: &Catalog, expected: Expected, mut damaged: Vec<Damage>, stopped: Option<String>, report: &mut Report) -> Result<()> {
    const SHOWN: usize = 10;
    let mut left: Vec<((i64, i64), Vec<Want>)> = expected.into_iter().collect();
    left.sort_by_key(|(at, _)| *at);
    let longest = left.iter().flat_map(|((block, _), w)| w.iter().map(move |w| w.last - block)).max().unwrap_or(0);
    let mut explained = vec![false; left.len()];
    damaged.sort_by_key(|d| d.first);
    for d in damaged {
        let mut objects: Vec<i64> = Vec::new();
        let from = left.partition_point(|((block, _), _)| *block < d.first - longest);
        for (i, ((block, _), wants)) in left.iter().enumerate().skip(from) {
            if *block > d.last {
                break;
            }
            if wants.iter().any(|w| w.last >= d.first) {
                explained[i] = true;
                objects.extend(wants.iter().map(|w| w.object));
            }
        }
        objects.sort();
        objects.dedup();
        let more = objects.len().saturating_sub(SHOWN);
        objects.truncate(SHOWN);
        let paths: Vec<i64> = objects.into_iter().map(|o| cat.object(o)).collect::<Result<Vec<_>, _>>()?.into_iter().flatten().map(|o| o.path_id).collect();
        let names = cat.full_paths(paths.iter().copied())?;
        let names: Vec<String> = paths.iter().filter_map(|p| names.get(p)).map(|n| String::from_utf8_lossy(n).into_owned()).collect();
        report.errors.push(match (names.is_empty(), more) {
            (true, _) => format!("{}; no file's data is lost to it", d.what),
            (_, 0) => format!("{}; it hits {}", d.what, names.join(", ")),
            (_, n) => format!("{}; it hits {} and {n} more", d.what, names.join(", ")),
        });
    }
    let rest: Vec<&(i64, i64)> = left.iter().zip(&explained).filter(|(_, e)| !**e).map(|((at, _), _)| at).collect();
    if let Some(why) = stopped {
        report.errors.push(format!("the cartridge was not read to its end: {why}; {} record(s) that the catalog places on it were not found", rest.len()));
        return Ok(());
    }
    for (block, offset) in rest.iter().take(SHOWN) {
        report.errors.push(format!("catalog places a chunk at block {block} offset {offset}, but it was not found there"));
    }
    if rest.len() > SHOWN {
        report.errors.push(format!("... and {} more records were not found where the catalog places them", rest.len() - SHOWN));
    }
    Ok(())
}

/// Check the session streams `svs` (and their catalogs) as the reader delivers them.
#[allow(clippy::too_many_arguments)]
fn check_sessions(
    cat: &Catalog,
    ra: &ReadAhead,
    svs: Vec<ltoarc_catalog::SessionVolume>,
    keys: &[Key],
    report: &mut Report,
    expected: &mut Expected,
    damaged: &mut Vec<Damage>,
    hashing: &mut Hashing,
    progress: &mut dyn Progress,
) -> Result<()> {
    for sv in svs {
        let session = cat
            .sessions()?
            .into_iter()
            .find(|s| s.id == sv.session_id)
            .ok_or_else(|| anyhow!("session {} missing", sv.session_id))?;
        report.sessions += 1;
        let dek = session
            .encryption
            .as_deref()
            .map(|e| crypt::unwrap(keys, &crypt::from_json(e)?))
            .transpose()
            .with_context(|| format!("session {}", session.uuid))?;
        let start = sv.start_object;
        let mut rd = StreamReader::idle(Blocks::new(ra));
        // What went wrong before the next record, if anything.
        let mut trouble = if rd.source_mut().skip_to(start as u64) {
            rd.restart_at(0).err()
        } else {
            let why = rd.source_mut().error.take();
            if why.is_none() || rd.source_mut().stopped {
                report.errors.push(format!("session {}: block {start} was not read{}", session.uuid, why.map(|w| format!(": {w}")).unwrap_or_default()));
                continue;
            }
            // The session goes on after it.
            why.map(Error::Io)
        };
        let mut files: HashMap<u64, FileState> = HashMap::new();
        'records: loop {
            let rec = match trouble.take().map_or_else(|| rd.next_record(), Err) {
                Ok(Some(r)) => r,
                Ok(None) => break,
                // A recovered session, or copy of one, ends where the crash cut it, often inside
                // a record.
                Err(ref e) if rd.ended() && !matches!(e, Error::Io(_)) && (session.status != "complete" || !cat.whole_copy(session.id, sv.copy)?) => break,
                Err(e) => {
                    // Note it, and go on at the next record that starts after it.
                    let mut e = Some(e);
                    while let Some(err) = e {
                        match (err, rd.source_mut().last) {
                            // (What the drive could not read is known from the reader.)
                            (Error::Io(_), _) if !rd.source_mut().stopped => {}
                            (Error::Io(_), _) => break 'records,
                            (err, Some(block)) if !rd.ended() => damaged.push(Damage { first: block as i64, last: block as i64, what: format!("block {block} is damaged: {err}") }),
                            (err, _) => {
                                report.errors.push(format!("session {}: {err}", session.uuid));
                                break 'records;
                            }
                        }
                        e = rd.resync().err();
                    }
                    // Past the end of the stream, which could not be told either?
                    let here = rd.position().map(|p| p.block_seq + start as u64);
                    if rd.ended() || here != rd.source_mut().last {
                        break;
                    }
                    continue;
                }
            };
            progress.data(rec.body.len() as u64, rec.body.len() as u64);
            let body = match crypt::record_body(dek.as_ref(), rec.header.rtype, rec.header.flags, &rec.body) {
                Ok(b) => b,
                Err(e) => {
                    report.errors.push(format!("session {}: record at block {}: {e}", session.uuid, start + rec.pos.block_seq as i64));
                    continue;
                }
            };
            let block = start + rec.pos.block_seq as i64;
            // A record that cannot be made sense of costs what is in it.
            if let Err(e) = check_record(cat, &session, block, &rec, &body, report, expected, &mut files, hashing, progress) {
                report.errors.push(format!("session {}: record at block {block}: {e:#}", session.uuid));
            }
        }
        if let Some(c) = sv.catalog_object {
            let mut rd = StreamReader::idle(Blocks::new(ra));
            if !rd.source_mut().skip_to(c as u64) {
                let why = rd.source_mut().error.take().map(|e| format!(": {e}")).unwrap_or_default();
                report.errors.push(format!("catalog at block {c} could not be read{why}"));
                continue;
            }
            match rd.restart_at(0).and_then(|()| rd.next_record()) {
                Ok(Some(r)) if r.header.rtype == rtype::CATALOG => match catalog_db(keys, &r) {
                    Ok(db) if db.starts_with(b"SQLite format 3\0") => report.catalogs += 1,
                    Ok(_) => report.errors.push(format!("catalog at block {c} is not an SQLite database")),
                    Err(e) => report.errors.push(format!("catalog at block {c}: {e}")),
                },
                Ok(_) => report.errors.push(format!("no catalog record at block {c}")),
                Err(e) => report.errors.push(format!("catalog at block {c}: {e}")),
            }
        }
    }
    Ok(())
}

/// Whether the file at `p` (as `md`) holds the data archived for `o`, by the checksums of its
/// pieces, and did not change while it was read.
pub fn holds_archived(cat: &Catalog, p: &Path, md: &std::fs::Metadata, o: &ObjectRow) -> Result<bool> {
    use crate::meta::{ctime_ns, mtime_ns};
    use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(p)?;
    let mut buf = Vec::new();
    // Between the pieces the file has holes, archived as such.
    let mut empty = |from: i64, to: i64| -> Result<bool> {
        let mut at = from;
        while at < to {
            buf.resize((to - at).min(1 << 20) as usize, 0);
            f.read_exact_at(&mut buf, at as u64)?;
            if buf.iter().any(|b| *b != 0) {
                return Ok(false);
            }
            at += buf.len() as i64;
        }
        Ok(true)
    };
    let mut pieces: Vec<ChunkRow> = cat.chunk_placements(o.id)?.into_iter().map(|c| c.chunk).collect();
    pieces.dedup_by_key(|c| c.id);
    let mut at = 0;
    let mut data = Vec::new();
    for c in &pieces {
        data.resize(c.raw_len as usize, 0);
        f.read_exact_at(&mut data, c.offset as u64)?;
        if !empty(at, c.offset)? || blake3::hash(&data).as_bytes()[..] != c.blake3[..] {
            return Ok(false);
        }
        at = c.offset + c.raw_len;
    }
    let after = std::fs::symlink_metadata(p)?;
    let state = |m: &std::fs::Metadata| (m.dev(), m.ino(), m.len(), mtime_ns(m), ctime_ns(m));
    Ok(empty(at, o.size)? && state(&f.metadata()?) == state(md) && state(&after) == state(md))
}

/// Check one record of a session stream (at `block`, its body decrypted) against the catalog,
/// and feed file contents to the hash pool.
#[allow(clippy::too_many_arguments)]
fn check_record(
    cat: &Catalog,
    session: &SessionRow,
    block: i64,
    rec: &Record,
    body: &[u8],
    report: &mut Report,
    expected: &mut Expected,
    files: &mut HashMap<u64, FileState>,
    hashing: &mut Hashing,
    progress: &mut dyn Progress,
) -> Result<()> {
    let at = (block, rec.pos.offset as i64);
    // For messages: a file whose FILE record was not read has its name from the catalog.
    let name_of = |files: &HashMap<u64, FileState>, id: u64| {
        let known = || cat.object_by_seq(session.id, id as i64).ok().flatten().and_then(|o| cat.full_paths([o.path_id]).ok()?.into_values().next());
        files.get(&id).map(|f| f.path.clone()).unwrap_or_else(|| known().map_or("?".into(), |n| String::from_utf8_lossy(&n).into_owned()))
    };
    let decoded = |h: &ChunkHeader, stored: &[u8]| match h.codec {
        codec::STORED => Ok(stored.to_vec()),
        codec::ZSTD => Ok(zstd::bulk::decompress(stored, h.raw_len as usize)?),
        other => bail!("unknown codec {other}"),
    };
    match rec.header.rtype {
        rtype::SESSION_BEGIN => {
            let b: SessionBegin = from_cbor(body)?;
            if b.session.to_string() != session.uuid {
                report.errors.push(format!("block {block}: session {} found where {} was expected", b.session, session.uuid));
            }
        }
        rtype::FILE => {
            let m: FileMeta = from_cbor(body)?;
            let path = String::from_utf8_lossy(&m.path).into_owned();
            // A file continued from the previous cartridge, or stored by reference to
            // data of an earlier session: its hash covers data this stream does not
            // hold, so only chunks are checked here (restore checks the whole file).
            if rec.header.flags & flags::CONTINUED != 0 || m.same_as.is_some() {
                files.insert(m.id, FileState { path, hashed_to: 0, algos: Vec::new(), pid: 0, object: 0 });
                return Ok(());
            }
            report.files += 1;
            progress.entry(Path::new(&path), 0);
            let object = cat.object_by_seq(session.id, m.id as i64)?;
            let hashes = match &object {
                Some(o) => cat.hashes(o.id)?,
                None => {
                    report.errors.push(format!("{path}: on tape but not in the catalog"));
                    Vec::new()
                }
            };
            let mut algos: Vec<Algo> = hashes.iter().filter(|h| h.kind == "content").filter_map(|h| Algo::parse(&h.algo)).collect();
            algos.sort();
            algos.dedup();
            hashing.next += 1;
            files.insert(m.id, FileState { path, hashed_to: 0, algos, pid: hashing.next, object: object.map_or(0, |o| o.id) });
        }
        rtype::CHUNK => {
            let h = ChunkHeader::decode(body)?;
            let data = decoded(&h, &body[CHUNK_HEADER_LEN..])?;
            report.chunks += 1;
            report.bytes += data.len() as u64;
            if blake3::hash(&data).as_bytes() != &h.blake3 {
                report.errors.push(format!("{}: chunk {} at block {block} is corrupt", name_of(files, h.object), h.seq));
            }
            match expected.remove(&at) {
                Some(w) if w.len() == 1 && w[0].blake3 == h.blake3 => {}
                Some(_) => report.errors.push(format!("{}: chunk at block {block} differs from the catalog", name_of(files, h.object))),
                None => report.errors.push(format!("{}: chunk at block {block} is not in the catalog", name_of(files, h.object))),
            }
            if let Some(f) = files.get_mut(&h.object) {
                hashing.pool.zeros(f.pid, &f.algos, h.offset.saturating_sub(f.hashed_to));
                f.hashed_to = h.offset + data.len() as u64;
                hashing.pool.data(f.pid, &f.algos, &Arc::new(data));
            }
        }
        rtype::PACK => {
            let (h, members, stored) = decode_pack(body)?;
            let raw = decoded(&h, stored)?;
            report.chunks += 1;
            report.bytes += raw.len() as u64;
            if blake3::hash(&raw).as_bytes() != &h.blake3 {
                report.errors.push(format!("pack at block {block} is corrupt"));
            }
            let mut want = expected.remove(&at).unwrap_or_default();
            for m in &members {
                let Some(data) = m.offset.checked_add(m.len).and_then(|end| raw.get(m.offset as usize..end as usize)) else {
                    report.errors.push(format!("{}: outside its pack at block {block}", name_of(files, m.object)));
                    continue;
                };
                if blake3::hash(data).as_bytes().as_slice() != m.blake3.as_slice() {
                    report.errors.push(format!("{}: packed data at block {block} is corrupt", name_of(files, m.object)));
                }
                match want.iter().position(|w| w.blake3 == m.blake3) {
                    Some(i) => {
                        want.swap_remove(i);
                    }
                    None => report.errors.push(format!("{}: packed at block {block} but not in the catalog", name_of(files, m.object))),
                }
                if let Some(f) = files.get_mut(&m.object) {
                    if !f.algos.is_empty() {
                        hashing.pool.data(f.pid, &f.algos, &Arc::new(data.to_vec()));
                    }
                    f.hashed_to = m.len;
                }
            }
            if !want.is_empty() {
                expected.insert(at, want);
            }
        }
        rtype::FILE_END => {
            let e: FileEnd = from_cbor(body)?;
            if let Some(f) = files.remove(&e.id) {
                if (e.status == "ok" || e.status == "changed") && !f.algos.is_empty() {
                    hashing.pool.zeros(f.pid, &f.algos, e.size.saturating_sub(f.hashed_to));
                    hashing.pool.end(f.pid, &f.algos);
                    hashing.pending.push((f.pid, f.object, f.path, e.hashes));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The SQLite database in a CATALOG record (decrypted when it is encrypted).
fn catalog_db(keys: &[Key], r: &ltoarc_format::stream::Record) -> Result<Vec<u8>> {
    let z = if r.header.flags & ltoarc_format::record::flags::ENCRYPTED != 0 {
        crypt::open_catalog(keys, &r.body)?
    } else {
        r.body.clone()
    };
    Ok(zstd::stream::decode_all(&z[..])?)
}

