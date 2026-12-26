//! A small HTTP/1.1 client for the engine's two listeners (`docs/api-v1.md` "Listeners"): the
//! Unix socket (`unix:/run/propel/propel.sock` on Linux, `~/.propel/run/propel.sock` on macOS, no
//! token) and the loopback TCP listener (`http://127.0.0.1:7171`, Windows or a remote `PROPEL_HOST`,
//! `Authorization: Bearer <token>`). Plain HTTP only (the engine serves no TLS), one request per
//! connection (`Connection: close`), bodies by `Content-Length`, chunked or to EOF.
//!
//! **Every wait can be stopped.** Reads time out every `poll` to look at the signal flag
//! (`signals.rs`): a stop closes the connection, which the engine takes as the client leaving
//! (a build or spawn is cancelled). A connection that sends nothing for `idle` fails with
//! `daemon_unreachable` (streams send keepalives: a build every 2 s, a followed log every 10 s).
//!
//! **An upload asks first** (`Expect: 100-continue`): a file body goes once the runtime answers
//! `100 Continue`, or after [`CONTINUE_WAIT`] of silence (a server that doesn't say). A runtime
//! that refuses before reading (a busy store, at once or after waiting for it) answers within
//! that, and the answer is read whole instead of a broken pipe from writing into a closed
//! connection.
//!
//! The token is only ever written into the `Authorization` header; no message names it.

use crate::signals;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

/// Where the engine answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// `unix:PATH`.
    Unix(PathBuf),
    /// `http://HOST:PORT`.
    Tcp { host: String, port: u16 },
}

impl Endpoint {
    /// `unix:PATH` or `http://HOST[:PORT]` (port 80 by default), as `connect --json` and
    /// `PROPEL_HOST` write them.
    pub fn parse(s: &str) -> Option<Endpoint> {
        if let Some(p) = s.strip_prefix("unix:") {
            return (!p.is_empty()).then(|| Endpoint::Unix(PathBuf::from(p)));
        }
        let rest = s.strip_prefix("http://")?.trim_end_matches('/');
        if rest.is_empty() || rest.contains('/') || rest.contains('@') {
            return None;
        }
        let (host, port) = if let Some(v6) = rest.strip_prefix('[') {
            let (h, after) = v6.split_once(']')?;
            let port = match after {
                "" => 80,
                p => p.strip_prefix(':')?.parse().ok()?,
            };
            (format!("[{h}]"), port)
        } else {
            match rest.split_once(':') {
                Some((h, p)) => (h.to_owned(), p.parse().ok()?),
                None => (rest.to_owned(), 80),
            }
        };
        if host.is_empty() || host == "[]" {
            return None;
        }
        Some(Endpoint::Tcp { host, port })
    }

    pub fn is_unix(&self) -> bool {
        matches!(self, Endpoint::Unix(_))
    }

    /// The `Host` header.
    fn host_header(&self) -> String {
        match self {
            Endpoint::Unix(_) => "propel".to_owned(),
            Endpoint::Tcp { host, port } => format!("{host}:{port}"),
        }
    }
}

impl std::fmt::Display for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::Unix(p) => write!(f, "unix:{}", p.display()),
            Endpoint::Tcp { host, port } => write!(f, "http://{host}:{port}"),
        }
    }
}

/// A request body.
#[derive(Debug, Clone, Copy)]
pub enum Body<'a> {
    Empty,
    Bytes(&'a [u8]),
    /// A file of this length, streamed.
    File(&'a Path, u64),
}

#[derive(Debug, Clone)]
pub struct Request<'a> {
    pub method: &'a str,
    /// The path and query (`/v1/instances?all=true`).
    pub target: String,
    pub headers: Vec<(&'a str, String)>,
    pub body: Body<'a>,
    /// The longest the answer may stay silent.
    pub idle: Duration,
}

impl<'a> Request<'a> {
    pub fn new(method: &'a str, target: impl Into<String>) -> Request<'a> {
        Request {
            method,
            target: target.into(),
            headers: Vec::new(),
            body: Body::Empty,
            idle: DEFAULT_IDLE,
        }
    }

    pub fn header(mut self, k: &'a str, v: impl Into<String>) -> Request<'a> {
        self.headers.push((k, v.into()));
        self
    }

    pub fn body(mut self, b: Body<'a>) -> Request<'a> {
        self.body = b;
        self
    }

    pub fn idle(mut self, d: Duration) -> Request<'a> {
        self.idle = d;
        self
    }
}

/// How a request failed.
#[derive(Debug)]
pub enum Failure {
    /// No connection was made (nothing was sent): safe to retry.
    Connect(io::Error),
    /// The connection broke, or the answer wasn't HTTP.
    Io(io::Error),
    /// Nothing came for the request's `idle`.
    Idle(Duration),
    /// A signal asked us to stop.
    Stopped(i32),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Connect(e) => write!(f, "can't connect: {e}"),
            Failure::Io(e) => write!(f, "{e}"),
            Failure::Idle(d) => write!(f, "no answer for {}s", d.as_secs()),
            Failure::Stopped(s) => write!(f, "stopped by signal {s}"),
        }
    }
}

/// What can stop a wait.
#[derive(Clone, Copy)]
pub struct Waiter {
    pub signal: &'static AtomicI32,
    /// Only a second signal does ([`signals::AGAIN`]), and only once there was no answer for this long.
    pub firm: Option<Duration>,
    pub poll: Duration,
}

impl Waiter {
    /// The signal that ends a wait in which there was nothing for `silent`, if one does.
    fn stopped(&self, silent: Duration) -> Option<i32> {
        let flag = self.signal.load(Ordering::SeqCst);
        let ends = match self.firm {
            None => flag != 0,
            Some(d) => flag & signals::AGAIN != 0 && silent >= d,
        };
        ends.then(|| signals::number(flag))
    }
}

enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Stream {
    fn connect(e: &Endpoint, poll: Duration) -> io::Result<Stream> {
        let s = match e {
            Endpoint::Tcp { host, port } => {
                let bare = host.trim_start_matches('[').trim_end_matches(']');
                let addrs: Vec<_> = (bare, *port).to_socket_addrs()?.collect();
                let mut last = io::Error::new(io::ErrorKind::NotFound, format!("{host} has no address"));
                let mut found = None;
                for a in addrs {
                    match TcpStream::connect_timeout(&a, Duration::from_secs(10)) {
                        Ok(s) => {
                            found = Some(s);
                            break;
                        }
                        Err(err) => last = err,
                    }
                }
                let s = found.ok_or(last)?;
                let _ = s.set_nodelay(true);
                Stream::Tcp(s)
            }
            #[cfg(unix)]
            Endpoint::Unix(p) => Stream::Unix(std::os::unix::net::UnixStream::connect(p)?),
            #[cfg(not(unix))]
            Endpoint::Unix(p) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "unix:{} needs a Unix socket, which this system lacks",
                        p.display()
                    ),
                ));
            }
        };
        s.set_read_timeout(Some(poll))?;
        s.set_write_timeout(Some(poll))?;
        Ok(s)
    }

    fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_read_timeout(d),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_read_timeout(d),
        }
    }

    fn set_write_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_write_timeout(d),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_write_timeout(d),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
        }
    }
}

/// The longest a request's answer may stay silent unless it says otherwise ([`Request::idle`]).
pub const DEFAULT_IDLE: Duration = Duration::from_secs(600);

/// How long a newer runtime waits for its busy store before it refuses a request that shares it
/// (`docs/api-v1.md` "The store lock").
pub const RUNTIME_STORE_WAIT: Duration = Duration::from_secs(30);

/// How long an upload waits for `100 Continue` (or a refusal) before sending its body anyway:
/// longer than [`RUNTIME_STORE_WAIT`], after which the runtime reads the body or refuses, so that
/// refusal is read whole rather than met mid-body (a reset connection, not a busy store).
const CONTINUE_WAIT: Duration = RUNTIME_STORE_WAIT.saturating_add(Duration::from_secs(5));

/// The marker a stopped or idle read carries in its `io::Error`.
const STOPPED: &str = "propel-box: stopped";
const IDLE: &str = "propel-box: idle";

/// A stream whose reads and writes wait in `poll` slices, looking at the signal in between, and
/// give up after `idle` without progress (an upload to a runtime that stopped reading too).
struct Patient {
    inner: Stream,
    waiter: Waiter,
    idle: Duration,
    last: Instant,
}

impl Read for Patient {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.waiter.stopped(self.last.elapsed()).is_some() {
                return Err(io::Error::other(STOPPED));
            }
            match self.inner.read(buf) {
                Ok(n) => {
                    self.last = Instant::now();
                    return Ok(n);
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if self.last.elapsed() >= self.idle {
                        return Err(io::Error::other(IDLE));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
}

impl Write for Patient {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            if self.waiter.stopped(self.last.elapsed()).is_some() {
                return Err(io::Error::other(STOPPED));
            }
            match self.inner.write(buf) {
                Ok(n) => {
                    self.last = Instant::now();
                    return Ok(n);
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if self.last.elapsed() >= self.idle {
                        return Err(io::Error::other(IDLE));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Decodes a chunked body.
struct Chunked<R> {
    inner: R,
    left: u64,
    done: bool,
}

impl<R: BufRead> Chunked<R> {
    fn line(&mut self) -> io::Result<String> {
        let mut l = String::new();
        if self.inner.read_line(&mut l)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the chunked body ended early",
            ));
        }
        Ok(l.trim_end_matches(['\r', '\n']).to_owned())
    }
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let line = self.line()?;
            let size = line.split(';').next().unwrap_or_default().trim();
            self.left = u64::from_str_radix(size, 16).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, format!("bad chunk size {size:?}"))
            })?;
            if self.left == 0 {
                // Trailers, then the empty line.
                while !self.line()?.is_empty() {}
                self.done = true;
                return Ok(0);
            }
        }
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the chunked body ended early",
            ));
        }
        self.left -= n as u64;
        if self.left == 0 {
            // The CRLF after the chunk.
            let _ = self.line()?;
        }
        Ok(n)
    }
}

/// An answer: its status, headers and body (decoded).
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    body: BufReader<Box<dyn Read + Send>>,
    /// What its reads wait for, to say why one failed.
    waiter: Waiter,
    idle: Duration,
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

impl Response {
    /// The first header named `name` (any case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The whole body, at most `limit` bytes.
    pub fn bytes(mut self, limit: u64) -> Result<Vec<u8>, Failure> {
        let mut out = Vec::new();
        (&mut self.body)
            .take(limit + 1)
            .read_to_end(&mut out)
            .map_err(|e| classify(e, self.waiter, self.idle))?;
        if out.len() as u64 > limit {
            return Err(Failure::Io(io::Error::other(format!(
                "the answer is larger than {limit} bytes"
            ))));
        }
        Ok(out)
    }

    /// The next line of the body (`None` at its end), without its line break.
    pub fn line(&mut self) -> Result<Option<String>, Failure> {
        let mut buf = Vec::new();
        let n = self
            .body
            .read_until(b'\n', &mut buf)
            .map_err(|e| classify(e, self.waiter, self.idle))?;
        if n == 0 {
            return Ok(None);
        }
        while buf.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
            buf.pop();
        }
        Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
    }
}

/// A read or write error as a [`Failure`]: our own stop and idle markers (the signal, `idle`), or
/// I/O.
fn classify(e: io::Error, w: Waiter, idle: Duration) -> Failure {
    match e.to_string().as_str() {
        STOPPED => Failure::Stopped(signals::number(w.signal.load(Ordering::SeqCst))),
        IDLE => Failure::Idle(idle),
        _ => Failure::Io(e),
    }
}

/// The status of the answer's next status line.
fn status_line(r: &mut impl BufRead) -> io::Result<u16> {
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    match (parts.next(), parts.next()) {
        (Some(v), Some(code)) if v.starts_with("HTTP/1.") => code.parse::<u16>().ok(),
        _ => None,
    }
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("not an HTTP answer: {:?}", line.trim_end()),
        )
    })
}

/// Reads past an interim (`1xx`) answer's headers.
fn skip_head(r: &mut impl BufRead) -> io::Result<()> {
    loop {
        let mut l = String::new();
        if r.read_line(&mut l)? == 0 || l.trim().is_empty() {
            return Ok(());
        }
    }
}

/// Sends `req` to `endpoint` (with `token` as its bearer token) and reads the answer's head.
pub fn send(
    endpoint: &Endpoint,
    token: Option<&str>,
    req: &Request<'_>,
    w: Waiter,
) -> Result<Response, Failure> {
    if let Some(s) = w.stopped(Duration::ZERO) {
        return Err(Failure::Stopped(s));
    }
    let stream = Stream::connect(endpoint, w.poll).map_err(Failure::Connect)?;
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: propel-box/{}\r\n",
        req.method,
        req.target,
        endpoint.host_header(),
        env!("CARGO_PKG_VERSION")
    );
    if let Some(t) = token {
        head.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    for (k, v) in &req.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    let len = match req.body {
        Body::Empty => 0,
        Body::Bytes(b) => b.len() as u64,
        Body::File(_, n) => n,
    };
    if len > 0 || !matches!(req.body, Body::Empty) || matches!(req.method, "POST" | "PUT") {
        head.push_str(&format!("Content-Length: {len}\r\n"));
    }
    let upload = matches!(req.body, Body::File(..));
    if upload {
        head.push_str("Expect: 100-continue\r\n");
    }
    head.push_str("\r\n");
    let write_body = |s: &mut Patient| -> io::Result<()> {
        match req.body {
            Body::Empty => {}
            Body::Bytes(b) => s.write_all(b)?,
            Body::File(p, n) => {
                let f = std::fs::File::open(p)?;
                let copied = io::copy(&mut f.take(n), s)?;
                if copied != n {
                    return Err(io::Error::other(format!(
                        "{} changed while it was sent",
                        p.display()
                    )));
                }
            }
        }
        s.flush()
    };
    let mut patient = Patient {
        inner: stream,
        waiter: w,
        idle: req.idle,
        last: Instant::now(),
    };
    let fail = |e: io::Error| classify(e, w, req.idle);
    patient.write_all(head.as_bytes()).map_err(fail)?;
    if !upload {
        write_body(&mut patient).map_err(fail)?;
    }
    let mut r = BufReader::new(patient);
    let mut early = None;
    if upload {
        r.get_mut().idle = CONTINUE_WAIT.min(req.idle);
        match status_line(&mut r) {
            Ok(100..=199) => skip_head(&mut r).map_err(fail)?,
            Ok(s) => early = Some(s),
            Err(e) if e.to_string() == IDLE => {}
            Err(e) => return Err(fail(e)),
        }
        r.get_mut().idle = req.idle;
        if early.is_none() {
            write_body(r.get_mut()).map_err(fail)?;
        }
    }
    let status = match early {
        Some(s) => s,
        None => loop {
            // Past any `100 Continue` the upload didn't wait for.
            match status_line(&mut r).map_err(fail)? {
                100..=199 => skip_head(&mut r).map_err(fail)?,
                s => break s,
            }
        },
    };
    let mut headers = Vec::new();
    loop {
        let mut l = String::new();
        if r.read_line(&mut l).map_err(fail)? == 0 {
            return Err(Failure::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the answer ended in its headers",
            )));
        }
        let l = l.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    let get = |n: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(n))
            .map(|(_, v)| v.clone())
    };
    let body: Box<dyn Read + Send> = if req.method == "HEAD" || status == 204 || status == 304 {
        Box::new(io::empty())
    } else if get("transfer-encoding").is_some_and(|t| t.to_ascii_lowercase().contains("chunked")) {
        Box::new(Chunked {
            inner: r,
            left: 0,
            done: false,
        })
    } else if let Some(n) = get("content-length").and_then(|v| v.parse::<u64>().ok()) {
        Box::new(r.take(n))
    } else {
        Box::new(r)
    };
    Ok(Response {
        status,
        headers,
        body: BufReader::new(body),
        waiter: w,
        idle: req.idle,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    static NO_SIGNAL: AtomicI32 = AtomicI32::new(0);

    fn waiter() -> Waiter {
        Waiter {
            signal: &NO_SIGNAL,
            firm: None,
            poll: Duration::from_millis(20),
        }
    }

    /// A one-shot server answering `reply` (raw bytes, with pauses at `\0`), returning what it got.
    fn serve(reply: &'static [u8]) -> (Endpoint, std::thread::JoinHandle<Vec<u8>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 4096];
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
                if got.windows(4).any(|w| w == b"\r\n\r\n") && !got.starts_with(b"POST") {
                    break;
                }
            }
            for part in reply.split(|b| *b == 0) {
                let _ = s.write_all(part);
                let _ = s.flush();
                std::thread::sleep(Duration::from_millis(60));
            }
            got
        });
        (
            Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port,
            },
            h,
        )
    }

    #[test]
    fn parses_endpoints() {
        assert_eq!(
            Endpoint::parse("unix:/run/propel/propel.sock"),
            Some(Endpoint::Unix("/run/propel/propel.sock".into()))
        );
        let tcp = Endpoint::parse("http://127.0.0.1:7171").unwrap();
        assert_eq!(tcp.to_string(), "http://127.0.0.1:7171");
        assert!(!tcp.is_unix());
        assert_eq!(tcp.host_header(), "127.0.0.1:7171");
        assert_eq!(
            Endpoint::parse("http://localhost/"),
            Some(Endpoint::Tcp {
                host: "localhost".into(),
                port: 80
            })
        );
        assert_eq!(
            Endpoint::parse("http://[::1]:7171"),
            Some(Endpoint::Tcp {
                host: "[::1]".into(),
                port: 7171
            })
        );
        let u = Endpoint::parse("unix:/s").unwrap();
        assert!(u.is_unix());
        assert_eq!(u.to_string(), "unix:/s");
        assert_eq!(u.host_header(), "propel");
        for bad in [
            "unix:",
            "https://h:1",
            "http://",
            "http://h:x",
            "http://h/p",
            "http://u@h:1",
            "http://:1",
            "/sock",
            "http://::1:2",
        ] {
            assert_eq!(Endpoint::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn reads_content_length_and_sends_auth() {
        let (e, h) = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nPropel-Api: 1\r\n\r\nhello trailing");
        let req = Request::new("GET", "/v1/health").header("Accept", "application/json");
        let r = send(&e, Some("tok"), &req, waiter()).unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("propel-api"), Some("1"));
        assert!(format!("{r:?}").contains("200"));
        assert_eq!(r.bytes(100).unwrap(), b"hello");
        let got = String::from_utf8(h.join().unwrap()).unwrap();
        assert!(got.starts_with("GET /v1/health HTTP/1.1\r\n"), "{got}");
        assert!(got.contains("Authorization: Bearer tok\r\n"));
        assert!(got.contains("Host: 127.0.0.1:"));
        assert!(got.contains("Accept: application/json\r\n"));
        assert!(!got.contains("Content-Length"));
    }

    #[test]
    fn reads_chunked_bodies_line_by_line() {
        let (e, h) = serve(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\none\ntw\r\n\x003;ext=1\r\no\r\n\r\n0\r\nX-T: 1\r\n\r\n",
        );
        let mut r = send(
            &e,
            None,
            &Request::new("GET", "/x").idle(Duration::from_secs(5)),
            waiter(),
        )
        .unwrap();
        assert_eq!(r.line().unwrap().as_deref(), Some("one"));
        assert_eq!(r.line().unwrap().as_deref(), Some("two"));
        assert_eq!(r.line().unwrap(), None);
        h.join().unwrap();
    }

    #[test]
    fn reads_to_eof_and_posts_bodies() {
        let (e, h) = serve(b"HTTP/1.1 201 Created\r\n\r\n{\"a\":1}");
        let req = Request::new("POST", "/v1/blobs").body(Body::Bytes(b"abc"));
        let r = send(&e, None, &req, waiter()).unwrap();
        assert_eq!(r.status, 201);
        assert_eq!(r.bytes(100).unwrap(), b"{\"a\":1}");
        let got = String::from_utf8(h.join().unwrap()).unwrap();
        assert!(got.contains("Content-Length: 3\r\n\r\nabc"), "{got}");
    }

    /// A one-shot server for an upload: reads its head, then (`continue_first`) says `100
    /// Continue` and reads `len` body bytes, or (`refuse`) answers at once with the body unread;
    /// otherwise it waits for the body unasked. What it got.
    fn serve_upload(
        len: usize,
        continue_first: bool,
        reply: &'static [u8],
    ) -> (Endpoint, std::thread::JoinHandle<Vec<u8>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut got = Vec::new();
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                got.extend_from_slice(line.as_bytes());
                if line == "\r\n" {
                    break;
                }
            }
            let mut w = s;
            let refuse = reply.starts_with(b"HTTP/1.1 4");
            if !refuse {
                if continue_first {
                    w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
                }
                let mut body = vec![0u8; len];
                if r.read_exact(&mut body).is_ok() {
                    got.extend_from_slice(&body);
                }
            }
            let _ = w.write_all(reply);
            got
        });
        (
            Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port,
            },
            h,
        )
    }

    #[test]
    fn an_upload_waits_for_100_continue_or_a_refusal() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("blob");
        std::fs::write(&f, b"filebody").unwrap();
        let created: &[u8] = b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n";
        let (e, h) = serve_upload(8, true, created);
        let req = Request::new("POST", "/v1/blobs").body(Body::File(&f, 8));
        assert_eq!(send(&e, None, &req, waiter()).unwrap().status, 201);
        let got = String::from_utf8(h.join().unwrap()).unwrap();
        assert!(
            got.contains("Expect: 100-continue\r\n") && got.ends_with("filebody"),
            "{got}"
        );

        // A server that never says: the body goes after a while anyway.
        let (e, h) = serve_upload(8, false, created);
        let req = Request::new("POST", "/v1/blobs")
            .body(Body::File(&f, 8))
            .idle(Duration::from_millis(300));
        assert_eq!(send(&e, None, &req, waiter()).unwrap().status, 201);
        assert!(h.join().unwrap().ends_with(b"filebody"));

        // Refused before the body is read (a busy store): that answer, not a broken pipe, even
        // for a body far larger than the socket buffers.
        let big = d.path().join("big");
        std::fs::write(&big, vec![7u8; 32 << 20]).unwrap();
        let (e, h) = serve_upload(0, false, b"HTTP/1.1 409 Conflict\r\nContent-Length: 2\r\n\r\n{}");
        let req = Request::new("POST", "/v1/blobs").body(Body::File(&big, 32 << 20));
        let r = send(&e, None, &req, waiter()).unwrap();
        assert_eq!(r.status, 409);
        assert_eq!(r.bytes(10).unwrap(), b"{}");
        h.join().unwrap();

        // A file shorter than promised fails.
        let (e, h) = serve_upload(99, true, created);
        let req = Request::new("POST", "/v1/blobs").body(Body::File(&f, 99));
        assert!(matches!(send(&e, None, &req, waiter()), Err(Failure::Io(_))));
        h.join().unwrap();
        // Not an HTTP answer while it waits.
        let (e, h) = serve_upload(0, false, b"HTTP/1.1 4xx\r\n\r\n");
        let req = Request::new("POST", "/v1/blobs").body(Body::File(&f, 8));
        assert!(matches!(send(&e, None, &req, waiter()), Err(Failure::Io(_))));
        h.join().unwrap();
    }

    #[test]
    fn head_has_no_body_and_limits_hold() {
        let (e, h) = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n");
        let r = send(&e, None, &Request::new("HEAD", "/v1/blobs/sha256:00"), waiter()).unwrap();
        assert_eq!(r.bytes(10).unwrap(), b"");
        h.join().unwrap();
        let (e, h) = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789");
        let r = send(&e, None, &Request::new("GET", "/big"), waiter()).unwrap();
        assert!(r.bytes(4).is_err());
        h.join().unwrap();
    }

    #[test]
    fn bad_answers_fail() {
        for reply in [
            &b"garbage\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nPartial",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
        ] {
            let (e, h) = serve(reply);
            let res = send(&e, None, &Request::new("GET", "/"), waiter()).and_then(|r| r.bytes(100));
            assert!(res.is_err(), "{}", String::from_utf8_lossy(reply));
            h.join().unwrap();
        }
    }

    #[test]
    fn connection_failures_are_connect_failures() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let e = Endpoint::Tcp {
            host: "127.0.0.1".into(),
            port,
        };
        let f = send(&e, None, &Request::new("GET", "/"), waiter()).unwrap_err();
        assert!(matches!(f, Failure::Connect(_)), "{f}");
        assert!(f.to_string().starts_with("can't connect"));
        let bad_host = Endpoint::Tcp {
            host: "no-such-host.invalid".into(),
            port: 1,
        };
        assert!(matches!(
            send(&bad_host, None, &Request::new("GET", "/"), waiter()),
            Err(Failure::Connect(_))
        ));
        #[cfg(unix)]
        {
            let u = Endpoint::Unix("/nonexistent/propel.sock".into());
            assert!(matches!(
                send(&u, None, &Request::new("GET", "/"), waiter()),
                Err(Failure::Connect(_))
            ));
        }
    }

    #[test]
    fn silence_is_idle_and_a_signal_stops() {
        let (e, h) = serve(b"\0\0\0\0HTTP/1.1 200 OK\r\n\r\n");
        let req = Request::new("GET", "/slow").idle(Duration::from_millis(50));
        let f = send(&e, None, &req, waiter()).unwrap_err();
        assert!(
            matches!(f, Failure::Idle(d) if d == Duration::from_millis(50)),
            "{f}"
        );
        assert!(f.to_string().contains("no answer"));
        h.join().unwrap();

        static SIG: AtomicI32 = AtomicI32::new(0);
        let w = Waiter {
            signal: &SIG,
            firm: None,
            poll: Duration::from_millis(20),
        };
        let (e, h) = serve(b"\0\0\0\0\0HTTP/1.1 200 OK\r\n\r\n");
        let t = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(80));
            SIG.store(2, Ordering::SeqCst);
        });
        let f = send(&e, None, &Request::new("GET", "/"), w).unwrap_err();
        assert!(matches!(f, Failure::Stopped(2)), "{f}");
        assert!(f.to_string().contains("signal 2"));
        t.join().unwrap();
        h.join().unwrap();
        // Already stopped: nothing is sent.
        assert!(matches!(
            send(&e, None, &Request::new("GET", "/"), w),
            Err(Failure::Stopped(2))
        ));
        // A stop mid-body.
        SIG.store(0, Ordering::SeqCst);
        let (e, h) = serve(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nab\0\0\0\0cd");
        let mut r = send(&e, None, &Request::new("GET", "/"), w).unwrap();
        SIG.store(15, Ordering::SeqCst);
        assert!(matches!(r.line(), Err(Failure::Stopped(_))));
        SIG.store(0, Ordering::SeqCst);
        h.join().unwrap();
        let idle = classify(io::Error::other(IDLE), w, Duration::from_secs(7));
        assert!(matches!(idle, Failure::Idle(d) if d.as_secs() == 7));
    }

    #[test]
    fn an_upload_nobody_reads_stops_on_a_signal_or_idles() {
        static SIG: AtomicI32 = AtomicI32::new(0);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let e = Endpoint::Tcp {
            host: "127.0.0.1".into(),
            port: l.local_addr().unwrap().port(),
        };
        // Accepts, never reads.
        let h = std::thread::spawn(move || {
            let a = l.accept().unwrap();
            let b = l.accept().unwrap();
            std::thread::sleep(Duration::from_secs(2));
            drop((a, b));
        });
        let big = vec![0u8; 64 << 20];
        let w = Waiter {
            signal: &SIG,
            firm: None,
            poll: Duration::from_millis(20),
        };
        let stop = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            SIG.store(15, Ordering::SeqCst);
        });
        let t0 = Instant::now();
        let r = send(&e, None, &Request::new("POST", "/").body(Body::Bytes(&big)), w);
        assert!(matches!(r, Err(Failure::Stopped(15))), "{r:?}");
        assert!(t0.elapsed() < Duration::from_secs(2));
        stop.join().unwrap();
        SIG.store(0, Ordering::SeqCst);
        let req = Request::new("POST", "/")
            .body(Body::Bytes(&big))
            .idle(Duration::from_millis(200));
        assert!(matches!(send(&e, None, &req, w), Err(Failure::Idle(d)) if d.as_millis() == 200));
        h.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn talks_over_a_unix_socket() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("p.sock");
        let l = std::os::unix::net::UnixListener::bind(&p).unwrap();
        let h = std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            let mut buf = [0u8; 1024];
            let n = s.read(&mut buf).unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        let e = Endpoint::Unix(p);
        let r = send(&e, None, &Request::new("GET", "/v1/health"), waiter()).unwrap();
        assert_eq!(r.bytes(10).unwrap(), b"ok");
        let got = h.join().unwrap();
        assert!(got.contains("Host: propel\r\n"));
        assert!(!got.contains("Authorization"));
    }
}
