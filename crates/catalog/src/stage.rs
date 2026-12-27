//! A session's rows until its cartridge is finished.
//!
//! Writing (or scanning) a cartridge takes hours, and SQLite has one writer at a time. So the
//! rows of a session go to a file of their own first, beside the catalog, and move into the
//! catalog in one short transaction when the cartridge is finished ([`Catalog::merge`]). Until
//! then the catalog says nothing about them, as it should: after a crash, what reached the
//! tape is read back from there (FORMAT.md §9).
//!
//! Rows wait under ids of their own (from [`LOCAL`] up). [`Catalog`] takes either kind of id
//! and knows where each of them went, so callers keep using the ids they were given.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};

use crate::archive::{chunk_row, object_row, CHUNK_COLS, OBJECT_COLS};
use crate::{Catalog, ChunkRow, Error, ObjectRow, Placement, Result, SessionRow, BUSY_TIMEOUT};

/// Ids from here up are those of rows not in the catalog yet.
pub(crate) const LOCAL: i64 = 1 << 62;
/// Each stage numbers its rows in a range of its own.
const STAGE_BITS: u32 = 40;
/// How long a merge waits for another process's transaction. By then the data is on tape, and
/// giving up means reading it back from there.
const MERGE_WAIT: Duration = Duration::from_secs(3600);

const SCHEMA: &str = "
    CREATE TABLE paths (id INTEGER PRIMARY KEY, parent INTEGER NOT NULL, name BLOB NOT NULL);
    CREATE UNIQUE INDEX paths_by_parent ON paths(parent, name);
    -- Where the paths above went (during a merge).
    CREATE TABLE path_ids (id INTEGER PRIMARY KEY, real INTEGER NOT NULL);
    CREATE TABLE objects (
        id INTEGER PRIMARY KEY, session_id INTEGER NOT NULL, path_id INTEGER NOT NULL, seq INTEGER NOT NULL,
        kind TEXT NOT NULL, mode INTEGER NOT NULL, uid INTEGER NOT NULL, gid INTEGER NOT NULL, user TEXT, grp TEXT,
        size INTEGER NOT NULL, mtime_ns INTEGER NOT NULL, atime_ns INTEGER NOT NULL, ctime_ns INTEGER NOT NULL,
        dev INTEGER NOT NULL, ino INTEGER NOT NULL, nlink INTEGER NOT NULL, rdev INTEGER NOT NULL,
        target BLOB, xattrs BLOB, extents BLOB, status TEXT NOT NULL, data_from INTEGER
    );
    CREATE TABLE object_hashes (object_id INTEGER NOT NULL, type INTEGER NOT NULL, digest BLOB NOT NULL, PRIMARY KEY (object_id, type)) WITHOUT ROWID;
    CREATE TABLE chunks (
        id INTEGER PRIMARY KEY, object_id INTEGER NOT NULL, seq INTEGER NOT NULL, offset INTEGER NOT NULL,
        raw_len INTEGER NOT NULL, stored_len INTEGER NOT NULL, codec INTEGER NOT NULL, blake3 BLOB NOT NULL,
        pack_offset INTEGER, UNIQUE (object_id, seq)
    );
    CREATE TABLE placements (
        chunk_id INTEGER NOT NULL, copy INTEGER NOT NULL, volume_id INTEGER NOT NULL, partition INTEGER NOT NULL,
        block INTEGER NOT NULL, offset INTEGER NOT NULL, stored_len INTEGER, PRIMARY KEY (chunk_id, copy)
    ) WITHOUT ROWID;
    -- Changes to objects that are in the catalog already.
    CREATE TABLE new_status (object_id INTEGER PRIMARY KEY, status TEXT NOT NULL, size INTEGER NOT NULL);
    CREATE TABLE new_xattrs (object_id INTEGER PRIMARY KEY, xattrs BLOB);
    CREATE TABLE dropped (object_id INTEGER NOT NULL, copy INTEGER NOT NULL, PRIMARY KEY (object_id, copy)) WITHOUT ROWID;
    -- Objects whose data is not all on finished cartridges (during a merge).
    CREATE TABLE unsettled (object_id INTEGER PRIMARY KEY, open INTEGER NOT NULL);
";

/// Rows `lo..hi` of a stage went into the catalog as `real` and up.
#[derive(Debug, Clone, Copy)]
struct Range {
    lo: i64,
    hi: i64,
    real: i64,
}

/// Where merged rows went, for as long as the catalog is open.
#[derive(Debug, Default)]
pub(crate) struct Moved {
    sessions: Vec<Range>,
    objects: Vec<Range>,
    chunks: Vec<Range>,
}

fn real(ranges: &[Range], id: i64) -> i64 {
    if id < LOCAL {
        return id;
    }
    ranges.iter().rev().find(|r| (r.lo..r.hi).contains(&id)).map_or(id, |r| id - r.lo + r.real)
}

/// Lengths of the lists a merge adds to, to take back what a failed one added.
#[derive(Debug, Clone, Copy)]
struct Marks {
    sessions: usize,
    objects: usize,
    chunks: usize,
    paths: usize,
}

/// The part of a session on one cartridge, as it is recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    pub session_id: i64,
    pub volume_id: i64,
    pub copy: i64,
    pub seq: i64,
}

/// What a merge found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Merged {
    /// The copy the part is recorded as: another than asked for when the session has that
    /// part, or data of that copy, on another cartridge already (two copies made at the same
    /// time, or one made again after a crash).
    pub copy: i64,
    /// Files stored by reference whose data went from the catalog meanwhile (its session was
    /// removed); they are recorded as `lost`, so the next session saves them again.
    pub lost: Vec<Vec<u8>>,
}

pub(crate) struct Stage {
    conn: Connection,
    path: PathBuf,
    /// Locked for as long as the stage lives, so nobody takes its file for a leftover.
    _lock: File,
    base: i64,
    next_path: Cell<i64>,
    next_object: Cell<i64>,
    next_chunk: Cell<i64>,
    session: RefCell<Option<SessionRow>>,
    /// Ids in the catalog of the paths merged so far, in order.
    paths: RefCell<Vec<i64>>,
    by_seq: Cell<bool>,
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn next(c: &Cell<i64>) -> i64 {
    let id = c.get();
    c.set(id + 1);
    id
}

/// Lock `f` for this process, if nobody else has.
fn lock(f: &File) -> bool {
    use std::os::fd::AsRawFd;
    // SAFETY: flock on a file descriptor that is open for the duration of the call.
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Remove the stages of processes that were killed.
fn sweep(dir: &Path, prefix: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        // One just made may not be locked yet.
        let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(60));
        if old && e.file_name().to_str().is_some_and(|n| n.starts_with(prefix)) && File::open(e.path()).is_ok_and(|f| lock(&f)) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Settings for a database nobody needs after a crash.
fn throwaway(conn: &Connection, schema: &str) -> Result<()> {
    conn.query_row(&format!("PRAGMA {schema}.journal_mode = MEMORY"), [], |_| Ok(()))?;
    conn.execute_batch(&format!("PRAGMA {schema}.synchronous = OFF; PRAGMA {schema}.cache_size = -65536;"))?;
    Ok(())
}

impl Stage {
    /// A stage in a new file beside `catalog` (or with the temporary files, for a catalog in
    /// memory or in a folder that cannot be written).
    fn create(catalog: Option<&Path>, serial: i64) -> Result<Stage> {
        use std::os::unix::fs::OpenOptionsExt;
        let name = catalog.and_then(|p| p.file_name()).map_or("ltoarc".into(), |n| n.to_string_lossy().into_owned());
        let prefix = format!("{name}.stage-");
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let file = format!("{prefix}{}-{serial}-{nanos:x}", std::process::id());
        let mut made = None;
        let beside = catalog.map(|p| p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_path_buf());
        for dir in beside.into_iter().chain([std::env::temp_dir()]) {
            sweep(&dir, &prefix);
            let path = dir.join(&file);
            // It names the files being saved, whoever may read the folder.
            match File::options().read(true).write(true).create_new(true).mode(0o600).open(&path) {
                Ok(f) => {
                    made = Some(Ok((path, f)));
                    break;
                }
                Err(e) => made = Some(Err(e)),
            }
        }
        let (path, f) = made.expect("a folder was tried")?;
        lock(&f);
        let conn = Connection::open(&path)?;
        throwaway(&conn, "main")?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch("BEGIN")?;
        let base = LOCAL + (serial << STAGE_BITS);
        Ok(Stage {
            conn,
            path,
            _lock: f,
            base,
            next_path: Cell::new(base),
            next_object: Cell::new(base),
            next_chunk: Cell::new(base),
            session: RefCell::new(None),
            paths: RefCell::new(Vec::new()),
            by_seq: Cell::new(false),
        })
    }

    pub(crate) fn create_session(&self, s: &SessionRow) -> i64 {
        *self.session.borrow_mut() = Some(s.clone());
        self.base
    }

    /// Where path `id` is now: in the catalog, or still here.
    pub(crate) fn real_path(&self, id: i64) -> i64 {
        if id < LOCAL {
            return id;
        }
        usize::try_from(id - self.base).ok().and_then(|i| self.paths.borrow().get(i).copied()).unwrap_or(id)
    }

    pub(crate) fn path_child(&self, parent: i64, name: &[u8]) -> Result<i64> {
        let mut st = self.conn.prepare_cached("SELECT id FROM paths WHERE parent = ?1 AND name = ?2")?;
        if let Some(id) = st.query_row(params![parent, name], |r| r.get(0)).optional()? {
            return Ok(id);
        }
        let id = next(&self.next_path);
        self.conn.prepare_cached("INSERT INTO paths (id, parent, name) VALUES (?1, ?2, ?3)")?.execute(params![id, parent, name])?;
        Ok(id)
    }

    pub(crate) fn insert_object(&self, o: &ObjectRow) -> Result<i64> {
        let id = next(&self.next_object);
        self.conn
            .prepare_cached(
                "INSERT INTO objects (id, session_id, path_id, seq, kind, mode, uid, gid, user, grp, size, mtime_ns,
                    atime_ns, ctime_ns, dev, ino, nlink, rdev, target, xattrs, extents, status, data_from)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
            )?
            .execute(params![
                id,
                o.session_id,
                self.real_path(o.path_id),
                o.seq,
                o.kind,
                o.mode,
                o.uid,
                o.gid,
                o.user,
                o.grp,
                o.size,
                o.mtime_ns,
                o.atime_ns,
                o.ctime_ns,
                o.dev,
                o.ino,
                o.nlink,
                o.rdev,
                o.target,
                o.xattrs,
                o.extents,
                o.status,
                o.data_from
            ])?;
        Ok(id)
    }

    pub(crate) fn set_object_status(&self, id: i64, status: &str, size: i64) -> Result<()> {
        let sql = if id >= LOCAL {
            "UPDATE objects SET status = ?2, size = ?3 WHERE id = ?1"
        } else {
            "INSERT OR REPLACE INTO new_status (object_id, status, size) VALUES (?1, ?2, ?3)"
        };
        self.conn.prepare_cached(sql)?.execute(params![id, status, size])?;
        Ok(())
    }

    pub(crate) fn set_object_xattrs(&self, id: i64, xattrs: Option<&[u8]>) -> Result<()> {
        let sql = if id >= LOCAL {
            "UPDATE objects SET xattrs = ?2 WHERE id = ?1"
        } else {
            "INSERT OR REPLACE INTO new_xattrs (object_id, xattrs) VALUES (?1, ?2)"
        };
        self.conn.prepare_cached(sql)?.execute(params![id, xattrs])?;
        Ok(())
    }

    /// `o` from the catalog, with the changes waiting here.
    pub(crate) fn overlay(&self, mut o: ObjectRow) -> Result<ObjectRow> {
        let status = self.conn.prepare_cached("SELECT status, size FROM new_status WHERE object_id = ?1")?.query_row([o.id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        if let Some((status, size)) = status {
            (o.status, o.size) = (status, size);
        }
        if let Some(x) = self.conn.prepare_cached("SELECT xattrs FROM new_xattrs WHERE object_id = ?1")?.query_row([o.id], |r| r.get(0)).optional()? {
            o.xattrs = x;
        }
        Ok(o)
    }

    pub(crate) fn object(&self, id: i64) -> Result<Option<ObjectRow>> {
        Ok(self.conn.prepare_cached(&format!("SELECT {OBJECT_COLS} FROM objects o WHERE o.id = ?1"))?.query_row([id], object_row).optional()?)
    }

    pub(crate) fn object_by_seq(&self, session_id: i64, seq: i64) -> Result<Option<ObjectRow>> {
        // Only a scan asks for this.
        if !self.by_seq.replace(true) {
            self.conn.execute_batch("CREATE INDEX IF NOT EXISTS objects_by_session ON objects(session_id, seq)")?;
        }
        Ok(self
            .conn
            .prepare_cached(&format!("SELECT {OBJECT_COLS} FROM objects o WHERE o.session_id = ?1 AND o.seq = ?2"))?
            .query_row(params![session_id, seq], object_row)
            .optional()?)
    }

    /// `rivals`: the other hash types of the same profile, of which an object keeps one.
    pub(crate) fn insert_hash(&self, object_id: i64, htype: i64, rivals: &[i64], digest: &rusqlite::types::Value) -> Result<()> {
        for t in rivals {
            self.conn.prepare_cached("DELETE FROM object_hashes WHERE object_id = ?1 AND type = ?2")?.execute([object_id, *t])?;
        }
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO object_hashes (object_id, type, digest) VALUES (?1, ?2, ?3)")?
            .execute(params![object_id, htype, digest])?;
        Ok(())
    }

    pub(crate) fn insert_chunk(&self, c: &ChunkRow, object_id: i64) -> Result<i64> {
        let id = next(&self.next_chunk);
        self.conn
            .prepare_cached(
                "INSERT INTO chunks (id, object_id, seq, offset, raw_len, stored_len, codec, blake3, pack_offset)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )?
            .execute(params![id, object_id, c.seq, c.offset, c.raw_len, c.stored_len, c.codec, c.blake3, c.pack_offset])?;
        Ok(id)
    }

    pub(crate) fn insert_placement(&self, p: &Placement, chunk_id: i64) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO placements (chunk_id, copy, volume_id, partition, block, offset, stored_len)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(params![chunk_id, p.copy, p.volume_id, p.partition, p.block, p.offset, p.stored_len])?;
        Ok(())
    }

    pub(crate) fn chunk(&self, object_id: i64, seq: i64) -> Result<Option<ChunkRow>> {
        let sql = format!("SELECT {CHUNK_COLS} FROM chunks c WHERE c.object_id = ?1 AND c.seq = ?2");
        Ok(self.conn.prepare_cached(&sql)?.query_row([object_id, seq], chunk_row).optional()?)
    }

    pub(crate) fn is_placed(&self, chunk_id: i64) -> Result<bool> {
        Ok(self.conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM placements WHERE chunk_id = ?1)")?.query_row([chunk_id], |r| r.get(0))?)
    }

    /// (id, offset, length) of the object's chunks waiting here.
    pub(crate) fn chunk_ranges(&self, object_id: i64) -> Result<Vec<(i64, i64, i64)>> {
        let mut st = self.conn.prepare_cached("SELECT id, offset, raw_len FROM chunks WHERE object_id = ?1")?;
        Ok(st.query_map([object_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Forget where copy `copy` of an object lies: `chunks` are its chunks in the catalog.
    /// `kept`: those on finished cartridges stay.
    pub(crate) fn drop_placements(&self, object_id: i64, copy: i64, chunks: &[i64], kept: bool) -> Result<()> {
        for c in chunks {
            self.conn.prepare_cached("DELETE FROM placements WHERE chunk_id = ?1 AND copy = ?2")?.execute([*c, copy])?;
        }
        self.conn
            .prepare_cached("DELETE FROM placements WHERE copy = ?2 AND chunk_id IN (SELECT id FROM chunks WHERE object_id = ?1)")?
            .execute([object_id, copy])?;
        if kept {
            return Ok(());
        }
        // Those of its parts on finished cartridges go with the next merge.
        self.conn.prepare_cached("INSERT OR IGNORE INTO dropped (object_id, copy) VALUES (?1, ?2)")?.execute([object_id, copy])?;
        Ok(())
    }
}

/// A session being staged ([`Catalog::stage`]). What was not merged by the time it is dropped
/// is forgotten, and a merge not committed is undone.
#[must_use]
pub struct Staging<'a>(&'a Catalog);

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        if self.0.in_transaction() {
            let _ = self.0.rollback();
        }
        self.0.stages.borrow_mut().pop();
    }
}

impl Catalog {
    /// From here on, keep the rows of the session being written (sessions, paths, objects,
    /// hashes, chunks and placements) apart, until [`Catalog::merge`]. Everything else goes to
    /// the catalog at once, as always. Stages nest: a cartridge may need recovering in the
    /// middle of a session.
    pub fn stage(&self) -> Result<Staging<'_>> {
        if self.in_transaction() {
            return Err(Error::Invalid("a session cannot be staged inside a transaction".into()));
        }
        let serial = self.serial.replace(self.serial.get() + 1);
        let path = self.conn.path().filter(|p| !p.is_empty()).map(PathBuf::from);
        let stage = Stage::create(path.as_deref(), serial)?;
        self.stages.borrow_mut().push(stage);
        Ok(Staging(self))
    }

    /// Run `f` on the stage rows go to now. None when they go to the catalog itself.
    pub(crate) fn staged<R>(&self, f: impl FnOnce(&Stage) -> Result<R>) -> Option<Result<R>> {
        if self.merging.get().is_some() {
            return None;
        }
        self.stages.borrow().last().map(f)
    }

    /// The catalog's id of a session that was staged and merged (others are as given).
    pub fn real_session(&self, id: i64) -> i64 {
        real(&self.moved.borrow().sessions, id)
    }

    pub(crate) fn real_object(&self, id: i64) -> i64 {
        real(&self.moved.borrow().objects, id)
    }

    pub(crate) fn real_chunk(&self, id: i64) -> i64 {
        real(&self.moved.borrow().chunks, id)
    }

    /// The copy number to record `part` as: its own, or a free one when the session has that
    /// part, or some of the same data as that copy, elsewhere already. For a merge, once the
    /// staged placements name the catalog's chunks.
    fn free_copy(&self, session_id: i64, part: &Part) -> Result<i64> {
        let sql = "SELECT CASE WHEN EXISTS (SELECT 1 FROM main.session_volumes WHERE session_id = ?1 AND copy = ?2 AND seq = ?3)
                       OR EXISTS (SELECT 1 FROM stage.placements p CROSS JOIN main.placements m ON m.chunk_id = p.chunk_id AND m.copy = p.copy
                                  WHERE p.volume_id = ?4 AND p.copy = ?2 AND m.volume_id != ?4)
                     THEN (SELECT MAX(copy) + 1 FROM main.session_volumes WHERE session_id = ?1) ELSE ?2 END";
        Ok(self.conn.query_row(sql, [session_id, part.copy, part.seq, part.volume_id], |r| r.get(0))?)
    }

    /// The cartridge of `part` is finished: move the staged rows into the catalog. This opens
    /// a transaction for the caller to record the part itself in, and to [`Catalog::commit`].
    ///
    /// Placements on cartridges still being written (by the session's other drives) stay
    /// behind. Objects whose data is not all on finished cartridges are in the catalog as
    /// `truncated` until it is; so are those in `open`, which are still being written (with
    /// the size of what is there).
    pub fn merge(&self, part: &Part, open: &[i64]) -> Result<Merged> {
        if self.in_transaction() {
            return Err(Error::Invalid("a merge needs a transaction of its own".into()));
        }
        let marks = {
            let stages = self.stages.borrow();
            let st = stages.last().ok_or_else(|| Error::Invalid("no session is staged".into()))?;
            let path = st.path.to_str().ok_or_else(|| Error::Invalid("the catalog's folder is not UTF-8".into()))?;
            st.conn.execute_batch("COMMIT")?;
            self.conn.execute("ATTACH DATABASE ?1 AS stage", [path])?;
            let m = self.moved.borrow();
            Marks { sessions: m.sessions.len(), objects: m.objects.len(), chunks: m.chunks.len(), paths: st.paths.borrow().len() }
        };
        let begun = throwaway(&self.conn, "stage").and_then(|()| {
            // A merge touches index pages all over the catalog.
            self.conn.execute_batch("PRAGMA main.cache_size = -262144")?;
            self.conn.busy_timeout(MERGE_WAIT)?;
            let r = self.conn.execute_batch("BEGIN IMMEDIATE");
            self.conn.busy_timeout(BUSY_TIMEOUT)?;
            Ok(r?)
        });
        self.merging.set(Some(Merge(marks)));
        let r = begun.and_then(|()| self.merge_rows(part, open));
        if r.is_err() {
            let _ = self.rollback();
        }
        r
    }

    fn merge_rows(&self, part: &Part, open: &[i64]) -> Result<Merged> {
        let stages = self.stages.borrow();
        let st = stages.last().expect("merge checked");
        let c = &self.conn;
        // The session.
        let session = self.real_session(part.session_id);
        let session = if session >= LOCAL {
            let mut row = st.session.borrow().clone().ok_or_else(|| Error::Invalid("the session is not staged".into()))?;
            if let Some(p) = row.parent_id {
                row.parent_id = c.query_row("SELECT id FROM sessions WHERE id = ?1", [p], |r| r.get(0)).optional()?;
            }
            let id = self.insert_session(&row)?;
            self.moved.borrow_mut().sessions.push(Range { lo: session, hi: session + 1, real: id });
            id
        } else {
            if !c.query_row("SELECT EXISTS (SELECT 1 FROM sessions WHERE id = ?1)", [session], |r| r.get::<_, bool>(0))? {
                return Err(Error::Invalid("the session was removed from the catalog while this part of it was written".into()));
            }
            session
        };

        // Paths: another process may have added the same ones meanwhile.
        {
            let mut paths = st.paths.borrow_mut();
            let mut from = c.prepare("SELECT id, parent, name FROM stage.paths ORDER BY id")?;
            let mut to = c.prepare("INSERT INTO stage.path_ids (id, real) VALUES (?1, ?2)")?;
            let mut rows = from.query([])?;
            while let Some(r) = rows.next()? {
                let (id, parent): (i64, i64) = (r.get(0)?, r.get(1)?);
                let parent = if parent >= LOCAL { paths[(parent - st.base) as usize] } else { parent };
                let real = self.catalog_child(parent, r.get_ref(2)?.as_blob().map_err(rusqlite::Error::from)?)?;
                debug_assert_eq!(paths.len() as i64, id - st.base);
                paths.push(real);
                to.execute([id, real])?;
            }
        }

        // Objects and chunks keep their order, from the first free id on.
        let (objects, object_from) = self.range("objects")?;
        let lost: Vec<i64> = c
            .prepare(
                "SELECT COALESCE(p.real, o.path_id) FROM stage.objects o LEFT JOIN stage.path_ids p ON p.id = o.path_id
                 WHERE o.data_from IS NOT NULL AND NOT EXISTS (SELECT 1 FROM main.objects d WHERE d.id = o.data_from AND d.status != 'lost')",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        c.execute(
            "INSERT INTO main.objects (id, session_id, path_id, seq, kind, mode, uid, gid, user, grp, size, mtime_ns, atime_ns,
                                       ctime_ns, dev, ino, nlink, rdev, target, xattrs, extents, status, data_from)
             SELECT o.id - ?1 + ?2, ?3, COALESCE(p.real, o.path_id), o.seq, o.kind, o.mode, o.uid, o.gid, o.user, o.grp, o.size,
                    o.mtime_ns, o.atime_ns, o.ctime_ns, o.dev, o.ino, o.nlink, o.rdev, o.target, o.xattrs, o.extents,
                    CASE WHEN o.data_from IS NOT NULL AND (d.id IS NULL OR d.status = 'lost') THEN 'lost' ELSE o.status END, d.id
             FROM stage.objects o LEFT JOIN stage.path_ids p ON p.id = o.path_id LEFT JOIN main.objects d ON d.id = o.data_from
             ORDER BY o.id",
            params![objects.lo, objects.real, session],
        )?;
        let (chunks, _) = self.range("chunks")?;
        c.execute(
            "INSERT INTO main.chunks (id, object_id, seq, offset, raw_len, stored_len, codec, blake3, pack_offset)
             SELECT id - ?1 + ?2, CASE WHEN object_id >= ?5 THEN object_id - ?3 + ?4 ELSE object_id END,
                    seq, offset, raw_len, stored_len, codec, blake3, pack_offset
             FROM stage.chunks ORDER BY id",
            params![chunks.lo, chunks.real, objects.lo, objects.real, LOCAL],
        )?;
        {
            let mut m = self.moved.borrow_mut();
            m.objects.push(objects);
            m.chunks.push(chunks);
        }

        // Where the finished cartridge has them; the rest waits under the chunks' new ids.
        c.execute("UPDATE stage.placements SET chunk_id = chunk_id - ?1 + ?2 WHERE chunk_id >= ?3", params![chunks.lo, chunks.real, LOCAL])?;
        let copy = self.free_copy(session, part)?;
        if copy != part.copy {
            c.execute("UPDATE stage.placements SET copy = ?3 WHERE volume_id = ?1 AND copy = ?2", [part.volume_id, part.copy, copy])?;
        }
        c.execute(
            "DELETE FROM main.placements WHERE (chunk_id, copy) IN
               (SELECT k.id, CASE WHEN d.copy = ?1 THEN ?2 ELSE d.copy END FROM stage.dropped d JOIN main.chunks k ON k.object_id = d.object_id)",
            [part.copy, copy],
        )?;
        c.execute(
            "INSERT OR REPLACE INTO main.placements (chunk_id, copy, volume_id, partition, block, offset, stored_len)
             SELECT chunk_id, copy, volume_id, partition, block, offset, stored_len FROM stage.placements
             WHERE volume_id = ?1 AND EXISTS (SELECT 1 FROM main.chunks k WHERE k.id = chunk_id) ORDER BY chunk_id, copy",
            [part.volume_id],
        )?;
        c.execute("DELETE FROM stage.placements WHERE volume_id = ?1", [part.volume_id])?;

        // Hashes; an object that was in the catalog keeps one per profile there too.
        c.execute(
            "DELETE FROM main.object_hashes WHERE (object_id, type) IN
               (SELECT h.object_id, t.id FROM stage.object_hashes h JOIN main.hash_types n ON n.id = h.type
                  JOIN main.hash_types t ON t.profile = n.profile WHERE h.object_id < ?1)",
            [LOCAL],
        )?;
        c.execute(
            "INSERT INTO main.object_hashes (object_id, type, digest)
             SELECT CASE WHEN object_id >= ?3 THEN object_id - ?1 + ?2 ELSE object_id END AS id, type, digest
             FROM stage.object_hashes ORDER BY id, type",
            params![objects.lo, objects.real, LOCAL],
        )?;

        // Statuses wait until the data they speak of is on finished cartridges.
        for id in open {
            c.execute("INSERT OR IGNORE INTO stage.unsettled (object_id, open) VALUES (?1, 1)", [self.real_object(*id)])?;
        }
        c.execute(
            "INSERT OR IGNORE INTO stage.unsettled (object_id, open)
             SELECT k.object_id, 0 FROM stage.placements p JOIN main.chunks k ON k.id = p.chunk_id
             WHERE NOT EXISTS (SELECT 1 FROM main.placements m WHERE m.chunk_id = p.chunk_id)",
            [],
        )?;
        c.execute_batch(
            "INSERT OR IGNORE INTO stage.new_status (object_id, status, size)
               SELECT o.id, o.status, o.size FROM stage.unsettled u JOIN main.objects o ON o.id = u.object_id;
             UPDATE main.objects SET status = 'truncated' WHERE id IN (SELECT object_id FROM stage.unsettled);
             UPDATE main.objects SET size = (SELECT COALESCE(MAX(k.offset + k.raw_len), 0) FROM main.chunks k
                 WHERE k.object_id = main.objects.id AND EXISTS (SELECT 1 FROM main.placements m WHERE m.chunk_id = k.id))
               WHERE id IN (SELECT object_id FROM stage.unsettled WHERE open);
             UPDATE main.objects SET (status, size) = (SELECT n.status, n.size FROM stage.new_status n WHERE n.object_id = main.objects.id)
               WHERE id IN (SELECT object_id FROM stage.new_status WHERE object_id NOT IN (SELECT object_id FROM stage.unsettled));
             DELETE FROM stage.new_status WHERE object_id NOT IN (SELECT object_id FROM stage.unsettled);
             UPDATE main.objects SET xattrs = (SELECT n.xattrs FROM stage.new_xattrs n WHERE n.object_id = main.objects.id)
               WHERE id IN (SELECT object_id FROM stage.new_xattrs);",
        )?;

        // Retention, not knowing of this session, may have given up a cartridge that holds
        // data it refers to: that one is needed after all.
        c.execute(
            "UPDATE main.volumes SET state = 'full' WHERE state = 'expired' AND id IN
               (SELECT m.volume_id FROM main.objects o CROSS JOIN main.chunks k ON k.object_id = o.data_from
                  CROSS JOIN main.placements m ON m.chunk_id = k.id
                WHERE o.id >= ?1 AND o.data_from IS NOT NULL)",
            [object_from],
        )?;
        c.execute_batch(
            "DELETE FROM stage.paths; DELETE FROM stage.path_ids; DELETE FROM stage.objects; DELETE FROM stage.object_hashes;
             DELETE FROM stage.chunks; DELETE FROM stage.new_xattrs; DELETE FROM stage.dropped; DELETE FROM stage.unsettled;",
        )?;
        let names = self.full_paths(lost.iter().copied())?;
        Ok(Merged { copy, lost: lost.iter().filter_map(|p| names.get(p).cloned()).collect() })
    }

    /// The staged ids of `table`, and where they go: after the last id in the catalog.
    fn range(&self, table: &str) -> Result<(Range, i64)> {
        let (lo, hi) = self.conn.query_row(&format!("SELECT COALESCE(MIN(id), 0), COALESCE(MAX(id), -1) + 1 FROM stage.{table}"), [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let real: i64 = self.conn.query_row(&format!("SELECT COALESCE(MAX(id), 0) + 1 FROM main.{table}"), [], |r| r.get(0))?;
        Ok((Range { lo, hi, real }, real))
    }

    /// The transaction of a merge has ended: go on staging (after a failed one, only to the
    /// end of the [`Staging`]).
    pub(crate) fn end_merge(&self, done: bool) {
        let Some(Merge(marks)) = self.merging.take() else { return };
        let _ = self.conn.execute_batch("DETACH DATABASE stage; PRAGMA main.cache_size = -2000");
        let stages = self.stages.borrow();
        let Some(st) = stages.last() else { return };
        if !done {
            let mut m = self.moved.borrow_mut();
            m.sessions.truncate(marks.sessions);
            m.objects.truncate(marks.objects);
            m.chunks.truncate(marks.chunks);
            st.paths.borrow_mut().truncate(marks.paths);
        }
        let _ = st.conn.execute_batch("BEGIN");
    }
}

/// A merge under way.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Merge(Marks);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HashRow, SessionVolume, View, ROOT_PATH};

    struct Env {
        dir: tempfile::TempDir,
        c: Catalog,
        lib: i64,
    }

    impl Env {
        fn new() -> Env {
            let dir = tempfile::tempdir().unwrap();
            let c = Catalog::open(&dir.path().join("c.db")).unwrap();
            let row = crate::LibraryRow {
                id: 0,
                name: String::new(),
                serial: "L".into(),
                backend: "sim".into(),
                location: "/".into(),
                vendor: "v".into(),
                product: "p".into(),
                revision: "r".into(),
                slots: 4,
                ie_slots: 0,
                bays: 2,
                slot_base: Some(0x1000),
                ie_base: None,
                bay_base: Some(0x100),
                last_seen: 0,
            };
            let lib = c.upsert_library(&row, "lib1").unwrap().id;
            Env { dir, c, lib }
        }

        /// The catalog as another process has it open.
        fn other(&self) -> Catalog {
            Catalog::open(&self.dir.path().join("c.db")).unwrap()
        }

        fn volume(&self, barcode: &str, slot: i64) -> i64 {
            self.c.volume_seen(barcode, Some("LTO-8"), "data", self.lib, 0x1000 + slot).unwrap().0.id
        }

        fn stages(&self) -> usize {
            std::fs::read_dir(self.dir.path()).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".stage-")).count()
        }
    }

    fn session(uuid: &str, started: i64) -> SessionRow {
        SessionRow { uuid: uuid.into(), level: "full".into(), started, status: "partial".into(), host: "h".into(), sources: "[]".into(), ..Default::default() }
    }

    fn file(session_id: i64, path_id: i64, seq: i64, size: i64) -> ObjectRow {
        ObjectRow { session_id, path_id, seq, kind: "file".into(), size, status: "ok".into(), ..Default::default() }
    }

    fn chunk(object_id: i64, seq: i64) -> ChunkRow {
        ChunkRow { object_id, seq, offset: seq * 10, raw_len: 10, stored_len: 10, blake3: vec![seq as u8; 32], ..Default::default() }
    }

    fn at(chunk_id: i64, copy: i64, volume_id: i64, block: i64) -> Placement {
        Placement { chunk_id, copy, volume_id, partition: 0, block, offset: 0, stored_len: None }
    }

    /// Record a finished cartridge, as a backup does.
    fn finish(c: &Catalog, part: Part, open: &[i64]) -> Merged {
        let m = c.merge(&part, open).unwrap();
        c.add_session_volume(&SessionVolume { session_id: part.session_id, copy: m.copy, seq: part.seq, volume_id: part.volume_id, ..Default::default() }).unwrap();
        c.commit().unwrap();
        m
    }

    fn status(c: &Catalog, id: i64) -> (String, i64) {
        let o = c.object(id).unwrap().unwrap();
        (o.status, o.size)
    }

    /// Another process writes to the catalog while a session is staged, the same paths
    /// included; ids given before a merge work after it.
    #[test]
    fn others_write_while_a_session_is_staged() {
        let e = Env::new();
        let (v1, v2) = (e.volume("V1", 0), e.volume("V2", 1));
        let known = e.c.intern_path(b"/data").unwrap();
        let other = e.other();
        let staging = e.c.stage().unwrap();
        let sid = e.c.create_session(&session("u1", 100)).unwrap();
        let sub = e.c.intern_path(b"/data/sub").unwrap();
        let (a, b) = (e.c.path_child(sub, b"a").unwrap(), e.c.path_child(sub, b"b").unwrap());
        assert_eq!(e.c.path_child(sub, b"a").unwrap(), a);
        assert_eq!(e.c.intern_path(b"/data").unwrap(), known);
        let oa = e.c.insert_object(&file(sid, a, 1, 0)).unwrap();
        let ca = e.c.insert_chunk(&chunk(oa, 0)).unwrap();
        e.c.insert_placement(&at(ca, 1, v1, 5)).unwrap();
        e.c.insert_hash(oa, &HashRow { profile: "blake3".into(), kind: "content".into(), algo: "blake3".into(), digest: "ab".into() }).unwrap();
        e.c.set_object_status(oa, "ok", 10).unwrap();
        assert_eq!(e.c.object_by_seq(sid, 1).unwrap().unwrap().size, 10);
        let ob = e.c.insert_object(&file(sid, b, 2, 0)).unwrap();
        let cb = e.c.insert_chunk(&chunk(ob, 0)).unwrap();
        e.c.insert_placement(&at(cb, 1, v1, 6)).unwrap();

        // Meanwhile: a robot move, a session of its own, a path both have.
        other.log_event("move", "V9", "slot 1 -> drive 0").unwrap();
        other.begin().unwrap();
        let theirs = other.create_session(&session("u0", 90)).unwrap();
        let shared = other.intern_path(b"/data/sub/a").unwrap();
        let o0 = other.insert_object(&file(theirs, shared, 1, 3)).unwrap();
        other.commit().unwrap();
        assert_eq!(other.sessions().unwrap().len(), 1, "a staged session is not in the catalog");

        // The first cartridge is full in the middle of b.
        finish(&e.c, Part { session_id: sid, volume_id: v1, copy: 1, seq: 1 }, &[ob]);
        let real = e.c.real_session(sid);
        assert!(real < LOCAL);
        assert_eq!(other.session("u1").unwrap().unwrap().id, real);
        assert_eq!(other.lookup_path(b"/data/sub/a").unwrap(), Some(shared));
        assert_eq!(status(&e.c, oa), ("ok".into(), 10));
        assert_eq!(other.latest(shared, View::default()).unwrap().unwrap().session_id, real);
        assert_eq!(other.object(o0).unwrap().unwrap().size, 3);
        let in_other = other.object_by_seq(real, 2).unwrap().unwrap();
        assert_eq!(in_other.status, "truncated", "b has more to come");

        // It ends on the second, with ids from before the merge.
        let cb2 = e.c.insert_chunk(&chunk(ob, 1)).unwrap();
        e.c.insert_placement(&at(cb2, 1, v2, 3)).unwrap();
        e.c.set_object_status(ob, "ok", 20).unwrap();
        assert_eq!(status(&e.c, ob), ("ok".into(), 20));
        let c = e.c.path_child(sub, b"c").unwrap();
        let oc = e.c.insert_object(&file(e.c.real_session(sid), c, 3, 0)).unwrap();
        other.log_event("move", "V9", "drive 0 -> slot 1").unwrap();
        finish(&e.c, Part { session_id: sid, volume_id: v2, copy: 1, seq: 2 }, &[]);
        drop(staging);
        assert_eq!(status(&other, in_other.id), ("ok".into(), 20));
        let real_b: Vec<_> = other.chunk_placements(in_other.id).unwrap().iter().map(|p| (p.barcode.clone(), p.placement.block)).collect();
        assert_eq!(real_b, [("V1".to_string(), 6), ("V2".to_string(), 3)]);
        assert_eq!(e.c.object(oc).unwrap().unwrap().path_id, other.lookup_path(b"/data/sub/c").unwrap().unwrap());
        assert_eq!(other.hashes(e.c.real_object(oa)).unwrap()[0].digest, "ab");
        assert_eq!(other.session_volumes(real).unwrap().len(), 2);
        assert_eq!(e.stages(), 0);
    }

    /// A session that fails leaves nothing behind, whether before its first merge or in the
    /// middle of one; what earlier merges recorded stays.
    #[test]
    fn what_is_not_merged_is_forgotten() {
        let e = Env::new();
        let (v1, v2) = (e.volume("V1", 0), e.volume("V2", 1));
        let staging = e.c.stage().unwrap();
        let sid = e.c.create_session(&session("u1", 100)).unwrap();
        let p = e.c.path_child(ROOT_PATH, b"a").unwrap();
        e.c.insert_object(&file(sid, p, 1, 0)).unwrap();
        drop(staging);
        assert_eq!((e.c.sessions().unwrap().len(), e.c.lookup_path(b"/a").unwrap(), e.stages()), (0, None, 0));

        let staging = e.c.stage().unwrap();
        let sid = e.c.create_session(&session("u2", 100)).unwrap();
        let p = e.c.path_child(ROOT_PATH, b"a").unwrap();
        let o = e.c.insert_object(&file(sid, p, 1, 0)).unwrap();
        finish(&e.c, Part { session_id: sid, volume_id: v1, copy: 1, seq: 1 }, &[]);
        let p2 = e.c.path_child(ROOT_PATH, b"b").unwrap();
        e.c.insert_object(&file(e.c.real_session(sid), p2, 2, 0)).unwrap();
        e.c.set_object_status(o, "unreadable", 7).unwrap();
        e.c.merge(&Part { session_id: sid, volume_id: v2, copy: 1, seq: 2 }, &[]).unwrap();
        drop(staging);
        assert!(!e.c.in_transaction());
        assert_eq!(e.c.lookup_path(b"/b").unwrap(), None);
        assert_eq!(status(&e.c, o), ("ok".into(), 0));
        assert_eq!(e.c.session_volumes(e.c.real_session(sid)).unwrap().len(), 1);
        // The catalog works as before.
        e.c.begin().unwrap();
        e.c.create_session(&session("u3", 200)).unwrap();
        e.c.commit().unwrap();
        assert_eq!(e.other().sessions().unwrap().len(), 2);
    }

    /// Two drives, one cartridge finished: files on the other's are not whole yet, and their
    /// placements are not known until it is finished too.
    #[test]
    fn files_on_unfinished_cartridges_are_not_whole() {
        let e = Env::new();
        let (v1, v2) = (e.volume("V1", 0), e.volume("V2", 1));
        let staging = e.c.stage().unwrap();
        let sid = e.c.create_session(&session("u1", 100)).unwrap();
        let mut ids = Vec::new();
        for (n, vols) in [vec![v1], vec![v2], vec![v1, v2]].iter().enumerate() {
            let p = e.c.path_child(ROOT_PATH, format!("f{n}").as_bytes()).unwrap();
            let o = e.c.insert_object(&file(sid, p, n as i64, 10)).unwrap();
            let ch = e.c.insert_chunk(&chunk(o, 0)).unwrap();
            for v in vols {
                e.c.insert_placement(&at(ch, if *v == v1 { 1 } else { 2 }, *v, n as i64)).unwrap();
            }
            ids.push(o);
        }
        finish(&e.c, Part { session_id: sid, volume_id: v1, copy: 1, seq: 1 }, &[]);
        let other = e.other();
        let of = |o: i64| {
            let o = e.c.real_object(o);
            (status(&other, o).0, other.chunk_placements(o).unwrap().len())
        };
        assert_eq!(ids.iter().map(|o| of(*o)).collect::<Vec<_>>(), [("ok".into(), 1), ("truncated".into(), 0), ("ok".into(), 1)]);
        assert_eq!(status(&e.c, ids[1]).0, "ok", "its own process knows better");
        finish(&e.c, Part { session_id: sid, volume_id: v2, copy: 2, seq: 1 }, &[]);
        assert_eq!(ids.iter().map(|o| of(*o)).collect::<Vec<_>>(), [("ok".into(), 1), ("ok".into(), 1), ("ok".into(), 2)]);
        drop(staging);
    }

    /// The session a file's data is in goes while the reference to it is staged; a cartridge
    /// given up meanwhile is kept when the new session needs it.
    #[test]
    fn references_are_checked_when_merged() {
        let e = Env::new();
        let (v1, v2) = (e.volume("V1", 0), e.volume("V2", 1));
        let mut old = Vec::new();
        for (n, v) in [v1, v2].into_iter().enumerate() {
            let sid = e.c.create_session(&session(&format!("old{n}"), n as i64)).unwrap();
            let p = e.c.path_child(ROOT_PATH, format!("f{n}").as_bytes()).unwrap();
            let o = e.c.insert_object(&file(sid, p, 0, 10)).unwrap();
            let ch = e.c.insert_chunk(&chunk(o, 0)).unwrap();
            e.c.insert_placement(&at(ch, 1, v, 1)).unwrap();
            old.push((sid, o));
        }
        let v3 = e.volume("V3", 2);
        let staging = e.c.stage().unwrap();
        let sid = e.c.create_session(&SessionRow { parent_id: Some(old[0].0), ..session("new", 100) }).unwrap();
        let mut ids = Vec::new();
        for (n, (_, o)) in old.iter().enumerate() {
            let p = e.c.path_child(ROOT_PATH, format!("moved{n}").as_bytes()).unwrap();
            ids.push(e.c.insert_object(&ObjectRow { data_from: Some(*o), ..file(sid, p, n as i64, 10) }).unwrap());
        }
        let other = e.other();
        other.delete_session(old[0].0).unwrap();
        let mut v = other.volume_by_id(v2).unwrap().unwrap();
        v.state = "expired".into();
        other.update_volume(&v).unwrap();
        let m = finish(&e.c, Part { session_id: sid, volume_id: v3, copy: 1, seq: 1 }, &[]);
        drop(staging);
        assert_eq!(m.lost, [b"/moved0".to_vec()]);
        assert_eq!((status(&e.c, ids[0]).0, status(&e.c, ids[1]).0), ("lost".into(), "ok".into()));
        assert_eq!(e.c.session("new").unwrap().unwrap().parent_id, None);
        assert_eq!(e.c.volume_by_id(v2).unwrap().unwrap().state, "full");
    }

    /// A cartridge is recovered (a stage of its own) while a session is staged.
    #[test]
    fn stages_nest() {
        let e = Env::new();
        let (v1, v2) = (e.volume("V1", 0), e.volume("V2", 1));
        let outer = e.c.stage().unwrap();
        let sid = e.c.create_session(&session("outer", 100)).unwrap();
        let p = e.c.path_child(ROOT_PATH, b"a").unwrap();
        let o = e.c.insert_object(&file(sid, p, 1, 1)).unwrap();
        {
            let _inner = e.c.stage().unwrap();
            assert_eq!(e.stages(), 2);
            let sid = e.c.create_session(&session("inner", 50)).unwrap();
            let p = e.c.path_child(ROOT_PATH, b"a").unwrap();
            e.c.insert_object(&file(sid, p, 1, 2)).unwrap();
            finish(&e.c, Part { session_id: sid, volume_id: v2, copy: 1, seq: 1 }, &[]);
        }
        assert_eq!(e.c.sessions().unwrap().len(), 1);
        finish(&e.c, Part { session_id: sid, volume_id: v1, copy: 1, seq: 1 }, &[]);
        drop(outer);
        assert_eq!(e.c.sessions().unwrap().len(), 2);
        assert_eq!(status(&e.c, o).1, 1);
        let a = e.c.lookup_path(b"/a").unwrap().unwrap();
        assert_eq!(e.c.latest(a, View::default()).unwrap().unwrap().size, 1);
    }

    /// Two copies made at the same time get a number each; a stage left by a process that was
    /// killed is removed, one in use is not.
    #[test]
    fn copy_numbers_and_leftovers() {
        let e = Env::new();
        let (v1, v2) = (e.volume("V1", 0), e.volume("V2", 1));
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        let leftover = |name: &str| {
            let f = File::create(e.dir.path().join(name)).unwrap();
            f.set_modified(old).unwrap();
            f
        };
        drop(leftover("c.db.stage-1-0"));
        let used = leftover("c.db.stage-2-0");
        assert!(lock(&used));
        drop(leftover("other.db.stage-1-0"));

        let sid = e.c.create_session(&session("u", 1)).unwrap();
        let p = e.c.path_child(ROOT_PATH, b"a").unwrap();
        let o = e.c.insert_object(&file(sid, p, 0, 10)).unwrap();
        let ch = e.c.insert_chunk(&chunk(o, 0)).unwrap();
        e.c.insert_placement(&at(ch, 1, v1, 1)).unwrap();
        e.c.add_session_volume(&SessionVolume { session_id: sid, copy: 1, seq: 1, volume_id: v1, ..Default::default() }).unwrap();
        let staging = e.c.stage().unwrap();
        assert!(!e.dir.path().join("c.db.stage-1-0").exists());
        assert!(e.dir.path().join("c.db.stage-2-0").exists() && e.dir.path().join("other.db.stage-1-0").exists());
        e.c.insert_placement(&at(ch, 1, v2, 9)).unwrap();
        let m = finish(&e.c, Part { session_id: sid, volume_id: v2, copy: 1, seq: 1 }, &[]);
        drop(staging);
        assert_eq!(m.copy, 2);
        let p: Vec<_> = e.c.chunk_placements(o).unwrap().iter().map(|p| (p.placement.copy, p.barcode.clone())).collect();
        assert_eq!(p, [(1, "V1".to_string()), (2, "V2".to_string())]);
    }
}
