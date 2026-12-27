//! Rebuild catalog entries from what is on tape, without using any catalog: every FILE record
//! carries full metadata and every CHUNK record its own position.
//!
//! A session spanning cartridges is rebuilt one cartridge at a time, in any order: a stream
//! whose session is already known adds its part to it, matching files by their record id
//! (a CONTINUED FILE record names the file whose data carries on from the previous one).

use std::collections::HashMap;

use anyhow::{Context, Result};
use ltoarc_catalog::{Catalog, ChunkRow, HashRow, ObjectRow, Part, Placement, SessionRow, SessionVolume, VolumeRow};
use ltoarc_device::{Error as DevError, Position, ReadStatus, TapeDrive};
use ltoarc_format::record::{
    codec, decode_pack, flags, from_cbor, rtype, to_cbor, ChunkHeader, FileEnd, FileMeta, SessionBegin, SessionEnd,
    CHUNK_HEADER_LEN,
};
use ltoarc_format::stream::StreamReader;
use ltoarc_format::{parse_block, BlockHeader, BlockKind, Error as FormatError, VolumeLabel, MAGIC};

use crate::crypt::{self, Key};
use crate::tapeio::{read_label, TapeBlocks};

#[derive(Debug, Default)]
pub struct Report {
    pub label: Option<VolumeLabel>,
    pub added: Vec<String>,
    pub skipped: Vec<String>,
    pub files: u64,
    pub chunks: u64,
    pub bytes: u64,
    pub catalogs: u64,
    pub foreign_files: u64,
    /// The cartridge has the bootstrap file (FORMAT.md §5).
    pub bootstrap: bool,
    pub errors: Vec<String>,
    /// What is worth knowing but not wrong with the cartridge.
    pub notes: Vec<String>,
}

/// A file of the stream whose FILE_END has not come, or whose data is not all known yet.
struct Seen {
    oid: i64,
    /// First met in this stream; its row is this scan's to fill in.
    fresh: bool,
    /// The catalog has all of it already, from another copy: only where this copy of it lies
    /// is new.
    whole: bool,
    /// Stored by reference: its data is that of another file.
    reference: bool,
    /// Its record says that it began on an earlier cartridge.
    continued: bool,
    /// Bytes of its data in this stream, and how many a FILE_END should have been preceded by.
    held: u64,
    data: u64,
    /// The stream gave it data the catalog did not have.
    gained: bool,
    /// Its FILE_END, saying that all of it was saved, was in this stream.
    ended: bool,
    size: u64,
}

/// The parts (offset, length) of a file that are data: all of it, or what is between its holes.
fn data_parts(extents: Option<&[u8]>, size: i64) -> Result<Vec<(i64, i64)>> {
    Ok(match extents {
        Some(x) => from_cbor::<Vec<(u64, u64)>>(x)?.into_iter().map(|(at, len)| (at as i64, len as i64)).collect(),
        None => vec![(0, size)],
    })
}

/// How far into a file the data known (`have`, in order) goes without a gap, and whether that
/// is all of `parts`.
fn reach(parts: &[(i64, i64)], have: &[(i64, i64)]) -> (i64, bool) {
    let mut end = 0;
    let mut have = have.iter().peekable();
    for &(at, len) in parts {
        let mut pos = at;
        while pos < at + len {
            match have.peek() {
                Some(&&(o, l)) if o + l <= pos => {
                    have.next();
                }
                Some(&&(o, l)) if o <= pos => {
                    pos = o + l;
                    end = pos;
                }
                _ => return (end, false),
            }
        }
    }
    (end, true)
}

/// How much of an object some cartridge holds: see [`reach`].
fn known_data(cat: &Catalog, o: &ObjectRow) -> Result<(i64, bool)> {
    Ok(reach(&data_parts(o.extents.as_deref(), o.size)?, &cat.placed_ranges(o.id)?))
}

/// The catalog's chunk for the one on tape, and whether it is new: every copy of a session
/// holds the same chunks. None if the catalog has another chunk in its place.
fn chunk_for(cat: &Catalog, c: ChunkRow) -> Result<Option<(i64, bool, i64)>> {
    match cat.chunk(c.object_id, c.seq)? {
        Some(k) if k.blake3 == c.blake3 && k.raw_len == c.raw_len && k.offset == c.offset => Ok(Some((k.id, false, k.stored_len))),
        Some(_) => Ok(None),
        None => Ok(Some((cat.insert_chunk(&c)?, true, c.stored_len))),
    }
}

/// How many blocks in a row a scan steps over in a session before it leaves the rest of it: the
/// drive may take minutes for each.
const BAD_IN_A_ROW: u32 = 16;

/// Go on to the tape file after the one that starts at block `start`; false when there is no
/// way on.
fn next_file(drive: &mut dyn TapeDrive, start: i64, report: &mut Report) -> Result<bool> {
    let why = match drive.space_filemarks(1) {
        // (The last file may have been cut short, before its filemark.)
        Ok(()) | Err(DevError::EndOfData) if drive.position()?.pos.object as i64 > start => return Ok(true),
        Ok(()) | Err(DevError::EndOfData) => "the drive does not get past it".to_string(),
        Err(e) => e.to_string(),
    };
    report.errors.push(format!("what follows the tape file at block {start} was not scanned: {why}"));
    Ok(false)
}

/// Note that the first block of the tape file at `start` could not be read (`why`), and go on
/// to the next file, as [`next_file`].
fn pass_unreadable(drive: &mut dyn TapeDrive, start: i64, why: &DevError, buf: &mut [u8], report: &mut Report) -> Result<bool> {
    // The block after it tells what the file is.
    let second = drive.locate(Position { partition: 0, object: start as u64 + 1 }).and_then(|()| drive.read_block(buf));
    let kind = match &second {
        Ok(ReadStatus::Data(n)) => BlockHeader::decode(&buf[..*n]).ok().map(|h| h.kind),
        _ => None,
    };
    report.errors.push(format!("block {start} cannot be read: {why}; {}", lost_with_first(kind)));
    if matches!(second, Ok(ReadStatus::Filemark | ReadStatus::EndOfData) | Err(DevError::EndOfData)) {
        return Ok(true);
    }
    next_file(drive, start, report)
}

/// What the first block of a tape file of that kind takes with it.
fn lost_with_first(kind: Option<BlockKind>) -> &'static str {
    match kind {
        Some(BlockKind::Data) => "it says which session begins there, so that session is not added",
        Some(BlockKind::Catalog) => "a volume catalog begins there, which a scan does not need",
        _ => "if a session begins there, it is not added",
    }
}

/// Note what is wrong with a session (`e`) and go on at the next record that starts after it.
/// False when that is all there is to read of the session.
fn go_on(rd: &mut StreamReader<TapeBlocks<'_>>, start: i64, uuid: &str, e: FormatError, report: &mut Report) -> bool {
    let mut unread = 0;
    let mut e = Some(e);
    while let Some(err) = e {
        // The stream ended inside a record: a crash cut it.
        if rd.ended() {
            report.errors.push(format!("session {uuid}: {err}"));
            return false;
        }
        let read = start + rd.source_mut().blocks as i64;
        if let FormatError::Io(why) = err {
            report.errors.push(format!("session {uuid}: block {read} cannot be read: {why}"));
            unread += 1;
            let stop = if unread == BAD_IN_A_ROW {
                Some(format!("{unread} blocks in a row"))
            } else {
                rd.source_mut().skip_bad(start as u64).err().map(|e| format!("{e:#}"))
            };
            if let Some(why) = stop {
                report.errors.push(format!("session {uuid}: the rest of it was not scanned: {why}"));
                return false;
            }
        } else {
            unread = 0;
            report.errors.push(format!("session {uuid}: block {} is damaged: {err}", read - 1));
        }
        e = rd.resync().err();
    }
    // Past the end of the session, whose filemark could not be read either?
    let last = rd.source_mut().blocks - 1;
    !rd.ended() && rd.current_block().is_some_and(|h| h.kind == BlockKind::Data && h.block_seq == last)
}

/// Scan the whole cartridge. Sessions already in the catalog are skipped unless `replace`.
/// Encrypted sessions need the key they were written with among `keys`.
pub fn scan_volume(cat: &Catalog, drive: &mut dyn TapeDrive, volume: &VolumeRow, replace: bool, keys: &[Key]) -> Result<Report> {
    let label = read_label(drive)?;
    let mut report = Report { label: Some(label.clone()), ..Default::default() };
    let mut v = volume.clone();
    if v.uuid.is_none() {
        v.uuid = Some(label.volume_uuid.to_string());
        v.generation = Some(label.generation.clone());
        v.pool = label.pool.clone();
        if v.state == "new" || v.state == "blank" || v.state == "foreign" {
            v.state = "scratch".into();
        }
        v.block_size = Some(label.block_size as i64);
        cat.update_volume(&v)?;
    } else {
        crate::backup::check_label(&label, volume)?;
        if v.block_size != Some(label.block_size as i64) {
            v.block_size = Some(label.block_size as i64);
            cat.update_volume(&v)?;
        }
    }
    let bs = label.block_size as usize;
    // Position after the label and its filemark.
    drive.locate(Position { partition: 0, object: 0 })?;
    drive.space_filemarks(1)?;
    let mut last_session: Option<SessionVolume> = None;
    let mut buf = vec![0u8; bs];
    loop {
        let file_start = drive.position()?.pos.object as i64;
        let first = match drive.read_block(&mut buf) {
            Ok(ReadStatus::Data(n)) => buf[..n].to_vec(),
            Ok(ReadStatus::Filemark) => continue,
            Ok(ReadStatus::EndOfData) | Err(DevError::EndOfData) => break,
            Err(e) => {
                last_session = None;
                if !pass_unreadable(drive, file_start, &e, &mut buf, &mut report)? {
                    break;
                }
                continue;
            }
        };
        let kind = match parse_block(&first) {
            Ok((h, _)) => Some(h.kind),
            Err(e) if first.starts_with(MAGIC) => {
                let kind = BlockHeader::decode(&first).ok().map(|h| h.kind);
                report.errors.push(format!("block {file_start} is damaged: {e}; {}", lost_with_first(kind)));
                last_session = None;
                if !next_file(drive, file_start, &mut report)? {
                    break;
                }
                continue;
            }
            Err(_) => None,
        };
        let on = match kind {
            Some(BlockKind::Data) => {
                let src = TapeBlocks::new(drive, bs).with_pending(first);
                let mut rd = StreamReader::new(src)?;
                match scan_session(cat, &mut rd, v.id, file_start, replace, keys, &mut report) {
                    Ok(sv) => last_session = sv,
                    Err(e) => {
                        last_session = None;
                        report.errors.push(format!("session at block {file_start}: {e:#}"));
                    }
                }
                let src = rd.into_source();
                src.hit_filemark || src.hit_eod || next_file(src.drive, file_start, &mut report)?
            }
            Some(BlockKind::Catalog) => {
                report.catalogs += 1;
                if let Some(mut sv) = last_session.take() {
                    sv.catalog_object = Some(file_start);
                    cat.add_session_volume(&sv)?;
                }
                next_file(drive, file_start, &mut report)?
            }
            None if crate::bootstrap::is_tar(&first) => {
                report.bootstrap = true;
                next_file(drive, file_start, &mut report)?
            }
            Some(BlockKind::Label) | None => {
                report.foreign_files += 1;
                report.notes.push(format!("the tape file at block {file_start} does not begin like one of ltoarc's"));
                next_file(drive, file_start, &mut report)?
            }
        };
        if !on {
            break;
        }
    }
    Ok(report)
}

/// Scan the one session stream starting at `start` (crash recovery). None if nothing there,
/// or the session part is already in the catalog.
pub fn scan_stream_at(
    cat: &Catalog,
    drive: &mut dyn TapeDrive,
    volume: &VolumeRow,
    start: u64,
    keys: &[Key],
    report: &mut Report,
) -> Result<Option<SessionVolume>> {
    let label = read_label(drive)?;
    let bs = label.block_size as usize;
    drive.locate(Position { partition: 0, object: start })?;
    let mut buf = vec![0u8; bs];
    let first = match drive.read_block(&mut buf) {
        Ok(ReadStatus::Data(n)) => buf[..n].to_vec(),
        Ok(_) | Err(DevError::EndOfData) => return Ok(None),
        Err(e) => return Err(e).context(format!("reading block {start}")),
    };
    let mut rd = StreamReader::new(TapeBlocks::new(drive, bs).with_pending(first))?;
    scan_session(cat, &mut rd, volume.id, start as i64, false, keys, report)
}

fn scan_session(
    cat: &Catalog,
    rd: &mut StreamReader<TapeBlocks<'_>>,
    volume_id: i64,
    start: i64,
    replace: bool,
    keys: &[Key],
    report: &mut Report,
) -> Result<Option<SessionVolume>> {
    let first = rd.next_record()?.context("empty session stream")?;
    if first.header.rtype != rtype::SESSION_BEGIN {
        anyhow::bail!("stream does not start with SESSION_BEGIN");
    }
    let begin: SessionBegin = from_cbor(&first.body)?;
    let uuid = begin.session.to_string();
    let dek = begin.encryption.as_ref().map(|w| crypt::unwrap(keys, w)).transpose().with_context(|| format!("session {uuid}"))?;
    // A session already known from another cartridge gets this cartridge's part added: more of
    // the same copy, or another copy.
    let mut known = None;
    if let Some(existing) = cat.session(&uuid)? {
        let parts = cat.session_volumes(existing.id)?;
        let here = parts.iter().any(|sv| sv.volume_id == volume_id && sv.start_object == start);
        if here && !replace {
            report.skipped.push(uuid);
            return Ok(None);
        }
        if here {
            if parts.iter().any(|sv| sv.volume_id != volume_id || sv.start_object != start) {
                anyhow::bail!("session {uuid} spans other cartridges too; --replace only re-reads single-cartridge sessions");
            }
            cat.delete_session(existing.id)?;
        } else {
            known = Some(existing);
        }
    }
    // Reading a cartridge takes hours: the catalog gets the rows once they are all there.
    let staging = cat.stage()?;
    let r = (|| -> Result<SessionVolume> {
        let session_id = match &known {
            Some(s) => s.id,
            None => cat.create_session(&SessionRow {
                uuid: uuid.clone(),
                job: begin.job.clone(),
                level: begin.level.clone(),
                started: begin.started,
                status: "partial".into(),
                host: begin.host.clone(),
                sources: serde_json::to_string(
                    &begin.sources.iter().map(|s| String::from_utf8_lossy(s).into_owned()).collect::<Vec<_>>(),
                )?,
                stats: Some(r#"{"recovered_by":"scan"}"#.into()),
                encryption: begin.encryption.as_ref().map(crypt::to_json),
                ..Default::default()
            })?,
        };
        let mut seen: HashMap<u64, Seen> = HashMap::new();
        let (mut files, mut bytes, mut stored) = (0i64, 0i64, 0i64);
        let mut end: Option<SessionEnd> = None;
        let mut continues = false;
        loop {
            let rec = match rd.next_record() {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) => {
                    if go_on(rd, start, &uuid, e, report) {
                        continue;
                    }
                    break;
                }
            };
            let body = match crypt::record_body(dek.as_ref(), rec.header.rtype, rec.header.flags, &rec.body) {
                Ok(b) => b,
                Err(e) => {
                    report.errors.push(format!("session {uuid}: record at block {}: {e}", start + rec.pos.block_seq as i64));
                    continue;
                }
            };
            match rec.header.rtype {
                rtype::FILE => {
                    let m: FileMeta = from_cbor(&body)?;
                    let is_file = m.kind.as_str() == "file";
                    let continued = rec.header.flags & flags::CONTINUED != 0;
                    let data = m.extents.as_ref().map_or(m.size, |x| x.iter().map(|e| e.1).sum());
                    // Known from another cartridge (always so for a CONTINUED record when the
                    // previous cartridge was read first).
                    if known.is_some() || continued {
                        if let Some(o) = cat.object_by_seq(session_id, m.id as i64)? {
                            if is_file {
                                let reference = m.same_as.is_some();
                                let whole = o.status == "ok" && (o.data_from.is_some() || known_data(cat, &o)?.1);
                                seen.insert(m.id, Seen { oid: o.id, fresh: false, whole, reference, continued, held: 0, data, gained: false, ended: false, size: m.size });
                            }
                            report.files += u64::from(!continued);
                            continue;
                        }
                    }
                    let path_id = cat.intern_path(&m.path)?;
                    // A file stored by reference: its data is that of a file of an earlier
                    // session, which has to be in the catalog (scan that cartridge first).
                    let (data_from, status) = match &m.same_as {
                        Some(r) => match cat.session(&r.session.to_string())? {
                            Some(s) => match cat.object_by_seq(s.id, r.id as i64)? {
                                Some(o) => (Some(o.data_object()), "ok"),
                                None => (None, "unresolved"),
                            },
                            None => (None, "unresolved"),
                        },
                        None => (None, "ok"),
                    };
                    if status == "unresolved" {
                        report.errors.push(format!(
                            "{}: its data is that of file {} of session {}, which this catalog does not have; scan the cartridges of that session, then this one again",
                            String::from_utf8_lossy(&m.path),
                            m.same_as.as_ref().map_or(0, |r| r.id),
                            m.same_as.as_ref().map(|r| r.session.to_string()).unwrap_or_default()
                        ));
                    }
                    let oid = cat.insert_object(&ObjectRow {
                        id: 0,
                        session_id,
                        path_id,
                        seq: m.id as i64,
                        kind: m.kind.as_str().into(),
                        mode: m.mode as i64,
                        uid: m.uid as i64,
                        gid: m.gid as i64,
                        user: m.user.clone(),
                        grp: m.group.clone(),
                        size: m.size as i64,
                        mtime_ns: m.mtime_ns,
                        atime_ns: m.atime_ns,
                        ctime_ns: m.ctime_ns,
                        dev: m.dev as i64,
                        ino: m.ino as i64,
                        nlink: m.nlink as i64,
                        rdev: m.rdev as i64,
                        target: m.target.as_ref().map(|t| t.to_vec()),
                        xattrs: (!m.xattrs.is_empty()).then(|| to_cbor(&m.xattrs)),
                        extents: m.extents.as_ref().map(to_cbor),
                        status: status.into(),
                        data_from,
                    })?;
                    for (profile, digest) in &m.fingerprints {
                        cat.insert_hash(
                            oid,
                            &HashRow { profile: profile.clone(), kind: "fingerprint".into(), algo: profile.clone(), digest: digest.clone() },
                        )?;
                    }
                    if is_file {
                        let reference = m.same_as.is_some();
                        seen.insert(m.id, Seen { oid, fresh: true, whole: false, reference, continued, held: 0, data, gained: false, ended: false, size: m.size });
                        files += 1;
                    }
                    report.files += 1;
                }
                rtype::CHUNK => {
                    let h = ChunkHeader::decode(&body)?;
                    let data_ok = {
                        let stored_bytes = &body[CHUNK_HEADER_LEN..];
                        let raw = match h.codec {
                            codec::ZSTD => zstd::bulk::decompress(stored_bytes, h.raw_len as usize).ok(),
                            _ => Some(stored_bytes.to_vec()),
                        };
                        raw.is_some_and(|d| blake3::hash(&d).as_bytes() == &h.blake3)
                    };
                    if !data_ok {
                        report.errors.push(format!("session {uuid}: corrupt chunk at block {}", start + rec.pos.block_seq as i64));
                    }
                    let Some(f) = seen.get_mut(&h.object) else {
                        report.errors.push(format!("session {uuid}: chunk for unknown object {}", h.object));
                        continue;
                    };
                    let row = ChunkRow {
                        id: 0,
                        object_id: f.oid,
                        seq: h.seq as i64,
                        offset: h.offset as i64,
                        raw_len: h.raw_len as i64,
                        stored_len: h.stored_len as i64,
                        codec: h.codec as i64,
                        blake3: h.blake3.to_vec(),
                        pack_offset: None,
                    };
                    report.chunks += 1;
                    report.bytes += h.raw_len;
                    let Some((chunk_id, new, recorded)) = chunk_for(cat, row)? else {
                        report.errors.push(format!(
                            "session {uuid}: chunk {} of file {} at block {} is not the one the catalog has",
                            h.seq,
                            h.object,
                            start + rec.pos.block_seq as i64
                        ));
                        continue;
                    };
                    f.held += h.raw_len;
                    f.gained |= new;
                    if new {
                        bytes += h.raw_len as i64;
                        stored += h.stored_len as i64;
                    }
                    // Damaged data is of use only where there is no other.
                    if data_ok || !cat.is_placed(chunk_id)? {
                        cat.insert_placement(&Placement {
                            chunk_id,
                            copy: begin.copy as i64,
                            volume_id,
                            partition: 0,
                            block: start + rec.pos.block_seq as i64,
                            offset: rec.pos.offset as i64,
                            stored_len: (h.stored_len as i64 != recorded).then_some(h.stored_len as i64),
                        })?;
                    }
                }
                rtype::PACK => {
                    let (h, members, stored_bytes) = decode_pack(&body)?;
                    let raw = match h.codec {
                        codec::ZSTD => zstd::bulk::decompress(stored_bytes, h.raw_len as usize).ok(),
                        _ => Some(stored_bytes.to_vec()),
                    };
                    let block = start + rec.pos.block_seq as i64;
                    let pack_ok = raw.as_ref().is_some_and(|d| blake3::hash(d).as_bytes() == &h.blake3);
                    if !pack_ok {
                        report.errors.push(format!("session {uuid}: corrupt pack at block {block}"));
                    }
                    let mut any_new = false;
                    for m in &members {
                        let Some(f) = seen.get_mut(&m.object) else {
                            report.errors.push(format!("session {uuid}: packed data for unknown object {}", m.object));
                            continue;
                        };
                        let row = ChunkRow {
                            id: 0,
                            object_id: f.oid,
                            seq: 0,
                            offset: 0,
                            raw_len: m.len as i64,
                            stored_len: h.stored_len as i64,
                            codec: h.codec as i64,
                            blake3: m.blake3.clone(),
                            pack_offset: Some(m.offset as i64),
                        };
                        let Some((chunk_id, new, recorded)) = chunk_for(cat, row)? else {
                            report.errors.push(format!("session {uuid}: file {} in the pack at block {block} is not the one the catalog has", m.object));
                            continue;
                        };
                        f.held += m.len;
                        f.gained |= new;
                        any_new |= new;
                        // A copy made from the source files has zeros in place of a file that
                        // had changed since, in a pack that is otherwise fine.
                        let there = raw
                            .as_ref()
                            .and_then(|d| d.get(m.offset as usize..(m.offset + m.len) as usize))
                            .is_some_and(|d| blake3::hash(d).as_bytes()[..] == m.blake3[..]);
                        if there || (!pack_ok && !cat.is_placed(chunk_id)?) {
                            cat.insert_placement(&Placement {
                                chunk_id,
                                copy: begin.copy as i64,
                                volume_id,
                                partition: 0,
                                block,
                                offset: rec.pos.offset as i64,
                                stored_len: (h.stored_len as i64 != recorded).then_some(h.stored_len as i64),
                            })?;
                        }
                    }
                    if any_new {
                        bytes += h.raw_len as i64;
                        stored += h.stored_len as i64;
                    }
                    report.chunks += 1;
                    report.bytes += h.raw_len;
                }
                rtype::FILE_END => {
                    let e: FileEnd = from_cbor(&body)?;
                    let Some(f) = seen.get_mut(&e.id) else { continue };
                    if f.whole {
                        // A copy holds all of a file or none of it.
                        if e.status == "unreadable" {
                            cat.drop_staged_placements(f.oid, begin.copy as i64)?;
                        }
                        seen.remove(&e.id);
                        continue;
                    }
                    for (profile, algo, digest) in &e.hashes {
                        cat.insert_hash(
                            f.oid,
                            &HashRow { profile: profile.clone(), kind: "content".into(), algo: algo.clone(), digest: digest.clone() },
                        )?;
                    }
                    // What another copy lacks says nothing about the ones known before it.
                    if e.status == "ok" || f.fresh || f.gained {
                        if let Some(o) = cat.object(f.oid)? {
                            // A reference that could not be resolved stays so.
                            let status = if f.reference && e.status == "ok" { &o.status } else { &e.status };
                            // Stream sources learn their size only at the end.
                            if (&o.status, o.size) != (status, e.size as i64) {
                                cat.set_object_status(f.oid, status, e.size as i64)?;
                            }
                        }
                    }
                    if !e.xattrs.is_empty() {
                        let base: Vec<(serde_bytes::ByteBuf, serde_bytes::ByteBuf)> = match cat.object(f.oid)?.and_then(|o| o.xattrs) {
                            Some(c) => from_cbor(&c)?,
                            None => Vec::new(),
                        };
                        let mut merged: Vec<_> = base.into_iter().filter(|(n, _)| !e.xattrs.iter().any(|(x, _)| x == n)).collect();
                        merged.extend(e.xattrs.iter().cloned());
                        cat.set_object_xattrs(f.oid, Some(&to_cbor(&merged)))?;
                    }
                    f.ended = e.status == "ok";
                    // Most files are all in this stream; the others are looked at below.
                    let all_here = f.fresh && !f.continued && f.held == if f.size == e.size { f.data } else { e.size };
                    if f.reference || !matches!(e.status.as_str(), "ok" | "truncated") || (f.ended && all_here) {
                        seen.remove(&e.id);
                    }
                }
                rtype::SESSION_END => end = Some(from_cbor(&body)?),
                rtype::VOLUME_END => continues = true,
                _ => {}
            }
        }
        // Files not all on this cartridge: those a crash cut short, and those that go on (or
        // began) on another one. They are whole once every part of them is known.
        for f in seen.values().filter(|f| !f.whole && !f.reference) {
            let Some(o) = cat.object(f.oid)?.filter(|o| matches!(o.status.as_str(), "ok" | "truncated" | "lost")) else { continue };
            let (held, all) = known_data(cat, &o)?;
            let ended = f.ended || cat.hashes(f.oid)?.iter().any(|h| h.kind == "content") || (f.size > 0 && held as u64 >= f.size);
            let (status, size) = match (ended, all) {
                (true, true) => ("ok", o.size),
                (true, false) => ("truncated", o.size),
                (false, _) => ("truncated", held),
            };
            if (o.status.as_str(), o.size) != (status, size) {
                cat.set_object_status(f.oid, status, size)?;
            }
        }
        if end.is_none() && !continues && known.as_ref().is_some_and(|s| s.status == "complete") {
            report.notes.push(format!("session {uuid}: copy {} was cut short here; copy the session again if you need all of it twice", begin.copy));
        }
        let blocks = rd.source_mut().blocks as i64;
        let part = Part { session_id, volume_id, copy: begin.copy as i64, seq: begin.volume_seq as i64 };
        let merged = cat.merge(&part, &[])?;
        let session_id = cat.real_session(session_id);
        for path in &merged.lost {
            report.errors.push(format!("{}: the session holding its data was removed from the catalog meanwhile", String::from_utf8_lossy(path)));
        }
        // Files elsewhere that share data which is back.
        cat.revive_references(session_id)?;
        // What the catalog knows of the session from elsewhere stays.
        let (base, status, ended, stats) = match known {
            Some(s) => ((s.files, s.bytes, s.stored_bytes), s.status, s.ended, s.stats),
            None => ((0, 0, 0), "partial".to_string(), None, None),
        };
        let status = match &end {
            Some(e) if status != "complete" => e.status.clone(),
            _ => status,
        };
        cat.update_session(&SessionRow {
            id: session_id,
            ended: ended.or(end.as_ref().map(|e| e.ended)),
            status,
            files: base.0 + files,
            bytes: base.1 + bytes,
            stored_bytes: base.2 + stored,
            stats: stats.or_else(|| Some(r#"{"recovered_by":"scan"}"#.into())),
            ..Default::default()
        })?;
        let sv = SessionVolume {
            session_id,
            copy: merged.copy,
            seq: begin.volume_seq as i64,
            volume_id,
            partition: 0,
            start_object: start,
            end_object: Some(start + blocks),
            catalog_object: None,
            verified_at: None,
        };
        cat.add_session_volume(&sv)?;
        cat.commit()?;
        Ok(sv)
    })();
    drop(staging);
    let sv = r?;
    report.added.push(uuid);
    Ok(Some(sv))
}
