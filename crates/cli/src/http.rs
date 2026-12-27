//! As much of an HTTP/1.1 server as the web interface needs, on plain threads: one for each
//! connection, up to a limit. Whatever a client says or fails to say costs it its own
//! connection and nothing else: heads and bodies are limited in size, and both, like the
//! taking of a reply, in time.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Request line and headers.
const HEAD_MAX: usize = 32 << 10;
/// Connections at once; a browser opens six, and keeps them for a while.
const CONNECTIONS: usize = 128;

/// How long a client may take.
#[derive(Debug, Clone, Copy)]
pub struct Patience {
    /// Until the next request begins, on a connection kept.
    pub idle: Duration,
    /// For all of a request, once it began.
    pub request: Duration,
    /// For taking a reply.
    pub reply: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Patience { idle: Duration::from_secs(30), request: Duration::from_secs(20), reply: Duration::from_secs(120) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Other,
}

pub struct Reply {
    code: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

impl Reply {
    pub fn new(code: u16, ctype: &str, body: Vec<u8>) -> Reply {
        Reply { code, headers: vec![("Content-Type", ctype.into())], body }
    }

    pub fn with(mut self, name: &'static str, value: impl Into<String>) -> Reply {
        self.headers.push((name, value.into()));
        self
    }
}

/// Why a request got no further: the status to answer it with, and what to say.
type Refusal = (u16, &'static str);

pub struct Request<'c> {
    pub method: Method,
    /// Path and query.
    pub target: String,
    headers: Vec<(String, String)>,
    conn: &'c mut Conn,
    /// Bytes of the body not taken yet.
    left: u64,
    expects_continue: bool,
    deadline: Instant,
}

impl Request<'_> {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|h| h.0.eq_ignore_ascii_case(name)).map(|h| h.1.as_str())
    }

    /// The body, unless it is longer than `max`.
    pub fn body(&mut self, max: u64) -> Result<Vec<u8>, (u16, String)> {
        if self.left > max {
            return Err((413, format!("the request is larger than {max} bytes")));
        }
        if std::mem::take(&mut self.expects_continue) && self.left > 0 {
            self.conn.send(b"HTTP/1.1 100 Continue\r\n\r\n", self.deadline).map_err(|e| (400, e.to_string()))?;
        }
        while (self.conn.buf.len() as u64) < self.left {
            match self.conn.fill(self.deadline) {
                Ok(0) => return Err((400, "the request ends early".into())),
                Ok(_) => {}
                Err(e) => return Err((408, format!("the rest of the request did not come: {e}"))),
            }
        }
        let rest = self.conn.buf.split_off(self.left as usize);
        self.left = 0;
        Ok(std::mem::replace(&mut self.conn.buf, rest))
    }
}

struct Conn {
    stream: TcpStream,
    /// Bytes that came and are not used yet.
    buf: Vec<u8>,
}

impl Conn {
    /// Take what comes next, waiting for it until `deadline`: how much, 0 at the end.
    fn fill(&mut self, deadline: Instant) -> io::Result<usize> {
        let mut b = [0u8; 16 << 10];
        loop {
            self.stream.set_read_timeout(Some(left(deadline)?))?;
            match self.stream.read(&mut b) {
                Ok(n) => {
                    self.buf.extend_from_slice(&b[..n]);
                    return Ok(n);
                }
                Err(e) if passing(&e) => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn send(&mut self, mut data: &[u8], deadline: Instant) -> io::Result<()> {
        while !data.is_empty() {
            self.stream.set_write_timeout(Some(left(deadline)?))?;
            match self.stream.write(&data[..data.len().min(256 << 10)]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => data = &data[n..],
                Err(e) if passing(&e) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The head of the next request, without its empty line. None when the client is done.
    fn head(&mut self, p: &Patience) -> Result<Option<(String, Instant)>, Refusal> {
        if self.buf.is_empty() && !matches!(self.fill(Instant::now() + p.idle), Ok(n) if n > 0) {
            return Ok(None);
        }
        let deadline = Instant::now() + p.request;
        let mut seen = 0;
        loop {
            // (The empty line may come in two parts.)
            let from = usize::saturating_sub(seen, 3);
            if let Some(i) = self.buf[from..].windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + from) {
                let rest = self.buf.split_off(i + 4);
                let mut head = std::mem::replace(&mut self.buf, rest);
                head.truncate(i);
                return Ok(Some((String::from_utf8_lossy(&head).into_owned(), deadline)));
            }
            if self.buf.len() > HEAD_MAX {
                return Err((431, "the headers are too long"));
            }
            seen = self.buf.len();
            match self.fill(deadline) {
                Ok(0) => return Err((400, "the request ends early")),
                Ok(_) => {}
                Err(_) => return Err((408, "the request did not come in time")),
            }
        }
    }

    /// Answer; true if the connection goes on.
    fn answer(&mut self, r: Reply, body: bool, keep: bool, p: &Patience) -> bool {
        let mut b = format!("HTTP/1.1 {} {}\r\nContent-Length: {}\r\n", r.code, reason(r.code), r.body.len());
        for (name, value) in &r.headers {
            // (A line break would begin another header.)
            b += &format!("{name}: {}\r\n", value.replace(['\r', '\n'], " "));
        }
        b += if keep { "Connection: keep-alive\r\n\r\n" } else { "Connection: close\r\n\r\n" };
        let mut b = b.into_bytes();
        if body {
            b.extend_from_slice(&r.body);
        }
        self.send(&b, Instant::now() + p.reply).is_ok() && keep
    }

    /// Hang up. What the client still sends is taken for a moment: closed over it, the
    /// connection would be reset and the reply lost.
    fn close(mut self) {
        let _ = self.stream.shutdown(Shutdown::Write);
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut taken = 0;
        while let Ok(n) = self.fill(deadline) {
            taken += n;
            if n == 0 || taken > 4 << 20 {
                break;
            }
            self.buf.clear();
        }
    }
}

fn left(deadline: Instant) -> io::Result<Duration> {
    match deadline.saturating_duration_since(Instant::now()) {
        Duration::ZERO => Err(io::ErrorKind::TimedOut.into()),
        d => Ok(d),
    }
}

/// Whether to try again after `e`; at the deadline, `left` ends it.
fn passing(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

fn reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Content Too Large",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        c if c >= 500 => "Internal Server Error",
        _ => "Error",
    }
}

struct Head {
    method: Method,
    target: String,
    headers: Vec<(String, String)>,
    length: u64,
    keep: bool,
    no_body: bool,
}

/// Read a request's head. What two servers could understand in two ways is refused: a proxy
/// in front must see the same requests as this end.
fn parse(head: &str) -> Result<Head, Refusal> {
    const BAD: Refusal = (400, "not an HTTP request this server understands");
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(version), None) = (first.next(), first.next(), first.next(), first.next()) else { return Err(BAD) };
    if !matches!(version, "HTTP/1.1" | "HTTP/1.0") || !target.starts_with('/') {
        return Err(BAD);
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for l in lines {
        let Some((name, value)) = l.split_once(':') else { return Err(BAD) };
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)) || value.contains(['\r', '\n', '\0']) {
            return Err(BAD);
        }
        headers.push((name.into(), value.trim().into()));
    }
    let all = |n: &str| headers.iter().filter(|h| h.0.eq_ignore_ascii_case(n)).map(|h| h.1.as_str()).collect::<Vec<_>>();
    if !all("Transfer-Encoding").is_empty() {
        return Err((411, "send the request with a Content-Length"));
    }
    let length = match all("Content-Length")[..] {
        [] => 0,
        [n] if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => n.parse().unwrap_or(u64::MAX),
        _ => return Err(BAD),
    };
    let says = |what: &str| all("Connection").iter().flat_map(|v| v.split(',')).any(|v| v.trim().eq_ignore_ascii_case(what));
    let keep = version == "HTTP/1.1" && !says("close");
    let (target, no_body) = (target.to_string(), method == "HEAD");
    let method = match method {
        "GET" => Method::Get,
        "POST" => Method::Post,
        _ => Method::Other,
    };
    Ok(Head { method, target, headers, length, keep, no_body })
}

fn refusal((code, why): Refusal) -> Reply {
    Reply::new(code, "text/plain; charset=utf-8", format!("{why}\n").into_bytes())
}

fn converse(mut conn: Conn, p: &Patience, handler: &dyn Fn(&mut Request) -> Reply) {
    let _ = conn.stream.set_nodelay(true);
    loop {
        let (h, deadline) = match conn.head(p).and_then(|h| h.map(|(h, d)| Ok((parse(&h)?, d))).transpose()) {
            Ok(Some(h)) => h,
            Ok(None) => return,
            Err(r) => {
                conn.answer(refusal(r), true, false, p);
                break;
            }
        };
        let expects_continue = h.headers.iter().any(|x| x.0.eq_ignore_ascii_case("Expect") && x.1.eq_ignore_ascii_case("100-continue"));
        let mut rq = Request { method: h.method, target: h.target, headers: h.headers, conn: &mut conn, left: h.length, expects_continue, deadline };
        let r = handler(&mut rq);
        // A body nobody wanted is not read to get to what follows it.
        let keep = h.keep && rq.left == 0;
        if !conn.answer(r, !h.no_body, keep, p) {
            break;
        }
    }
    conn.close();
}

/// Serve `listener` from threads of its own with `handler`, for as long as the process runs.
pub fn serve(listener: TcpListener, p: Patience, handler: impl Fn(&mut Request) -> Reply + Send + Sync + 'static) -> io::Result<SocketAddr> {
    let bound = listener.local_addr()?;
    let (handler, open) = (Arc::new(handler), Arc::new(AtomicUsize::new(0)));
    /// One connection less when it goes, however it ends.
    struct Open(Arc<AtomicUsize>);
    impl Drop for Open {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    std::thread::Builder::new().name("web".into()).spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                // (Out of file descriptors, say: it may pass.)
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            let guard = Open(open.clone());
            if open.fetch_add(1, Ordering::SeqCst) >= CONNECTIONS {
                let _ = stream.set_nonblocking(true);
                let _ = (&stream).write(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                continue;
            }
            let handler = handler.clone();
            // (No thread to be had: the client has to try again.)
            let _ = std::thread::Builder::new().name("web request".into()).spawn(move || {
                let _guard = guard;
                converse(Conn { stream, buf: Vec::new() }, &p, &*handler);
            });
        }
    })?;
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that says what it was asked, with little patience.
    fn server() -> SocketAddr {
        let ms = Duration::from_millis;
        let p = Patience { idle: ms(1500), request: ms(500), reply: ms(1500) };
        serve(TcpListener::bind("127.0.0.1:0").unwrap(), p, |rq| {
            if rq.target == "/ignored" {
                return Reply::new(200, "text/plain", b"not read".to_vec());
            }
            if rq.target == "/large" {
                return Reply::new(200, "text/plain", vec![b'x'; 64 << 20]);
            }
            match rq.body(5000) {
                Ok(b) => Reply::new(200, "text/plain", format!("{:?} {} {} {}", rq.method, rq.target, rq.header("x-a").unwrap_or("-"), b.len()).into_bytes()).with("X-B", "one\r\nX-C: two"),
                Err((c, e)) => Reply::new(c, "text/plain", e.into_bytes()),
            }
        })
        .unwrap()
    }

    fn connect(at: SocketAddr) -> TcpStream {
        let s = TcpStream::connect(at).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s
    }

    /// Everything the server answers to `rq` until it hangs up.
    fn ask(at: SocketAddr, rq: &str) -> String {
        let mut s = connect(at);
        s.write_all(rq.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn requests_and_replies() {
        let at = server();
        let r = ask(at, "GET /a?b=c HTTP/1.1\r\nHost: x\r\nX-A:  yes \r\nConnection: close\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 200 OK\r\n") && r.ends_with("\r\n\r\nGet /a?b=c yes 0") && r.contains("Connection: close"), "{r}");
        assert!(!r.contains("\nX-C"), "a value adds no header: {r}");
        // Two requests at once on one connection, the second with a body that comes later.
        let mut s = connect(at);
        s.write_all(b"POST /1 HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcPOST /2 HTTP/1.1\r\nconnection: Close\r\ncontent-length: 4000\r\n\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        s.write_all(&[b'z'; 4000]).unwrap();
        let mut r = String::new();
        s.read_to_string(&mut r).unwrap();
        assert!(r.contains("Post /1 - 3HTTP/1.1 200") && r.ends_with("Post /2 - 4000"), "{r}");
        // curl asks before it sends a larger body.
        let mut s = connect(at);
        s.write_all(b"POST /3 HTTP/1.1\r\nExpect: 100-continue\r\nConnection: close\r\nContent-Length: 2\r\n\r\n").unwrap();
        let mut b = [0; 25];
        s.read_exact(&mut b).unwrap();
        assert_eq!(&b, b"HTTP/1.1 100 Continue\r\n\r\n");
        s.write_all(b"ok").unwrap();
        let mut r = String::new();
        s.read_to_string(&mut r).unwrap();
        assert!(r.ends_with("Post /3 - 2"), "{r}");
        let r = ask(at, "HEAD / HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 200 OK") && r.ends_with("\r\n\r\n"), "no body: {r}");
        assert!(ask(at, "GET / HTTP/1.0\r\n\r\n").ends_with("Get / - 0"));
    }

    #[test]
    fn what_is_refused() {
        let at = server();
        let code = |rq: &str| ask(at, rq).split_whitespace().nth(1).unwrap_or_default().to_string();
        for (rq, want) in [
            ("nonsense\r\n\r\n", "400"),
            ("GET http://other/ HTTP/1.1\r\n\r\n", "400"),
            ("GET / HTTP/2\r\n\r\n", "400"),
            ("GET / HTTP/1.1\r\n folded\r\n\r\n", "400"),
            ("GET / HTTP/1.1\r\nBad Name: x\r\n\r\n", "400"),
            ("GET / HTTP/1.1\r\nX: a\nY: b\r\n\r\n", "400"),
            ("POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab", "400"),
            ("POST / HTTP/1.1\r\nContent-Length: +1\r\n\r\na", "400"),
            ("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n", "411"),
            // Claimed, and never sent: nothing is made ready for it.
            ("POST / HTTP/1.1\r\nContent-Length: 5001\r\n\r\n", "413"),
            ("POST / HTTP/1.1\r\nContent-Length: 999999999999999999\r\n\r\n", "413"),
            ("POST / HTTP/1.1\r\nContent-Length: 99999999999999999999999999\r\n\r\n", "413"),
            ("POST /ignored HTTP/1.1\r\nContent-Length: 999999999999999999\r\n\r\n", "200"),
        ] {
            assert_eq!(code(rq), want, "{rq}");
        }
        assert_eq!(code(&format!("GET /{} HTTP/1.1\r\n", "a".repeat(40 << 10))), "431");
        // What follows a body that was not read is not taken for a request.
        let r = ask(at, "POST /ignored HTTP/1.1\r\nContent-Length: 40\r\n\r\nGET /inner HTTP/1.1\r\n\r\n");
        assert!(r.contains("not read") && !r.contains("/inner"), "{r}");
    }

    #[test]
    fn slow_clients_hold_up_nobody() {
        let at = server();
        // Half a head, half a body, nothing at all, and a reply nobody takes.
        let slow: Vec<TcpStream> = ["GET / HT", "POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc", "", "GET /large HTTP/1.1\r\n\r\n"]
            .iter()
            .cycle()
            .take(40)
            .map(|rq| {
                let mut s = connect(at);
                s.write_all(rq.as_bytes()).unwrap();
                s
            })
            .collect();
        let t = Instant::now();
        assert!(ask(at, "GET /quick HTTP/1.1\r\nConnection: close\r\n\r\n").ends_with("Get /quick - 0"));
        assert!(t.elapsed() < Duration::from_millis(1000), "{:?}", t.elapsed());
        // A client that sends a byte now and then does not last longer.
        let mut s = connect(at);
        let t = Instant::now();
        while s.write_all(b"G").is_ok() && t.elapsed() < Duration::from_secs(8) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        for (i, mut s) in slow.into_iter().enumerate().filter(|(i, _)| i % 4 < 3) {
            let mut r = String::new();
            let _ = s.read_to_string(&mut r);
            assert!(if i % 4 == 2 { r.is_empty() } else { r.starts_with("HTTP/1.1 408") }, "{i}: {r}");
        }
    }

    #[test]
    fn connections_are_limited() {
        let at = server();
        let held: Vec<TcpStream> = (0..CONNECTIONS).map(|_| connect(at)).collect();
        let mut more = connect(at);
        let mut r = String::new();
        let _ = more.read_to_string(&mut r);
        assert!(r.starts_with("HTTP/1.1 503"), "{r}");
        drop(held);
        let t = Instant::now();
        while !ask(at, "GET / HTTP/1.0\r\n\r\n").starts_with("HTTP/1.1 200") {
            assert!(t.elapsed() < Duration::from_secs(5), "places come free");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
