//! A plain-HTTP server that runs `git http-backend` as a CGI program.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::git;

/// The user name passed to `git http-backend` as `REMOTE_USER`.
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
}

/// A running server. It stops when dropped.
pub struct Server {
    http: Arc<tiny_http::Server>,
    requests: Arc<Mutex<Vec<Request>>>,
    port: u16,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Serve the repositories below `root` on a free port of `127.0.0.1`.
    pub fn start(root: &Path) -> Server {
        let http = Arc::new(tiny_http::Server::http("127.0.0.1:0").expect("bind test server"));
        let port = http
            .server_addr()
            .to_ip()
            .expect("test server listens on an IP address")
            .port();
        let root = root.to_owned();
        let requests: Arc<Mutex<Vec<Request>>> = Arc::default();
        let thread = std::thread::spawn({
            let http = Arc::clone(&http);
            let requests = Arc::clone(&requests);
            move || {
                for request in http.incoming_requests() {
                    let url = request.url();
                    requests.lock().expect("request log").push(Request {
                        method: request.method().as_str().to_owned(),
                        path: url.split_once('?').map_or(url, |(path, _)| path).to_owned(),
                    });
                    let root = root.clone();
                    std::thread::spawn(move || handle(&root, request));
                }
            }
        });
        Server {
            http,
            requests,
            port,
            thread: Some(thread),
        }
    }

    /// The requests received so far, in order.
    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().expect("request log").clone()
    }

    /// The number of receive-pack POST requests received so far, which carry pushed updates.
    pub fn receive_pack_posts(&self) -> usize {
        self.requests()
            .iter()
            .filter(|r| r.method == "POST" && r.path.ends_with("/git-receive-pack"))
            .count()
    }

    /// The URL of the repository at `path` below the root.
    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}/{}", self.port, path)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.http.unblock();
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}

fn handle(root: &PathBuf, mut request: tiny_http::Request) {
    let mut body = Vec::new();
    if let Err(err) = request.as_reader().read_to_end(&mut body) {
        respond_error(request, &format!("reading request body: {err}"));
        return;
    }
    let url = request.url().to_owned();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));

    let mut cmd = Command::new("git");
    git::isolate(&mut cmd);
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("REQUEST_METHOD", request.method().as_str())
        .env("REMOTE_USER", REMOTE_USER)
        .env("REMOTE_ADDR", "127.0.0.1")
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("SERVER_PROTOCOL", "HTTP/1.1")
        .env("GATEWAY_INTERFACE", "CGI/1.1");
    for header in request.headers() {
        let name = header
            .field
            .as_str()
            .as_str()
            .to_ascii_uppercase()
            .replace('-', "_");
        let value = header.value.as_str();
        match name.as_str() {
            "CONTENT_TYPE" => {
                cmd.env("CONTENT_TYPE", value);
            }
            "CONTENT_LENGTH" => {}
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
        Err(err) => {
            respond_error(request, &format!("starting git http-backend: {err}"));
            return;
        }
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
            Err(err) => {
                respond_error(request, &format!("reading CGI headers: {err}"));
                return;
            }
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
        } else if let Ok(header) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes())
        {
            headers.push(header);
        }
    }
    let mut response_body = Vec::new();
    stdout.read_to_end(&mut response_body).ok();
    writer.join().ok();
    let stderr = stderr_reader.join().unwrap_or_default();
    child.wait().ok();
    if !stderr.is_empty() {
        eprintln!("git http-backend: {stderr}");
    }

    let mut response = tiny_http::Response::from_data(response_body).with_status_code(status);
    for header in headers {
        response.add_header(header);
    }
    request.respond(response).ok();
}

fn respond_error(request: tiny_http::Request, message: &str) {
    eprintln!("test server: {message}");
    request
        .respond(tiny_http::Response::from_string(message).with_status_code(500))
        .ok();
}
