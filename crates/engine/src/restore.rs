//! Restoring files: plan from the catalog, read chunks in tape order, verify, apply metadata.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use ltoarc_catalog::{Catalog, ChunkPlacement, ChunkRow, HashRow, ObjectRow, Placement, View};
use ltoarc_device::TapeDrive;
use ltoarc_format::record::{codec, decode_pack, from_cbor, rtype, ChunkHeader, PackMember, CHUNK_HEADER_LEN};
use ltoarc_format::stream::{RecordPos, StreamReader};
use serde_bytes::ByteBuf;

use crate::crypt::{self, Key};
use crate::hash::{Algo, Hasher};
use crate::meta;
use crate::readahead::{self, Blocks, ReadAhead};
use crate::tapeio::read_label;

/// Read-ahead memory: 2 GiB, or a quarter of available memory if that is less.
pub fn default_read_buffer() -> u64 {
    (crate::ringbuf::Config::default_for_host().capacity).min(2 << 30)
}

/// Added to the name of a file until all its data is restored.
const INCOMPLETE: &str = ".incomplete";

/// Reading through up to this many bytes is cheaper than a LOCATE (which can take a minute).
const READ_THROUGH_BYTES: u64 = 4 << 30;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub dest: PathBuf,
    /// Remove this prefix from archived paths before placing them under `dest`.
    pub strip_prefix: Option<PathBuf>,
    pub overwrite: bool,
    pub view: View,
    /// Restore from this copy only (default: the lowest-numbered copy that holds each chunk).
    pub copy: Option<i64>,
    /// Set owner and group (default: only when running as root).
    pub owners: Option<bool>,
    /// Keys for encrypted sessions.
    pub keys: Vec<Key>,
    /// Memory for reading ahead of the restore (default: 2 GiB or a quarter of free memory).
    pub read_buffer: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub archived: Vec<u8>,
    pub dest: PathBuf,
    pub obj: ObjectRow,
    /// Restore as a hard link to this already-restored path.
    pub link_to: Option<PathBuf>,
    pub hashes: Vec<HashRow>,
    pub chunks: usize,
    /// Why it cannot be restored whole. It is then an error of its own, and what is at its
    /// destination stays; what there is of its data goes to NAME.incomplete.
    pub problem: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Piece {
    pub item: usize,
    pub chunk: ChunkRow,
    pub placement: Placement,
    /// First block of the session stream holding this chunk.
    pub stream_start: i64,
    /// FILE record id of the object whose data this is.
    pub obj_seq: i64,
    /// Session that wrote it.
    pub session_id: i64,
    /// Upper bound of the length of the record holding it (for planning reads).
    pub record_len: u64,
}

#[derive(Debug, Default)]
pub struct Plan {
    pub items: Vec<Item>,
    /// Pieces per cartridge barcode, in tape order.
    pub volumes: BTreeMap<String, Vec<Piece>>,
    /// The volume UUID of each of those cartridges, when the catalog has it (the label on tape
    /// may carry an older name).
    pub uuids: HashMap<String, String>,
    pub bytes: u64,
    /// Wrapped data keys of the encrypted sessions involved, by session id.
    pub encryption: HashMap<i64, String>,
    /// Files whose newest version is passed over as its data is not held, and which version is
    /// restored instead.
    pub warnings: Vec<String>,
    /// Files selected of which no version holds data.
    pub errors: Vec<String>,
}

impl Plan {
    pub fn barcodes(&self) -> Vec<String> {
        self.volumes.keys().cloned().collect()
    }

    /// Put the pieces of each cartridge in tape order, and look up which volume it is.
    fn settle(&mut self, cat: &Catalog) -> Result<()> {
        for (barcode, pieces) in self.volumes.iter_mut() {
            pieces.sort_by_key(|p| (p.placement.partition, p.placement.block, p.placement.offset));
            if let Some(u) = cat.volume_by_id(pieces[0].placement.volume_id)?.and_then(|v| v.uuid) {
                self.uuids.insert(barcode.clone(), u);
            }
        }
        Ok(())
    }

    /// What is known not to be restored (or not whole) before anything is read.
    pub fn problems(&self) -> Vec<String> {
        let items = self.items.iter().filter_map(|it| it.problem.as_ref().map(|why| format!("{}: {why}", String::from_utf8_lossy(&it.archived))));
        self.errors.iter().cloned().chain(items).collect()
    }
}

fn dest_for(archived: &[u8], opts: &Options) -> Result<PathBuf> {
    let p = meta::os(archived);
    let rel = match &opts.strip_prefix {
        Some(prefix) => p.strip_prefix(prefix).map_err(|_| anyhow!("{} is not under {}", p.display(), prefix.display()))?,
        None => p.strip_prefix("/").unwrap_or(p),
    };
    Ok(opts.dest.join(rel))
}

/// Where session streams start, by (session, copy, volume), as looked up so far. (A cartridge
/// can hold a copy that was cut short and the one made after it.)
pub type StreamStarts = HashMap<(i64, i64, i64), i64>;

/// Where a file's data is.
pub struct Pieces {
    /// One piece per chunk, in file order, with the cartridge it is on.
    pub list: Vec<(String, Piece)>,
    /// Why the pieces do not make up the whole file, if they do not.
    pub missing: Option<String>,
}

/// Bytes a record takes on tape: record header, CHUNK header and encryption overhead around
/// its data; a pack of `members` files adds its member table.
pub(crate) fn record_len(stored: i64, members: Option<i64>) -> u64 {
    24 + 72 + 4 + crypt::OVERHEAD as u64 + stored as u64 + members.map_or(0, |n| 160 * n.max(1) as u64)
}

/// The piece at `cp`, of object number `obj_seq` in session `session_id`. None when the
/// catalog does not know where that session's stream starts on the cartridge.
fn piece_at(cat: &Catalog, cp: ChunkPlacement, item: usize, obj_seq: i64, session_id: i64, starts: &mut StreamStarts) -> Result<Option<(String, Piece)>> {
    let pl = &cp.placement;
    let key = (session_id, pl.copy, pl.volume_id);
    let start = match starts.get(&key) {
        Some(&s) => s,
        None => {
            let Some(v) = cat.session_volumes(session_id)?.into_iter().find(|v| v.volume_id == pl.volume_id && v.copy == pl.copy) else { return Ok(None) };
            starts.insert(key, v.start_object);
            v.start_object
        }
    };
    let members = if cp.chunk.pack_offset.is_some() { Some(cat.record_members(pl.volume_id, pl.copy, pl.block, pl.offset)?) } else { None };
    let record_len = record_len(pl.stored_len.unwrap_or(cp.chunk.stored_len), members);
    Ok(Some((cp.barcode, Piece { item, chunk: cp.chunk, placement: cp.placement, stream_start: start, obj_seq, session_id, record_len })))
}

/// Where a file's data is: each chunk from the lowest copy that holds it (or copy `copy`
/// only). A file stored by reference reads the chunks of the file that holds its data. `item`
/// tags the pieces.
pub fn object_pieces(cat: &Catalog, src: &ObjectRow, item: usize, copy: Option<i64>, starts: &mut StreamStarts) -> Result<Pieces> {
    let holder;
    let src = match src.data_from {
        Some(d) => match cat.object(d)? {
            Some(o) => {
                holder = o;
                &holder
            }
            None => return Ok(Pieces { list: Vec::new(), missing: Some("the file holding its data is missing from the catalog".into()) }),
        },
        None => src,
    };
    let mut list: Vec<(String, Piece)> = Vec::new();
    // (In order of chunk and copy.)
    for cp in cat.chunk_placements(src.id)? {
        if copy.is_some_and(|c| c != cp.placement.copy) || list.last().is_some_and(|(_, p)| p.chunk.id == cp.chunk.id) {
            continue;
        }
        list.extend(piece_at(cat, cp, item, src.seq, src.session_id, starts)?);
    }
    let missing = missing_data(src, &list, copy);
    Ok(Pieces { list, missing })
}

/// What `src` lacks when `list` is all there is of its data: chunks are numbered from 0, and
/// together hold the file (but for its holes, when it is sparse).
fn missing_data(src: &ObjectRow, list: &[(String, Piece)], copy: Option<i64>) -> Option<String> {
    let of = copy.map_or("the cartridges in the catalog".into(), |c| format!("copy {c}"));
    let size = src.size.max(0) as u64;
    let extents: Option<Vec<(u64, u64)>> = src.extents.as_deref().and_then(|x| from_cbor(x).ok());
    let want: u64 = extents.map_or(size, |x| x.iter().map(|(start, len)| (start + len).min(size).saturating_sub(*start)).sum());
    let have: u64 = list.iter().map(|(_, p)| p.chunk.raw_len as u64).sum();
    if want > 0 && list.is_empty() {
        Some(format!("{of} do{} not hold its data", if copy.is_some() { "es" } else { "" }))
    } else if have < want || list.iter().enumerate().any(|(i, (_, p))| p.chunk.seq != i as i64) {
        Some(format!("{of} hold{} only {have} of its {want} bytes", if copy.is_some() { "s" } else { "" }))
    } else if size == 0 && have > 0 {
        // The size of a command's output is known at its end only.
        Some("its end is on a cartridge that has not been scanned".into())
    } else {
        None
    }
}

/// Another place to read `p` from: the lowest copy that is not among `tried` and not on one of
/// the cartridges `unread`.
pub fn other_copy(cat: &Catalog, p: &Piece, tried: &[i64], unread: &HashSet<String>, starts: &mut StreamStarts) -> Result<Option<(String, Piece)>> {
    for cp in cat.chunk_copies(&p.chunk)? {
        if tried.contains(&cp.placement.copy) || unread.contains(&cp.barcode) {
            continue;
        }
        if let Some(x) = piece_at(cat, cp, p.item, p.obj_seq, p.session_id, starts)? {
            return Ok(Some(x));
        }
    }
    Ok(None)
}

/// Data keys of the encrypted sessions among `sessions`.
pub fn session_keys(cat: &Catalog, sessions: &HashSet<i64>, keys: &[Key]) -> Result<HashMap<i64, Key>> {
    let mut deks = HashMap::new();
    for s in cat.sessions()? {
        if let (true, Some(e)) = (sessions.contains(&s.id), &s.encryption) {
            let dek = crypt::unwrap(keys, &crypt::from_json(e)?).with_context(|| format!("session {} is encrypted", &s.uuid[..8]))?;
            deks.insert(s.id, dek);
        }
    }
    Ok(deks)
}

/// What to say about versions a view passes over because their data is not held (`over`, from
/// [`Catalog::passed_over`]): a warning naming the file, why, and the version it shows instead,
/// or an error when it shows none.
pub fn passed_over(cat: &Catalog, over: &[(Vec<u8>, ObjectRow)], view: View) -> Result<(Vec<String>, Vec<String>)> {
    let (mut warnings, mut errors) = (Vec::new(), Vec::new());
    if over.is_empty() {
        return Ok((warnings, errors));
    }
    let sessions: HashMap<i64, ltoarc_catalog::SessionRow> = cat.sessions()?.into_iter().map(|s| (s.id, s)).collect();
    let version = |o: &ObjectRow| {
        let Some(s) = sessions.get(&o.session_id) else { return "of an unknown session".to_string() };
        let at = chrono::DateTime::from_timestamp(s.started, 0).map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string());
        format!("of {} (session {})", at.unwrap_or_else(|| s.started.to_string()), &s.uuid[..8.min(s.uuid.len())])
    };
    for (path, o) in over {
        let what = format!("{}: its newest version, {}, {}", String::from_utf8_lossy(path), version(o), o.not_held().unwrap_or("is not held"));
        match cat.latest(o.path_id, view)? {
            Some(older) => warnings.push(format!("{what}; the one {} is used instead", version(&older))),
            None => errors.push(format!("{what}, and there is no other version to use instead")),
        }
    }
    Ok((warnings, errors))
}

/// Whether an archived path leads out of where it is restored: a cartridge someone else wrote
/// may hold such paths.
fn leads_outside(path: &[u8]) -> bool {
    meta::os(path).components().any(|c| c == std::path::Component::ParentDir)
}

/// Build a restore plan for the given archived paths (each restored with everything below it).
pub fn plan(cat: &Catalog, selections: &[PathBuf], opts: &Options) -> Result<Plan> {
    let mut seen = HashSet::new();
    let mut rows: Vec<(Vec<u8>, ObjectRow)> = Vec::new();
    // Versions newer than those restored, but without their data.
    let mut over: Vec<(Vec<u8>, ObjectRow)> = Vec::new();
    for sel in selections {
        let id = cat
            .lookup_path(sel.as_os_str().as_bytes())?
            .ok_or_else(|| anyhow!("{} is not in the catalog", sel.display()))?;
        let found = cat.resolve(id, opts.view)?;
        let without = cat.passed_over(id, opts.view)?;
        if found.is_empty() && without.is_empty() {
            bail!("nothing archived at or below {} in the selected view", sel.display());
        }
        over.extend(without.into_iter().filter(|(_, o)| seen.insert(o.id)));
        for (path, o) in found {
            if seen.insert(o.id) {
                rows.push((path, o));
            }
        }
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut outside = Vec::new();
    rows.retain(|(path, _)| {
        let bad = leads_outside(path);
        if bad {
            outside.push(format!("{}: not restored: \"..\" in its path leads out of the destination", String::from_utf8_lossy(path)));
        }
        !bad
    });
    let index: HashMap<Vec<u8>, usize> = rows.iter().enumerate().map(|(i, (p, _))| (p.clone(), i)).collect();
    let mut plan = Plan::default();
    // Hard links whose first path is not selected: the first such link receives the data.
    let mut data_holder: HashMap<Vec<u8>, PathBuf> = HashMap::new();
    let mut data_from: Vec<Option<ObjectRow>> = Vec::new();
    for (path, obj) in &rows {
        let dest = dest_for(path, opts)?;
        let mut item = Item { archived: path.clone(), dest: dest.clone(), obj: obj.clone(), link_to: None, hashes: Vec::new(), chunks: 0, problem: None };
        let mut source = None;
        match obj.kind.as_str() {
            "file" => source = Some(obj.clone()),
            "hardlink" => {
                let target = obj.target.clone().unwrap_or_default();
                if let Some(&ti) = index.get(&target) {
                    item.link_to = Some(dest_for(&rows[ti].0, opts)?);
                } else if let Some(holder) = data_holder.get(&target) {
                    item.link_to = Some(holder.clone());
                } else {
                    let tid = cat.lookup_path(&target)?;
                    if let Some(tid) = tid {
                        over.extend(cat.passed_over(tid, opts.view)?.into_iter().filter(|(p, o)| *p == target && seen.insert(o.id)));
                    }
                    match tid.map(|t| cat.latest(t, opts.view)).transpose()?.flatten() {
                        Some(tobj) => {
                            data_holder.insert(target, dest);
                            item.obj = ObjectRow { kind: "file".into(), ..tobj.clone() };
                            source = Some(tobj);
                        }
                        None => item.problem = Some(format!("it is a hard link to {}, of which this view has no version", String::from_utf8_lossy(&target))),
                    }
                }
            }
            _ => {}
        }
        // Shown because its session was asked for: its data is not there, or not all of it.
        if let Some(why) = source.as_ref().and_then(|s| s.not_held()) {
            item.problem = Some(format!("this version {why}"));
        }
        if let Some(src) = &source {
            item.hashes = cat.hashes(src.id)?.into_iter().filter(|h| h.kind == "content").collect();
        }
        data_from.push(source);
        plan.items.push(item);
    }
    (plan.warnings, plan.errors) = passed_over(cat, &over, opts.view)?;
    plan.errors.append(&mut outside);
    let mut starts = StreamStarts::new();
    for (i, src) in data_from.iter().enumerate() {
        let Some(src) = src else { continue };
        let pieces = object_pieces(cat, src, i, opts.copy, &mut starts)?;
        let item = &mut plan.items[i];
        item.problem = item.problem.take().or(pieces.missing);
        item.chunks = pieces.list.len();
        for (barcode, p) in pieces.list {
            plan.bytes += p.chunk.raw_len as u64;
            plan.volumes.entry(barcode).or_default().push(p);
        }
    }
    plan.settle(cat)?;
    let needed: HashSet<i64> = plan.volumes.values().flatten().map(|p| p.session_id).collect();
    for s in cat.sessions()? {
        if let (true, Some(e)) = (needed.contains(&s.id), s.encryption) {
            plan.encryption.insert(s.id, e);
        }
    }
    Ok(plan)
}

#[derive(Debug, Default)]
pub struct Report {
    pub files: u64,
    pub dirs: u64,
    pub others: u64,
    pub bytes: u64,
    pub chunks: u64,
    pub locates: u64,
    /// How the tape was read (all cartridges): speed, pacing, locates, stops.
    pub read: crate::readahead::ReadStats,
    pub verified_hashes: u64,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

struct Streaming {
    next_seq: i64,
    hashed_to: u64,
    /// Content hashes computed on the way (in the hash pool, by item index).
    algos: Vec<Algo>,
}

/// A file being written: under NAME.incomplete until all its data is there.
struct Part {
    path: PathBuf,
    /// Closed between cartridges, and once a piece of it failed.
    file: Option<File>,
}

/// A piece that could not be restored so far.
struct Failed {
    piece: Piece,
    /// (copy, cartridge, why) of each attempt.
    tried: Vec<(i64, String, String)>,
}

/// What another copy made good for a cartridge.
#[derive(Default)]
struct Recovered {
    pieces: u64,
    files: HashSet<usize>,
    from: std::collections::BTreeSet<String>,
    /// What was wrong with the first of them.
    why: String,
}

/// Restores a plan: [`Restorer::volume`] for each of its cartridges (or
/// [`Restorer::skip_volume`] for one that cannot be had), then those `other_copies` names
/// until it names none, then [`Restorer::finish`]. What cannot be read costs only the files it
/// belongs to.
pub struct Restorer {
    plan: Plan,
    opts: Options,
    parts: HashMap<usize, Part>,
    /// Names in the plan that look like those of `parts`.
    reserved: HashSet<PathBuf>,
    remaining: Vec<usize>,
    stream: HashMap<usize, Streaming>,
    rehash: HashSet<usize>,
    done_hash: HashMap<usize, Vec<(String, String)>>,
    pool: crate::hash::HashPool,
    /// Data keys of encrypted sessions.
    deks: HashMap<i64, Key>,
    /// Speed-matching range of the drive reading the next cartridge (None: full speed).
    pace: Option<crate::ringbuf::Pace>,
    /// Pieces that failed and were not restored since, by (item, chunk id).
    failed: BTreeMap<(usize, i64), Failed>,
    /// Files that cannot be written at their destination, which no other copy helps, by item.
    unwritable: HashMap<usize, String>,
    /// Cartridges that could not be read at all.
    unread: HashSet<String>,
    /// Why nothing more can be written (the disk is full).
    stopped: Option<String>,
    /// By the cartridge that failed.
    recovered: BTreeMap<String, Recovered>,
    pub report: Report,
}

fn content_algos(hashes: &[HashRow]) -> Vec<Algo> {
    let mut algos: Vec<Algo> = hashes.iter().filter_map(|h| Algo::parse(&h.algo)).collect();
    algos.sort();
    algos.dedup();
    algos
}

fn content_hashers(hashes: &[HashRow]) -> Vec<(String, Hasher)> {
    content_algos(hashes).into_iter().map(|a| (a.name().to_string(), a.hasher())).collect()
}

/// Whether folder `dir`, as far as it exists, is in `root` (a real path, which exists): not when
/// a symbolic link takes it elsewhere, say one that was restored before.
fn stays_in(root: &Path, dir: &Path) -> std::io::Result<bool> {
    for at in dir.ancestors() {
        match std::fs::canonicalize(at) {
            Ok(real) => return Ok(real.starts_with(root)),
            // Not there yet; a link to nowhere is no folder either.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if std::fs::symlink_metadata(at).is_ok() {
                    return Ok(false);
                }
            }
            // (A file where a folder goes: making the folder says so.)
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {}
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Whether nothing more can be written to the destination after `e`, whatever the file.
fn ends_writing(e: &anyhow::Error) -> bool {
    let os = e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()).and_then(|e| e.raw_os_error());
    matches!(os, Some(libc::ENOSPC | libc::EDQUOT | libc::EROFS | libc::EIO))
}

impl Restorer {
    /// Check destinations and create directories.
    pub fn new(plan: Plan, opts: Options) -> Result<Restorer> {
        let mut clashes = Vec::new();
        for it in plan.items.iter().filter(|it| it.problem.is_none()) {
            if it.obj.kind != "dir" && std::fs::symlink_metadata(&it.dest).is_ok() {
                clashes.push(it.dest.display().to_string());
            }
        }
        if !clashes.is_empty() && !opts.overwrite {
            bail!(
                "{} destination(s) already exist, e.g. {} (use --overwrite)",
                clashes.len(),
                clashes.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
            );
        }
        std::fs::create_dir_all(&opts.dest).with_context(|| format!("creating {}", opts.dest.display()))?;
        let root = std::fs::canonicalize(&opts.dest)?;
        let mut unwritable = HashMap::new();
        let mut inside: HashMap<&Path, bool> = HashMap::new();
        for (i, it) in plan.items.iter().enumerate().filter(|(_, it)| it.problem.is_none() || it.chunks > 0) {
            let dir = if it.obj.kind == "dir" { it.dest.as_path() } else { it.dest.parent().unwrap_or(Path::new("/")) };
            let ok = match inside.get(dir) {
                Some(ok) => *ok,
                None => {
                    let ok = stays_in(&root, dir).with_context(|| format!("looking at {}", dir.display()))?;
                    if ok {
                        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
                    }
                    inside.insert(dir, ok);
                    ok
                }
            };
            if !ok {
                unwritable.insert(i, format!("not restored: a symbolic link in {} leads out of {}", dir.display(), opts.dest.display()));
            }
        }
        drop(inside);
        // Every key needed, before any cartridge moves.
        let mut deks = HashMap::new();
        for (sid, e) in &plan.encryption {
            deks.insert(*sid, crypt::unwrap(&opts.keys, &crypt::from_json(e)?)?);
        }
        let report = Report { warnings: plan.warnings.clone(), errors: plan.errors.clone(), ..Default::default() };
        let remaining = plan.items.iter().map(|i| i.chunks).collect();
        let stream = plan
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.chunks > 0)
            .map(|(i, it)| (i, Streaming { next_seq: 0, hashed_to: 0, algos: content_algos(&it.hashes) }))
            .collect();
        let looks_partial = |p: &Path| p.file_name().is_some_and(|n| n.as_bytes().windows(INCOMPLETE.len()).any(|w| w == INCOMPLETE.as_bytes()));
        let reserved = plan.items.iter().filter(|it| looks_partial(&it.dest)).map(|it| it.dest.clone()).collect();
        Ok(Restorer {
            plan,
            opts,
            parts: HashMap::new(),
            reserved,
            remaining,
            stream,
            rehash: HashSet::new(),
            done_hash: HashMap::new(),
            pool: crate::hash::HashPool::new(),
            deks,
            pace: None,
            failed: BTreeMap::new(),
            unwritable,
            unread: HashSet::new(),
            stopped: None,
            recovered: BTreeMap::new(),
            report,
        })
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    /// Match the drive reading the next cartridge to the restore's pace, within `pace`
    /// (that drive's speed-matching range), instead of reading at full speed.
    pub fn set_pace(&mut self, pace: Option<crate::ringbuf::Pace>) {
        self.pace = pace;
    }

    /// Restore every piece stored on the cartridge `barcode`, which is loaded in `drive`.
    /// A reader thread reads the needed stretches of tape ahead into memory (see
    /// `readahead`), so the drive streams while files are written out.
    ///
    /// Pieces that cannot be read are kept for `other_copies`. An error says that the
    /// cartridge could not be read at all, or that nothing more can be written
    /// ([`Restorer::stopped`]); `finish` reports what it cost.
    pub fn volume(&mut self, barcode: &str, drive: &mut dyn TapeDrive) -> Result<()> {
        if let Some(why) = &self.stopped {
            bail!("{why}");
        }
        let pieces = self.plan.volumes.remove(barcode).unwrap_or_default();
        if pieces.is_empty() {
            return Ok(());
        }
        let deks = std::mem::take(&mut self.deks);
        let buffer = self.opts.read_buffer.unwrap_or_else(default_read_buffer);
        let pace = self.pace;
        let uuid = self.plan.uuids.get(barcode).cloned();
        let mut handed = 0;
        let r = read_volume(drive, barcode, uuid.as_deref(), &pieces, buffer, pace, &deks, &mut |p, data| {
            handed += 1;
            self.take(barcode, p, data)
        });
        self.deks = deks;
        for part in self.parts.values_mut() {
            part.file = None;
        }
        match r {
            Ok(stats) => {
                self.report.locates += stats.locates;
                self.report.read.merge(&stats);
                Ok(())
            }
            Err(e) => {
                if self.stopped.is_none() {
                    self.give_up(barcode, &pieces[handed..], &format!("{e:#}"));
                }
                Err(e)
            }
        }
    }

    /// Cartridge `barcode` cannot be had: its pieces are to come from other copies.
    pub fn skip_volume(&mut self, barcode: &str, why: &str) {
        let pieces = self.plan.volumes.remove(barcode).unwrap_or_default();
        self.give_up(barcode, &pieces, why);
    }

    fn give_up(&mut self, barcode: &str, pieces: &[Piece], why: &str) {
        self.unread.insert(barcode.to_string());
        for p in pieces {
            self.fail(barcode, p, why.to_string());
        }
    }

    /// Whether nothing more can be written, so that reading on is of no use.
    pub fn stopped(&self) -> bool {
        self.stopped.is_some()
    }

    /// Look for the pieces that failed on copies not tried yet: the cartridges to read next
    /// (`volume`), none when there is nothing left to try. A copy asked for by number is the
    /// only one used.
    pub fn other_copies(&mut self, cat: &Catalog) -> Result<Vec<String>> {
        if self.opts.copy.is_some() || self.stopped() {
            return Ok(Vec::new());
        }
        let mut starts = StreamStarts::new();
        for f in self.failed.values().filter(|f| !self.unwritable.contains_key(&f.piece.item)) {
            let tried: Vec<i64> = f.tried.iter().map(|t| t.0).collect();
            if let Some((barcode, p)) = other_copy(cat, &f.piece, &tried, &self.unread, &mut starts)? {
                self.plan.volumes.entry(barcode).or_default().push(p);
            }
        }
        self.plan.settle(cat)?;
        Ok(self.plan.barcodes())
    }

    fn fail(&mut self, barcode: &str, p: &Piece, why: String) {
        // Its hash is not that of data written in order any more.
        self.rehash.insert(p.item);
        if let Some(part) = self.parts.get_mut(&p.item) {
            part.file = None;
        }
        let f = self.failed.entry((p.item, p.chunk.id)).or_insert_with(|| Failed { piece: p.clone(), tried: Vec::new() });
        f.tried.push((p.placement.copy, barcode.to_string(), why));
    }

    /// Take what came of piece `p` of cartridge `barcode`. An error ends the restore.
    fn take(&mut self, barcode: &str, p: &Piece, data: PieceData) -> Result<()> {
        if self.unwritable.contains_key(&p.item) {
            return Ok(());
        }
        let r = match data {
            Ok((offset, data)) => self.write_piece(p, offset, data),
            Err(why) => {
                self.fail(barcode, p, why);
                return Ok(());
            }
        };
        if let Some(f) = self.failed.remove(&(p.item, p.chunk.id)) {
            for (_, bad, why) in f.tried {
                let r = self.recovered.entry(bad).or_insert_with(|| Recovered { why, ..Default::default() });
                r.pieces += 1;
                r.files.insert(p.item);
                r.from.insert(barcode.to_string());
            }
        }
        if let Err(e) = r {
            self.unwritable.insert(p.item, format!("{e:#}"));
            if ends_writing(&e) {
                self.stopped = Some(format!("{e:#}"));
                return Err(e);
            }
        }
        Ok(())
    }

    /// A new file for the data of `dest` until all of it is there, named after it.
    fn new_part(&self, dest: &Path) -> Result<Part> {
        let name = dest.file_name().unwrap_or_default().as_bytes();
        let mut short = false;
        for n in 0.. {
            let suffix = if n == 0 { INCOMPLETE.to_string() } else { format!("{INCOMPLETE}.{n}") };
            // A name as long as the file system takes gives way to the suffix.
            let keep = if short { name.len().saturating_sub(suffix.len()) } else { name.len() };
            let path = dest.with_file_name(std::ffi::OsStr::from_bytes(&[&name[..keep], suffix.as_bytes()].concat()));
            if self.reserved.contains(&path) {
                continue;
            }
            // What an earlier restore left.
            if self.opts.overwrite && n == 0 && !short && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                let _ = std::fs::remove_file(&path);
            }
            match OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
                Ok(f) => return Ok(Part { path, file: Some(f) }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => {}
                Err(e) if e.raw_os_error() == Some(libc::ENAMETOOLONG) && !short => short = true,
                Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
            }
        }
        unreachable!("the loop ends with a file or an error")
    }

    fn write_piece(&mut self, p: &Piece, offset: u64, data: &[u8]) -> Result<()> {
        let item = &self.plan.items[p.item];
        if !self.parts.contains_key(&p.item) {
            let part = self.new_part(&item.dest)?;
            self.parts.insert(p.item, part);
        }
        let part = self.parts.get_mut(&p.item).expect("just made");
        if part.file.is_none() {
            part.file = Some(OpenOptions::new().write(true).open(&part.path).with_context(|| format!("opening {}", part.path.display()))?);
        }
        let file = part.file.as_ref().expect("just opened");
        file.write_all_at(data, offset).with_context(|| format!("writing {}", part.path.display()))?;
        if let Some(s) = self.stream.get_mut(&p.item) {
            if p.chunk.seq == s.next_seq && offset >= s.hashed_to {
                if !s.algos.is_empty() {
                    self.pool.zeros(p.item as u64, &s.algos, offset - s.hashed_to);
                    self.pool.data(p.item as u64, &s.algos, &std::sync::Arc::new(data.to_vec()));
                }
                s.hashed_to = offset + data.len() as u64;
                s.next_seq += 1;
            } else {
                self.rehash.insert(p.item);
            }
        }
        self.report.bytes += data.len() as u64;
        self.report.chunks += 1;
        self.remaining[p.item] -= 1;
        if self.remaining[p.item] == 0 && item.problem.is_none() {
            file.set_len(item.obj.size as u64).with_context(|| format!("writing {}", part.path.display()))?;
            if !self.opts.overwrite && std::fs::symlink_metadata(&item.dest).is_ok() {
                bail!("a file of that name has appeared since the restore began");
            }
            std::fs::rename(&part.path, &item.dest).with_context(|| format!("renaming {}", part.path.display()))?;
            self.parts.remove(&p.item);
            if let Some(s) = self.stream.remove(&p.item) {
                if !self.rehash.contains(&p.item) && !s.algos.is_empty() {
                    self.pool.zeros(p.item as u64, &s.algos, (item.obj.size as u64).saturating_sub(s.hashed_to));
                    self.pool.end(p.item as u64, &s.algos);
                }
            }
        }
        Ok(())
    }

    /// Create entries without data, verify file hashes, and apply metadata. Files that lack
    /// data are errors in the report; they keep what there is of them as NAME.incomplete.
    pub fn finish(mut self) -> Result<Report> {
        // Digests computed while restoring.
        for (i, d) in std::mem::take(&mut self.pool).finish() {
            if !self.rehash.contains(&(i as usize)) {
                self.done_hash.insert(i as usize, d);
            }
        }
        for (barcode, r) in std::mem::take(&mut self.recovered) {
            self.report.warnings.push(format!(
                "{barcode}: {} piece(s) of {} file(s) could not be read ({}); restored from {} instead",
                r.pieces,
                r.files.len(),
                r.why,
                r.from.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        let owners = self.opts.owners.unwrap_or_else(|| unsafe { libc::geteuid() } == 0);
        let items = std::mem::take(&mut self.plan.items);
        // Cartridges the caller did not get to.
        let mut unread: HashMap<usize, String> = HashMap::new();
        for (barcode, pieces) in std::mem::take(&mut self.plan.volumes) {
            for p in pieces {
                unread.entry(p.item).or_insert_with(|| barcode.clone());
            }
        }
        // Files that are not all there: nothing goes under their names.
        let mut missing: HashSet<&Path> = HashSet::new();
        for (i, it) in items.iter().enumerate() {
            if it.problem.is_none() && self.remaining[i] == 0 && !self.unwritable.contains_key(&i) {
                continue;
            }
            missing.insert(&it.dest);
            let why = self.why_missing(i, it, unread.get(&i));
            let kept = match self.parts.remove(&i) {
                Some(part) => {
                    drop(part.file);
                    // As long as the file was: what is missing reads as zeros.
                    if let Ok(f) = OpenOptions::new().write(true).open(&part.path) {
                        if f.metadata().is_ok_and(|m| m.len() < it.obj.size as u64) {
                            let _ = f.set_len(it.obj.size as u64);
                        }
                    }
                    format!("; what could be restored is in {}", part.path.display())
                }
                None => String::new(),
            };
            self.report.errors.push(format!("{}: {why}{kept}", it.dest.display()));
        }
        let lacks_target = |it: &Item| it.link_to.as_deref().is_some_and(|t| missing.contains(t));
        for it in items.iter().filter(|it| it.problem.is_none() && lacks_target(it)) {
            let target = it.link_to.as_deref().unwrap_or(Path::new(""));
            self.report.errors.push(format!("{}: it is a hard link to {}, which was not restored", it.dest.display(), target.display()));
        }
        let held = || items.iter().enumerate().filter(|(_, it)| !missing.contains(it.dest.as_path()) && !lacks_target(it));
        for (_, it) in held() {
            if let Err(e) = self.create(it) {
                self.report.errors.push(format!("{}: {e:#}", it.dest.display()));
            }
        }
        for (i, it) in held().filter(|(_, it)| it.obj.kind == "file" && it.link_to.is_none()) {
            self.check_hashes(i, it);
        }
        let mut dirs = Vec::new();
        for (_, it) in held() {
            if it.obj.kind == "dir" {
                dirs.push(it);
            } else if it.link_to.is_none() {
                self.apply_meta(it, owners);
            }
        }
        dirs.sort_by_key(|d| std::cmp::Reverse(d.dest.components().count()));
        for d in dirs {
            self.apply_meta(d, owners);
        }
        Ok(self.report)
    }

    /// Why file `i` is not all there: the first pieces that could not be read and what was
    /// tried for them, or that the restore did not get to it (cartridge `unread`).
    fn why_missing(&self, i: usize, it: &Item, unread: Option<&String>) -> String {
        const SHOWN: usize = 3;
        let mut why: Vec<String> = it.problem.iter().chain(self.unwritable.get(&i)).cloned().collect();
        let failed: Vec<&Failed> = self.failed.range((i, i64::MIN)..=(i, i64::MAX)).map(|(_, f)| f).collect();
        if !failed.is_empty() {
            let bytes: i64 = failed.iter().map(|f| f.piece.chunk.raw_len).sum();
            let mut places: Vec<String> = failed
                .iter()
                .take(SHOWN)
                .map(|f| {
                    let c = &f.piece.chunk;
                    let tried: Vec<String> = f.tried.iter().map(|(copy, barcode, why)| format!("copy {copy} on {barcode}: {why}")).collect();
                    format!("bytes {}-{}: {}", c.offset, c.offset + c.raw_len - 1, tried.join("; "))
                })
                .collect();
            if failed.len() > SHOWN {
                places.push(format!("and {} more places", failed.len() - SHOWN));
            }
            why.push(format!("{bytes} of its {} bytes could not be read ({})", it.obj.size, places.join("; ")));
        }
        if why.is_empty() {
            why.push(match (&self.stopped, unread) {
                (Some(s), _) => format!("not restored, as the restore ended early ({s})"),
                (None, Some(barcode)) => format!("not restored: {barcode} was not read"),
                (None, None) => "not all of it was restored".into(),
            });
        }
        why.join("; ")
    }

    fn create(&mut self, it: &Item) -> Result<()> {
        let o = &it.obj;
        if self.opts.overwrite && o.kind != "dir" && o.kind != "file" {
            let _ = std::fs::remove_file(&it.dest);
        }
        if let Some(target) = &it.link_to {
            if self.opts.overwrite {
                let _ = std::fs::remove_file(&it.dest);
            }
            std::fs::hard_link(target, &it.dest)?;
            self.report.files += 1;
            return Ok(());
        }
        match o.kind.as_str() {
            "dir" => self.report.dirs += 1,
            "file" => {
                if it.chunks == 0 {
                    if self.opts.overwrite {
                        let _ = std::fs::remove_file(&it.dest);
                    }
                    let f = File::create(&it.dest)?;
                    f.set_len(o.size as u64)?;
                }
                self.report.files += 1;
            }
            "symlink" => {
                std::os::unix::fs::symlink(meta::os(o.target.as_deref().unwrap_or_default()), &it.dest)?;
                self.report.others += 1;
            }
            "fifo" | "char" | "block" => {
                meta::mknod(&it.dest, o.mode as u32, o.rdev as u64)?;
                self.report.others += 1;
            }
            "socket" => self.report.warnings.push(format!("{}: sockets are not restored", it.dest.display())),
            other => self.report.warnings.push(format!("{}: unknown kind {other}", it.dest.display())),
        }
        Ok(())
    }

    fn check_hashes(&mut self, i: usize, it: &Item) {
        if it.hashes.is_empty() {
            return;
        }
        let computed: Vec<(String, String)> = match self.done_hash.remove(&i) {
            Some(c) => c,
            None => match hash_file(&it.dest, content_hashers(&it.hashes)) {
                Ok(c) => c,
                Err(e) => {
                    self.report.errors.push(format!("{}: cannot re-read for hashing: {e}", it.dest.display()));
                    return;
                }
            },
        };
        for h in &it.hashes {
            if let Some((_, got)) = computed.iter().find(|(a, _)| *a == h.algo) {
                if *got == h.digest {
                    self.report.verified_hashes += 1;
                } else {
                    self.report.errors.push(format!(
                        "{}: {} {} hash mismatch (expected {}, got {})",
                        it.dest.display(),
                        h.profile,
                        h.algo,
                        h.digest,
                        got
                    ));
                }
            }
        }
    }

    fn set_xattrs(&mut self, p: &Path, list: Vec<(ByteBuf, ByteBuf)>) {
        for (name, value) in list {
            if let Err(e) = meta::set_xattr(p, &name, &value) {
                if tell_xattr(&name) {
                    self.report.warnings.push(format!("{}: xattr {}: {e}", p.display(), String::from_utf8_lossy(&name)));
                }
            }
        }
    }

    fn apply_meta(&mut self, it: &Item, owners: bool) {
        let o = &it.obj;
        let p = &it.dest;
        let xattrs: Vec<(ByteBuf, ByteBuf)> = o.xattrs.as_deref().and_then(|x| from_cbor(x).ok()).unwrap_or_default();
        // A file that its mode makes read-only takes no more of the user's; a new owner costs a
        // file its capabilities, and a new mode may change its ACL.
        let (first, last): (Vec<_>, Vec<_>) = xattrs.into_iter().partition(|(name, _)| name.starts_with(b"user."));
        self.set_xattrs(p, first);
        if owners {
            if let Err(e) = meta::lchown(p, o.uid as u32, o.gid as u32) {
                self.report.warnings.push(format!("{}: chown: {e}", p.display()));
            }
        }
        if o.kind != "symlink" {
            if let Err(e) = std::fs::set_permissions(p, std::fs::Permissions::from_mode(o.mode as u32 & 0o7777)) {
                self.report.warnings.push(format!("{}: chmod: {e}", p.display()));
            }
        }
        self.set_xattrs(p, last);
        if let Err(e) = meta::set_times(p, o.atime_ns, o.mtime_ns) {
            self.report.warnings.push(format!("{}: times: {e}", p.display()));
        }
    }
}

/// Whether an xattr that could not be set is worth a word: labels of a security module and
/// trusted.* are the system's, and usually only root may set them.
fn tell_xattr(name: &[u8]) -> bool {
    name == b"security.capability" || !(name.starts_with(b"security.") || name.starts_with(b"trusted."))
}

/// The digests of a file's content, read through once.
fn hash_file(path: &Path, mut hashers: Vec<(String, Hasher)>) -> std::io::Result<Vec<(String, String)>> {
    use std::io::Read;
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => hashers.iter_mut().for_each(|(_, h)| h.update(&buf[..n])),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(hashers.into_iter().map(|(a, h)| (a, h.finish())).collect())
}

/// What came of a piece: its bytes and the file offset they start at, checked against their
/// BLAKE3, or why there are none.
pub type PieceData<'a> = std::result::Result<(u64, &'a [u8]), String>;

/// Takes each piece in turn. An error ends the read.
pub type PieceSink<'a> = dyn FnMut(&Piece, PieceData) -> Result<()> + 'a;

/// Read the pieces stored on cartridge `barcode` (loaded in `drive`, sorted by position)
/// through the read-ahead thread, check each against its BLAKE3, and hand each to `sink`, in
/// order: one that cannot be read or fails its check fails alone. An error means that the
/// cartridge could not be read at all, or that `sink` ended the read.
#[allow(clippy::too_many_arguments)]
pub fn read_volume(
    drive: &mut dyn TapeDrive,
    barcode: &str,
    uuid: Option<&str>,
    pieces: &[Piece],
    read_buffer: u64,
    pace: Option<crate::ringbuf::Pace>,
    deks: &HashMap<i64, Key>,
    sink: &mut PieceSink,
) -> Result<crate::readahead::ReadStats> {
    let label = read_label(drive)?;
    // The volume UUID says which cartridge it is; the name on the label may be an old one.
    match uuid {
        Some(u) if label.volume_uuid.to_string() != u => {
            bail!("loaded cartridge holds volume {} ({}), but the catalog expects {u} for {barcode}", label.volume_uuid, label.barcode)
        }
        None if label.barcode != barcode => bail!("loaded cartridge is labelled {}, expected {barcode}", label.barcode),
        _ => {}
    }
    let gap_blocks = (READ_THROUGH_BYTES / label.block_size as u64).max(1);
    let payload = (label.block_size as u64).saturating_sub(ltoarc_format::HEADER_LEN as u64).max(1);
    let ranges: Vec<(u8, u64, u64)> = pieces
        .iter()
        .map(|p| {
            let first = p.placement.block as u64;
            (p.placement.partition as u8, first, first + (p.placement.offset as u64 + p.record_len).div_ceil(payload))
        })
        .collect();
    let extents = readahead::extents(&ranges, gap_blocks);
    let mut ext_of = Vec::with_capacity(ranges.len());
    let mut k = 0;
    for r in &ranges {
        while !(extents[k].partition == r.0 && r.1 >= extents[k].start && r.1 <= extents[k].end.unwrap_or(u64::MAX)) {
            k += 1;
        }
        ext_of.push(k);
    }
    let ra = ReadAhead::paced(read_buffer, pace, None);
    let bs = label.block_size as usize;
    let (stats, result) = std::thread::scope(|s| {
        let reader = s.spawn(|| ra.read(drive, bs, &extents));
        let r = consume(pieces, &ext_of, &ra, deks, sink);
        ra.cancel();
        (reader.join(), r)
    });
    let stats = stats.map_err(|_| anyhow!("tape reader thread panicked"))?;
    result?;
    Ok(stats)
}

/// A record's data, decoded.
enum Body {
    Pack(Vec<u8>, Vec<PackMember>),
    Chunk(ChunkHeader, Vec<u8>),
}

/// (partition, block, offset) of a record.
type Place = (i64, i64, i64);
/// A record's data, or why there is none.
type Decoded = std::result::Result<Body, String>;

fn consume(pieces: &[Piece], ext_of: &[usize], ra: &ReadAhead, deks: &HashMap<i64, Key>, sink: &mut PieceSink) -> Result<()> {
    let mut records = Records { rd: StreamReader::idle(Blocks::new(ra)), cur: None, damaged: None };
    // The last record read, for the other pieces in it: several files usually come out of one
    // pack, and files stored by reference may share a chunk.
    let mut last: Option<(Place, Decoded)> = None;
    for (p, ext) in pieces.iter().zip(ext_of) {
        let key = (p.placement.partition, p.placement.block, p.placement.offset);
        let body = match last.take() {
            Some((k, body)) if k == key => body,
            _ => records.read(p, *ext, deks.get(&p.session_id)).map_err(|e| format!("{e:#}")),
        };
        let data = match &body {
            Ok(b) => piece_data(p, b).map_err(|e| format!("{e:#}")),
            Err(e) => Err(e.clone()),
        };
        sink(p, data)?;
        last = Some((key, body));
    }
    Ok(())
}

/// The records of a cartridge, in order, past what cannot be read.
struct Records<'a> {
    rd: StreamReader<Blocks<'a>>,
    /// (extent, stream start) the reader is in.
    cur: Option<(usize, i64)>,
    /// The last block that came off the tape damaged, and how.
    damaged: Option<(u64, String)>,
}

impl Records<'_> {
    /// Read and decode the record that piece `p` is in, in extent `ext`.
    fn read(&mut self, p: &Piece, ext: usize, dek: Option<&Key>) -> Result<Body> {
        let block = p.placement.block as u64;
        let at = Some((ext, p.stream_start));
        let target = RecordPos { block_seq: (p.placement.block - p.stream_start) as u64, offset: p.placement.offset as u32 };
        if self.cur == at && self.rd.position().is_some_and(|c| c.block_seq == target.block_seq && c.offset <= target.offset) {
            // Further on in the block at hand.
            self.rd.seek_forward(target)?;
        } else {
            self.cur = None;
            let src = self.rd.source_mut();
            if !src.skip_to(block) {
                let damaged = self.damaged.as_ref().filter(|(b, _)| *b == block).map(|(_, why)| why.clone());
                bail!("{}", src.error.take().or(damaged).unwrap_or_else(|| format!("the tape reader did not reach block {block}")));
            }
            let r = self.rd.restart_at(target.offset);
            self.check(r)?;
            self.cur = at;
        }
        let r = self.rd.next_record();
        let rec = self.check(r)?.ok_or_else(|| anyhow!("no record at block {block}"))?;
        let body = crypt::record_body(dek, rec.header.rtype, rec.header.flags, &rec.body).with_context(|| format!("record at block {block}"))?;
        decode(&body, rec.header.rtype).with_context(|| format!("record at block {block} offset {}", target.offset))
    }

    /// Name the block an error is about, and remember it for the other records in it.
    fn check<T>(&mut self, r: ltoarc_format::Result<T>) -> Result<T> {
        r.map_err(|e| match (e, self.rd.source_mut().last) {
            // (Not read: says which block itself.)
            (ltoarc_format::Error::Io(why), _) => anyhow!(why),
            (e, Some(block)) => {
                let why = format!("block {block} is damaged: {e}");
                self.damaged = Some((block, why.clone()));
                anyhow!(why)
            }
            (e, None) => e.into(),
        })
    }
}

fn decode(body: &[u8], rt: u16) -> Result<Body> {
    let raw = |h: &ChunkHeader, stored: &[u8]| match h.codec {
        codec::STORED => Ok(stored.to_vec()),
        codec::ZSTD => Ok(zstd::bulk::decompress(stored, h.raw_len as usize)?),
        other => bail!("unknown codec {other}"),
    };
    match rt {
        rtype::PACK => {
            let (h, members, stored) = decode_pack(body)?;
            Ok(Body::Pack(raw(&h, stored)?, members))
        }
        rtype::CHUNK => {
            let h = ChunkHeader::decode(body)?;
            let data = raw(&h, &body[CHUNK_HEADER_LEN..])?;
            Ok(Body::Chunk(h, data))
        }
        other => bail!("expected file data, found record type {other}"),
    }
}

/// Piece `p`'s bytes out of its record and the file offset they go to, checked against tape
/// and catalog.
fn piece_data<'a>(p: &Piece, body: &'a Body) -> Result<(u64, &'a [u8])> {
    let block = p.placement.block;
    match body {
        Body::Pack(raw, members) => {
            let off = p.chunk.pack_offset.ok_or_else(|| anyhow!("catalog expects a chunk but tape holds a pack at block {block}"))?;
            let m = members
                .iter()
                .find(|m| m.object as i64 == p.obj_seq)
                .ok_or_else(|| anyhow!("pack at block {block} has no member for object {}", p.obj_seq))?;
            if m.offset as i64 != off || m.len as i64 != p.chunk.raw_len {
                bail!("pack member for object {} disagrees with the catalog", p.obj_seq);
            }
            let data = m.offset.checked_add(m.len).and_then(|end| raw.get(m.offset as usize..end as usize)).ok_or_else(|| anyhow!("pack member outside the pack"))?;
            if blake3::hash(data).as_bytes().as_slice() != m.blake3.as_slice() || m.blake3 != p.chunk.blake3 {
                bail!("packed data at block {block} fails its BLAKE3 check");
            }
            Ok((0, data))
        }
        Body::Chunk(h, data) => {
            if h.object as i64 != p.obj_seq || h.seq as i64 != p.chunk.seq {
                bail!("chunk at block {block} belongs to object {} seq {}, expected {} seq {}", h.object, h.seq, p.obj_seq, p.chunk.seq);
            }
            if blake3::hash(data).as_bytes() != &h.blake3 || h.blake3.as_slice() != p.chunk.blake3.as_slice() {
                bail!("chunk {} at block {block} fails its BLAKE3 check", p.chunk.seq);
            }
            Ok((h.offset, data))
        }
    }
}
