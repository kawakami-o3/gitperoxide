//! An HTTP/1.1 server, over plain TCP or TLS, that runs `git http-backend` as a CGI program.
//!
//! The HTTP layer is written here rather than taken from a crate, so that the same code serves
//! plain and TLS connections and can answer like the servers the scenarios need (for example a
//! 401 sent without reading the request body).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::git;
use crate::tls::{ServerOptions, TestCa};

/// The user name passed to `git http-backend` as `REMOTE_USER` for requests that need no
/// credentials or whose credentials were accepted.
///
/// `git http-backend` refuses receive-pack for requests without a `REMOTE_USER`.
pub const REMOTE_USER: &str = "tester";

/// A request the server received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// The HTTP method, like `GET` or `POST`.
    pub method: String,
    /// The path, without the query.
    pub path: String,
    /// The value of the `Authorization` header, if any.
    pub authorization: Option<String>,
    /// The value of the `Host` header, like `127.0.0.1:8080`.
    pub host: String,
    /// Every header, by name as sent and value, in the order received.
    pub headers: Vec<(String, String)>,
}

/// A redirect the server answers with instead of serving a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// The status, like 301, 302 or 307.
    pub status: u16,
    /// The URL that replaces the matched path prefix, like `http://localhost:8080/new.git`.
    /// The rest of the path and the query are appended, unless `exact`.
    pub to: String,
    /// Send `to` as it is.
    pub exact: bool,
    /// The methods to redirect, like `GET`; all methods if empty.
    pub methods: Vec<String>,
}

/// What a repository requires before `git http-backend` runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    /// Basic authentication with the token as the user name and an empty password, as GitHub
    /// accepts it.
    Token(String),
    /// Basic authentication with a user name and a password.
    Basic {
        /// The user name.
        user: String,
        /// The password.
        password: String,
    },
    /// A `Bearer` token.
    Bearer(String),
    /// [`Auth::Token`] for POST requests that push or fetch only; other requests need no
    /// credentials.
    /// If `read_body` is false, the 401 is sent without reading the request body and the
    /// connection is closed.
    TokenOnPost {
        /// The token.
        token: String,
        /// Read the whole request body before answering 401.
        read_body: bool,
    },
    /// [`Auth::Token`], but requests with the right credentials are answered with 403.
    Forbidden(String),
}

impl Auth {
    fn challenge(&self) -> &'static str {
        match self {
            Auth::Bearer(_) => "Bearer realm=\"test\"",
            _ => "Basic realm=\"test\"",
        }
    }

    /// Whether `request` needs credentials under this requirement.
    fn applies_to(&self, method: &str, path: &str) -> bool {
        match self {
            Auth::TokenOnPost { .. } => method == "POST" && path.contains("/git-"),
            _ => true,
        }
    }

    fn accepts(&self, authorization: Option<&str>) -> bool {
        let basic = |user: &str, password: &str| {
            authorization
                == Some(format!("Basic {}", base64(&format!("{user}:{password}"))).as_str())
        };
        match self {
            Auth::Token(token) | Auth::Forbidden(token) | Auth::TokenOnPost { token, .. } => {
                basic(token, "")
            }
            Auth::Basic { user, password } => basic(user, password),
            Auth::Bearer(token) => authorization == Some(format!("Bearer {token}").as_str()),
        }
    }
}

/// A running server. It stops accepting connections when dropped.
pub struct Server {
    port: u16,
    scheme: &'static str,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// State the connection handlers read and write.
#[derive(Default)]
struct Shared {
    root: PathBuf,
    requests: Mutex<Vec<Request>>,
    /// Capabilities to leave out of advertisements.
    hidden_capabilities: Mutex<Vec<String>>,
    /// The bodies of receive-pack POST requests, in order.
    receive_pack_bodies: Mutex<Vec<Vec<u8>>>,
    /// Requirements by path prefix below the root, like `srv.git`.
    auth: Mutex<Vec<(String, Auth)>>,
    /// Redirects by path prefix below the root, applied after the credentials were accepted.
    redirects: Mutex<Vec<(String, Redirect)>>,
    /// Path prefixes below the root whose receive-pack POST requests fail.
    failing_posts: Mutex<Vec<String>>,
    /// Path prefixes below the root, and what `info/refs` requests are answered with.
    advertisements: Mutex<Vec<(String, Vec<u8>)>>,
    /// What to do with POST requests that fetch objects.
    on_fetch: Mutex<Option<OnFetch>>,
}

/// What to do with a POST request that fetches objects, instead of only answering it.
pub enum OnFetch {
    /// Call this first, then answer.
    Call(Box<dyn FnMut() + Send>),
    /// Answer with this pack, whatever was asked for. Only for protocol v2.
    Pack(Vec<u8>),
    /// Answer with these bytes, whatever was asked for.
    Body(Vec<u8>),
    /// Never answer.
    Stall,
    /// Answer, with a pause before each of this many parts of the body.
    Slowly(u32, Duration),
    /// Answer as a remote that does not include annotated tags along with commits, once.
    WithoutIncludeTag,
}

impl Server {
    /// Serve the repositories below `root` over plain HTTP on a free port of `127.0.0.1`.
    pub fn start(root: &Path) -> Server {
        Server::spawn(root, None)
    }

    /// Serve the repositories below `root` over HTTPS with a certificate of `ca`.
    pub fn start_tls(root: &Path, ca: &TestCa) -> Server {
        Server::start_tls_with(root, ca, &ServerOptions::default())
    }

    /// Like [`Server::start_tls()`], with `options`.
    pub fn start_tls_with(root: &Path, ca: &TestCa, options: &ServerOptions) -> Server {
        Server::spawn(root, Some(ca.server_config(options)))
    }

    fn spawn(root: &Path, tls: Option<Arc<rustls::ServerConfig>>) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let port = listener.local_addr().expect("local address").port();
        let shared = Arc::new(Shared {
            root: root.to_owned(),
            ..Default::default()
        });
        let stop = Arc::new(AtomicBool::new(false));
        let scheme = if tls.is_some() { "https" } else { "http" };
        let thread = std::thread::spawn({
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let shared = Arc::clone(&shared);
                    let tls = tls.clone();
                    std::thread::spawn(move || {
                        // A connection left open by a client must not keep the thread forever.
                        stream.set_read_timeout(Some(Duration::from_secs(60))).ok();
                        match tls {
                            Some(config) => {
                                let Ok(connection) = rustls::ServerConnection::new(config) else {
                                    return;
                                };
                                serve(&shared, rustls::StreamOwned::new(connection, stream));
                            }
                            None => serve(&shared, stream),
                        }
                    });
                }
            }
        });
        Server {
            port,
            scheme,
            shared,
            stop,
            thread: Some(thread),
        }
    }

    /// Require `auth` for the repositories whose path below the root starts with `prefix`.
    pub fn require_auth(&self, prefix: &str, auth: Auth) {
        self.shared
            .auth
            .lock()
            .expect("auth list")
            .push((prefix.to_owned(), auth));
    }

    /// Answer requests whose path below the root starts with `prefix` with `redirect`, once
    /// the credentials [`Server::require_auth()`] asks for were accepted.
    pub fn redirect(&self, prefix: &str, redirect: Redirect) {
        self.shared
            .redirects
            .lock()
            .expect("redirect list")
            .push((prefix.to_owned(), redirect));
    }

    /// Answer `info/refs` requests for the repositories whose path below the root starts with
    /// `prefix` with the pkt-lines `lines`, after the line that names the service, and a flush.
    pub fn advertise(&self, prefix: &str, lines: &[&str]) {
        let pkt = |line: &str| format!("{:04x}{line}", line.len() + 4);
        let mut body = pkt("# service=git-receive-pack\n") + "0000";
        for line in lines {
            body.push_str(&pkt(line));
        }
        body.push_str("0000");
        self.shared
            .advertisements
            .lock()
            .expect("advertisements")
            .push((prefix.to_owned(), body.into_bytes()));
    }

    /// Answer receive-pack POST requests with 500, after reading them, for the repositories whose
    /// path below the root starts with `prefix`.
    pub fn fail_posts(&self, prefix: &str) {
        self.shared
            .failing_posts
            .lock()
            .expect("failing posts")
            .push(prefix.to_owned());
    }

    /// Do `on_fetch` with each POST request that fetches objects from now on.
    pub fn on_fetch(&self, on_fetch: OnFetch) {
        *self.shared.on_fetch.lock().expect("fetch action") = Some(on_fetch);
    }

    /// The port the server listens on, on `127.0.0.1`.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The requests received so far, in order.
    pub fn requests(&self) -> Vec<Request> {
        self.shared.requests.lock().expect("request log").clone()
    }

    /// The number of receive-pack POST requests received so far, which carry pushed updates.
    pub fn receive_pack_posts(&self) -> usize {
        self.requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/git-receive-pack"))
            .count()
    }

    /// Leave `capabilities` out of advertisements from now on, as a remote that does not support
    /// them would. Of protocol v2, these are the features of `fetch`. `git http-backend` always
    /// advertises some of them.
    pub fn hide_capabilities(&self, capabilities: &[&str]) {
        *self
            .shared
            .hidden_capabilities
            .lock()
            .expect("capability list") = capabilities.iter().map(|c| (*c).to_owned()).collect();
    }

    /// For each receive-pack POST request so far that reached `git http-backend`, the
    /// capabilities the client requested on its first command.
    pub fn requested_capabilities(&self) -> Vec<Vec<String>> {
        self.receive_pack_bodies()
            .iter()
            .map(|body| {
                let line = first_packet_line(body).unwrap_or_default();
                let caps = line.split(|b| *b == 0).nth(1).unwrap_or_default();
                String::from_utf8_lossy(caps)
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect()
            })
            .collect()
    }

    /// The bodies of the receive-pack POST requests so far that reached `git http-backend`, in
    /// order.
    pub fn receive_pack_bodies(&self) -> Vec<Vec<u8>> {
        self.shared
            .receive_pack_bodies
            .lock()
            .expect("body log")
            .clone()
    }

    /// The URL of the repository at `path` below the root.
    pub fn url(&self, path: &str) -> String {
        format!("{}://127.0.0.1:{}/{}", self.scheme, self.port, path)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accepting thread up.
        TcpStream::connect(("127.0.0.1", self.port)).ok();
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}

/// A parsed request head.
struct Head {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A response to send.
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Serve the requests of one connection until the client closes it.
fn serve<S: Read + Write>(shared: &Shared, stream: S) {
    let mut stream = BufReader::new(stream);
    loop {
        let Some(head) = read_head(&mut stream) else {
            return;
        };
        let (path, _) = head.url.split_once('?').unwrap_or((&head.url, ""));
        let path = path.to_owned();
        shared.requests.lock().expect("request log").push(Request {
            method: head.method.clone(),
            path: path.clone(),
            authorization: head.header("Authorization").map(str::to_owned),
            host: head.header("Host").unwrap_or_default().to_owned(),
            headers: head.headers.clone(),
        });
        let close = head
            .header("Connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));

        let auth = shared
            .auth
            .lock()
            .expect("auth list")
            .iter()
            .find(|(prefix, _)| path.trim_start_matches('/').starts_with(prefix.as_str()))
            .map(|(_, auth)| auth.clone())
            .filter(|auth| auth.applies_to(&head.method, &path));
        let refused = auth
            .as_ref()
            .filter(|auth| !auth.accepts(head.header("Authorization")));
        if let Some(auth) = refused
            && matches!(
                auth,
                Auth::TokenOnPost {
                    read_body: false,
                    ..
                }
            )
        {
            let response = Response {
                status: 401,
                headers: vec![("WWW-Authenticate".into(), auth.challenge().into())],
                body: Vec::new(),
            };
            write_response(stream.get_mut(), &response, true);
            return;
        }

        if head
            .header("Expect")
            .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
            && stream
                .get_mut()
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .is_err()
        {
            return;
        }
        let Some(body) = read_body(&mut stream, &head) else {
            return;
        };

        let redirect = shared
            .redirects
            .lock()
            .expect("redirect list")
            .iter()
            .find(|(prefix, redirect)| {
                path.trim_start_matches('/').starts_with(prefix.as_str())
                    && (redirect.methods.is_empty() || redirect.methods.contains(&head.method))
            })
            .map(|(prefix, redirect)| {
                let rest = &path.trim_start_matches('/')[prefix.len()..];
                let query = head.url.split_once('?').map(|(_, q)| format!("?{q}"));
                let location = if redirect.exact {
                    redirect.to.clone()
                } else {
                    format!("{}{rest}{}", redirect.to, query.unwrap_or_default())
                };
                (redirect.status, location)
            });
        let response = match (refused, &auth) {
            (None, _) if redirect.is_some() => {
                let (status, location) = redirect.expect("checked");
                Response {
                    status,
                    headers: vec![("Location".into(), location)],
                    body: Vec::new(),
                }
            }
            (Some(auth), _) => Response {
                status: 401,
                headers: vec![("WWW-Authenticate".into(), auth.challenge().into())],
                body: Vec::new(),
            },
            (None, Some(Auth::Forbidden(_))) => Response {
                status: 403,
                headers: Vec::new(),
                body: b"forbidden\n".to_vec(),
            },
            (None, _)
                if head.method == "POST"
                    && path.ends_with("/git-receive-pack")
                    && shared
                        .failing_posts
                        .lock()
                        .expect("failing posts")
                        .iter()
                        .any(|prefix| {
                            path.trim_start_matches('/').starts_with(prefix.as_str())
                        }) =>
            {
                Response {
                    status: 500,
                    headers: Vec::new(),
                    body: Vec::new(),
                }
            }
            (None, _) => match advertisement(shared, &path) {
                Some(body) => Response {
                    status: 200,
                    headers: vec![(
                        "Content-Type".into(),
                        "application/x-git-receive-pack-advertisement".into(),
                    )],
                    body,
                },
                None => match intercept_fetch(shared, &path, &body) {
                    Intercepted::Answer(response) => response,
                    Intercepted::Stall => {
                        // The client gives up and closes the connection.
                        stream.read_to_end(&mut Vec::new()).ok();
                        return;
                    }
                    Intercepted::Slowly(parts, pause) => {
                        let response = run_backend(shared, &head, body);
                        write_slowly(stream.get_mut(), &response, parts, pause);
                        return;
                    }
                    Intercepted::WithoutIncludeTag => {
                        let mut body = body;
                        let line = b"0010include-tag\n";
                        let at = body.windows(line.len()).position(|bytes| bytes == line);
                        let at = at.expect("the client asks for tags");
                        body.drain(at..at + line.len());
                        run_backend(shared, &head, body)
                    }
                    Intercepted::No => run_backend(shared, &head, body),
                },
            },
        };
        if !write_response(stream.get_mut(), &response, close) || close {
            return;
        }
    }
}

enum Intercepted {
    No,
    Answer(Response),
    Stall,
    Slowly(u32, Duration),
    WithoutIncludeTag,
}

/// Do what [`Server::on_fetch()`] set, if the request fetches objects.
fn intercept_fetch(shared: &Shared, path: &str, body: &[u8]) -> Intercepted {
    let mut on_fetch = shared.on_fetch.lock().expect("fetch action");
    // `ls-refs` goes to the same path. git compresses long bodies, which are never `ls-refs`.
    if !path.ends_with("/git-upload-pack") || body.windows(7).any(|bytes| bytes == b"ls-refs") {
        return Intercepted::No;
    }
    match &mut *on_fetch {
        None => Intercepted::No,
        Some(OnFetch::Call(call)) => {
            call();
            Intercepted::No
        }
        Some(OnFetch::Stall) => Intercepted::Stall,
        Some(OnFetch::Slowly(parts, pause)) => Intercepted::Slowly(*parts, *pause),
        Some(OnFetch::WithoutIncludeTag) => {
            *on_fetch = None;
            Intercepted::WithoutIncludeTag
        }
        Some(OnFetch::Pack(pack)) => Intercepted::Answer(upload_pack_result(packfile(pack))),
        Some(OnFetch::Body(body)) => Intercepted::Answer(upload_pack_result(body.clone())),
    }
}

fn upload_pack_result(body: Vec<u8>) -> Response {
    Response {
        status: 200,
        headers: vec![(
            "Content-Type".into(),
            "application/x-git-upload-pack-result".into(),
        )],
        body,
    }
}

/// The section of a response of protocol v2 that has `pack`, which is the last one.
pub fn packfile(pack: &[u8]) -> Vec<u8> {
    let mut body = b"000dpackfile\n".to_vec();
    for chunk in pack.chunks(60000) {
        body.extend_from_slice(format!("{:04x}\x01", chunk.len() + 5).as_bytes());
        body.extend_from_slice(chunk);
    }
    body.extend_from_slice(b"0000");
    body
}

/// The answer [`Server::advertise()`] set for a request of `path`.
fn advertisement(shared: &Shared, path: &str) -> Option<Vec<u8>> {
    let path = path.trim_start_matches('/');
    if !path.ends_with("/info/refs") {
        return None;
    }
    let advertisements = shared.advertisements.lock().expect("advertisements");
    let (_, body) = advertisements
        .iter()
        .find(|(prefix, _)| path.starts_with(prefix.as_str()))?;
    Some(body.clone())
}

fn read_head(stream: &mut impl BufRead) -> Option<Head> {
    let mut line = String::new();
    if stream.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let url = parts.next()?.to_owned();
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':')?;
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    Some(Head {
        method,
        url,
        headers,
    })
}

/// Read the request body, from `Content-Length` or chunked transfer encoding.
fn read_body(stream: &mut impl BufRead, head: &Head) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    if head
        .header("Transfer-Encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        loop {
            let mut size = String::new();
            stream.read_line(&mut size).ok()?;
            let size = size.trim_end_matches(['\r', '\n']);
            let size = size.split(';').next()?.trim();
            let size = usize::from_str_radix(size, 16).ok()?;
            if size == 0 {
                // Trailers, up to the empty line.
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).ok()? == 0
                        || line.trim_end_matches(['\r', '\n']).is_empty()
                    {
                        return Some(body);
                    }
                }
            }
            let start = body.len();
            body.resize(start + size, 0);
            stream.read_exact(&mut body[start..]).ok()?;
            let mut crlf = [0; 2];
            stream.read_exact(&mut crlf).ok()?;
        }
    }
    let len = head
        .header("Content-Length")
        .map_or(Some(0), |v| v.parse::<usize>().ok())?;
    body.resize(len, 0);
    stream.read_exact(&mut body).ok()?;
    Some(body)
}

/// Write `response`; return whether that succeeded.
fn write_response(stream: &mut impl Write, response: &Response, close: bool) -> bool {
    let reason = match response.status {
        200 => "OK",
        301 => "Moved Permanently",
        302 => "Found",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", response.status);
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
    if close {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).is_ok()
        && stream.write_all(&response.body).is_ok()
        && stream.flush().is_ok()
}

/// Write `response` and close the connection, with a pause before each of `parts` parts of the
/// body.
fn write_slowly(stream: &mut impl Write, response: &Response, parts: u32, pause: Duration) {
    let empty = Response {
        status: response.status,
        headers: response.headers.clone(),
        body: Vec::new(),
    };
    // The length of the body is told by the end of the connection.
    let mut head = Vec::new();
    write_response(&mut head, &empty, true);
    let head = String::from_utf8(head)
        .expect("a UTF-8 head")
        .replace("Content-Length: 0\r\n", "");
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    let size = response.body.len().div_ceil(parts as usize).max(1);
    for part in response.body.chunks(size) {
        stream.flush().ok();
        std::thread::sleep(pause);
        if stream.write_all(part).is_err() {
            return;
        }
    }
    stream.flush().ok();
}

/// The payload of the first packet line in `data`.
fn first_packet_line(data: &[u8]) -> Option<&[u8]> {
    let len = usize::from_str_radix(std::str::from_utf8(data.get(..4)?).ok()?, 16).ok()?;
    data.get(4..len)
}

/// Remove `hidden` capabilities from an advertisement (`info/refs`): they follow the
/// NUL of the first ref line, after the service line and its flush packet. Those of protocol v2
/// are in the line of `fetch`.
fn hide_capabilities(body: Vec<u8>, hidden: &[String]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    let mut rest = body.as_slice();
    let mut done = false;
    while rest.len() >= 4 {
        let Some(len) = std::str::from_utf8(&rest[..4])
            .ok()
            .and_then(|len| usize::from_str_radix(len, 16).ok())
        else {
            break;
        };
        let (line, next) = rest.split_at(len.max(4).min(rest.len()));
        rest = next;
        let payload = &line[4..];
        match payload.iter().position(|b| *b == 0) {
            Some(nul) if !done => {
                done = true;
                let caps = String::from_utf8_lossy(&payload[nul + 1..]);
                let kept: Vec<&str> = caps
                    .trim_end_matches('\n')
                    .split(' ')
                    .filter(|cap| {
                        let name = cap.split_once('=').map_or(*cap, |(name, _)| name);
                        !hidden.iter().any(|h| h == name)
                    })
                    .collect();
                let mut new_payload = payload[..=nul].to_vec();
                new_payload.extend_from_slice(kept.join(" ").as_bytes());
                new_payload.push(b'\n');
                out.extend_from_slice(format!("{:04x}", new_payload.len() + 4).as_bytes());
                out.extend_from_slice(&new_payload);
            }
            _ => match payload.strip_prefix(b"fetch=") {
                Some(features) => {
                    let features = String::from_utf8_lossy(features);
                    let kept: Vec<&str> = features
                        .split_whitespace()
                        .filter(|feature| !hidden.iter().any(|h| h == feature))
                        .collect();
                    let line = format!("fetch={}\n", kept.join(" "));
                    out.extend_from_slice(format!("{:04x}{line}", line.len() + 4).as_bytes());
                }
                None => out.extend_from_slice(line),
            },
        }
    }
    out.extend_from_slice(rest);
    out
}

/// Run `git http-backend` for the request and return its response.
fn run_backend(shared: &Shared, head: &Head, body: Vec<u8>) -> Response {
    let (path, query) = head.url.split_once('?').unwrap_or((&head.url, ""));
    if head.method == "POST" && path.ends_with("/git-receive-pack") {
        shared
            .receive_pack_bodies
            .lock()
            .expect("body log")
            .push(body.clone());
    }
    let advertisement = query.contains("service=git-");

    let mut cmd = Command::new("git");
    git::isolate(&mut cmd);
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", &shared.root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", &head.method)
        .env("REMOTE_USER", REMOTE_USER)
        .env("REMOTE_ADDR", "127.0.0.1")
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("SERVER_PROTOCOL", "HTTP/1.1")
        .env("GATEWAY_INTERFACE", "CGI/1.1");
    for (name, value) in &head.headers {
        let name = name.to_ascii_uppercase().replace('-', "_");
        match name.as_str() {
            "CONTENT_TYPE" => {
                cmd.env("CONTENT_TYPE", value);
            }
            // The body is passed whole, with its length set above.
            "CONTENT_LENGTH" | "TRANSFER_ENCODING" | "AUTHORIZATION" => {}
            _ => {
                cmd.env(format!("HTTP_{name}"), value);
            }
        }
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => return error_response(&format!("starting git http-backend: {err}")),
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    let writer = std::thread::spawn(move || stdin.write_all(&body));
    let mut stderr = child.stderr.take().expect("piped stderr");
    let stderr_reader = std::thread::spawn(move || {
        let mut text = String::new();
        stderr.read_to_string(&mut text).ok();
        text
    });

    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut status = 200;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        match stdout.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => return error_response(&format!("reading CGI headers: {err}")),
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        if name.eq_ignore_ascii_case("Status") {
            status = value
                .split_whitespace()
                .next()
                .and_then(|code| code.parse().ok())
                .unwrap_or(500);
        } else if name.eq_ignore_ascii_case("Content-Length") {
            // The body may be rewritten; the length is set from the body sent.
        } else {
            headers.push((name.to_owned(), value.to_owned()));
        }
    }
    let mut response_body = Vec::new();
    stdout.read_to_end(&mut response_body).ok();
    if advertisement {
        let hidden = shared
            .hidden_capabilities
            .lock()
            .expect("capability list")
            .clone();
        if !hidden.is_empty() {
            response_body = hide_capabilities(response_body, &hidden);
        }
    }
    writer.join().ok();
    let stderr = stderr_reader.join().unwrap_or_default();
    child.wait().ok();
    if !stderr.is_empty() {
        eprintln!("git http-backend: {stderr}");
    }
    Response {
        status,
        headers,
        body: response_body,
    }
}

fn error_response(message: &str) -> Response {
    eprintln!("test server: {message}");
    Response {
        status: 500,
        headers: Vec::new(),
        body: message.as_bytes().to_vec(),
    }
}

/// Standard base64 with padding, for comparing Basic credentials.
pub(crate) fn base64(input: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.as_bytes().chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_known_values() {
        assert_eq!(super::base64("tok:"), "dG9rOg==");
        assert_eq!(super::base64("alice:secret"), "YWxpY2U6c2VjcmV0");
        assert_eq!(super::base64("ab"), "YWI=");
    }
}
