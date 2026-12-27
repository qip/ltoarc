//! Archive content: sessions, paths, objects (file versions), hashes, chunks, placements.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{params, OptionalExtension, Row};

use crate::stage::LOCAL;
use crate::{Catalog, Error, Result};

pub const ROOT_PATH: i64 = 1;



#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionRow {
    pub id: i64,
    pub uuid: String,
    pub job: Option<String>,
    pub level: String,
    pub parent_id: Option<i64>,
    pub started: i64,
    pub ended: Option<i64>,
    /// running | complete | partial | failed
    pub status: String,
    pub host: String,
    /// JSON array of source paths.
    pub sources: String,
    pub files: i64,
    pub bytes: i64,
    pub stored_bytes: i64,
    pub stats: Option<String>,
    /// Wrapped data key (JSON) when the session's records are encrypted.
    pub encryption: Option<String>,
    /// When retention expired the session: it no longer shows in views, and its cartridges
    /// may be reused once nothing else needs them.
    pub expired_at: Option<i64>,
}

const SESSION_COLS: &str =
    "id, uuid, job, level, parent_id, started, ended, status, host, sources, files, bytes, stored_bytes, stats, encryption, expired_at";

fn session_row(r: &Row) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: r.get(0)?,
        uuid: r.get(1)?,
        job: r.get(2)?,
        level: r.get(3)?,
        parent_id: r.get(4)?,
        started: r.get(5)?,
        ended: r.get(6)?,
        status: r.get(7)?,
        host: r.get(8)?,
        sources: r.get(9)?,
        files: r.get(10)?,
        bytes: r.get(11)?,
        stored_bytes: r.get(12)?,
        stats: r.get(13)?,
        encryption: r.get(14)?,
        expired_at: r.get(15)?,
    })
}

/// One run of a scheduled job.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct JobRun {
    pub id: i64,
    pub job: String,
    /// Run id (a timestamp like 20261031T020000), as hooks see it in {run}.
    pub run: String,
    pub started: i64,
    pub ended: Option<i64>,
    /// running | ok | planned (`--dry-run`) | incomplete | failed
    pub status: String,
    pub summary: Option<String>,
    pub log: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionVolume {
    pub session_id: i64,
    pub copy: i64,
    pub seq: i64,
    pub volume_id: i64,
    pub partition: i64,
    pub start_object: i64,
    pub end_object: Option<i64>,
    pub catalog_object: Option<i64>,
    /// When `ltoarc verify` last read this part back without errors.
    pub verified_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ObjectRow {
    pub id: i64,
    pub session_id: i64,
    pub path_id: i64,
    /// Object number within the session (the FILE record id).
    pub seq: i64,
    pub kind: String,
    pub mode: i64,
    pub uid: i64,
    pub gid: i64,
    pub user: Option<String>,
    pub grp: Option<String>,
    pub size: i64,
    pub mtime_ns: i64,
    pub atime_ns: i64,
    pub ctime_ns: i64,
    pub dev: i64,
    pub ino: i64,
    pub nlink: i64,
    pub rdev: i64,
    pub target: Option<Vec<u8>>,
    /// CBOR list of (name, value) pairs.
    pub xattrs: Option<Vec<u8>>,
    /// CBOR list of (offset, length) data extents for sparse files.
    pub extents: Option<Vec<u8>>,
    /// ok | changed, or its data is not held (see [`ObjectRow::not_held`]):
    /// unreadable | truncated | lost | unresolved
    pub status: String,
    /// The data is that of this earlier object (a moved or duplicate file): its chunks hold
    /// it. Always the object that has the chunks, never another reference.
    pub data_from: Option<i64>,
}

impl ObjectRow {
    /// The object whose chunks hold this one's data.
    pub fn data_object(&self) -> i64 {
        self.data_from.unwrap_or(self.id)
    }

    /// Why this version's data is not held (or not all of it), to follow "this version";
    /// None when it is. The statuses are those of `HELD`.
    pub fn not_held(&self) -> Option<&'static str> {
        Some(match self.status.as_str() {
            "truncated" => "was cut short (its session ran out of cartridges, was interrupted, or is still being written)",
            "unreadable" => "could not be read when it was backed up",
            "lost" => "has lost its data: the cartridge or session that held it was overwritten or removed from the catalog",
            "unresolved" => "takes its data from a session this catalog does not have",
            _ => return None,
        })
    }
}

pub(crate) const OBJECT_COLS: &str = "o.id, o.session_id, o.path_id, o.seq, o.kind, o.mode, o.uid, o.gid, o.user, o.grp, o.size, \
     o.mtime_ns, o.atime_ns, o.ctime_ns, o.dev, o.ino, o.nlink, o.rdev, o.target, o.xattrs, o.extents, o.status, o.data_from";

pub(crate) fn object_row(r: &Row) -> rusqlite::Result<ObjectRow> {
    Ok(ObjectRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        path_id: r.get(2)?,
        seq: r.get(3)?,
        kind: r.get(4)?,
        mode: r.get(5)?,
        uid: r.get(6)?,
        gid: r.get(7)?,
        user: r.get(8)?,
        grp: r.get(9)?,
        size: r.get(10)?,
        mtime_ns: r.get(11)?,
        atime_ns: r.get(12)?,
        ctime_ns: r.get(13)?,
        dev: r.get(14)?,
        ino: r.get(15)?,
        nlink: r.get(16)?,
        rdev: r.get(17)?,
        target: r.get(18)?,
        xattrs: r.get(19)?,
        extents: r.get(20)?,
        status: r.get(21)?,
        data_from: r.get(22)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChunkRow {
    pub id: i64,
    pub object_id: i64,
    pub seq: i64,
    pub offset: i64,
    pub raw_len: i64,
    pub stored_len: i64,
    pub codec: i64,
    pub blake3: Vec<u8>,
    /// For files stored inside a PACK record: offset of this file's bytes in the raw pack.
    /// `codec` and `stored_len` then describe the whole pack.
    pub pack_offset: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Placement {
    pub chunk_id: i64,
    pub copy: i64,
    pub volume_id: i64,
    pub partition: i64,
    pub block: i64,
    pub offset: i64,
    /// Stored size of this copy's record when it differs from the chunk's (a copy made
    /// again from the source may compress differently).
    pub stored_len: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashRow {
    pub profile: String,
    pub kind: String,
    pub algo: String,
    pub digest: String,
}

/// Chunk with its placements, for restore planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkPlacement {
    pub chunk: ChunkRow,
    pub placement: Placement,
    pub barcode: String,
}

pub(crate) const CHUNK_COLS: &str = "c.id, c.object_id, c.seq, c.offset, c.raw_len, c.stored_len, c.codec, c.blake3, c.pack_offset";

pub(crate) fn chunk_row(r: &Row) -> rusqlite::Result<ChunkRow> {
    Ok(ChunkRow {
        id: r.get(0)?,
        object_id: r.get(1)?,
        seq: r.get(2)?,
        offset: r.get(3)?,
        raw_len: r.get(4)?,
        stored_len: r.get(5)?,
        codec: r.get(6)?,
        blake3: r.get(7)?,
        pack_offset: r.get(8)?,
    })
}

/// Which sessions are visible: complete or partial ones, optionally started no later than
/// `as_of`, optionally a single session.
#[derive(Debug, Clone, Copy, Default)]
pub struct View {
    pub as_of: Option<i64>,
    pub session: Option<i64>,
}

/// What a folder holds, summed up ([`Catalog::summarize`]).
#[derive(Debug, Clone, Default)]
pub struct FolderSummary {
    /// (session id, files, bytes of files, entries)
    pub sessions: Vec<(i64, i64, i64, i64)>,
    /// (copy, barcode, files, bytes)
    pub tapes: Vec<(i64, String, i64, i64)>,
}

/// Versions whose data is held. The others were cut short (`truncated`: the session ran out of
/// tape, was interrupted, or is still being written), never read (`unreadable`), or stored by reference to data the
/// catalog no longer has (`lost`) or never had (`unresolved`). See [`ObjectRow::not_held`].
macro_rules! held {
    () => {
        "o.status NOT IN ('truncated', 'unreadable', 'lost', 'unresolved')"
    };
}
const HELD: &str = held!();

/// Objects a view shows. A version whose data is not held shows only when its session is asked
/// for; otherwise the newest version that has its data stands ([`Catalog::passed_over`] tells
/// which were left out).
const VISIBLE: &str = concat!(
    "s.status IN ('complete', 'partial') AND s.expired_at IS NULL AND (?9 IS NULL OR s.started <= ?9) AND (?10 IS NULL OR s.id = ?10)
     AND (",
    held!(),
    " OR ?10 IS NOT NULL)"
);

/// Row ids for an SQL `IN (...)`.
fn id_list(ids: &[i64]) -> String {
    ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

impl Catalog {
    /// Start a transaction. Other processes cannot write to the catalog until it ends, so it
    /// must not wait for a drive or anything else that takes time (see [`Catalog::stage`]).
    pub fn begin(&self) -> Result<()> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        self.end_merge(true);
        Ok(())
    }

    pub fn rollback(&self) -> Result<()> {
        let r = if self.in_transaction() { self.conn.execute_batch("ROLLBACK") } else { Ok(()) };
        self.end_merge(false);
        Ok(r?)
    }

    pub fn in_transaction(&self) -> bool {
        !self.conn.is_autocommit()
    }

    // --- sessions --------------------------------------------------------------------

    pub fn create_session(&self, s: &SessionRow) -> Result<i64> {
        self.staged(|st| Ok(st.create_session(s))).unwrap_or_else(|| self.insert_session(s))
    }

    pub(crate) fn insert_session(&self, s: &SessionRow) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO sessions (uuid, job, level, parent_id, started, ended, status, host, sources, files, bytes,
                                   stored_bytes, stats, encryption)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                s.uuid,
                s.job,
                s.level,
                s.parent_id,
                s.started,
                s.ended,
                s.status,
                s.host,
                s.sources,
                s.files,
                s.bytes,
                s.stored_bytes,
                s.stats,
                s.encryption
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Remove a session and everything recorded for it (paths are kept).
    pub fn delete_session(&self, id: i64) -> Result<()> {
        self.conn.execute_batch("SAVEPOINT del")?;
        let r = (|| -> Result<()> {
            for sql in [
                // Sessions built on it lose their parent; files that took their data from
                // its files have lost it (retention never gets here while they are live).
                "UPDATE sessions SET parent_id = NULL WHERE parent_id = ?1",
                "UPDATE objects SET data_from = NULL, status = 'lost'
                   WHERE data_from IN (SELECT id FROM objects WHERE session_id = ?1) AND session_id != ?1",
                "DELETE FROM placements WHERE chunk_id IN
                   (SELECT c.id FROM chunks c JOIN objects o ON o.id = c.object_id WHERE o.session_id = ?1)",
                "DELETE FROM chunks WHERE object_id IN (SELECT id FROM objects WHERE session_id = ?1)",
                "DELETE FROM object_hashes WHERE object_id IN (SELECT id FROM objects WHERE session_id = ?1)",
                "DELETE FROM objects WHERE session_id = ?1",
                "DELETE FROM session_volumes WHERE session_id = ?1",
                "DELETE FROM sessions WHERE id = ?1",
            ] {
                self.conn.execute(sql, [id])?;
            }
            Ok(())
        })();
        self.conn.execute_batch(if r.is_ok() { "RELEASE del" } else { "ROLLBACK TO del; RELEASE del" })?;
        r
    }

    /// The cartridge was erased: drop what the catalog places on it. Sessions left with no
    /// cartridge at all are deleted; others keep their parts on other cartridges and copies.
    /// Files that had data on it which is nowhere else are `lost` from then on, with those
    /// stored by reference to them, so that views pass over them and the next session saves
    /// them again.
    /// Returns the number of sessions deleted.
    pub fn forget_volume(&self, volume_id: i64) -> Result<usize> {
        self.conn.execute_batch("SAVEPOINT forget")?;
        let r = (|| -> Result<usize> {
            let only_here: Vec<i64> = self
                .conn
                .prepare(
                    "SELECT DISTINCT session_id FROM session_volumes sv WHERE volume_id = ?1
                       AND NOT EXISTS (SELECT 1 FROM session_volumes o WHERE o.session_id = sv.session_id AND o.volume_id != ?1)",
                )?
                .query_map([volume_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for id in &only_here {
                self.delete_session(*id)?;
            }
            const GONE: &str = "SELECT c.object_id FROM placements p JOIN chunks c ON c.id = p.chunk_id
                                WHERE p.volume_id = ?1 AND NOT EXISTS (SELECT 1 FROM placements o WHERE o.chunk_id = p.chunk_id AND o.volume_id != ?1)";
            for of in ["data_from", "id"] {
                self.conn.execute(&format!("UPDATE objects SET status = 'lost' WHERE status IN ('ok', 'changed') AND {of} IN ({GONE})"), [volume_id])?;
            }
            self.conn.execute("DELETE FROM placements WHERE volume_id = ?1", [volume_id])?;
            self.conn.execute("DELETE FROM session_volumes WHERE volume_id = ?1", [volume_id])?;
            Ok(only_here.len())
        })();
        self.conn.execute_batch(if r.is_ok() { "RELEASE forget" } else { "ROLLBACK TO forget; RELEASE forget" })?;
        r
    }

    /// Files stored by reference to files of session `id` that were `lost` with them: those
    /// whose data is back (its cartridge was scanned) are as they were.
    pub fn revive_references(&self, id: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE objects SET status = 'ok' WHERE status = 'lost'
               AND data_from IN (SELECT id FROM objects WHERE session_id = ?1 AND status IN ('ok', 'changed'))",
            [id],
        )?)
    }

    /// Files of a session with data that no cartridge holds once those of `gone` (volume ids)
    /// are rewritten, or that refer to such data. With an empty `gone`: those that lost it
    /// earlier. (They are marked `lost` when that happens, but catalogs written by older
    /// versions still have them as `ok`.) Only a session that lacks a part in every copy is
    /// looked at then, which the numbers of its parts tell, so a missing last one goes
    /// unnoticed.
    pub fn unheld_files(&self, session_id: i64, gone: &[i64]) -> Result<Vec<i64>> {
        let mut parts: HashMap<i64, Vec<i64>> = HashMap::new();
        for sv in self.session_volumes(session_id)? {
            parts.entry(sv.copy).or_default().push(sv.seq);
        }
        let whole = |mut seqs: Vec<i64>| {
            seqs.sort();
            seqs.iter().enumerate().all(|(i, s)| *s == i as i64 + 1)
        };
        if gone.is_empty() && parts.into_values().any(whole) {
            return Ok(Vec::new());
        }
        let mut st = self.conn.prepare(&format!(
            "SELECT DISTINCT o.id FROM objects o CROSS JOIN chunks c ON c.object_id = COALESCE(o.data_from, o.id)
             WHERE o.session_id = ?1 AND o.kind = 'file'
               AND NOT EXISTS (SELECT 1 FROM placements p WHERE p.chunk_id = c.id AND p.volume_id NOT IN ({}))",
            id_list(gone)
        ))?;
        Ok(st.query_map([session_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Files of other sessions than those with a part on `gone` (volume ids) whose data, which
    /// they only refer to, no cartridge holds once those are rewritten: how many, by session.
    pub fn referring_files(&self, gone: &[i64]) -> Result<Vec<(i64, i64)>> {
        let gone = id_list(gone);
        let mut st = self.conn.prepare(&format!(
            "SELECT o.session_id, COUNT(*) FROM objects o
             WHERE o.status IN ('ok', 'changed')
               AND o.data_from IN (SELECT c.object_id FROM placements p JOIN chunks c ON c.id = p.chunk_id
                 WHERE p.volume_id IN ({gone})
                   AND NOT EXISTS (SELECT 1 FROM placements k WHERE k.chunk_id = p.chunk_id AND k.volume_id NOT IN ({gone})))
               AND o.session_id NOT IN (SELECT session_id FROM session_volumes WHERE volume_id IN ({gone}))
             GROUP BY o.session_id ORDER BY o.session_id"
        ))?;
        Ok(st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether copy `copy` of a session has all the cartridges it was written to: their parts
    /// are numbered from 1. (That the last one is missing cannot be told from the numbers.)
    pub fn all_parts(&self, session_id: i64, copy: i64) -> Result<bool> {
        let mut seqs: Vec<i64> = self.session_volumes(session_id)?.iter().filter(|sv| sv.copy == copy).map(|sv| sv.seq).collect();
        seqs.sort();
        Ok(!seqs.is_empty() && seqs.iter().enumerate().all(|(i, s)| *s == i as i64 + 1))
    }

    /// Whether some data written with a session is on no cartridge any more: the one that held
    /// it was overwritten or forgotten.
    pub fn lost_data(&self, session_id: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM objects o CROSS JOIN chunks c ON c.object_id = o.id WHERE o.session_id = ?1
               AND NOT EXISTS (SELECT 1 FROM placements p WHERE p.chunk_id = c.id))",
            [session_id],
            |r| r.get(0),
        )?)
    }

    pub fn update_session(&self, s: &SessionRow) -> Result<()> {
        self.conn.execute(
            "UPDATE sessions SET ended = ?2, status = ?3, files = ?4, bytes = ?5, stored_bytes = ?6, stats = ?7
             WHERE id = ?1",
            params![self.real_session(s.id), s.ended, s.status, s.files, s.bytes, s.stored_bytes, s.stats],
        )?;
        Ok(())
    }

    /// The session `key` stands for: its UUID or the start of one, or its number. An error when
    /// several start with it. (A number as long as the start of a UUID that listings show is
    /// taken for one, if there is such a session.)
    pub fn session(&self, key: &str) -> Result<Option<SessionRow>> {
        const SHORT: usize = 8;
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Ok(None);
        }
        let mut st = self.conn.prepare(&format!("SELECT {SESSION_COLS} FROM sessions WHERE substr(uuid, 1, length(?1)) = ?1 ORDER BY started, id"))?;
        let mut named: Vec<SessionRow> = st.query_map([&key], session_row)?.collect::<rusqlite::Result<_>>()?;
        if let Some(i) = named.iter().position(|s| s.uuid == key) {
            return Ok(Some(named.swap_remove(i)));
        }
        if named.is_empty() || key.len() < SHORT {
            if let Some(s) = key.parse().ok().map(|id| self.session_by_id(id)).transpose()?.flatten() {
                return Ok(Some(s));
            }
        }
        if named.len() > 1 {
            let some: Vec<&str> = named.iter().take(5).map(|s| s.uuid.as_str()).collect();
            let more = if named.len() > some.len() { ", ..." } else { "" };
            return Err(Error::Invalid(format!("{} sessions start with {key}: {}{more}", named.len(), some.join(", "))));
        }
        Ok(named.pop())
    }

    /// The session with this number, as other rows refer to it.
    pub fn session_by_id(&self, id: i64) -> Result<Option<SessionRow>> {
        Ok(self.conn.query_row(&format!("SELECT {SESSION_COLS} FROM sessions WHERE id = ?1"), [id], session_row).optional()?)
    }

    /// Encryption of the sessions on a volume: None if it holds none yet, else the wrapped
    /// key JSON of each (None for plaintext sessions).
    pub fn volume_encryption(&self, volume_id: i64) -> Result<Option<Vec<Option<String>>>> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT s.id, s.encryption FROM sessions s JOIN session_volumes sv ON sv.session_id = s.id
             WHERE sv.volume_id = ?1",
        )?;
        let v: Vec<Option<String>> = st.query_map([volume_id], |r| r.get(1))?.collect::<rusqlite::Result<_>>()?;
        Ok((!v.is_empty()).then_some(v))
    }

    pub fn sessions(&self) -> Result<Vec<SessionRow>> {
        let mut st = self.conn.prepare(&format!("SELECT {SESSION_COLS} FROM sessions ORDER BY started, id"))?;
        Ok(st.query_map([], session_row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_session_volume(&self, v: &SessionVolume) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO session_volumes
               (session_id, copy, seq, volume_id, partition, start_object, end_object, catalog_object, verified_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                self.real_session(v.session_id),
                v.copy,
                v.seq,
                v.volume_id,
                v.partition,
                v.start_object,
                v.end_object,
                v.catalog_object,
                v.verified_at
            ],
        )?;
        Ok(())
    }

    pub fn session_volumes(&self, session_id: i64) -> Result<Vec<SessionVolume>> {
        self.sv_query("WHERE session_id = ?1 ORDER BY copy, seq", session_id)
    }

    /// Session pieces stored on a volume, in tape order.
    pub fn volume_sessions(&self, volume_id: i64) -> Result<Vec<SessionVolume>> {
        self.sv_query("WHERE volume_id = ?1 ORDER BY partition, start_object", volume_id)
    }

    fn sv_query(&self, tail: &str, id: i64) -> Result<Vec<SessionVolume>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT session_id, copy, seq, volume_id, partition, start_object, end_object, catalog_object, verified_at
             FROM session_volumes {tail}"
        ))?;
        Ok(st
            .query_map([id], |r| {
                Ok(SessionVolume {
                    session_id: r.get(0)?,
                    copy: r.get(1)?,
                    seq: r.get(2)?,
                    volume_id: r.get(3)?,
                    partition: r.get(4)?,
                    start_object: r.get(5)?,
                    end_object: r.get(6)?,
                    catalog_object: r.get(7)?,
                    verified_at: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    // --- paths -----------------------------------------------------------------------

    /// Child `name` of `parent`, created if missing.
    pub fn path_child(&self, parent: i64, name: &[u8]) -> Result<i64> {
        let parent = self.staged(|st| Ok(st.real_path(parent))).transpose()?.unwrap_or(parent);
        if parent < LOCAL {
            if let Some(id) = self.find_child(parent, name)? {
                return Ok(id);
            }
        }
        self.staged(|st| st.path_child(parent, name)).unwrap_or_else(|| self.catalog_child(parent, name))
    }

    /// Child `name` of `parent` in the catalog itself, created if missing.
    pub(crate) fn catalog_child(&self, parent: i64, name: &[u8]) -> Result<i64> {
        let mut st = self.conn.prepare_cached("SELECT id FROM paths WHERE parent = ?1 AND name = ?2")?;
        if let Some(id) = st.query_row(params![parent, name], |r| r.get(0)).optional()? {
            return Ok(id);
        }
        self.conn
            .prepare_cached("INSERT INTO paths (parent, name) VALUES (?1, ?2)")?
            .execute(params![parent, name])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Child `name` of `parent`, if recorded.
    pub fn find_child(&self, parent: i64, name: &[u8]) -> Result<Option<i64>> {
        Ok(self
            .conn
            .prepare_cached("SELECT id FROM paths WHERE parent = ?1 AND name = ?2")?
            .query_row(params![parent, name], |r| r.get(0))
            .optional()?)
    }

    /// Id of an absolute path, created if missing.
    pub fn intern_path(&self, path: &[u8]) -> Result<i64> {
        let mut id = ROOT_PATH;
        for comp in path.split(|&c| c == b'/').filter(|c| !c.is_empty()) {
            id = self.path_child(id, comp)?;
        }
        Ok(id)
    }

    /// Id of an absolute path if it is known.
    pub fn lookup_path(&self, path: &[u8]) -> Result<Option<i64>> {
        let mut st = self.conn.prepare_cached("SELECT id FROM paths WHERE parent = ?1 AND name = ?2")?;
        let mut id = ROOT_PATH;
        for comp in path.split(|&c| c == b'/').filter(|c| !c.is_empty()) {
            match st.query_row(params![id, comp], |r| r.get(0)).optional()? {
                Some(child) => id = child,
                None => return Ok(None),
            }
        }
        Ok(Some(id))
    }

    /// Full absolute paths of the given path ids.
    pub fn full_paths(&self, ids: impl IntoIterator<Item = i64>) -> Result<HashMap<i64, Vec<u8>>> {
        let mut parent: HashMap<i64, (Option<i64>, Vec<u8>)> = HashMap::new();
        let mut st = self.conn.prepare_cached("SELECT parent, name FROM paths WHERE id = ?1")?;
        let mut out = HashMap::new();
        for id in ids {
            let mut chain = Vec::new();
            let mut cur = Some(id);
            while let Some(c) = cur {
                if c == ROOT_PATH {
                    break;
                }
                if let std::collections::hash_map::Entry::Vacant(e) = parent.entry(c) {
                    e.insert(st.query_row([c], |r| Ok((r.get(0)?, r.get(1)?)))?);
                }
                let (p, name) = &parent[&c];
                chain.push(name.clone());
                cur = *p;
            }
            let mut path = Vec::new();
            for name in chain.iter().rev() {
                path.push(b'/');
                path.extend_from_slice(name);
            }
            if path.is_empty() {
                path.push(b'/');
            }
            out.insert(id, path);
        }
        Ok(out)
    }

    pub fn path_name(&self, id: i64) -> Result<Option<(Option<i64>, Vec<u8>)>> {
        Ok(self
            .conn
            .prepare_cached("SELECT parent, name FROM paths WHERE id = ?1")?
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    }

    // --- objects, hashes, chunks -----------------------------------------------------

    pub fn insert_object(&self, o: &ObjectRow) -> Result<i64> {
        if let Some(id) = self.staged(|st| st.insert_object(o)) {
            return id;
        }
        self.conn
            .prepare_cached(
                "INSERT INTO objects (session_id, path_id, seq, kind, mode, uid, gid, user, grp, size, mtime_ns,
                    atime_ns, ctime_ns, dev, ino, nlink, rdev, target, xattrs, extents, status, data_from)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22)",
            )?
            .execute(params![
                o.session_id,
                o.path_id,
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
        Ok(self.conn.last_insert_rowid())
    }

    pub fn set_object_status(&self, id: i64, status: &str, size: i64) -> Result<()> {
        let id = self.real_object(id);
        if let Some(r) = self.staged(|st| st.set_object_status(id, status, size)) {
            return r;
        }
        self.conn
            .prepare_cached("UPDATE objects SET status = ?2, size = ?3 WHERE id = ?1")?
            .execute(params![id, status, size])?;
        Ok(())
    }

    pub fn set_object_xattrs(&self, id: i64, xattrs: Option<&[u8]>) -> Result<()> {
        let id = self.real_object(id);
        if let Some(r) = self.staged(|st| st.set_object_xattrs(id, xattrs)) {
            return r;
        }
        self.conn.prepare_cached("UPDATE objects SET xattrs = ?2 WHERE id = ?1")?.execute(params![id, xattrs])?;
        Ok(())
    }

    pub fn set_object_ctime(&self, id: i64, ctime_ns: i64) -> Result<()> {
        self.conn.prepare_cached("UPDATE objects SET ctime_ns = ?2 WHERE id = ?1")?.execute(params![self.real_object(id), ctime_ns])?;
        Ok(())
    }

    pub fn object(&self, id: i64) -> Result<Option<ObjectRow>> {
        let id = self.real_object(id);
        if id >= LOCAL {
            return self.staged(|st| st.object(id)).unwrap_or(Ok(None));
        }
        let o = self
            .conn
            .query_row(&format!("SELECT {OBJECT_COLS} FROM objects o WHERE o.id = ?1"), [id], object_row)
            .optional()?;
        self.with_staged_changes(o)
    }

    pub fn object_by_seq(&self, session_id: i64, seq: i64) -> Result<Option<ObjectRow>> {
        if let Some(o) = self.staged(|st| st.object_by_seq(session_id, seq)).transpose()?.flatten() {
            return Ok(Some(o));
        }
        let o = self
            .conn
            .prepare_cached(&format!("SELECT {OBJECT_COLS} FROM objects o WHERE o.session_id = ?1 AND o.seq = ?2"))?
            .query_row(params![self.real_session(session_id), seq], object_row)
            .optional()?;
        self.with_staged_changes(o)
    }

    fn with_staged_changes(&self, o: Option<ObjectRow>) -> Result<Option<ObjectRow>> {
        let Some(o) = o else { return Ok(None) };
        self.staged(|st| st.overlay(o.clone())).unwrap_or(Ok(o)).map(Some)
    }

    pub fn session_objects(&self, session_id: i64) -> Result<Vec<ObjectRow>> {
        let mut st =
            self.conn.prepare(&format!("SELECT {OBJECT_COLS} FROM objects o WHERE o.session_id = ?1 ORDER BY o.seq"))?;
        Ok(st.query_map([session_id], object_row)?.collect::<rusqlite::Result<_>>()?)
    }

    /// Entries of a session (deletions aside, and files it has no data of) of which no later
    /// complete, unexpired session holds an intact version: what only this session has. 0 for a
    /// partial session that a later run covered entirely.
    pub fn uncovered_entries(&self, session_id: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM objects o JOIN sessions s ON s.id = o.session_id
             WHERE o.session_id = ?1 AND o.kind != 'whiteout' AND o.status NOT IN ('unreadable', 'lost', 'unresolved') AND NOT EXISTS (
               SELECT 1 FROM objects o2 JOIN sessions s2 ON s2.id = o2.session_id
               WHERE o2.path_id = o.path_id AND o2.kind != 'whiteout' AND o2.status = 'ok'
                 AND s2.status = 'complete' AND s2.expired_at IS NULL
                 AND (s2.started > s.started OR (s2.started = s.started AND s2.id > s.id)))",
            [session_id],
            |r| r.get(0),
        )?)
    }

    /// Every recorded version of a path (deletions included), newest session first.
    pub fn path_versions(&self, path_id: i64) -> Result<Vec<ObjectRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {OBJECT_COLS} FROM objects o JOIN sessions s ON s.id = o.session_id WHERE o.path_id = ?1 ORDER BY s.started DESC, o.id DESC"
        ))?;
        Ok(st.query_map([path_id], object_row)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn insert_hash(&self, object_id: i64, h: &HashRow) -> Result<()> {
        // One hash per profile and object, as before the types had a table of their own.
        let of_profile = || -> Result<Vec<(i64, bool)>> {
            let mut st = self.conn.prepare_cached("SELECT id, kind = ?2 AND algo = ?3 FROM hash_types WHERE profile = ?1")?;
            Ok(st.query_map(params![h.profile, h.kind, h.algo], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
        };
        let mut types = of_profile()?;
        if !types.iter().any(|t| t.1) {
            self.conn
                .prepare_cached("INSERT OR IGNORE INTO hash_types (profile, kind, algo) VALUES (?1, ?2, ?3)")?
                .execute(params![h.profile, h.kind, h.algo])?;
            types = of_profile()?;
        }
        let own = types.iter().find(|t| t.1).ok_or_else(|| Error::Invalid(format!("hash type {} was not recorded", h.profile)))?.0;
        let rivals: Vec<i64> = types.iter().filter(|t| !t.1).map(|t| t.0).collect();
        let (object_id, digest) = (self.real_object(object_id), digest_value(&h.digest));
        if let Some(r) = self.staged(|st| st.insert_hash(object_id, own, &rivals, &digest)) {
            return r;
        }
        for t in rivals {
            self.conn.prepare_cached("DELETE FROM object_hashes WHERE object_id = ?1 AND type = ?2")?.execute([object_id, t])?;
        }
        self.conn
            .prepare_cached("INSERT OR REPLACE INTO object_hashes (object_id, type, digest) VALUES (?1, ?2, ?3)")?
            .execute(params![object_id, own, digest])?;
        Ok(())
    }

    pub fn hashes(&self, object_id: i64) -> Result<Vec<HashRow>> {
        let mut st = self.conn.prepare_cached(
            "SELECT t.profile, t.kind, t.algo, h.digest FROM object_hashes h JOIN hash_types t ON t.id = h.type
             WHERE h.object_id = ?1 ORDER BY t.profile",
        )?;
        Ok(st
            .query_map([object_id], |r| Ok(HashRow { profile: r.get(0)?, kind: r.get(1)?, algo: r.get(2)?, digest: digest_text(r, 3)? }))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn insert_chunk(&self, c: &ChunkRow) -> Result<i64> {
        let object_id = self.real_object(c.object_id);
        if let Some(id) = self.staged(|st| st.insert_chunk(c, object_id)) {
            return id;
        }
        self.conn
            .prepare_cached(
                "INSERT INTO chunks (object_id, seq, offset, raw_len, stored_len, codec, blake3, pack_offset)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?
            .execute(params![object_id, c.seq, c.offset, c.raw_len, c.stored_len, c.codec, c.blake3, c.pack_offset])?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn insert_placement(&self, p: &Placement) -> Result<()> {
        let chunk_id = self.real_chunk(p.chunk_id);
        if let Some(r) = self.staged(|st| st.insert_placement(p, chunk_id)) {
            return r;
        }
        self.conn
            .prepare_cached(
                "INSERT OR REPLACE INTO placements (chunk_id, copy, volume_id, partition, block, offset, stored_len)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?
            .execute(params![chunk_id, p.copy, p.volume_id, p.partition, p.block, p.offset, p.stored_len])?;
        Ok(())
    }

    /// Every chunk in the record of copy `copy` at (volume, block, offset), with the FILE
    /// record id and session of its object: the members of a pack.
    pub fn record_chunks(&self, volume_id: i64, copy: i64, block: i64, offset: i64) -> Result<Vec<(ChunkRow, i64, i64)>> {
        let mut st = self.conn.prepare_cached(
            "SELECT c.id, c.object_id, c.seq, c.offset, c.raw_len, c.stored_len, c.codec, c.blake3, c.pack_offset, o.seq, o.session_id
             FROM placements p JOIN chunks c ON c.id = p.chunk_id JOIN objects o ON o.id = c.object_id
             WHERE p.volume_id = ?1 AND p.copy = ?2 AND p.block = ?3 AND p.offset = ?4",
        )?;
        Ok(st
            .query_map(params![volume_id, copy, block, offset], |r| {
                Ok((
                    ChunkRow {
                        id: r.get(0)?,
                        object_id: r.get(1)?,
                        seq: r.get(2)?,
                        offset: r.get(3)?,
                        raw_len: r.get(4)?,
                        stored_len: r.get(5)?,
                        codec: r.get(6)?,
                        blake3: r.get(7)?,
                        pack_offset: r.get(8)?,
                    },
                    r.get(9)?,
                    r.get(10)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Forget where copy `copy` holds an object's data (a copy that could not take all of it).
    pub fn drop_placements(&self, object_id: i64, copy: i64) -> Result<()> {
        let object_id = self.real_object(object_id);
        let chunks: Vec<i64> = self.conn.prepare_cached("SELECT id FROM chunks WHERE object_id = ?1")?.query_map([object_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        if let Some(r) = self.staged(|st| st.drop_placements(object_id, copy, &chunks, false)) {
            return r;
        }
        self.conn.execute("DELETE FROM placements WHERE copy = ?2 AND chunk_id IN (SELECT id FROM chunks WHERE object_id = ?1)", params![object_id, copy])?;
        Ok(())
    }

    /// Forget where the cartridge being recorded holds an object's data as copy `copy`; what
    /// the catalog has from other cartridges stays.
    pub fn drop_staged_placements(&self, object_id: i64, copy: i64) -> Result<()> {
        let object_id = self.real_object(object_id);
        let chunks: Vec<i64> = self.conn.prepare_cached("SELECT id FROM chunks WHERE object_id = ?1")?.query_map([object_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        self.staged(|st| st.drop_placements(object_id, copy, &chunks, true)).unwrap_or(Ok(()))
    }

    /// Chunk `seq` of an object, if it is known.
    pub fn chunk(&self, object_id: i64, seq: i64) -> Result<Option<ChunkRow>> {
        let object_id = self.real_object(object_id);
        let sql = format!("SELECT {CHUNK_COLS} FROM chunks c WHERE c.object_id = ?1 AND c.seq = ?2");
        if let Some(c) = self.conn.prepare_cached(&sql)?.query_row([object_id, seq], chunk_row).optional()? {
            return Ok(Some(c));
        }
        self.staged(|st| st.chunk(object_id, seq)).unwrap_or(Ok(None))
    }

    /// Whether any cartridge is known to hold a chunk.
    pub fn is_placed(&self, chunk_id: i64) -> Result<bool> {
        let chunk_id = self.real_chunk(chunk_id);
        Ok(self.conn.prepare_cached("SELECT EXISTS (SELECT 1 FROM placements WHERE chunk_id = ?1)")?.query_row([chunk_id], |r| r.get(0))?
            || self.staged(|st| st.is_placed(chunk_id)).unwrap_or(Ok(false))?)
    }

    /// The parts (offset, length) of an object's own data that some cartridge holds, in order.
    pub fn placed_ranges(&self, object_id: i64) -> Result<Vec<(i64, i64)>> {
        let object_id = self.real_object(object_id);
        let mut chunks: Vec<(i64, i64, i64)> = self
            .conn
            .prepare_cached("SELECT id, offset, raw_len FROM chunks WHERE object_id = ?1")?
            .query_map([object_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        chunks.extend(self.staged(|st| st.chunk_ranges(object_id)).transpose()?.unwrap_or_default());
        let mut out = Vec::new();
        for (id, offset, len) in chunks {
            if self.is_placed(id)? {
                out.push((offset, len));
            }
        }
        out.sort();
        Ok(out)
    }

    /// Whether copy `copy` holds all the data of a session: a copy that was cut short, or was
    /// made from source files that had changed, does not.
    pub fn whole_copy(&self, session_id: i64, copy: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM session_volumes WHERE session_id = ?1 AND copy = ?2)
               AND NOT EXISTS (SELECT 1 FROM objects o CROSS JOIN chunks c ON c.object_id = o.id WHERE o.session_id = ?1
                 AND EXISTS (SELECT 1 FROM placements p WHERE p.chunk_id = c.id)
                 AND NOT EXISTS (SELECT 1 FROM placements p WHERE p.chunk_id = c.id AND p.copy = ?2))",
            params![session_id, copy],
            |r| r.get(0),
        )?)
    }

    /// The data records of copy `copy` of a session, in the order they lie on tape: every
    /// chunk with its placement (a pack's members share one, ordered by pack offset).
    pub fn session_records(&self, session_id: i64, copy: i64) -> Result<Vec<(ChunkRow, Placement)>> {
        let mut st = self.conn.prepare(
            "SELECT c.id, c.object_id, c.seq, c.offset, c.raw_len, c.stored_len, c.codec, c.blake3, c.pack_offset,
                    p.volume_id, p.partition, p.block, p.offset, p.stored_len
             FROM chunks c JOIN objects o ON o.id = c.object_id JOIN placements p ON p.chunk_id = c.id AND p.copy = ?2
               JOIN session_volumes sv ON sv.session_id = o.session_id AND sv.volume_id = p.volume_id AND sv.copy = p.copy
             WHERE o.session_id = ?1
             GROUP BY c.id
             ORDER BY MIN(sv.seq), p.block, p.offset, c.pack_offset",
        )?;
        Ok(st
            .query_map(params![session_id, copy], |r| {
                Ok((
                    ChunkRow {
                        id: r.get(0)?,
                        object_id: r.get(1)?,
                        seq: r.get(2)?,
                        offset: r.get(3)?,
                        raw_len: r.get(4)?,
                        stored_len: r.get(5)?,
                        codec: r.get(6)?,
                        blake3: r.get(7)?,
                        pack_offset: r.get(8)?,
                    },
                    Placement {
                        chunk_id: r.get(0)?,
                        copy,
                        volume_id: r.get(9)?,
                        partition: r.get(10)?,
                        block: r.get(11)?,
                        offset: r.get(12)?,
                        stored_len: r.get(13)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// How many chunks share a record position (the members of a pack; 1 for a chunk).
    pub fn record_members(&self, volume_id: i64, copy: i64, block: i64, offset: i64) -> Result<i64> {
        Ok(self
            .conn
            .prepare_cached("SELECT COUNT(*) FROM placements WHERE volume_id = ?1 AND copy = ?2 AND block = ?3 AND offset = ?4")?
            .query_row(params![volume_id, copy, block, offset], |r| r.get(0))?)
    }

    /// Chunks whose copy `copy` sits in the record at (volume, block, offset): one for a
    /// CHUNK record, every member for a PACK.
    pub fn chunks_at(&self, volume_id: i64, copy: i64, block: i64, offset: i64) -> Result<Vec<i64>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT chunk_id FROM placements WHERE volume_id = ?1 AND copy = ?2 AND block = ?3 AND offset = ?4")?;
        Ok(st.query_map(params![volume_id, copy, block, offset], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Chunks of an object with every placement (one row per chunk and copy).
    pub fn chunk_placements(&self, object_id: i64) -> Result<Vec<ChunkPlacement>> {
        let mut st = self.conn.prepare_cached(
            "SELECT c.id, c.object_id, c.seq, c.offset, c.raw_len, c.stored_len, c.codec, c.blake3,
                    p.copy, p.volume_id, p.partition, p.block, p.offset, v.barcode, c.pack_offset, p.stored_len
             FROM chunks c JOIN placements p ON p.chunk_id = c.id JOIN volumes v ON v.id = p.volume_id
             WHERE c.object_id = COALESCE((SELECT data_from FROM objects WHERE id = ?1), ?1) ORDER BY c.seq, p.copy",
        )?;
        Ok(st
            .query_map([object_id], |r| {
                let chunk = ChunkRow {
                    id: r.get(0)?,
                    object_id: r.get(1)?,
                    seq: r.get(2)?,
                    offset: r.get(3)?,
                    raw_len: r.get(4)?,
                    stored_len: r.get(5)?,
                    codec: r.get(6)?,
                    blake3: r.get(7)?,
                    pack_offset: r.get(14)?,
                };
                Ok(ChunkPlacement {
                    placement: Placement {
                        chunk_id: chunk.id,
                        copy: r.get(8)?,
                        volume_id: r.get(9)?,
                        partition: r.get(10)?,
                        block: r.get(11)?,
                        offset: r.get(12)?,
                        stored_len: r.get(15)?,
                    },
                    chunk,
                    barcode: r.get(13)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Every place `chunk` is at, lowest copy first.
    pub fn chunk_copies(&self, chunk: &ChunkRow) -> Result<Vec<ChunkPlacement>> {
        let mut st = self.conn.prepare_cached(
            "SELECT p.copy, p.volume_id, p.partition, p.block, p.offset, p.stored_len, v.barcode
             FROM placements p JOIN volumes v ON v.id = p.volume_id WHERE p.chunk_id = ?1 ORDER BY p.copy",
        )?;
        Ok(st
            .query_map([chunk.id], |r| {
                Ok(ChunkPlacement {
                    chunk: chunk.clone(),
                    placement: Placement {
                        chunk_id: chunk.id,
                        copy: r.get(0)?,
                        volume_id: r.get(1)?,
                        partition: r.get(2)?,
                        block: r.get(3)?,
                        offset: r.get(4)?,
                        stored_len: r.get(5)?,
                    },
                    barcode: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Every chunk placed on a volume, in tape order: (placement, chunk, session id).
    pub fn volume_placements(&self, volume_id: i64) -> Result<Vec<(Placement, ChunkRow, i64)>> {
        let mut st = self.conn.prepare(
            "SELECT p.chunk_id, p.copy, p.volume_id, p.partition, p.block, p.offset,
                    c.object_id, c.seq, c.offset, c.raw_len, c.stored_len, c.codec, c.blake3, o.session_id, c.pack_offset,
                    p.stored_len
             FROM placements p JOIN chunks c ON c.id = p.chunk_id JOIN objects o ON o.id = c.object_id
             WHERE p.volume_id = ?1 ORDER BY p.partition, p.block, p.offset",
        )?;
        Ok(st
            .query_map([volume_id], |r| {
                Ok((
                    Placement {
                        chunk_id: r.get(0)?,
                        copy: r.get(1)?,
                        volume_id: r.get(2)?,
                        partition: r.get(3)?,
                        block: r.get(4)?,
                        offset: r.get(5)?,
                        stored_len: r.get(15)?,
                    },
                    ChunkRow {
                        id: r.get(0)?,
                        object_id: r.get(6)?,
                        seq: r.get(7)?,
                        offset: r.get(8)?,
                        raw_len: r.get(9)?,
                        stored_len: r.get(10)?,
                        codec: r.get(11)?,
                        blake3: r.get(12)?,
                        pack_offset: r.get(14)?,
                    },
                    r.get(13)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    // --- views -----------------------------------------------------------------------

    /// Latest visible version of every path under `prefix` (inclusive), with full paths.
    pub fn resolve(&self, prefix: i64, view: View) -> Result<Vec<(Vec<u8>, ObjectRow)>> {
        let sql = format!(
            "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION ALL SELECT p.id FROM paths p JOIN sub ON p.parent = sub.id)
             SELECT * FROM (
               SELECT {OBJECT_COLS}, ROW_NUMBER() OVER (PARTITION BY o.path_id ORDER BY s.started DESC, o.id DESC) AS rn
               FROM objects o JOIN sessions s ON s.id = o.session_id
               WHERE o.path_id IN (SELECT id FROM sub) AND {VISIBLE}
             ) WHERE rn = 1 AND kind != 'whiteout'"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows: Vec<ObjectRow> = st
            .query_map(
                params![prefix, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, view.as_of, view.session],
                object_row,
            )?
            .collect::<rusqlite::Result<_>>()?;
        let paths = self.full_paths(rows.iter().map(|o| o.path_id))?;
        let mut out: Vec<(Vec<u8>, ObjectRow)> = rows.into_iter().map(|o| (paths[&o.path_id].clone(), o)).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// The versions under `prefix` (inclusive) that are the newest of their path in `view` but
    /// that it does not show, as their data is not held; with full paths. Views show an older
    /// version instead, or nothing. (A view of one session shows every version: none then.)
    ///
    /// Reads each version under `prefix` once, by path, and looks for a newer one only for the
    /// few without data: less work than [`Catalog::resolve`] of the same folder.
    pub fn passed_over(&self, prefix: i64, view: View) -> Result<Vec<(Vec<u8>, ObjectRow)>> {
        if view.session.is_some() {
            return Ok(Vec::new());
        }
        let shown = |s: &str| format!("{s}.status IN ('complete', 'partial') AND {s}.expired_at IS NULL AND (?2 IS NULL OR {s}.started <= ?2)");
        let sql = format!(
            "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION ALL SELECT p.id FROM paths p JOIN sub ON p.parent = sub.id)
             SELECT {OBJECT_COLS} FROM sub CROSS JOIN objects o ON o.path_id = sub.id JOIN sessions s ON s.id = o.session_id
             WHERE NOT ({HELD}) AND {} AND NOT EXISTS (
               SELECT 1 FROM objects n JOIN sessions t ON t.id = n.session_id
               WHERE n.path_id = o.path_id AND {} AND (t.started > s.started OR (t.started = s.started AND n.id > o.id)))",
            shown("s"),
            shown("t")
        );
        let rows: Vec<ObjectRow> = self.conn.prepare_cached(&sql)?.query_map(params![prefix, view.as_of], object_row)?.collect::<rusqlite::Result<_>>()?;
        let paths = self.full_paths(rows.iter().map(|o| o.path_id))?;
        let mut out: Vec<(Vec<u8>, ObjectRow)> = rows.into_iter().map(|o| (paths[&o.path_id].clone(), o)).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// For each child of `parent`: the session (in view) that backed up anything at or under it
    /// last, and when. A folder record stays with the session that first saw the folder as it is,
    /// so its own session says little about when what it holds was backed up.
    pub fn last_backups(&self, parent: i64, view: View) -> Result<HashMap<i64, (i64, i64)>> {
        let sql = format!(
            "WITH RECURSIVE sub(id, top) AS (SELECT id, id FROM paths WHERE parent = ?1
               UNION ALL SELECT p.id, sub.top FROM paths p JOIN sub ON p.parent = sub.id)
             SELECT sub.top, o.session_id, MAX(s.started)
             FROM sub JOIN objects o ON o.path_id = sub.id JOIN sessions s ON s.id = o.session_id
             WHERE {VISIBLE} GROUP BY sub.top"
        );
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(
            params![parent, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, view.as_of, view.session],
            |r| Ok((r.get::<_, i64>(0)?, (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What the folder `prefix` holds in `view`, summed up in the database (nothing per entry
    /// comes back): per session, (session id, files, bytes of files, entries) of the versions
    /// it shows; per cartridge, (copy, barcode, files with data on it, their bytes).
    pub fn summarize(&self, prefix: i64, view: View) -> Result<FolderSummary> {
        // The whole archive needs no walk down the folder tree (a million paths, in one
        // catalog tried, for a view of one session).
        let under = if prefix == ROOT_PATH { "?1 = ?1" } else { "o.path_id IN (SELECT id FROM sub)" };
        // A view of one session reads only its objects (by index; VISIBLE alone cannot).
        let under = if view.session.is_some() { format!("o.session_id = ?10 AND {under}") } else { under.to_string() };
        let latest = format!(
            "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION ALL SELECT p.id FROM paths p JOIN sub ON p.parent = sub.id),
             latest AS (SELECT * FROM (
               SELECT o.id, o.kind, o.size, o.session_id, COALESCE(o.data_from, o.id) AS data,
                 ROW_NUMBER() OVER (PARTITION BY o.path_id ORDER BY s.started DESC, o.id DESC) AS rn
               FROM objects o JOIN sessions s ON s.id = o.session_id
               WHERE {under} AND {VISIBLE}
             ) WHERE rn = 1 AND kind != 'whiteout')"
        );
        let args = params![prefix, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, view.as_of, view.session];
        let mut st = self.conn.prepare(&format!(
            "{latest} SELECT session_id, SUM(kind = 'file'), SUM(CASE WHEN kind = 'file' THEN size ELSE 0 END), COUNT(*)
             FROM latest GROUP BY session_id"
        ))?;
        let sessions = st.query_map(args, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
        let mut st = self.conn.prepare(&format!(
            "{latest} SELECT copy, barcode, COUNT(*), SUM(size) FROM (
               SELECT l.id, l.size, p.copy, v.barcode FROM latest l
               JOIN chunks c ON c.object_id = l.data JOIN placements p ON p.chunk_id = c.id JOIN volumes v ON v.id = p.volume_id
               WHERE l.kind = 'file' GROUP BY l.id, p.copy, v.id)
             GROUP BY copy, barcode ORDER BY copy, barcode"
        ))?;
        let tapes = st.query_map(args, |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(FolderSummary { sessions, tapes })
    }

    /// Latest visible version of one path.
    pub fn latest(&self, path_id: i64, view: View) -> Result<Option<ObjectRow>> {
        let sql = format!(
            "SELECT {OBJECT_COLS} FROM objects o JOIN sessions s ON s.id = o.session_id
             WHERE o.path_id = ?1 AND {VISIBLE} ORDER BY s.started DESC, o.id DESC LIMIT 1"
        );
        Ok(self
            .conn
            .prepare_cached(&sql)?
            .query_row(
                params![path_id, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, view.as_of, view.session],
                object_row,
            )
            .optional()?
            .filter(|o| o.kind != "whiteout"))
    }

    /// Children of a directory path that have a visible version: (path id, name, object).
    pub fn children(&self, dir: i64, view: View) -> Result<Vec<(i64, Vec<u8>, ObjectRow)>> {
        let sql = format!(
            "SELECT * FROM (
               SELECT {OBJECT_COLS}, ROW_NUMBER() OVER (PARTITION BY o.path_id ORDER BY s.started DESC, o.id DESC) AS rn,
                      pa.name
               FROM paths pa JOIN objects o ON o.path_id = pa.id JOIN sessions s ON s.id = o.session_id
               WHERE pa.parent = ?1 AND {VISIBLE}
             ) WHERE rn = 1 AND kind != 'whiteout' ORDER BY name"
        );
        let mut st = self.conn.prepare_cached(&sql)?;
        Ok(st
            .query_map(
                params![dir, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, view.as_of, view.session],
                |r| {
                    let o = object_row(r)?;
                    Ok((o.path_id, r.get::<_, Vec<u8>>(24)?, o))
                },
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Whether any path at or below `path_id` is live in the view, its latest visible version
    /// not a whiteout (for directories implied by backed-up descendants, e.g. "/" or "/nebula"
    /// when only "/nebula/Movies" was saved). A deleted or renamed directory is not.
    pub fn has_visible_below(&self, path_id: i64, view: View) -> Result<bool> {
        let sql = format!(
            "WITH RECURSIVE sub(id) AS (SELECT ?1 UNION ALL SELECT p.id FROM paths p JOIN sub ON p.parent = sub.id)
             SELECT EXISTS (SELECT 1 FROM sub WHERE (
               SELECT o.kind FROM objects o JOIN sessions s ON s.id = o.session_id
               WHERE o.path_id = sub.id AND {VISIBLE} ORDER BY s.started DESC, o.id DESC LIMIT 1
             ) != 'whiteout')"
        );
        Ok(self.conn.prepare_cached(&sql)?.query_row(
            params![path_id, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, None::<i64>, view.as_of, view.session],
            |r| r.get(0),
        )?)
    }

    /// What a listing of a directory shows: its children with a visible version, and
    /// directories that exist only as ancestors of live paths (no object of their own), by name.
    pub fn entries(&self, dir: i64, view: View) -> Result<Vec<(i64, Vec<u8>, Option<ObjectRow>)>> {
        let mut out: Vec<(i64, Vec<u8>, Option<ObjectRow>)> = self.children(dir, view)?.into_iter().map(|(id, n, o)| (id, n, Some(o))).collect();
        let listed: HashSet<i64> = out.iter().map(|(id, _, _)| *id).collect();
        for (cid, name) in self.child_paths(dir)? {
            if !listed.contains(&cid) && self.has_visible_below(cid, view)? {
                out.push((cid, name, None));
            }
        }
        out.sort_by(|a, b| a.1.cmp(&b.1));
        Ok(out)
    }

    /// Child path ids of a directory (whether or not they have objects).
    pub fn child_paths(&self, dir: i64) -> Result<Vec<(i64, Vec<u8>)>> {
        let mut st = self.conn.prepare_cached("SELECT id, name FROM paths WHERE parent = ?1 ORDER BY name")?;
        Ok(st.query_map([dir], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Barcodes and positions holding an object's first chunk, per copy.
    pub fn object_locations(&self, object_id: i64) -> Result<Vec<(i64, String, i64, i64)>> {
        let mut st = self.conn.prepare_cached(
            "SELECT p.copy, v.barcode, p.partition, MIN(p.block)
             FROM chunks c JOIN placements p ON p.chunk_id = c.id JOIN volumes v ON v.id = p.volume_id
             WHERE c.object_id = COALESCE((SELECT data_from FROM objects WHERE id = ?1), ?1)
             GROUP BY p.copy, v.barcode ORDER BY p.copy, MIN(p.block)",
        )?;
        Ok(st.query_map([object_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    /// The cartridges holding each object's data (a reference's: its data object's), by
    /// object id: (copy, barcode), by copy and then in the order they were written. Objects
    /// with no data on tape (folders, links, empty files) are left out.
    pub fn objects_volumes(&self, ids: &[i64]) -> Result<HashMap<i64, Vec<(i64, String)>>> {
        let mut out: HashMap<i64, Vec<(i64, String)>> = HashMap::new();
        for batch in ids.chunks(500) {
            let marks = vec!["?"; batch.len()].join(",");
            let mut st = self.conn.prepare(&format!(
                "SELECT o.id, p.copy, v.barcode, MIN(p.block)
                 FROM objects o JOIN chunks c ON c.object_id = COALESCE(o.data_from, o.id)
                 JOIN placements p ON p.chunk_id = c.id JOIN volumes v ON v.id = p.volume_id
                 WHERE o.id IN ({marks})
                 GROUP BY o.id, p.copy, v.barcode
                 ORDER BY o.id, p.copy, MIN(c.seq)"
            ))?;
            let rows = st.query_map(rusqlite::params_from_iter(batch.iter()), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?;
            for row in rows {
                let (id, copy, barcode) = row?;
                out.entry(id).or_default().push((copy, barcode));
            }
        }
        Ok(out)
    }

    // --- incremental sessions, references, retention ------------------------------------

    /// A second connection to the same catalog file, for reading while this one writes
    /// (None for an in-memory catalog).
    pub fn reader(&self) -> Result<Option<Catalog>> {
        match self.conn.path().filter(|p| !p.is_empty()) {
            Some(p) => Ok(Some(Catalog::open(Path::new(p))?)),
            None => Ok(None),
        }
    }

    /// A job's sessions that views show (finished, not expired), oldest first.
    pub fn job_sessions(&self, job: &str) -> Result<Vec<SessionRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SESSION_COLS} FROM sessions
             WHERE job = ?1 AND status IN ('complete', 'partial') AND expired_at IS NULL ORDER BY started, id"
        ))?;
        Ok(st.query_map([job], session_row)?.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether the directory `path`, empty now and with inode `ino` on device `dev`, had another
    /// filesystem mounted on it when `job` (None: a session without one) on `host` last saved
    /// it, with something in it. Device numbers may change from one boot to the next, so what
    /// tells is that it was on another device than its parent directory in the same session;
    /// for a source, whose parent is not saved, that it was on another one than now.
    pub fn was_mounted(&self, path: &[u8], job: Option<&str>, host: &str, dev: i64, ino: i64) -> Result<bool> {
        const OF_JOB: &str = "s.status IN ('complete', 'partial') AND s.expired_at IS NULL AND s.job IS ?2 AND s.host = ?3";
        let Some(id) = self.lookup_path(path)? else { return Ok(false) };
        let newest = |id: i64| -> Result<Option<(String, i64, i64)>> {
            Ok(self
                .conn
                .prepare_cached(&format!(
                    "SELECT o.kind, o.dev, o.ino FROM objects o JOIN sessions s ON s.id = o.session_id
                     WHERE o.path_id = ?1 AND {OF_JOB} ORDER BY s.started DESC, o.id DESC LIMIT 1"
                ))?
                .query_row(params![id, job, host], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?)
        };
        let Some((_, was_dev, _)) = newest(id)?.filter(|(kind, _, was)| kind == "dir" && *was != ino) else { return Ok(false) };
        let with_parent: Option<(i64, i64, i64)> = self
            .conn
            .prepare_cached(&format!(
                "SELECT o.dev, q.dev, q.path_id FROM paths p JOIN objects o ON o.path_id = p.id
                   JOIN objects q ON q.path_id = p.parent AND q.session_id = o.session_id JOIN sessions s ON s.id = o.session_id
                 WHERE p.id = ?1 AND o.kind = 'dir' AND q.kind = 'dir' AND {OF_JOB} ORDER BY s.started DESC, o.id DESC LIMIT 1"
            ))?
            .query_row(params![id, job, host], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let mounted = match with_parent {
            Some((own, of_parent, parent)) => own != of_parent && newest(parent)?.is_none_or(|p| p.1 != was_dev),
            None => was_dev != dev,
        };
        if !mounted {
            return Ok(false);
        }
        for (child, _) in self.child_paths(id)? {
            if newest(child)?.is_some_and(|c| c.0 != "whiteout") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The newest object of every path among `sessions` (whiteouts included), with its
    /// full path: the state an incremental session compares against. Unlike the views it takes
    /// the versions whose data is not held too, so that such a file is read again.
    pub fn state_of(&self, sessions: &[i64]) -> Result<Vec<(Vec<u8>, ObjectRow)>> {
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let ids = id_list(sessions);
        let sql = format!(
            "SELECT * FROM (
               SELECT {OBJECT_COLS}, ROW_NUMBER() OVER (PARTITION BY o.path_id ORDER BY s.started DESC, o.id DESC) AS rn
               FROM objects o JOIN sessions s ON s.id = o.session_id WHERE o.session_id IN ({ids})
             ) WHERE rn = 1"
        );
        let rows: Vec<ObjectRow> = self.conn.prepare(&sql)?.query_map([], object_row)?.collect::<rusqlite::Result<_>>()?;
        let paths = self.full_paths(rows.iter().map(|o| o.path_id))?;
        Ok(rows.into_iter().map(|o| (paths[&o.path_id].clone(), o)).collect())
    }

    /// Hashes of every object in `sessions`, by object.
    pub fn session_hashes(&self, sessions: &[i64]) -> Result<HashMap<i64, Vec<HashRow>>> {
        let mut out: HashMap<i64, Vec<HashRow>> = HashMap::new();
        if sessions.is_empty() {
            return Ok(out);
        }
        let ids = id_list(sessions);
        let mut st = self.conn.prepare(&format!(
            "SELECT h.object_id, t.profile, t.kind, t.algo, h.digest
             FROM object_hashes h JOIN hash_types t ON t.id = h.type JOIN objects o ON o.id = h.object_id
             WHERE o.session_id IN ({ids})"
        ))?;
        let rows = st.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, HashRow { profile: r.get(1)?, kind: r.get(2)?, algo: r.get(3)?, digest: digest_text(r, 4)? }))
        })?;
        for row in rows {
            let (id, h) = row?;
            out.entry(id).or_default().push(h);
        }
        Ok(out)
    }

    /// Whether copy `copy` of every chunk of the object holding `object_id`'s data is on
    /// tape, on cartridges other than those of `gone` (volume ids).
    pub fn placed(&self, object_id: i64, copy: i64, gone: &[i64]) -> Result<bool> {
        Ok(self.conn.prepare_cached(&format!(
            "SELECT NOT EXISTS (SELECT 1 FROM chunks c WHERE c.object_id = COALESCE((SELECT data_from FROM objects WHERE id = ?1), ?1)
               AND NOT EXISTS (SELECT 1 FROM placements p WHERE p.chunk_id = c.id AND p.copy = ?2 AND p.volume_id NOT IN ({})))",
            id_list(gone)
        ))?
        .query_row(params![object_id, copy], |r| r.get(0))?)
    }

    /// An archived file of `size` bytes with content digest `digest` (algorithm `algo`)
    /// whose data copy `copy` holds (on cartridges other than those of `gone`), from a session
    /// that is not expired: (the object holding the data, that object's session uuid).
    pub fn find_content(&self, algo: &str, digest: &str, size: i64, copy: i64, gone: &[i64]) -> Result<Option<(ObjectRow, String)>> {
        let sql = format!(
            "SELECT {OBJECT_COLS}, s.uuid FROM object_hashes h JOIN hash_types t ON t.id = h.type
               JOIN objects o ON o.id = h.object_id JOIN sessions s ON s.id = o.session_id
             WHERE substr(h.digest, 1, 8) = substr(?2, 1, 8) AND h.digest = ?2 AND t.algo = ?1 AND o.size = ?3 AND o.kind = 'file' AND o.status = 'ok' AND o.data_from IS NULL
               AND s.status IN ('complete', 'partial') AND s.expired_at IS NULL
             ORDER BY s.started DESC LIMIT 8"
        );
        let found: Vec<(ObjectRow, String)> = self
            .conn
            .prepare_cached(&sql)?
            .query_map(params![algo, digest_value(digest), size], |r| Ok((object_row(r)?, r.get(23)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (o, uuid) in found {
            if self.placed(o.id, copy, gone)? {
                return Ok(Some((o, uuid)));
            }
        }
        Ok(None)
    }

    /// Whether any archived file has exactly `size` bytes (cheap test before hashing a file
    /// to look for a duplicate).
    pub fn any_file_of_size(&self, size: i64) -> Result<bool> {
        Ok(self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM objects WHERE kind = 'file' AND size = ?1 AND status = 'ok' AND data_from IS NULL)")?
            .query_row([size], |r| r.get(0))?)
    }

    /// Record that every session part on `volume_id` read back without errors.
    pub fn set_verified(&self, volume_id: i64, at: i64) -> Result<()> {
        self.conn.execute("UPDATE session_volumes SET verified_at = ?2 WHERE volume_id = ?1", params![volume_id, at])?;
        Ok(())
    }

    pub fn expire_session(&self, id: i64, at: i64) -> Result<()> {
        self.conn.execute("UPDATE sessions SET expired_at = ?2 WHERE id = ?1", params![id, at])?;
        Ok(())
    }

    /// Volumes holding nothing still needed: every session part on them is expired, and no
    /// object of a live session takes its data from chunks placed on them.
    pub fn reusable_volumes(&self) -> Result<Vec<i64>> {
        let mut st = self.conn.prepare(
            "SELECT v.id FROM volumes v
             WHERE EXISTS (SELECT 1 FROM session_volumes sv WHERE sv.volume_id = v.id)
               AND NOT EXISTS (SELECT 1 FROM session_volumes sv JOIN sessions s ON s.id = sv.session_id
                               WHERE sv.volume_id = v.id AND s.expired_at IS NULL)
               AND NOT EXISTS (SELECT 1 FROM placements p JOIN chunks c ON c.id = p.chunk_id
                               JOIN objects o ON o.data_from = c.object_id JOIN sessions s ON s.id = o.session_id
                               WHERE p.volume_id = v.id AND s.expired_at IS NULL)",
        )?;
        Ok(st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    /// Copies of an object's data that are complete on tape and were verified after being
    /// written (`ltoarc verify` of the cartridges holding them).
    pub fn verified_copies(&self, object_id: i64) -> Result<Vec<i64>> {
        let mut st = self.conn.prepare_cached(
            "WITH d(id) AS (SELECT COALESCE((SELECT data_from FROM objects WHERE id = ?1), ?1))
             SELECT p.copy FROM chunks c JOIN placements p ON p.chunk_id = c.id JOIN objects o ON o.id = c.object_id
               LEFT JOIN session_volumes sv ON sv.session_id = o.session_id AND sv.volume_id = p.volume_id AND sv.copy = p.copy
             WHERE c.object_id = (SELECT id FROM d)
             GROUP BY p.copy
             HAVING COUNT(DISTINCT c.id) = (SELECT COUNT(*) FROM chunks WHERE object_id = (SELECT id FROM d))
                AND MIN(sv.verified_at IS NOT NULL) = 1
             ORDER BY p.copy",
        )?;
        Ok(st.query_map([object_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    // --- job runs ---------------------------------------------------------------------

    pub fn start_job_run(&self, job: &str, run: &str, log: Option<&str>) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO job_runs (job, run, started, status, log) VALUES (?1, ?2, ?3, 'running', ?4)",
            params![job, run, crate::now(), log],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn end_job_run(&self, id: i64, status: &str, summary: &str) -> Result<()> {
        self.conn.execute("UPDATE job_runs SET ended = ?2, status = ?3, summary = ?4 WHERE id = ?1", params![id, crate::now(), status, summary])?;
        Ok(())
    }

    /// A job's runs (every job's with `job` None), newest first.
    pub fn job_runs_of(&self, job: Option<&str>, limit: usize) -> Result<Vec<JobRun>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id, job, run, started, ended, status, summary, log FROM job_runs WHERE ?1 IS NULL OR job = ?1
             ORDER BY started DESC, id DESC LIMIT ?2",
        )?;
        Ok(st
            .query_map(params![job, limit as i64], |r| {
                Ok(JobRun { id: r.get(0)?, job: r.get(1)?, run: r.get(2)?, started: r.get(3)?, ended: r.get(4)?, status: r.get(5)?, summary: r.get(6)?, log: r.get(7)? })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// A job's runs, newest first.
    pub fn job_runs(&self, job: &str, limit: usize) -> Result<Vec<JobRun>> {
        self.job_runs_of(Some(job), limit)
    }

    pub fn job_run(&self, id: i64) -> Result<Option<JobRun>> {
        Ok(self
            .conn
            .query_row("SELECT id, job, run, started, ended, status, summary, log FROM job_runs WHERE id = ?1", [id], |r| {
                Ok(JobRun { id: r.get(0)?, job: r.get(1)?, run: r.get(2)?, started: r.get(3)?, ended: r.get(4)?, status: r.get(5)?, summary: r.get(6)?, log: r.get(7)? })
            })
            .optional()?)
    }

    /// Write a consistent copy of the whole catalog to `dest` (replaced atomically).
    pub fn copy_to(&self, dest: &Path) -> Result<()> {
        let tmp = dest.with_extension("tmp-copy");
        let _ = std::fs::remove_file(&tmp);
        crate::private::touch(&tmp)?;
        // One that replaces an earlier copy is for whoever could read that.
        if let Ok(md) = std::fs::metadata(dest) {
            std::fs::set_permissions(&tmp, md.permissions())?;
        }
        self.conn.execute("VACUUM INTO ?1", [tmp.to_string_lossy()])?;
        std::fs::rename(&tmp, dest)?;
        Ok(())
    }

    // --- volume catalog export -------------------------------------------------------

    /// Write a self-contained catalog of everything stored on `volume_id` to `dest`
    /// (a new SQLite file with the same schema). Must not run inside a transaction.
    pub fn export_volume(&self, volume_id: i64, dest: &Path) -> Result<()> {
        if dest.exists() {
            std::fs::remove_file(dest)?;
        }
        drop(Catalog::open_plain(dest)?);
        let dest_s = dest.to_str().ok_or_else(|| Error::Invalid("export path is not UTF-8".into()))?;
        self.conn.execute_batch("PRAGMA foreign_keys = OFF")?;
        self.conn.execute("ATTACH DATABASE ?1 AS v", [dest_s])?;
        let result = (|| -> Result<()> {
            self.conn.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS export_sessions (id INTEGER PRIMARY KEY);
                 DELETE FROM export_sessions;",
            )?;
            self.conn.execute(
                "INSERT INTO export_sessions SELECT DISTINCT session_id FROM session_volumes WHERE volume_id = ?1",
                [volume_id],
            )?;
            self.conn.execute_batch(
                "BEGIN;
                 INSERT INTO v.volumes (id, barcode, generation, kind, state, uuid, pool, library_id, element, capacity_mb,
                                        registered_at, updated_at, notes)
                   SELECT id, barcode, generation, kind, state, uuid, pool, NULL, NULL, capacity_mb, registered_at,
                          updated_at, notes FROM volumes
                   WHERE id IN (SELECT volume_id FROM session_volumes WHERE session_id IN (SELECT id FROM export_sessions));
                 INSERT INTO v.sessions SELECT * FROM sessions WHERE id IN (SELECT id FROM export_sessions);
                 INSERT INTO v.session_volumes SELECT * FROM session_volumes
                   WHERE session_id IN (SELECT id FROM export_sessions);
                 INSERT INTO v.objects SELECT * FROM objects WHERE session_id IN (SELECT id FROM export_sessions);
                 INSERT OR IGNORE INTO v.hash_types SELECT * FROM hash_types;
                 INSERT INTO v.object_hashes SELECT h.* FROM object_hashes h JOIN v.objects o ON o.id = h.object_id;
                 INSERT INTO v.chunks SELECT c.* FROM chunks c JOIN v.objects o ON o.id = c.object_id;
                 INSERT INTO v.placements SELECT p.* FROM placements p JOIN v.chunks c ON c.id = p.chunk_id;
                 INSERT OR IGNORE INTO v.paths
                   WITH RECURSIVE need(id) AS (
                     SELECT DISTINCT path_id FROM v.objects
                     UNION SELECT p.parent FROM paths p JOIN need ON p.id = need.id WHERE p.parent IS NOT NULL)
                   SELECT p.* FROM paths p WHERE p.id IN (SELECT id FROM need) AND p.id != 1;
                 COMMIT;",
            )?;
            Ok(())
        })();
        if result.is_err() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
        self.conn.execute_batch("DETACH DATABASE v; PRAGMA foreign_keys = ON")?;
        result
    }
}

/// A digest as stored: lowercase hex as the bytes it spells (half the size), anything else
/// as the text it is.
fn digest_value(digest: &str) -> rusqlite::types::Value {
    let hex = !digest.is_empty() && digest.len() % 2 == 0 && digest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !hex {
        return rusqlite::types::Value::Text(digest.to_string());
    }
    let nibble = |b: u8| if b <= b'9' { b - b'0' } else { b - b'a' + 10 };
    rusqlite::types::Value::Blob(digest.as_bytes().chunks(2).map(|p| nibble(p[0]) << 4 | nibble(p[1])).collect())
}

/// A stored digest back as text (see [`digest_value`]).
fn digest_text(r: &Row, i: usize) -> rusqlite::Result<String> {
    use rusqlite::types::ValueRef;
    Ok(match r.get_ref(i)? {
        ValueRef::Blob(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
        other => return Err(rusqlite::Error::InvalidColumnType(i, "digest".into(), other.data_type())),
    })
}

/// Migration v11: hash types in a table of their own, digests as bytes indexed by their first
/// 8, and placements keyed by (chunk, copy) with no separate row id. The volume index leaves
/// out the partition so that a record's chunks are found by volume, block and offset alone.
pub(crate) const MIGRATION_V11: &str = "
    CREATE TABLE hash_types (
        id INTEGER PRIMARY KEY,
        profile TEXT NOT NULL,
        kind TEXT NOT NULL,
        algo TEXT NOT NULL,
        UNIQUE (profile, kind, algo)
    );
    INSERT INTO hash_types (profile, kind, algo) SELECT DISTINCT profile, kind, algo FROM object_hashes ORDER BY 1, 2, 3;
    CREATE TABLE object_hashes_v11 (
        object_id INTEGER NOT NULL REFERENCES objects(id),
        type INTEGER NOT NULL REFERENCES hash_types(id),
        digest BLOB NOT NULL,
        PRIMARY KEY (object_id, type)
    ) WITHOUT ROWID;
    INSERT INTO object_hashes_v11
      SELECT h.object_id, t.id,
             CASE WHEN h.digest = '' OR length(h.digest) % 2 OR h.digest GLOB '*[^0-9a-f]*' THEN h.digest
                  ELSE unhex(h.digest) END
      FROM object_hashes h JOIN hash_types t USING (profile, kind, algo) ORDER BY 1, 2;
    DROP TABLE object_hashes;
    ALTER TABLE object_hashes_v11 RENAME TO object_hashes;
    CREATE INDEX hashes_by_digest ON object_hashes(substr(digest, 1, 8));
    CREATE TABLE placements_v11 (
        chunk_id INTEGER NOT NULL REFERENCES chunks(id),
        copy INTEGER NOT NULL,
        volume_id INTEGER NOT NULL REFERENCES volumes(id),
        partition INTEGER NOT NULL,
        block INTEGER NOT NULL,
        offset INTEGER NOT NULL,
        stored_len INTEGER,
        PRIMARY KEY (chunk_id, copy)
    ) WITHOUT ROWID;
    INSERT INTO placements_v11 SELECT chunk_id, copy, volume_id, partition, block, offset, stored_len
      FROM placements ORDER BY chunk_id, copy;
    DROP TABLE placements;
    ALTER TABLE placements_v11 RENAME TO placements;
    CREATE INDEX placements_by_volume ON placements(volume_id, block, offset);
";

/// Migration v2 as one batch: archive tables plus the `labelled` flag on volumes.
pub(crate) const MIGRATION_V2_ALL: &str = concat!(
    "ALTER TABLE volumes ADD COLUMN labelled INTEGER NOT NULL DEFAULT 1;",
    include_str!("migration_v2.sql")
);

/// Migration v3: files packed together in PACK records.
pub(crate) const MIGRATION_V3: &str = "ALTER TABLE chunks ADD COLUMN pack_offset INTEGER;";

/// Migration v6: files stored by reference to earlier data (moves, duplicates), a size
/// index to find candidates, when each session part was last verified, and expiry.
/// Migration v8: runs of scheduled jobs.
pub(crate) const MIGRATION_V8: &str = "
    CREATE TABLE job_runs (
        id INTEGER PRIMARY KEY,
        job TEXT NOT NULL,
        run TEXT NOT NULL,
        started INTEGER NOT NULL,
        ended INTEGER,
        status TEXT NOT NULL,
        summary TEXT,
        log TEXT
    );
    CREATE INDEX job_runs_by_job ON job_runs(job, started);
";

/// Migration v7: a copy's own stored size where it differs from the chunk's.
pub(crate) const MIGRATION_V7: &str = "ALTER TABLE placements ADD COLUMN stored_len INTEGER;";

pub(crate) const MIGRATION_V6: &str = "
    ALTER TABLE objects ADD COLUMN data_from INTEGER REFERENCES objects(id);
    CREATE INDEX objects_by_size ON objects(size) WHERE kind = 'file';
    CREATE INDEX objects_by_data ON objects(data_from) WHERE data_from IS NOT NULL;
    ALTER TABLE session_volumes ADD COLUMN verified_at INTEGER;
    ALTER TABLE sessions ADD COLUMN expired_at INTEGER;
";

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(session_id: i64, path_id: i64, seq: i64, kind: &str, size: i64) -> ObjectRow {
        ObjectRow { session_id, path_id, seq, kind: kind.into(), size, status: "ok".into(), ..Default::default() }
    }

    #[test]
    fn sessions_by_name() {
        let c = Catalog::in_memory().unwrap();
        let new = |uuid: &str| c.create_session(&SessionRow { uuid: uuid.into(), level: "full".into(), sources: "[]".into(), ..Default::default() }).unwrap();
        let ids = [new("2abc0000-0000"), new("abcd1111-0000"), new("abcd2222-0000"), new("12345678-0000"), new("12345678")];
        let name = |k: &str| c.session(k).map(|s| s.map(|s| s.id)).map_err(|e| e.to_string());
        assert_eq!(name("abcd1"), Ok(Some(ids[1])));
        assert_eq!(name("ABCD2222"), Ok(Some(ids[2])));
        assert_eq!(name("12345678"), Ok(Some(ids[4])), "a whole UUID before the start of another");
        assert_eq!(name("12345678-"), Ok(Some(ids[3])));
        // A number is one, though a UUID starts with it.
        assert_eq!(name("2"), Ok(Some(ids[1])));
        assert_eq!(name("2a"), Ok(Some(ids[0])));
        let e = name("abcd").unwrap_err();
        assert!(e.contains("2 sessions start with abcd: abcd1111-0000, abcd2222-0000"), "{e}");
        for none in ["", " ", "%", "abcd%", "_bcd1111", "99", "zz"] {
            assert_eq!(name(none), Ok(None), "{none:?}");
        }
        assert_eq!(c.session_by_id(ids[1]).unwrap().unwrap().uuid, "abcd1111-0000");
        assert!(c.session_by_id(99).unwrap().is_none());
    }

    #[test]
    fn sessions_views_and_export() {
        let dir = tempfile::tempdir().unwrap();
        let c = Catalog::open(&dir.path().join("c.db")).unwrap();
        let lib = c
            .upsert_library(
                &crate::LibraryRow {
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
                    bays: 1,
                    slot_base: Some(0x1000),
                    ie_base: None,
                    bay_base: Some(0x100),
                    last_seen: 0,
                },
                "lib1",
            )
            .unwrap();
        let (vol, _) = c.volume_seen("V1", Some("LTO-8"), "data", lib.id, 0x1000).unwrap();
        let un = c.register_unlabelled("PRGP04", Some("LTO-7"), lib.id, 0x1003).unwrap();
        assert!(!un.labelled);
        assert_eq!(c.unlabelled_at(lib.id, 0x1003).unwrap().unwrap().barcode, "PRGP04");
        assert!(c.register_unlabelled("V1", None, lib.id, 0x1002).is_err());

        let mut sessions = Vec::new();
        for (n, started) in [(1, 100), (2, 200)] {
            let sid = c
                .create_session(&SessionRow {
                    uuid: format!("uuid-{n}"),
                    level: "full".into(),
                    started,
                    status: "complete".into(),
                    host: "h".into(),
                    sources: "[]".into(),
                    ..Default::default()
                })
                .unwrap();
            c.add_session_volume(&SessionVolume {
                session_id: sid,
                copy: 1,
                seq: 1,
                volume_id: vol.id,
                start_object: n * 10,
                ..Default::default()
            })
            .unwrap();
            sessions.push(sid);
        }
        let dir_id = c.intern_path(b"/data/sub").unwrap();
        let f1 = c.intern_path(b"/data/sub/a.txt").unwrap();
        let f2 = c.intern_path(b"/data/b.bin").unwrap();
        assert_eq!(c.lookup_path(b"/data/sub/a.txt").unwrap(), Some(f1));
        assert_eq!(c.lookup_path(b"/data/nope").unwrap(), None);
        c.insert_object(&obj(sessions[0], dir_id, 0, "dir", 0)).unwrap();
        let o1 = c.insert_object(&obj(sessions[0], f1, 1, "file", 5)).unwrap();
        c.insert_object(&obj(sessions[0], f2, 2, "file", 7)).unwrap();
        let o1b = c.insert_object(&obj(sessions[1], f1, 0, "file", 6)).unwrap();
        let ch = c
            .insert_chunk(&ChunkRow { object_id: o1, seq: 0, offset: 0, raw_len: 5, stored_len: 5, codec: 0, blake3: vec![1; 32], ..Default::default() })
            .unwrap();
        c.insert_placement(&Placement { chunk_id: ch, copy: 1, volume_id: vol.id, partition: 0, block: 12, offset: 0, stored_len: None }).unwrap();
        c.insert_hash(o1, &HashRow { profile: "blake3".into(), kind: "content".into(), algo: "blake3".into(), digest: "ab".into() })
            .unwrap();

        let data = c.lookup_path(b"/data").unwrap().unwrap();
        let all = c.resolve(data, View::default()).unwrap();
        let names: Vec<_> = all.iter().map(|(p, o)| (String::from_utf8_lossy(p).to_string(), o.size)).collect();
        assert_eq!(names, [("/data/b.bin".into(), 7), ("/data/sub".into(), 0), ("/data/sub/a.txt".into(), 6)]);
        let old = c.resolve(data, View { as_of: Some(150), session: None }).unwrap();
        assert_eq!(old.iter().find(|(p, _)| p.ends_with(b"a.txt")).unwrap().1.id, o1);
        assert_eq!(c.latest(f1, View::default()).unwrap().unwrap().id, o1b);
        let kids = c.children(data, View::default()).unwrap();
        assert_eq!(kids.iter().map(|k| k.1.clone()).collect::<Vec<_>>(), vec![b"b.bin".to_vec(), b"sub".to_vec()]);
        assert!(c.has_visible_below(ROOT_PATH, View::default()).unwrap());
        assert_eq!(c.chunk_placements(o1).unwrap()[0].barcode, "V1");
        assert_eq!(c.object_locations(o1).unwrap(), vec![(1, "V1".to_string(), 0, 12)]);
        assert_eq!(c.volume_placements(vol.id).unwrap().len(), 1);

        let out = dir.path().join("vol.db");
        c.export_volume(vol.id, &out).unwrap();
        let e = Catalog::open_plain(&out).unwrap();
        assert_eq!(e.sessions().unwrap().len(), 2);
        let ed = e.lookup_path(b"/data").unwrap().unwrap();
        assert_eq!(e.resolve(ed, View::default()).unwrap().len(), 3);
        assert_eq!(e.hashes(o1).unwrap()[0].digest, "ab");
        assert_eq!(e.volume("V1").unwrap().unwrap().library_id, None);
    }

    /// A folder renamed between sessions: the incremental one records whiteouts for the old
    /// folder and its files, which leave the listings of later views, and so does a folder
    /// implied only by files that were deleted.
    #[test]
    fn renamed_folder_leaves_later_views() {
        let c = Catalog::in_memory().unwrap();
        let session = |started| {
            c.create_session(&SessionRow {
                uuid: format!("uuid-{started}"),
                level: "full".into(),
                started,
                status: "complete".into(),
                host: "h".into(),
                sources: "[]".into(),
                ..Default::default()
            })
            .unwrap()
        };
        let (full, inc) = (session(100), session(200));
        let photos = c.intern_path(b"/data/photos").unwrap();
        let old = c.intern_path(b"/data/photos/kyoto").unwrap();
        let new = c.intern_path(b"/data/photos/kyoto-autumn").unwrap();
        let gone = c.intern_path(b"/data/tmp/x.log").unwrap();
        c.insert_object(&obj(full, photos, 0, "dir", 0)).unwrap();
        c.insert_object(&obj(full, old, 1, "dir", 0)).unwrap();
        c.insert_object(&obj(full, gone, 2, "file", 1)).unwrap();
        c.insert_object(&obj(inc, photos, 0, "dir", 0)).unwrap();
        c.insert_object(&obj(inc, new, 1, "dir", 0)).unwrap();
        c.insert_object(&obj(inc, old, 2, "whiteout", 0)).unwrap();
        c.insert_object(&obj(inc, gone, 3, "whiteout", 0)).unwrap();
        for (n, name) in [b"a.ARW", b"b.ARW"].into_iter().enumerate() {
            let n = n as i64;
            c.insert_object(&obj(full, c.path_child(old, name).unwrap(), 3 + n, "file", 9)).unwrap();
            c.insert_object(&obj(inc, c.path_child(new, name).unwrap(), 4 + n, "file", 9)).unwrap();
            c.insert_object(&obj(inc, c.path_child(old, name).unwrap(), 6 + n, "whiteout", 0)).unwrap();
        }
        let data = c.lookup_path(b"/data").unwrap().unwrap();
        let tmp = c.lookup_path(b"/data/tmp").unwrap().unwrap();
        let names = |dir, view| -> Vec<(String, bool)> {
            c.entries(dir, view).unwrap().into_iter().map(|(_, n, o)| (String::from_utf8(n).unwrap(), o.is_some())).collect()
        };
        let latest = View::default();
        assert_eq!(names(photos, latest), [("kyoto-autumn".into(), true)]);
        assert_eq!(names(new, latest), [("a.ARW".into(), true), ("b.ARW".into(), true)]);
        assert!(names(old, latest).is_empty());
        assert!(c.latest(old, latest).unwrap().is_none());
        assert!(!c.has_visible_below(old, latest).unwrap());
        assert_eq!(names(data, latest), [("photos".into(), true)], "tmp/ held only a deleted file");
        assert_eq!(names(ROOT_PATH, latest), [("data".into(), false)]);
        assert_eq!(c.resolve(data, latest).unwrap().len(), 4);
        // Earlier views still show the folder as it was.
        for view in [View { as_of: Some(150), session: None }, View { as_of: None, session: Some(full) }] {
            assert_eq!(names(photos, view), [("kyoto".into(), true)]);
            assert_eq!(names(old, view), [("a.ARW".into(), true), ("b.ARW".into(), true)]);
            assert_eq!(names(data, view), [("photos".into(), true), ("tmp".into(), false)]);
        }
        assert!(names(tmp, View { as_of: Some(250), session: None }).is_empty());
    }

    /// Versions whose data is not held stay out of every view but that of their own session;
    /// an incremental session still compares with them, so that it reads the files again.
    #[test]
    fn versions_without_data_are_passed_over() {
        let c = Catalog::in_memory().unwrap();
        let session = |started, status: &str| {
            c.create_session(&SessionRow {
                uuid: format!("uuid-{started}"),
                level: "full".into(),
                started,
                status: status.into(),
                host: "h".into(),
                sources: "[]".into(),
                ..Default::default()
            })
            .unwrap()
        };
        let (first, second, third) = (session(100, "complete"), session(200, "partial"), session(300, "complete"));
        let dir = c.intern_path(b"/data/docs").unwrap();
        c.insert_object(&obj(first, dir, 0, "dir", 0)).unwrap();
        let mut seq = 0;
        let mut add = |session, path: i64, kind: &str, status: &str| {
            seq += 1;
            c.insert_object(&ObjectRow { status: status.into(), ..obj(session, path, seq, kind, 10) }).unwrap()
        };
        let path = |name: &str| c.path_child(dir, name.as_bytes()).unwrap();
        let bad = ["truncated", "unreadable", "lost", "unresolved"];
        let mut held = Vec::new();
        for status in bad {
            held.push((path(status), add(first, path(status), "file", "ok"), add(second, path(status), "file", status)));
        }
        // Read while it changed: its data is held.
        add(first, path("changed"), "file", "ok");
        let changed = add(second, path("changed"), "file", "changed");
        // Never read; read again later; deleted before it could be read again.
        let never = add(second, path("never"), "file", "unreadable");
        add(second, path("again"), "file", "unreadable");
        let again = add(third, path("again"), "file", "ok");
        add(second, path("deleted"), "file", "unreadable");
        add(third, path("deleted"), "whiteout", "ok");

        let latest = View::default();
        for (p, good, _) in &held {
            assert_eq!(c.latest(*p, latest).unwrap().unwrap().id, *good);
        }
        assert_eq!(c.latest(path("changed"), latest).unwrap().unwrap().id, changed);
        assert_eq!(c.latest(path("again"), latest).unwrap().unwrap().id, again);
        assert!(c.latest(path("never"), latest).unwrap().is_none());
        let names = |rows: Vec<Vec<u8>>| rows.into_iter().map(|n| String::from_utf8_lossy(&n).rsplit('/').next().unwrap().to_string()).collect::<Vec<_>>();
        let shown = ["again", "changed", "lost", "truncated", "unreadable", "unresolved"];
        assert_eq!(names(c.children(dir, latest).unwrap().into_iter().map(|e| e.1).collect()), shown);
        assert_eq!(names(c.entries(dir, latest).unwrap().into_iter().map(|e| e.1).collect()), shown);
        assert_eq!(c.resolve(dir, latest).unwrap().len(), 1 + shown.len());
        assert_eq!(c.summarize(dir, latest).unwrap().sessions.iter().map(|s| s.1).sum::<i64>(), shown.len() as i64);
        // What last backed up a file is the session that has its data.
        let last = c.last_backups(dir, latest).unwrap();
        assert_eq!(last[&path("lost")].0, first);
        assert_eq!(last[&path("changed")].0, second);
        assert!(!last.contains_key(&path("never")));

        // Which were left out: the newest versions only, below a folder or of one file.
        let over = |id, view| c.passed_over(id, view).unwrap();
        assert_eq!(names(over(dir, latest).into_iter().map(|(p, _)| p).collect()), ["lost", "never", "truncated", "unreadable", "unresolved"]);
        assert!(over(dir, latest).iter().all(|(_, o)| o.session_id == second && o.not_held().is_some()));
        assert_eq!(over(path("never"), latest)[0].1.id, never);
        assert!(over(path("again"), latest).is_empty());
        let then = |t| View { as_of: Some(t), session: None };
        assert_eq!(names(over(dir, then(250)).into_iter().map(|(p, _)| p).collect()).len(), 7, "again and deleted as well");
        assert!(over(dir, then(150)).is_empty());

        // The session asked for shows what it recorded.
        let own = View { as_of: None, session: Some(second) };
        for (p, _, version) in &held {
            let o = c.latest(*p, own).unwrap().unwrap();
            assert_eq!((o.id, o.not_held().is_some()), (*version, true));
        }
        assert!(over(dir, own).is_empty());
        // Of a partial session, what a later run should save again counts; what it never had not.
        assert_eq!(c.uncovered_entries(second).unwrap(), 2, "truncated and changed");

        let state: HashMap<Vec<u8>, String> = c.state_of(&[first, second]).unwrap().into_iter().map(|(p, o)| (p, o.status)).collect();
        for status in bad {
            assert_eq!(state[format!("/data/docs/{status}").as_bytes()], status);
        }
    }
}
