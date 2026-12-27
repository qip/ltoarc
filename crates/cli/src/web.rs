//! The web interface, served by ltoarcd (`web = "ADDR"` in [daemon], or `--web ADDR`).
//!
//! Pages (web/*, built into the binary) over a JSON API on the catalog and the scheduler:
//! drives and libraries, cartridges, sessions, the archive as of any time, jobs and their
//! runs with live logs. Actions (run a job, restore, verify, load and unload, moving
//! cartridges between slots, inventory, hardware scan, wear check, cleaning, an ad-hoc backup
//! or its plan)
//! run as child `ltoarc` commands that
//! the daemon tracks, recorded as runs of the pseudo-job `@KIND` with their logs.
//!
//! Access needs the token in the state directory (`ltoarc daemon url` prints a link that
//! logs in with it), sent as `Authorization: Bearer TOKEN`, or a login made with it, whose id
//! is in a cookie (HttpOnly, SameSite=Strict). Requests that change anything are POSTs carrying `X-Ltoarc: 1`, which a
//! page on another site cannot send. Bind to loopback, or put a TLS proxy in front.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use anyhow::{anyhow, Context as _, Result};
use chrono::Local;
use globset::Glob;
use ltoarc_catalog::{private, Catalog, DriveRow, LibraryRow, ObjectRow, SessionRow, StatsRow, View, VolumeRow, ROOT_PATH};
use serde_json::{json, Value};

use crate::daemon::{Shared, Task, Unrecorded};
use crate::http::{serve, Method, Patience, Reply, Request};
use crate::lease::{Leases, Priority};

pub struct Web {
    pub shared: Arc<Mutex<Shared>>,
    pub catalog: PathBuf,
    pub state: PathBuf,
    pub exe: PathBuf,
    pub child_args: Vec<OsString>,
    pub lock_dir: PathBuf,
    pub token: String,
    /// `[backup]` from the config: the defaults the backup dialog starts from.
    pub backup: crate::ctx::BackupDefaults,
}

const INDEX: &str = include_str!("../web/index.html");
const APP: &str = include_str!("../web/app.js");
const STYLE: &str = include_str!("../web/style.css");
const ICON: &str = include_str!("../web/icon.svg");

/// Entries a listing returns at most.
const LIST_MAX: usize = 5000;
/// Log bytes a request returns at most.
const LOG_CHUNK: u64 = 256 << 10;

/// Serve on `addr`, with a few workers (each with its own catalog connection) for all requests;
/// returns the address bound.
pub fn start(addr: &str, web: Web) -> Result<String> {
    // (One for as long as the daemon runs.)
    let web: &'static Web = Box::leak(Box::new(web));
    let listener = std::net::TcpListener::bind(addr).with_context(|| format!("web interface on {addr}"))?;
    let mut idle = Vec::new();
    for _ in 0..4 {
        let cat = Catalog::open(&web.catalog)?;
        cat.wait_at_most(crate::daemon::CATALOG_WAIT)?;
        idle.push(Worker { leases: Leases::new(web.lock_dir.clone(), Priority::Interactive, "ltoarcd web"), web, cat });
    }
    let site = Site { web, logins: Logins::load(web.state.join("web.logins"), &web.token), idle: Mutex::new(idle), freed: Condvar::new() };
    Ok(serve(listener, Patience::default(), move |rq| site.answer(rq))?.to_string())
}

/// An error with the HTTP status to answer it with.
#[derive(Debug)]
struct Status(u16, String);

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for Status {}

fn http(code: u16, msg: impl Into<String>) -> anyhow::Error {
    Status(code, msg.into()).into()
}

fn json_reply(code: u16, v: &Value) -> Reply {
    Reply::new(code, "application/json", serde_json::to_vec(v).unwrap_or_default()).with("Cache-Control", "no-store")
}

fn error_reply(code: u16, msg: &str) -> Reply {
    json_reply(code, &json!({ "error": msg }))
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                Ok(v) => {
                    out.push(v);
                    i += 2;
                }
                Err(_) => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&').filter(|p| !p.is_empty()).map(|p| p.split_once('=').unwrap_or((p, ""))).map(|(k, v)| (decode(k), decode(v))).collect()
}

fn arg<'q>(q: &'q HashMap<String, String>, k: &str) -> Result<&'q str> {
    q.get(k).map(String::as_str).filter(|v| !v.is_empty()).ok_or_else(|| http(400, format!("missing {k}")))
}

fn text(b: &Value, k: &str) -> Result<Option<String>> {
    match &b[k] {
        Value::Null => Ok(None),
        Value::String(s) if s.trim().is_empty() => Ok(None),
        Value::String(s) => Ok(Some(s.trim().to_string())),
        _ => Err(http(400, format!("{k}: expected text"))),
    }
}

fn flag(b: &Value, k: &str) -> bool {
    b[k].as_bool().unwrap_or(false)
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// "drwxr-xr-x" for an object.
fn mode_string(kind: &str, mode: i64) -> String {
    let t = match kind {
        "dir" => 'd',
        "symlink" => 'l',
        "fifo" => 'p',
        "char" => 'c',
        "block" => 'b',
        "socket" => 's',
        _ => '-',
    };
    let mut s = String::from(t);
    for shift in [6, 3, 0] {
        let b = (mode >> shift) & 7;
        s.push(if b & 4 != 0 { 'r' } else { '-' });
        s.push(if b & 2 != 0 { 'w' } else { '-' });
        s.push(if b & 1 != 0 { 'x' } else { '-' });
    }
    s
}

fn object_json(o: &ObjectRow) -> Value {
    json!({
        "id": o.id, "session": o.session_id, "kind": o.kind, "size": o.size,
        "mtime": o.mtime_ns.div_euclid(1_000_000_000), "mode": mode_string(&o.kind, o.mode),
        "user": o.user.clone().unwrap_or_else(|| o.uid.to_string()), "group": o.grp.clone().unwrap_or_else(|| o.gid.to_string()),
        "status": o.status, "target": o.target.as_deref().map(lossy), "by_reference": o.data_from.is_some(),
    })
}

/// Large catalog requests: one at a time across the web workers ([`Worker::heavy`]).
static HEAVY: Mutex<()> = Mutex::new(());
/// How long a large catalog request may take before it is stopped.
const HEAVY_BUDGET: Duration = Duration::from_secs(20);
/// How long a listing may spend looking up cartridges before it goes without them.
const LIST_BUDGET: Duration = Duration::from_secs(2);

/// Lower this thread's CPU priority (nice 10) and I/O priority (best effort, lowest level), so
/// a running backup wins over it. Best effort: failures are ignored.
fn background_priority() {
    // SAFETY: plain syscalls about the calling thread.
    unsafe {
        let tid = libc::gettid();
        libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, 10);
        // ioprio_set(IOPRIO_WHO_PROCESS, tid, IOPRIO_CLASS_BE << 13 | 7)
        libc::syscall(libc::SYS_ioprio_set, 1, tid, (2 << 13) | 7);
    }
}

/// The error is a catalog query stopped by its deadline.
fn interrupted(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<ltoarc_catalog::Error>().is_some_and(|x| x.interrupted()))
}

/// Which session backed up each of `objects`, when, and the cartridges holding its data. With a
/// `budget`, cartridges are left out if looking them up takes longer (then false).
fn backed_up(cat: &Catalog, objects: &[&ObjectRow], budget: Option<Duration>) -> Result<(BackedUp, bool)> {
    let sessions: HashMap<i64, SessionRow> = cat.sessions()?.into_iter().map(|s| (s.id, s)).collect();
    let ids: Vec<i64> = objects.iter().filter(|o| o.kind == "file").map(|o| o.id).collect();
    let deadline = budget.map(|b| cat.deadline(b));
    let tapes = cat.objects_volumes(&ids);
    drop(deadline);
    let (tapes, complete) = match tapes {
        Ok(t) => (t, true),
        Err(e) if e.interrupted() => (HashMap::new(), false),
        Err(e) => return Err(e.into()),
    };
    Ok((BackedUp { sessions, tapes }, complete))
}

/// About the folder `id` (at `path`) in `view`: see [`Worker::tree`].
fn tree_summary(cat: &Catalog, path: &str, id: i64, view: View) -> Result<Value> {
    let sum = cat.summarize(id, view)?;
    let all: HashMap<i64, SessionRow> = cat.sessions()?.into_iter().map(|s| (s.id, s)).collect();
    let (mut files, mut bytes, mut entries) = (0i64, 0i64, 0i64);
    let mut sessions: Vec<Value> = Vec::new();
    for (sid, f, b, n) in &sum.sessions {
        files += f;
        bytes += b;
        entries += n;
        if let Some(s) = all.get(sid) {
            sessions.push(json!({ "short": &s.uuid[..8.min(s.uuid.len())], "started": s.started, "job": s.job, "level": s.level,
                "status": session_status(s), "files": f, "bytes": b, "entries": n }));
        }
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s["started"].as_i64().unwrap_or(0)));
    let tapes: Vec<Value> = sum.tapes.iter().map(|(copy, barcode, f, b)| json!({ "copy": copy, "barcode": barcode, "files": f, "bytes": b })).collect();
    Ok(json!({ "path": path, "entries": entries, "files": files, "bytes": bytes,
        "last_backup": sessions.first().map(|s| s["started"].clone()), "sessions": sessions, "tapes": tapes }))
}

/// Sessions and cartridges for annotating archive listings.
struct BackedUp {
    sessions: HashMap<i64, SessionRow>,
    tapes: HashMap<i64, Vec<(i64, String)>>,
}

impl BackedUp {
    /// Add to `j` (the object's JSON) when and by which session `o` was backed up, and where its
    /// data is: "tapes", the cartridges of its first copy, and "copies", how many copies.
    fn annotate(&self, o: &ObjectRow, j: &mut Value) {
        if let Some(s) = self.sessions.get(&o.session_id) {
            j["session_short"] = s.uuid[..8.min(s.uuid.len())].into();
            j["backed_up"] = s.started.into();
            j["job"] = s.job.clone().into();
        }
        if let Some(t) = self.tapes.get(&o.id) {
            let first = t.iter().map(|x| x.0).min().unwrap_or(1);
            j["tapes"] = t.iter().filter(|x| x.0 == first).map(|x| x.1.clone()).collect::<Vec<_>>().into();
            let mut copies: Vec<i64> = t.iter().map(|x| x.0).collect();
            copies.dedup();
            j["copies"] = copies.len().into();
        }
    }
}

fn session_status(s: &SessionRow) -> &str {
    if s.expired_at.is_some() { "expired" } else { &s.status }
}

fn stats_json(rows: &[StatsRow], keys: &[&str], drives: &[DriveRow]) -> Value {
    rows.iter()
        .map(|r| {
            let mut data = serde_json::Map::new();
            for k in keys {
                if let Some(v) = r.data.get(*k) {
                    data.insert((*k).into(), v.clone());
                }
            }
            json!({
                "at": r.taken_at, "event": r.event,
                "drive": r.drive_id.and_then(|id| drives.iter().find(|d| d.id == id)).map(|d| d.name.clone()),
                "data": data,
            })
        })
        .collect()
}

const DRIVE_KEYS: &[&str] = &[
    "lifetime_volume_loads",
    "lifetime_cleanings",
    "lifetime_power_on_hours",
    "lifetime_head_hours",
    "head_hours_since_cleaning",
    "lifetime_meters",
    "hard_write_errors",
    "hard_read_errors",
    "tapealerts",
];
const TAPE_KEYS: &[&str] = &[
    "load_count",
    "mib_written_life",
    "mib_read_life",
    "bom_passes",
    "mot_passes",
    "recovered_write_errors",
    "unrecovered_write_errors",
    "recovered_read_errors",
    "unrecovered_read_errors",
    "volume_lifetime_remaining",
    "remaining_mib",
];

struct Worker<'w> {
    web: &'w Web,
    cat: Catalog,
    leases: Leases,
}

/// What every request is answered from: the pages, the logins, and the workers, one of which a
/// request has only while its answer is made. Reading from and writing to a slow client takes
/// none.
struct Site {
    web: &'static Web,
    logins: Logins,
    idle: Mutex<Vec<Worker<'static>>>,
    freed: Condvar,
}

/// A worker, until it goes back.
struct Busy<'s>(&'s Site, Option<Worker<'static>>);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.idle.lock().unwrap_or_else(|e| e.into_inner()).extend(self.1.take());
        self.0.freed.notify_one();
    }
}

impl Site {
    fn worker(&self) -> Busy<'_> {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(w) = idle.pop() {
                return Busy(self, Some(w));
            }
            idle = self.freed.wait(idle).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn answer(&self, rq: &mut Request) -> Reply {
        let target = rq.target.clone();
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let r = match (rq.method, path) {
            (Method::Get, "/") | (Method::Get, "/index.html") => Reply::new(200, "text/html; charset=utf-8", INDEX.into()),
            (Method::Get, "/app.js") => Reply::new(200, "text/javascript; charset=utf-8", APP.into()),
            (Method::Get, "/style.css") => Reply::new(200, "text/css; charset=utf-8", STYLE.into()),
            (Method::Get, "/icon.svg") => Reply::new(200, "image/svg+xml", ICON.into()),
            (Method::Post, "/api/login") => self.login(rq),
            (Method::Post, "/api/logout") => {
                if let Some(id) = login_cookie(rq) {
                    self.logins.end(id);
                }
                json_reply(200, &json!({})).with("Set-Cookie", "ltoarc=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
            }
            (m, p) if p.starts_with("/api/") => {
                if !self.authorized(rq) {
                    error_reply(401, "log in first")
                } else if m == Method::Post && rq.header("X-Ltoarc") != Some("1") {
                    error_reply(403, "requests that change something need the X-Ltoarc: 1 header")
                } else {
                    let body = if m == Method::Post { read_json(rq, 1 << 20) } else { Ok(Value::Null) };
                    match body.and_then(|b| self.worker().1.as_ref().expect("a worker not given back").api(&m, p, &parse_query(query), b)) {
                        Ok(v) => json_reply(200, &v),
                        Err(e) => match e.downcast_ref::<Status>() {
                            Some(s) => error_reply(s.0, &s.1),
                            None => error_reply(400, &format!("{e:#}")),
                        },
                    }
                }
            }
            _ => error_reply(404, "not found"),
        };
        r.with("X-Content-Type-Options", "nosniff")
            .with("Referrer-Policy", "no-referrer")
            .with("Content-Security-Policy", "default-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'")
    }

    fn authorized(&self, rq: &Request) -> bool {
        match rq.header("Authorization").and_then(|v| v.strip_prefix("Bearer ")) {
            Some(t) => same(t.trim(), &self.web.token),
            None => login_cookie(rq).is_some_and(|id| self.logins.holds(id)),
        }
    }

    fn login(&self, rq: &mut Request) -> Reply {
        let token = read_json(rq, 4096).ok().and_then(|b| b["token"].as_str().map(str::to_string)).unwrap_or_default();
        if !same(token.trim(), &self.web.token) {
            return error_reply(401, "wrong token");
        }
        json_reply(200, &json!({})).with("Set-Cookie", format!("ltoarc={}; HttpOnly; SameSite=Strict; Path=/; Max-Age={LOGIN_SECS}", self.logins.begin()))
    }
}

fn login_cookie<'r>(rq: &'r Request) -> Option<&'r str> {
    rq.header("Cookie")?.split(';').map(str::trim).find_map(|kv| kv.strip_prefix("ltoarc="))
}

/// How long a login lasts.
const LOGIN_SECS: i64 = 30 * 86400;

/// The browsers logged in. Each has an id of its own in its cookie, not the token: logging out
/// ends that one wherever the cookie got to, and it ends by itself after [`LOGIN_SECS`]. They
/// are kept in a file, to outlast the daemon, for as long as the token stays the same.
struct Logins {
    file: PathBuf,
    /// The token they came with, by its hash.
    of: String,
    /// Until when each lasts, by id.
    open: Mutex<HashMap<String, i64>>,
}

impl Logins {
    fn load(file: PathBuf, token: &str) -> Logins {
        let mut h = ltoarc_engine::hash::Algo::parse("blake3").expect("built in").hasher();
        h.update(token.as_bytes());
        let of = h.finish();
        let v: Value = std::fs::read(&file).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let open = match (v["of"] == of.as_str(), v["logins"].as_object()) {
            (true, Some(l)) => l.iter().filter_map(|(id, until)| Some((id.clone(), until.as_i64()?))).collect(),
            _ => HashMap::new(),
        };
        Logins { file, of, open: Mutex::new(open) }
    }

    fn change(&self, f: impl FnOnce(&mut HashMap<String, i64>)) {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut open);
        let now = Local::now().timestamp();
        open.retain(|_, until| *until > now);
        let tmp = self.file.with_extension("tmp");
        let saved = private::file(&tmp)
            .and_then(|mut f| f.write_all(json!({ "of": self.of, "logins": *open }).to_string().as_bytes()))
            .and_then(|()| std::fs::rename(&tmp, &self.file));
        if let Err(e) = saved {
            eprintln!("ltoarcd: warning: logins to the web interface will not outlast the daemon: {}: {e}", self.file.display());
        }
    }

    /// A new one: its id.
    fn begin(&self) -> String {
        let id = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        self.change(|open| {
            open.insert(id.clone(), Local::now().timestamp() + LOGIN_SECS);
        });
        id
    }

    fn holds(&self, id: &str) -> bool {
        let now = Local::now().timestamp();
        self.open.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(k, until)| same(k, id) && *until > now)
    }

    fn end(&self, id: &str) {
        if self.holds(id) {
            self.change(|open| {
                open.remove(id);
            });
        }
    }
}

impl Worker<'_> {
    fn api(&self, m: &Method, path: &str, q: &HashMap<String, String>, body: Value) -> Result<Value> {
        match (m, path) {
            (Method::Get, "/api/overview") => self.overview(),
            (Method::Get, "/api/library") => self.library(),
            (Method::Get, "/api/volumes") => self.volumes(),
            (Method::Get, "/api/volume") => self.volume(arg(q, "barcode")?),
            (Method::Get, "/api/sessions") => self.sessions(),
            (Method::Get, "/api/session") => self.session(arg(q, "id")?),
            (Method::Get, "/api/ls") => self.ls(q),
            (Method::Get, "/api/stat") => self.stat(q),
            (Method::Get, "/api/find") => self.find(q),
            (Method::Get, "/api/tree") => self.tree(q),
            (Method::Get, "/api/folders") => self.folders(q),
            (Method::Get, "/api/jobs") => self.jobs(),
            (Method::Get, "/api/runs") => self.runs(q),
            (Method::Get, "/api/log") => self.log(q),
            (Method::Get, "/api/drive") => self.drive(arg(q, "name")?),
            (Method::Get, "/api/host") => self.host(),
            (Method::Get, "/api/space") => self.space(arg(q, "path")?),
            (Method::Post, "/api/run-job") => {
                let name = text(&body, "name")?.ok_or_else(|| http(400, "missing name"))?;
                crate::daemon::queue(&mut self.web.shared.lock().unwrap(), &name).map_err(|e| http(409, e.to_string()))?;
                Ok(json!({ "queued": name }))
            }
            (Method::Post, "/api/task") => self.task(&body),
            (Method::Post, "/api/stop") => self.stop(&body),
            _ => Err(http(404, "no such call")),
        }
    }

    // --- buffering ---------------------------------------------------------------------------

    /// What the backup dialog needs to size the buffer and estimate shoe-shining: this host's
    /// memory, the config's defaults, and each drive's thrashing as `calibrate` measured it
    /// (or as an IBM LTO-8 with LTO-7 media did, for drives not calibrated).
    fn host(&self) -> Result<Value> {
        use ltoarc_engine::bench::DriveBench;
        let stats = |b: &DriveBench, taken: Option<i64>| {
            json!({
                "max_write_mbps": b.max_write_mbps, "full_per_gb": b.thrash_full_per_gb, "per_stop": b.thrash_per_stop,
                "paced": b.thrash_paced, "taken": taken,
            })
        };
        let benches = self.cat.benchmarks()?;
        let drives: Vec<Value> = self
            .cat
            .drives()?
            .iter()
            .map(|d| {
                let prefix = format!("{}/", d.serial);
                let measured: Vec<Value> = benches
                    .iter()
                    .filter(|(kind, key, _, _)| kind == "drive" && key.starts_with(&prefix))
                    .filter_map(|(_, key, taken, data)| {
                        let b: DriveBench = serde_json::from_value(data.clone()).ok()?;
                        b.thrash_per_stop?;
                        let mut j = stats(&b, Some(*taken));
                        j["generation"] = json!(&key[prefix.len()..]);
                        Some(j)
                    })
                    .collect();
                json!({ "name": d.name, "product": d.product.trim(), "generation": d.generation, "measured": measured })
            })
            .collect();
        let b = &self.web.backup;
        Ok(json!({
            "mem_total": ltoarc_engine::ringbuf::meminfo("MemTotal:"),
            "mem_available": ltoarc_engine::ringbuf::meminfo("MemAvailable:"),
            "buffer_default": ltoarc_engine::ringbuf::Config::default_for_host().capacity,
            "backup": { "pace": b.pace, "buffer": b.buffer, "spool": b.spool, "spool_size": b.spool_size },
            "drives": drives,
            "assumed": stats(&DriveBench::assumed(), None),
        }))
    }

    /// Free space for a spool folder (or the nearest folder above it that exists).
    fn space(&self, path: &str) -> Result<Value> {
        let p = Path::new(path);
        if !p.is_absolute() {
            return Err(http(400, "the spool folder must be an absolute path"));
        }
        let at = p.ancestors().find(|a| a.exists()).unwrap_or(Path::new("/"));
        Ok(json!({ "path": path, "exists": p.is_dir(), "free": crate::archive::free_space(at)? }))
    }

    // --- hardware and cartridges ----------------------------------------------------------

    fn drive_json(&self, d: &DriveRow, libs: &[LibraryRow], vols: &[VolumeRow]) -> Result<Value> {
        let lib = d.library_id.and_then(|id| libs.iter().find(|l| l.id == id));
        let loaded = vols.iter().find(|v| v.library_id.is_some() && v.library_id == d.library_id && v.element.is_some() && v.element == d.element);
        let last = self.cat.drive_stats(d.id, 1)?.into_iter().next();
        let alerts: Vec<i64> = last
            .as_ref()
            .and_then(|r| r.data.get("tapealerts"))
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(|x| x["flag"].as_i64()).collect())
            .unwrap_or_default();
        let waiting: Vec<Value> =
            self.leases.waiting_for(d).into_iter().map(|(pid, what, since)| json!({ "pid": pid, "what": what, "since": since as i64 })).collect();
        Ok(json!({
            "name": d.name, "serial": d.serial, "vendor": d.vendor, "product": d.product, "revision": d.revision,
            "generation": d.generation, "state": d.state, "backend": d.backend,
            "library": lib.map(|l| l.name.clone()),
            "bay": lib.zip(d.element).map(|(l, e)| l.element_name(e)),
            "loaded": loaded.map(|v| v.barcode.clone()),
            "holder": (d.state == "attached").then(|| self.leases.holder(d)).flatten(),
            "waiting": waiting,
            "stats": stats_json(last.as_slice(), DRIVE_KEYS, &[]).get(0).cloned(),
            "needs_cleaning": alerts.contains(&20) || alerts.contains(&21),
        }))
    }

    fn volume_json(&self, v: &VolumeRow, libs: &[LibraryRow], sessions: &[SessionRow]) -> Result<Value> {
        let lib = v.library_id.and_then(|id| libs.iter().find(|l| l.id == id));
        let parts = self.cat.volume_sessions(v.id)?;
        let live: Vec<&SessionRow> =
            sessions.iter().filter(|s| s.expired_at.is_none() && parts.iter().any(|p| p.session_id == s.id)).collect();
        let room = crate::fit::room(&self.cat, v, false)?;
        let cap = crate::fit::capacity(v);
        let last = self.cat.volume_stats(v.id, 1)?.into_iter().next();
        Ok(json!({
            "barcode": v.barcode, "generation": v.generation, "kind": v.kind, "state": v.state, "pool": v.pool,
            "labelled": v.labelled, "uuid": v.uuid,
            "library": lib.map(|l| l.name.clone()),
            "place": lib.zip(v.element).map(|(l, e)| l.element_name(e)),
            "capacity": cap,
            "room": room.as_ref().map(|r| r.bytes), "room_how": room.as_ref().map(|r| r.how),
            "sessions": live.len(),
            "last_written": live.iter().filter_map(|s| s.ended).max(),
            "verified_at": parts.iter().filter_map(|p| p.verified_at).max(),
            "life_percent": last.as_ref().and_then(|r| r.data.get("volume_lifetime_remaining")).cloned(),
            "loads": last.as_ref().and_then(|r| r.data.get("load_count")).cloned(),
            "writable": crate::ctx::writable(v),
        }))
    }

    fn overview(&self) -> Result<Value> {
        let libs = self.cat.libraries()?;
        let vols = self.cat.volumes()?;
        let drives: Vec<Value> = self.cat.drives()?.iter().map(|d| self.drive_json(d, &libs, &vols)).collect::<Result<_>>()?;
        let mut states: BTreeMap<String, usize> = BTreeMap::new();
        for v in &vols {
            *states.entry(if v.kind == "data" { v.state.clone() } else { v.kind.clone() }).or_default() += 1;
        }
        let sessions = self.cat.sessions()?;
        let live: Vec<&SessionRow> = sessions.iter().filter(|s| s.expired_at.is_none()).collect();
        let recent: Vec<Value> = sessions.iter().rev().take(6).map(|s| self.session_brief(s, &vols)).collect::<Result<_>>()?;
        let events: Vec<Value> = self
            .cat
            .events(None, 15)?
            .into_iter()
            .map(|(at, kind, subject, message)| json!({ "at": at, "kind": kind, "subject": subject, "message": message }))
            .collect();
        let sh = self.web.shared.lock().unwrap();
        let next = sh.next.iter().min_by_key(|(_, t)| **t).map(|(n, t)| json!({ "job": n, "at": t.timestamp() }));
        let daemon = json!({ "jobs": sh.jobs.job.len(), "queued": sh.queue.len(), "stopping": sh.stopping, "parallel": sh.parallel, "next": next });
        drop(sh);
        Ok(json!({
            "host": std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim(),
            "version": env!("CARGO_PKG_VERSION"),
            "now": Local::now().timestamp(),
            "daemon": daemon,
            "libraries": libs.iter().map(|l| json!({ "name": l.name, "vendor": l.vendor, "product": l.product, "slots": l.slots, "ie_slots": l.ie_slots, "bays": l.bays,
                "cartridges": vols.iter().filter(|v| v.library_id == Some(l.id) && v.element.is_some()).count() })).collect::<Vec<_>>(),
            "drives": drives,
            "cartridges": { "count": vols.len(), "states": states },
            "sessions": { "count": live.len(), "files": live.iter().map(|s| s.files).sum::<i64>(), "bytes": live.iter().map(|s| s.bytes).sum::<i64>(),
                "stored": live.iter().map(|s| s.stored_bytes).sum::<i64>() },
            "running": self.running()?,
            "runs": self.cat.job_runs_of(None, 10)?.iter().map(run_json).collect::<Vec<_>>(),
            "recent_sessions": recent,
            "events": events,
        }))
    }

    fn library(&self) -> Result<Value> {
        let libs = self.cat.libraries()?;
        let vols = self.cat.volumes()?;
        let drives = self.cat.drives()?;
        let sessions = self.cat.sessions()?;
        let unnamed = self.cat.unnamed()?;
        let mut out = Vec::new();
        for l in &libs {
            let mut elements = Vec::new();
            let mut add = |kind: &str, base: Option<i64>, count: i64| -> Result<()> {
                let Some(base) = base else { return Ok(()) };
                for n in 1..=count {
                    let addr = base + n - 1;
                    let v = vols.iter().find(|v| v.library_id == Some(l.id) && v.element == Some(addr));
                    let d = drives.iter().find(|d| d.library_id == Some(l.id) && d.element == Some(addr));
                    // A cartridge the last inventory found here but could not name.
                    let u = unnamed.iter().find(|u| u.library_id == l.id && u.element == addr).filter(|_| v.is_none());
                    elements.push(json!({
                        "kind": kind, "n": n, "name": l.element_name(addr),
                        "volume": v.map(|v| self.volume_json(v, &libs, &sessions)).transpose()?,
                        "unnamed": u.map(|u| json!({ "exception": u.exception, "seen": u.seen_at,
                            "from": u.source.map(|s| l.element_name(s)) })),
                        "drive": d.map(|d| d.name.clone()), "attached": d.map(|d| d.state == "attached"),
                    }));
                }
                Ok(())
            };
            add("drive", l.bay_base, l.bays)?;
            add("ie", l.ie_base, l.ie_slots)?;
            add("slot", l.slot_base, l.slots)?;
            out.push(json!({
                "name": l.name, "vendor": l.vendor, "product": l.product, "serial": l.serial, "backend": l.backend, "last_seen": l.last_seen,
                "elements": elements, "layout": magazines(l.slots, l.ie_slots),
            }));
        }
        let outside: Vec<Value> =
            vols.iter().filter(|v| v.library_id.is_none() || v.element.is_none()).map(|v| self.volume_json(v, &libs, &sessions)).collect::<Result<_>>()?;
        Ok(json!({ "libraries": out, "outside": outside }))
    }

    fn volumes(&self) -> Result<Value> {
        let libs = self.cat.libraries()?;
        let sessions = self.cat.sessions()?;
        let vols: Vec<Value> = self.cat.volumes()?.iter().map(|v| self.volume_json(v, &libs, &sessions)).collect::<Result<_>>()?;
        Ok(json!({ "volumes": vols }))
    }

    fn volume(&self, barcode: &str) -> Result<Value> {
        let v = self.cat.volume(barcode)?.ok_or_else(|| http(404, format!("no cartridge {barcode}")))?;
        let libs = self.cat.libraries()?;
        let sessions = self.cat.sessions()?;
        let drives = self.cat.drives()?;
        let mut j = self.volume_json(&v, &libs, &sessions)?;
        let parts: Vec<Value> = self
            .cat
            .volume_sessions(v.id)?
            .iter()
            .map(|p| {
                let s = sessions.iter().find(|s| s.id == p.session_id);
                json!({
                    "session": s.map(|s| s.uuid[..8].to_string()), "job": s.and_then(|s| s.job.clone()), "level": s.map(|s| s.level.clone()),
                    "started": s.map(|s| s.started), "status": s.map(|s| session_status(s).to_string()),
                    "copy": p.copy, "seq": p.seq, "start": p.start_object, "end": p.end_object, "catalog": p.catalog_object, "verified_at": p.verified_at,
                })
            })
            .collect();
        j["parts"] = parts.into();
        j["stats"] = stats_json(&self.cat.volume_stats(v.id, 60)?, TAPE_KEYS, &drives);
        j["events"] = self
            .cat
            .events(Some(barcode), 30)?
            .into_iter()
            .map(|(at, kind, _, message)| json!({ "at": at, "kind": kind, "message": message }))
            .collect::<Vec<_>>()
            .into();
        j["drives"] = drives.iter().filter(|d| d.state == "attached").map(|d| d.name.clone()).collect::<Vec<_>>().into();
        // The drives that can tell whether it can become an M8 (and make it one).
        j["m8_drives"] = drives
            .iter()
            .filter(|d| d.state == "attached" && d.library_id == v.library_id && d.generation.as_deref() == Some("LTO-8"))
            .map(|d| d.name.clone())
            .collect::<Vec<_>>()
            .into();
        // Jobs whose tape sets reach it by name (a rename takes it out of them).
        let all = self.cat.volumes()?;
        let sh = self.web.shared.lock().unwrap();
        let mut in_jobs = Vec::new();
        for (name, job) in &sh.jobs.job {
            for (key, spec) in [("tape", &job.tape), ("tape2", &job.tape2), ("tapes", &job.tapes), ("from", &job.from), ("to", &job.to)] {
                let Some(spec) = spec else { continue };
                if crate::tape::resolve_quietly(&all, spec).is_ok_and(|set| set.iter().any(|x| x.id == v.id)) {
                    in_jobs.push(json!({ "job": name, "key": key, "spec": spec }));
                }
            }
        }
        drop(sh);
        j["in_jobs"] = in_jobs.into();
        // The latest verify's figures (kept by `ltoarc verify`).
        j["last_verify"] = match self.cat.benchmark("verify", barcode)? {
            Some((at, mut d)) => {
                d["at"] = at.into();
                d
            }
            None => Value::Null,
        };
        Ok(j)
    }

    fn drive(&self, name: &str) -> Result<Value> {
        let d = self.cat.drive(name)?.ok_or_else(|| http(404, format!("no drive {name}")))?;
        let mut j = self.drive_json(&d, &self.cat.libraries()?, &self.cat.volumes()?)?;
        j["history"] = stats_json(&self.cat.drive_stats(d.id, 60)?, DRIVE_KEYS, &[]);
        Ok(j)
    }

    // --- sessions ------------------------------------------------------------------------

    fn session_brief(&self, s: &SessionRow, vols: &[VolumeRow]) -> Result<Value> {
        let parts = self.cat.session_volumes(s.id)?;
        let tapes: Vec<Value> = parts
            .iter()
            .map(|p| json!({ "barcode": vols.iter().find(|v| v.id == p.volume_id).map(|v| v.barcode.clone()), "copy": p.copy }))
            .collect();
        let mut copies: Vec<i64> = parts.iter().map(|p| p.copy).collect();
        copies.sort();
        copies.dedup();
        let stats: Value = s.stats.as_deref().and_then(|t| serde_json::from_str(t).ok()).unwrap_or(Value::Null);
        // A partial session may be covered by a later run; what only it holds matters when
        // choosing what to copy.
        let only_here = if s.status == "partial" && s.expired_at.is_none() { Some(self.cat.uncovered_entries(s.id)?) } else { None };
        Ok(json!({
            "id": s.id, "uuid": s.uuid, "short": &s.uuid[..8.min(s.uuid.len())], "job": s.job, "level": s.level, "started": s.started, "ended": s.ended,
            "status": session_status(s), "files": s.files, "bytes": s.bytes, "stored": s.stored_bytes, "tapes": tapes, "copies": copies,
            "encrypted": s.encryption.is_some(), "writers": stats.get("writers").cloned(), "only_here": only_here,
        }))
    }

    fn sessions(&self) -> Result<Value> {
        let vols = self.cat.volumes()?;
        let list: Vec<Value> = self.cat.sessions()?.iter().rev().map(|s| self.session_brief(s, &vols)).collect::<Result<_>>()?;
        let drives = self.cat.drives()?.iter().filter(|d| d.state == "attached").count();
        Ok(json!({ "sessions": list, "attached_drives": drives }))
    }

    fn session(&self, key: &str) -> Result<Value> {
        let s = self.cat.session(key)?.ok_or_else(|| http(404, format!("no session {key}")))?;
        let vols = self.cat.volumes()?;
        let all = self.cat.sessions()?;
        let mut j = self.session_brief(&s, &vols)?;
        j["host"] = s.host.clone().into();
        j["sources"] = serde_json::from_str::<Value>(&s.sources).unwrap_or(Value::Null);
        j["stats"] = s.stats.as_deref().and_then(|t| serde_json::from_str(t).ok()).unwrap_or(Value::Null);
        j["parent"] = s.parent_id.and_then(|p| all.iter().find(|x| x.id == p)).map(|p| p.uuid[..8].to_string()).into();
        j["children"] = all.iter().filter(|x| x.parent_id == Some(s.id)).map(|x| x.uuid[..8].to_string()).collect::<Vec<_>>().into();
        j["expired_at"] = s.expired_at.into();
        j["parts"] = self
            .cat
            .session_volumes(s.id)?
            .iter()
            .map(|p| {
                json!({
                    "barcode": vols.iter().find(|v| v.id == p.volume_id).map(|v| v.barcode.clone()),
                    "copy": p.copy, "seq": p.seq, "start": p.start_object, "end": p.end_object, "catalog": p.catalog_object, "verified_at": p.verified_at,
                })
            })
            .collect::<Vec<_>>()
            .into();
        Ok(j)
    }

    // --- the archive ---------------------------------------------------------------------

    fn view(&self, q: &HashMap<String, String>) -> Result<View> {
        let as_of = q.get("as_of").filter(|s| !s.is_empty()).map(|s| crate::archive::parse_time(s)).transpose()?;
        let session = match q.get("session").filter(|s| !s.is_empty()) {
            Some(s) => Some(self.cat.session(s)?.ok_or_else(|| http(404, format!("no session {s}")))?.id),
            None => None,
        };
        Ok(View { as_of, session })
    }

    fn path_id(&self, path: &str) -> Result<i64> {
        if path == "/" {
            return Ok(ROOT_PATH);
        }
        self.cat.lookup_path(path.trim_end_matches('/').as_bytes())?.ok_or_else(|| http(404, format!("{path} is not in the catalog")))
    }

    fn ls(&self, q: &HashMap<String, String>) -> Result<Value> {
        let path = q.get("path").map(String::as_str).filter(|p| p.starts_with('/')).unwrap_or("/");
        let view = self.view(q)?;
        let id = self.path_id(path)?;
        let mut entries: Vec<(i64, Vec<u8>, Option<ObjectRow>)> = self.cat.entries(id, view)?;
        entries.sort_by(|a, b| {
            let dir = |o: &Option<ObjectRow>| o.as_ref().is_none_or(|o| o.kind == "dir");
            dir(&b.2).cmp(&dir(&a.2)).then_with(|| a.1.cmp(&b.1))
        });
        let total = entries.len();
        let base = path.trim_end_matches('/');
        let shown: Vec<&ObjectRow> = entries.iter().take(LIST_MAX).filter_map(|(_, _, o)| o.as_ref()).collect();
        // Cartridges only if they can be looked up quickly; folders' dates come separately
        // (`folders`), as they mean reading everything under them.
        let (backed, complete) = backed_up(&self.cat, &shown, Some(LIST_BUDGET))?;
        let list: Vec<Value> = entries
            .iter()
            .take(LIST_MAX)
            .map(|(pid, name, o)| {
                let name = lossy(name);
                let full = format!("{base}/{name}");
                let mut j = match o {
                    Some(o) => {
                        let mut j = object_json(o);
                        backed.annotate(o, &mut j);
                        j
                    }
                    None => json!({ "kind": "dir", "implied": true }),
                };
                j["name"] = name.into();
                j["path"] = full.into();
                if j["kind"] == "dir" {
                    // Its own record says little about what it holds: see `folders`.
                    for k in ["session_short", "backed_up", "job"] {
                        j.as_object_mut().map(|m| m.remove(k));
                    }
                }
                let _ = pid;
                j
            })
            .collect();
        let me = if id == ROOT_PATH { None } else { self.cat.latest(id, view)? };
        Ok(json!({ "path": path, "entries": list, "total": total, "self": me.as_ref().map(object_json), "tapes_complete": complete }))
    }

    fn stat(&self, q: &HashMap<String, String>) -> Result<Value> {
        let path = arg(q, "path")?;
        let view = self.view(q)?;
        let id = self.path_id(path)?;
        let sessions = self.cat.sessions()?;
        let versions = self.cat.path_versions(id)?;
        let current = match q.get("object").and_then(|o| o.parse::<i64>().ok()) {
            Some(oid) => versions.iter().find(|o| o.id == oid).cloned(),
            None => self.cat.latest(id, view)?,
        };
        let detail = match &current {
            Some(o) => {
                let data = o.data_from.unwrap_or(o.id);
                let hashes: Vec<Value> =
                    self.cat.hashes(o.id)?.iter().map(|h| json!({ "profile": h.profile, "kind": h.kind, "algo": h.algo, "digest": h.digest })).collect();
                let locations: Vec<Value> = self
                    .cat
                    .object_locations(o.id)?
                    .into_iter()
                    .map(|(copy, barcode, part, block)| json!({ "copy": copy, "barcode": barcode, "partition": part, "block": block }))
                    .collect();
                let xattrs: Vec<Value> = o
                    .xattrs
                    .as_deref()
                    .and_then(|x| ltoarc_format::record::from_cbor::<Vec<(serde_bytes::ByteBuf, serde_bytes::ByteBuf)>>(x).ok())
                    .unwrap_or_default()
                    .iter()
                    .map(|(n, v)| json!({ "name": lossy(n), "value": lossy(v) }))
                    .collect();
                let from = if data != o.id {
                    let src = self.cat.object(data)?;
                    src.map(|s| -> Result<Value> {
                        let p = self.cat.full_paths([s.path_id])?.remove(&s.path_id).map(|p| lossy(&p));
                        let sess = sessions.iter().find(|x| x.id == s.session_id).map(|x| x.uuid[..8].to_string());
                        Ok(json!({ "path": p, "session": sess }))
                    })
                    .transpose()?
                } else {
                    None
                };
                let mut j = object_json(o);
                if let Some(s) = sessions.iter().find(|s| s.id == o.session_id) {
                    j["session_short"] = s.uuid[..8.min(s.uuid.len())].into();
                    j["backed_up"] = s.started.into();
                    j["job"] = s.job.clone().into();
                    j["session_status"] = session_status(s).into();
                }
                j["hashes"] = hashes.into();
                j["locations"] = locations.into();
                j["xattrs"] = xattrs.into();
                j["data_from"] = from.into();
                j["chunks"] = self.cat.chunk_placements(data)?.iter().filter(|c| c.placement.copy == 1).count().into();
                Some(j)
            }
            None => None,
        };
        let versions: Vec<Value> = versions
            .iter()
            .map(|o| {
                let s = sessions.iter().find(|s| s.id == o.session_id);
                let mut j = object_json(o);
                j["session_short"] = s.map(|s| s.uuid[..8].to_string()).into();
                j["started"] = s.map(|s| s.started).into();
                j["session_status"] = s.map(|s| session_status(s).to_string()).into();
                j["job"] = s.and_then(|s| s.job.clone()).into();
                j
            })
            .collect();
        Ok(json!({ "path": path, "current": detail, "versions": versions }))
    }

    /// Run `f` on a read-only connection of its own, in a thread of its own at low CPU and I/O
    /// priority, stopped after `budget`: for requests that read much of the catalog (a folder's
    /// summary, finding files). One at a time across the web workers, so the others stay free
    /// (the Stop button of a running backup among them). Backups run in processes of their own
    /// and write through WAL, which readers never block; this keeps them from competing with
    /// such a request for CPU and the catalog's disk.
    fn heavy<T: Send>(&self, what: &str, budget: Duration, f: impl FnOnce(&Catalog) -> Result<T> + Send) -> Result<T> {
        let _one = match HEAVY.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(http(429, "another large catalog request is being answered; try again in a moment"));
            }
        };
        let path = &self.web.catalog;
        let done = std::thread::scope(|s| {
            s.spawn(|| -> Result<T> {
                background_priority();
                let cat = Catalog::open_reader(path)?;
                let _deadline = cat.deadline(budget);
                f(&cat)
            })
            .join()
        })
        .map_err(|_| anyhow!("{what}: the thread panicked"))?;
        done.map_err(|e| {
            if interrupted(&e) {
                http(503, format!("{what} would take longer than {} s; open a smaller folder", budget.as_secs()))
            } else {
                e
            }
        })
    }

    /// About a folder in a view: what it holds, which sessions backed that up (the newest is
    /// its last backup), and the cartridges it is on.
    fn tree(&self, q: &HashMap<String, String>) -> Result<Value> {
        let path = q.get("path").map(String::as_str).filter(|p| p.starts_with('/')).unwrap_or("/").to_string();
        let view = self.view(q)?;
        let id = self.path_id(&path)?;
        self.heavy("Summing up this folder", HEAVY_BUDGET, move |cat| tree_summary(cat, &path, id, view))
    }

    /// For each folder in a folder: the last session that backed up anything in it.
    fn folders(&self, q: &HashMap<String, String>) -> Result<Value> {
        let path = q.get("path").map(String::as_str).filter(|p| p.starts_with('/')).unwrap_or("/");
        let view = self.view(q)?;
        let id = self.path_id(path)?;
        self.heavy("Dating the folders here", HEAVY_BUDGET, move |cat| {
            let last = cat.last_backups(id, view)?;
            let sessions: HashMap<i64, SessionRow> = cat.sessions()?.into_iter().map(|s| (s.id, s)).collect();
            let mut out = serde_json::Map::new();
            for (cid, name) in cat.child_paths(id)? {
                if let Some(s) = last.get(&cid).and_then(|(sid, _)| sessions.get(sid)) {
                    out.insert(lossy(&name), json!({ "session_short": &s.uuid[..8.min(s.uuid.len())], "backed_up": s.started, "job": s.job }));
                }
            }
            Ok(Value::Object(out))
        })
    }

    fn find(&self, q: &HashMap<String, String>) -> Result<Value> {
        let pattern = arg(q, "pattern")?;
        let view = self.view(q)?;
        let root = match q.get("under").filter(|u| u.starts_with('/') && u.as_str() != "/") {
            Some(u) => self.path_id(u)?,
            None => ROOT_PATH,
        };
        let pat = if pattern.contains('/') { pattern.to_string() } else { format!("**/{pattern}") };
        let m = Glob::new(&pat).map_err(|e| http(400, e.to_string()))?.compile_matcher();
        self.heavy("Finding files", HEAVY_BUDGET, move |cat| find_in(cat, root, view, &m))
    }
}

/// Paths under `root` (in `view`) that `m` matches, with when and where they were backed up.
fn find_in(cat: &Catalog, root: i64, view: View, m: &globset::GlobMatcher) -> Result<Value> {
    {
        let mut out = Vec::new();
        let mut total = 0;
        for (path, o) in cat.resolve(root, view)? {
            let p = lossy(&path);
            if m.is_match(&p) {
                total += 1;
                if out.len() < LIST_MAX {
                    out.push((p, o));
                }
            }
        }
        let (backed, _) = backed_up(cat, &out.iter().map(|(_, o)| o).collect::<Vec<_>>(), None)?;
        let out: Vec<Value> = out
            .into_iter()
            .map(|(p, o)| {
                let mut j = object_json(&o);
                j["path"] = p.into();
                backed.annotate(&o, &mut j);
                j
            })
            .collect();
        Ok(json!({ "matches": out, "total": total }))
    }
}

impl Worker<'_> {
    // --- jobs, runs, tasks ---------------------------------------------------------------

    fn running(&self) -> Result<Vec<Value>> {
        let sh = self.web.shared.lock().unwrap();
        let mut out = Vec::new();
        for (name, r) in &sh.running {
            let run = self.cat.job_runs(name, 1)?.into_iter().next().filter(|x| x.log.as_deref() == Some(&*r.log.to_string_lossy()));
            out.push(json!({ "kind": "job", "job": name, "title": format!("job {name}"), "since": r.since.timestamp(), "run": run.map(|x| x.id),
                "progress": progress(&r.log) }));
        }
        for t in &sh.tasks {
            out.push(json!({ "kind": "task", "job": format!("@{}", t.kind), "title": t.title, "since": t.since.timestamp(), "run": t.run_id,
                "progress": progress(&t.log) }));
        }
        for name in &sh.queue {
            out.push(json!({ "kind": "queued", "job": name, "title": format!("job {name} (queued)") }));
        }
        Ok(out)
    }

    fn jobs(&self) -> Result<Value> {
        let sh = self.web.shared.lock().unwrap();
        let mut out = Vec::new();
        for (name, j) in &sh.jobs.job {
            let state = match sh.running.get(name) {
                Some(r) => json!({ "running": r.since.timestamp() }),
                None if sh.queue.contains(name) => json!("queued"),
                None => json!("idle"),
            };
            let last = self.cat.job_runs(name, 1)?.into_iter().next();
            out.push(json!({
                "name": name, "kind": j.kind, "schedule": j.schedule, "next": sh.next.get(name).map(|t| t.timestamp()),
                "state": state, "last": last.as_ref().map(run_json), "config": serde_json::to_value(j)?,
            }));
        }
        drop(sh);
        Ok(json!({ "jobs": out, "running": self.running()? }))
    }

    fn runs(&self, q: &HashMap<String, String>) -> Result<Value> {
        let limit = q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(100).min(1000);
        let runs = self.cat.job_runs_of(q.get("job").map(String::as_str).filter(|j| !j.is_empty()), limit)?;
        Ok(json!({ "runs": runs.iter().map(run_json).collect::<Vec<_>>() }))
    }

    /// A run's log from byte `from` on (the last LOG_CHUNK bytes when it starts at 0 and the
    /// log is longer). Only logs under the state directory are served.
    fn log(&self, q: &HashMap<String, String>) -> Result<Value> {
        let id: i64 = arg(q, "run")?.parse().map_err(|_| http(400, "run: expected a number"))?;
        let run = self.cat.job_run(id)?.ok_or_else(|| http(404, format!("no run {id}")))?;
        let path = PathBuf::from(run.log.clone().ok_or_else(|| http(404, "that run kept no log"))?);
        let logs = std::fs::canonicalize(self.web.state.join("logs"))?;
        let real = std::fs::canonicalize(&path).map_err(|e| http(404, format!("{}: {e}", path.display())))?;
        if !real.starts_with(&logs) {
            return Err(http(403, "that log is not in the daemon's state directory"));
        }
        let mut f = std::fs::File::open(&real)?;
        let size = f.metadata()?.len();
        let mut from: u64 = q.get("from").and_then(|f| f.parse().ok()).unwrap_or(0).min(size);
        let skipped = from == 0 && size > LOG_CHUNK;
        if skipped {
            from = size - LOG_CHUNK;
        }
        f.seek(SeekFrom::Start(from))?;
        let mut buf = Vec::new();
        f.take(LOG_CHUNK).read_to_end(&mut buf)?;
        let running = self.web.shared.lock().unwrap().tasks.iter().any(|t| t.run_id == id) || (run.ended.is_none() && run.status == "running");
        // What a task was started with, when it is one that can be started again.
        let request = std::fs::read(request_file(&real)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).unwrap_or(Value::Null);
        Ok(json!({
            "run": run_json(&run), "text": lossy(&buf), "from": from, "offset": from + buf.len() as u64, "size": size,
            "skipped": skipped, "running": running, "request": request,
        }))
    }

    /// Start a task: a child `ltoarc` command chosen from a fixed set, with checked values
    /// (option values go as --opt=VALUE, positional ones after --).
    fn task(&self, b: &Value) -> Result<Value> {
        let kind = text(b, "kind")?.ok_or_else(|| http(400, "missing kind"))?;
        let need = |k: &str| -> Result<String> { text(b, k)?.ok_or_else(|| http(400, format!("missing {k}"))) };
        let opt = |args: &mut Vec<OsString>, name: &str, k: &str| -> Result<()> {
            if let Some(v) = text(b, k)? {
                args.push(format!("--{name}={v}").into());
            }
            Ok(())
        };
        let drive = |k: &str| -> Result<Option<String>> {
            match text(b, k)? {
                Some(d) => Ok(Some(self.cat.drive(&d)?.ok_or_else(|| http(400, format!("no drive {d}")))?.name)),
                None => Ok(None),
            }
        };
        let paths = |k: &str| -> Result<Vec<String>> {
            let list: Vec<String> = b[k].as_array().map(|a| a.iter().filter_map(|p| p.as_str().map(str::to_string)).collect()).unwrap_or_default();
            if list.is_empty() || list.iter().any(|p| !p.starts_with('/')) {
                return Err(http(400, format!("{k}: expected absolute paths")));
            }
            Ok(list)
        };
        let mut args: Vec<OsString> = Vec::new();
        let mut request: Option<Value> = None;
        let title = match kind.as_str() {
            "restore" => {
                let ps = paths("paths")?;
                let to = need("to")?;
                if !to.starts_with('/') {
                    return Err(http(400, "to: expected an absolute path"));
                }
                args.extend(["restore".into(), format!("--to={to}").into()]);
                opt(&mut args, "strip-prefix", "strip_prefix")?;
                opt(&mut args, "as-of", "as_of")?;
                opt(&mut args, "session", "session")?;
                if let Some(c) = b["copy"].as_i64() {
                    args.push(format!("--copy={c}").into());
                }
                if flag(b, "overwrite") {
                    args.push("--overwrite".into());
                }
                if flag(b, "dry_run") {
                    args.push("--dry-run".into());
                }
                args.push("--".into());
                args.extend(ps.iter().map(OsString::from));
                let what = if ps.len() == 1 { ps[0].clone() } else { format!("{} paths", ps.len()) };
                format!("{}restore {what} to {to}", if flag(b, "dry_run") { "plan: " } else { "" })
            }
            "verify" => {
                let bc = need("barcode")?;
                let v = self.cat.volume(&bc)?.ok_or_else(|| http(400, format!("no cartridge {bc}")))?;
                args.push("verify".into());
                if let Some(d) = drive("drive")? {
                    args.push(format!("--drive={d}").into());
                }
                args.extend(["--".into(), v.barcode.clone().into()]);
                format!("verify {}", v.barcode)
            }
            "backup" => {
                let ps = paths("sources")?;
                let tape = need("tape")?;
                args.extend(["backup".into(), format!("--tape={tape}").into()]);
                opt(&mut args, "tape2", "tape2")?;
                opt(&mut args, "job", "job")?;
                opt(&mut args, "level", "level")?;
                // A plan always scans: without the sizes it cannot say whether the cartridges suffice.
                let dry = flag(b, "dry_run");
                let scan = dry || flag(b, "scan");
                if dry {
                    args.push("--dry-run".into());
                }
                if scan {
                    args.push("--plan=scan".into());
                }
                if flag(b, "overwrite") {
                    args.extend(["--overwrite".into(), "--yes".into()]);
                }
                if flag(b, "resume") {
                    args.push("--resume".into());
                }
                if flag(b, "delete_source") && !dry {
                    args.push("--delete-source".into());
                }
                // How the drive is fed and how much is buffered.
                opt(&mut args, "pace", "pace")?;
                opt(&mut args, "buffer", "buffer")?;
                if flag(b, "no_spool") {
                    args.push("--no-spool".into());
                } else {
                    opt(&mut args, "spool", "spool")?;
                    opt(&mut args, "spool-size", "spool_size")?;
                }
                args.push("--".into());
                args.extend(ps.iter().map(OsString::from));
                // Kept with the run, so the page can offer it again (a plan, for real).
                request = Some(json!({
                    "kind": "backup", "sources": ps, "tape": tape, "tape2": text(b, "tape2")?, "job": text(b, "job")?,
                    "level": text(b, "level")?, "scan": scan, "dry_run": dry, "overwrite": flag(b, "overwrite"),
                    "resume": flag(b, "resume"), "delete_source": flag(b, "delete_source") && !dry,
                    "pace": text(b, "pace")?, "buffer": text(b, "buffer")?, "spool": text(b, "spool")?,
                    "spool_size": text(b, "spool_size")?, "no_spool": flag(b, "no_spool"),
                }));
                format!("{}back up {} to {tape}", if dry { "plan: " } else { "" }, ps.join(", "))
            }
            "copy" => {
                // Another copy of the chosen sessions: from the cartridges holding them (or
                // the source disks) to the cartridges `to`.
                let keys: Vec<String> = b["sessions"].as_array().map(|a| a.iter().filter_map(|k| k.as_str().map(str::to_string)).collect()).unwrap_or_default();
                if keys.is_empty() {
                    return Err(http(400, "choose the sessions to copy"));
                }
                let mut rows = Vec::new();
                for k in &keys {
                    rows.push(self.cat.session(k)?.ok_or_else(|| http(400, format!("no session {k}")))?);
                }
                let to = need("to")?;
                args.extend(["copy".into(), format!("--to={to}").into()]);
                let from_source = flag(b, "from_source");
                if from_source {
                    args.push("--from-source".into());
                } else {
                    let mut from: Vec<String> = Vec::new();
                    let vols = self.cat.volumes()?;
                    for s in &rows {
                        for sv in self.cat.session_volumes(s.id)? {
                            if let Some(v) = vols.iter().find(|v| v.id == sv.volume_id) {
                                if !from.contains(&v.barcode) {
                                    from.push(v.barcode.clone());
                                }
                            }
                        }
                    }
                    if from.is_empty() {
                        return Err(http(400, "the chosen sessions are on no cartridge"));
                    }
                    args.push(format!("--from={}", from.join(",")).into());
                }
                for s in &rows {
                    args.push(format!("--session={}", s.uuid).into());
                }
                opt(&mut args, "pool", "pool")?;
                let dry = flag(b, "dry_run");
                if dry {
                    args.push("--dry-run".into());
                }
                if flag(b, "overwrite") {
                    args.extend(["--overwrite".into(), "--yes".into()]);
                }
                let what = match rows.as_slice() {
                    [one] => format!("session {}", &one.uuid[..8]),
                    many => format!("{} sessions", many.len()),
                };
                format!("{}copy {what} to {to}{}", if dry { "plan: " } else { "" }, if from_source { " from the source disks" } else { "" })
            }
            "m8test" => {
                // Whether an LTO-7 cartridge can still become an M8; nothing is written to it.
                let bc = need("barcode")?;
                let v = self.cat.volume(&bc)?.ok_or_else(|| http(400, format!("no cartridge {bc}")))?;
                if v.kind == "cleaning" {
                    return Err(http(400, format!("{bc} is a cleaning cartridge")));
                }
                args.extend(["tape".into(), "m8-test".into()]);
                if let Some(d) = drive("drive")? {
                    args.push(format!("--drive={d}").into());
                }
                args.extend(["--".into(), v.barcode.clone().into()]);
                format!("M8 test {}", v.barcode)
            }
            "inventory" => {
                args.extend(["tape".into(), "register".into()]);
                "read the library inventories".into()
            }
            "hwscan" => {
                // Finds libraries and drives (and which bay each drive is in). Not while a drive
                // works: the scan asks every drive who it is.
                for d in self.cat.drives()?.iter().filter(|d| d.state == "attached") {
                    if let Some(who) = self.leases.busy(d)? {
                        return Err(http(409, format!("drive {} is in use ({who}); scan when it is free", d.name)));
                    }
                }
                args.extend(["hw".into(), "scan".into()]);
                "scan for libraries and drives".into()
            }
            "generation" => {
                // The generation of a cartridge not written yet whose barcode does not say it.
                let bc = need("barcode")?;
                let v = self.cat.volume(&bc)?.ok_or_else(|| http(400, format!("no cartridge {bc}")))?;
                let g = need("generation")?;
                let g = g.parse::<ltoarc_device::Generation>().map_err(|e| http(400, e))?;
                args.extend(["tape".into(), "generation".into(), g.name().into(), "--".into(), v.barcode.clone().into()]);
                format!("record {} as {g}", v.barcode)
            }
            "rename" => {
                // A cartridge named by hand gets another name.
                let bc = need("barcode")?;
                let v = self.cat.volume(&bc)?.ok_or_else(|| http(400, format!("no cartridge {bc}")))?;
                if v.labelled {
                    return Err(http(400, format!("{bc} has a barcode the library reads; only cartridges named by hand can be renamed")));
                }
                let name = need("name")?;
                crate::tape::check_name(&name).map_err(|e| http(400, e.to_string()))?;
                if self.cat.volume(&name)?.is_some() {
                    return Err(http(400, format!("{name} is already the name of another cartridge")));
                }
                args.extend(["tape".into(), "rename".into(), "--".into(), v.barcode.clone().into(), name.clone().into()]);
                format!("rename {} to {name}", v.barcode)
            }
            "name" => {
                // A cartridge without a readable barcode, named where it is (a slot or I/E slot).
                let lib = need("library")?;
                let lib = self.cat.library(&lib)?.ok_or_else(|| http(400, format!("no library {lib}")))?;
                let place = need("place")?;
                let p: crate::arrange::Place = place.parse().map_err(|e: anyhow::Error| http(400, e.to_string()))?;
                if p == crate::arrange::Place::Ie(None) {
                    return Err(http(400, "say which I/E slot"));
                }
                let name = need("name")?;
                if self.cat.volume(&name)?.is_none_or(|v| v.labelled) {
                    crate::tape::check_name(&name).map_err(|e| http(400, e.to_string()))?;
                }
                args.extend(["tape".into(), "register".into(), format!("--library={}", lib.name).into(), format!("--slot={}", p.arg()).into()]);
                args.push(format!("--name={name}").into());
                if let Some(g) = text(b, "generation")? {
                    g.parse::<ltoarc_device::Generation>().map_err(|e| http(400, e))?;
                    args.push(format!("--generation={g}").into());
                }
                format!("name the cartridge in {} {p}: {name}", lib.name)
            }
            "check" => {
                args.extend(["stats".into(), "check".into()]);
                if flag(b, "retire") {
                    args.push("--retire".into());
                }
                if flag(b, "clean") {
                    args.push("--clean".into());
                }
                "check wear".into()
            }
            "load" => {
                let bc = need("barcode")?;
                let v = self.cat.volume(&bc)?.ok_or_else(|| http(400, format!("no cartridge {bc}")))?;
                args.extend(["tape".into(), "load".into()]);
                let d = drive("drive")?;
                if let Some(d) = &d {
                    args.push(format!("--drive={d}").into());
                }
                args.extend(["--".into(), v.barcode.clone().into()]);
                format!("load {}{}", v.barcode, d.map(|d| format!(" into {d}")).unwrap_or_default())
            }
            "unload" => {
                let d = drive("drive")?.ok_or_else(|| http(400, "missing drive"))?;
                args.extend(["tape".into(), "unload".into(), format!("--drive={d}").into()]);
                match b["slot"].as_i64() {
                    Some(n) => {
                        args.push(format!("--slot={n}").into());
                        format!("unload {d} to slot {n}")
                    }
                    None => format!("unload {d}"),
                }
            }
            "move" => {
                // Cartridges to other slots: [{barcode, place}], place as `tape move` takes it.
                let list = b["moves"].as_array().filter(|a| !a.is_empty()).ok_or_else(|| http(400, "missing moves"))?;
                let mut moves = Vec::new();
                for m in list {
                    let bc = text(m, "barcode")?.ok_or_else(|| http(400, "missing barcode"))?;
                    let v = self.cat.volume(&bc)?.ok_or_else(|| http(400, format!("no cartridge {bc}")))?;
                    let place = text(m, "place")?.ok_or_else(|| http(400, "missing place"))?;
                    let p: crate::arrange::Place = place.parse().map_err(|e: anyhow::Error| http(400, e.to_string()))?;
                    moves.push((v.barcode, p));
                }
                args.extend(["tape".into(), "move".into()]);
                if flag(b, "swap") {
                    args.push("--swap".into());
                }
                args.push("--".into());
                args.extend(moves.iter().map(|(bc, p)| OsString::from(format!("{bc}={}", p.arg()))));
                match moves.as_slice() {
                    [(bc, p)] => format!("move {bc} to {p}"),
                    many => format!("move {} cartridges", many.len()),
                }
            }
            "clean" => {
                let d = drive("drive")?.ok_or_else(|| http(400, "missing drive"))?;
                args.extend(["hw".into(), "clean".into(), "--".into(), d.clone().into()]);
                format!("clean {d}")
            }
            k => return Err(http(400, format!("no task kind {k}"))),
        };
        {
            let mut sh = self.web.shared.lock().unwrap();
            if sh.stopping {
                return Err(http(409, "the scheduler is stopping"));
            }
            // A stop waits for it from here on.
            sh.starting += 1;
        }
        // Without the lock: the catalog can be busy for half a minute, and the scheduler and
        // every other request would wait with this one.
        let now = Local::now();
        let log = self.web.state.join("logs").join(format!("@{kind}")).join(format!("{}.log", now.format("%Y%m%dT%H%M%S%.3f")));
        // A task's run is named by what it does.
        let started = self.cat.start_job_run(&format!("@{kind}"), &title, Some(&log.to_string_lossy())).map(|run_id| {
            if let Some(rq) = &request {
                let saved = private::dir(log.parent().unwrap()).and_then(|_| private::file(&request_file(&log))).and_then(|mut f| f.write_all(rq.to_string().as_bytes()));
                if let Err(e) = saved {
                    eprintln!("ltoarcd: warning: could not keep the request of {title}: {e}");
                }
            }
            let title_env = OsString::from(&title);
            (run_id, crate::daemon::spawn_ltoarc(&self.web.exe, &self.web.child_args, &args, &log, &[("LTOARC_TASK", &title_env)]))
        });
        let mut sh = self.web.shared.lock().unwrap();
        sh.starting -= 1;
        let (run_id, child) = started?;
        match child {
            Ok(child) => {
                println!("ltoarcd: task {title} (pid {}); log {}", child.id(), log.display());
                sh.tasks.push(Task { run_id, kind: kind.clone(), title: title.clone(), child, since: now, log });
            }
            Err(e) => {
                let summary = format!("could not start: {e:#}");
                sh.unrecorded.push(Unrecorded { name: format!("task {title}"), run_id: Some(run_id), log, status: "failed", summary, said: false });
                return Err(e);
            }
        }
        Ok(json!({ "run": run_id, "title": title }))
    }

    fn stop(&self, b: &Value) -> Result<Value> {
        let sh = self.web.shared.lock().unwrap();
        if let Some(id) = b["run"].as_i64() {
            if let Some(t) = sh.tasks.iter().find(|t| t.run_id == id) {
                crate::daemon::terminate(&t.child);
                return Ok(json!({ "stopping": t.title }));
            }
            let run = self.cat.job_run(id)?.ok_or_else(|| http(404, format!("no run {id}")))?;
            if let Some(r) = sh.running.get(&run.job).filter(|r| run.log.as_deref() == Some(&*r.log.to_string_lossy())) {
                crate::daemon::terminate(&r.child);
                return Ok(json!({ "stopping": run.job }));
            }
        }
        Err(http(404, "nothing running by that id"))
    }
}

/// Where the slots of a library sit, to draw it as it looks: magazines on the left and right
/// of the robot, four cartridges to a row from the front of the library to the back, rows
/// counted from the bottom, the lower magazines first and the left side before the right.
/// The I/E slots (mailslots) take the front of the bottom rows on the left, and slot numbers
/// go on past them. So are the IBM 3573 (TS3100, TS3200; Dell TL2000, TL4000), HPE MSL2024
/// and MSL4048 and the 8-slot autoloaders built like them numbered.
///
/// {"left": [magazine], "right": [magazine]}, the upper magazine first; a magazine is its
/// rows, the top one first; a row is four places from the front, each {"kind": "slot" or
/// "ie", "n"}, or null where the library reports no slot. None for libraries this cannot
/// fit (more than 96 places, or more I/E slots than the bottom magazine has rows).
fn magazines(slots: i64, ie: i64) -> Option<Value> {
    const ROW: i64 = 4;
    let rows = (slots + ie + 2 * ROW - 1) / (2 * ROW);
    if slots < 1 || ie < 0 || slots + ie > 96 || ie > rows.min(3) {
        return None;
    }
    // Each side bottom row first, front to back.
    let mut sides = vec![vec![Value::Null; (rows * ROW) as usize]; 2];
    for i in 0..ie {
        sides[0][(i * ROW) as usize] = json!({ "kind": "ie", "n": i + 1 });
    }
    let mut n = 1;
    for cell in sides.iter_mut().flatten() {
        if cell.is_null() && n <= slots {
            *cell = json!({ "kind": "slot", "n": n });
            n += 1;
        }
    }
    // Magazines of three rows, as in 2U and 4U libraries; else one per side.
    let per = (if rows % 3 == 0 { 3 } else { rows }) as usize;
    let side = |cells: &[Value]| -> Value {
        let rows: Vec<Value> = cells.chunks(ROW as usize).map(|r| Value::from(r.to_vec())).collect();
        rows.chunks(per).rev().map(|m| m.iter().rev().cloned().collect::<Vec<_>>()).collect::<Vec<_>>().into()
    };
    Some(json!({ "left": side(&sides[0]), "right": side(&sides[1]) }))
}

/// Where a task's request is kept: beside its log.
fn request_file(log: &Path) -> PathBuf {
    log.with_extension("json")
}

fn run_json(r: &ltoarc_catalog::JobRun) -> Value {
    json!({ "id": r.id, "job": r.job, "run": r.run, "started": r.started, "ended": r.ended, "status": r.status, "summary": r.summary, "has_log": r.log.is_some() })
}

/// The last progress line of a running command's log ("  1234 entries, 5.6 GB, 151.0 MB/s").
fn progress(log: &Path) -> Option<String> {
    let mut f = std::fs::File::open(log).ok()?;
    let size = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(size.saturating_sub(16 << 10))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    let text = lossy(&buf);
    text.lines().rev().map(str::trim).find(|l| !l.is_empty()).map(|l| l.chars().take(200).collect())
}

fn read_json(rq: &mut Request, max: u64) -> Result<Value> {
    let body = rq.body(max).map_err(|(code, why)| http(code, why))?;
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(&body).map_err(|e| http(400, format!("bad JSON: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logins_end_and_last() {
        let d = tempfile::tempdir().unwrap();
        let file = d.path().join("web.logins");
        let l = Logins::load(file.clone(), "token");
        let (a, b) = (l.begin(), l.begin());
        assert!(a != b && l.holds(&a) && l.holds(&b) && !l.holds("token") && !l.holds(""));
        l.end(&a);
        assert!(!l.holds(&a) && l.holds(&b));
        // The daemon starts again; then with another token.
        assert!(Logins::load(file.clone(), "token").holds(&b));
        assert!(!Logins::load(file.clone(), "other").holds(&b));
        let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&file).unwrap().permissions());
        assert_eq!(mode & 0o077, 0, "{mode:o}");
        assert!(!std::fs::read_to_string(&file).unwrap().contains("token"));
        // One that ran out, also while the daemon ran.
        *l.open.lock().unwrap().get_mut(&b).unwrap() = Local::now().timestamp() - 1;
        assert!(!l.holds(&b));
        let c = l.begin();
        let again = Logins::load(file, "token");
        assert!(again.holds(&c) && again.open.lock().unwrap().len() == 1);
    }

    #[test]
    fn query_decoding() {
        let q = parse_query("path=%2Fdata%2Fa+b&as_of=2026-10-30%2018%3A00&x");
        assert_eq!(q["path"], "/data/a b");
        assert_eq!(q["as_of"], "2026-10-30 18:00");
        assert_eq!(q["x"], "");
        assert_eq!(decode("100%"), "100%");
        assert_eq!(decode("%e2%9c%93"), "✓");
    }

    /// A side as text, a line per row from the top: "M1 1 2 3"; magazines apart by "|".
    fn drawn(side: &Value) -> Vec<String> {
        let cell = |c: &Value| match c["kind"].as_str() {
            Some("ie") => format!("M{}", c["n"]),
            Some(_) => c["n"].to_string(),
            None => "-".into(),
        };
        let mags: Vec<Vec<String>> =
            side.as_array().unwrap().iter().map(|m| m.as_array().unwrap().iter().map(|r| r.as_array().unwrap().iter().map(cell).collect::<Vec<_>>().join(" ")).collect()).collect();
        mags.join(&"|".to_string())
    }

    #[test]
    fn magazine_layouts() {
        // HPE 1/8 G2 with the mailslot on; numbered from the front, the right side mirrored on screen.
        let l = magazines(7, 1).unwrap();
        assert_eq!(drawn(&l["left"]), ["M1 1 2 3"]);
        assert_eq!(drawn(&l["right"]), ["4 5 6 7"]);
        // 2U (TS3100, TL2000, MSL2024), with and without the I/E slot.
        let l = magazines(23, 1).unwrap();
        assert_eq!(drawn(&l["left"]), ["8 9 10 11", "4 5 6 7", "M1 1 2 3"]);
        assert_eq!(drawn(&l["right"]), ["20 21 22 23", "16 17 18 19", "12 13 14 15"]);
        assert_eq!(drawn(&magazines(24, 0).unwrap()["left"]), ["9 10 11 12", "5 6 7 8", "1 2 3 4"]);
        // 4U (TS3200, TL4000, MSL4048) with the three-slot I/E station: two magazines a side.
        let l = magazines(45, 3).unwrap();
        assert_eq!(drawn(&l["left"]), ["18 19 20 21", "14 15 16 17", "10 11 12 13", "|", "M3 7 8 9", "M2 4 5 6", "M1 1 2 3"]);
        assert_eq!(drawn(&l["right"])[..3], ["42 43 44 45", "38 39 40 41", "34 35 36 37"]);
        assert_eq!(drawn(&l["right"])[4..], ["30 31 32 33", "26 27 28 29", "22 23 24 25"]);
        // Fewer slots reported than there are places (reserved ones): the last are blank.
        assert_eq!(drawn(&magazines(21, 1).unwrap()["right"])[0], "20 21 - -");
        // Too many I/E slots for the magazine, or too large a library: no layout.
        assert!(magazines(5, 3).is_none());
        assert!(magazines(200, 0).is_none());
    }

    #[test]
    fn modes() {
        assert_eq!(mode_string("dir", 0o755), "drwxr-xr-x");
        assert_eq!(mode_string("file", 0o640), "-rw-r-----");
    }
}
