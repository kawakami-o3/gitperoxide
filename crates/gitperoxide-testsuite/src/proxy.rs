//! An HTTP and SOCKS proxy that records what it is asked for.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::server::base64;
use crate::tls::{ServerOptions, TestCa};

/// How long a connection stays open without data.
const IDLE: Duration = Duration::from_secs(60);

/// What a proxy was asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    /// The kind of request and the host with its port, like `CONNECT h:443`, `GET h:80`,
    /// `SOCKS4 127.0.0.1:80`, `SOCKS4a h:80` or `SOCKS5 h:80`.
    pub what: String,
    /// The user name and password, as `<user>:<password>`.
    pub login: Option<String>,
}

/// A running proxy. It stops accepting connections when dropped.
///
/// Whatever host it is asked for, it connects to `127.0.0.1`, so that a request for a host that
/// does not exist succeeds only through it.
pub struct Proxy {
    port: u16,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    asked: Mutex<Vec<Asked>>,
    /// The user name and password it asks for, as `<user>:<password>`.
    login: Option<String>,
    stop: AtomicBool,
}

impl Proxy {
    /// A proxy on a free port of `127.0.0.1`.
    pub fn start() -> Proxy {
        Proxy::spawn(None, None)
    }

    /// Like [`Proxy::start()`], which asks for `login`, `<user>:<password>`.
    pub fn start_with_login(login: &str) -> Proxy {
        Proxy::spawn(Some(login.to_owned()), None)
    }

    /// Like [`Proxy::start()`], over TLS with a certificate of `ca`.
    pub fn start_tls(ca: &TestCa) -> Proxy {
        Proxy::spawn(None, Some(ca.server_config(&ServerOptions::default())))
    }

    fn spawn(login: Option<String>, tls: Option<Arc<rustls::ServerConfig>>) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test proxy");
        let port = listener.local_addr().expect("local address").port();
        let shared = Arc::new(Shared {
            login,
            ..Default::default()
        });
        let thread = std::thread::spawn({
            let shared = Arc::clone(&shared);
            move || {
                for stream in listener.incoming() {
                    if shared.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let shared = Arc::clone(&shared);
                    let tls = tls.clone();
                    std::thread::spawn(move || {
                        stream.set_read_timeout(Some(IDLE)).ok();
                        let stream = match tls {
                            Some(tls) => without_tls(tls, stream).ok(),
                            None => Some(stream),
                        };
                        stream.and_then(|stream| serve(&shared, stream));
                    });
                }
            }
        });
        Proxy {
            port,
            shared,
            thread: Some(thread),
        }
    }

    /// `127.0.0.1:<port>`.
    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// What it was asked for since the last call, in order.
    pub fn take(&self) -> Vec<Asked> {
        std::mem::take(&mut self.shared.asked.lock().expect("proxy log"))
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        // Wake the accepting thread up.
        TcpStream::connect(("127.0.0.1", self.port)).ok();
        if let Some(thread) = self.thread.take() {
            thread.join().ok();
        }
    }
}

fn byte(stream: &mut impl Read) -> Option<u8> {
    let mut byte = [0];
    stream.read_exact(&mut byte).ok()?;
    Some(byte[0])
}

fn until(stream: &mut impl Read, end: &[u8]) -> Option<Vec<u8>> {
    let mut read = Vec::new();
    while !read.ends_with(end) {
        read.push(byte(stream)?);
    }
    read.truncate(read.len() - end.len());
    Some(read)
}

fn exactly(stream: &mut impl Read, count: u8) -> Option<Vec<u8>> {
    (0..count).map(|_| byte(stream)).collect()
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A connection with what comes over TLS through `client`, and to which to write what goes there.
///
/// Each direction has a thread that waits for data, without a time after which it looks at the
/// other one: on Windows, a socket may not wait as briefly as it is told.
fn without_tls(
    config: Arc<rustls::ServerConfig>,
    mut client: TcpStream,
) -> std::io::Result<TcpStream> {
    let tls = rustls::ServerConnection::new(config).map_err(std::io::Error::other)?;
    let tls = Arc::new(Mutex::new(tls));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let plain = TcpStream::connect(listener.local_addr()?)?;
    plain.set_read_timeout(Some(IDLE))?;
    let (mut inner, _) = listener.accept()?;
    inner.set_read_timeout(Some(IDLE))?;

    let (mut from, mut to) = (inner.try_clone()?, client.try_clone()?);
    std::thread::spawn({
        let tls = Arc::clone(&tls);
        move || -> std::io::Result<()> {
            let mut buffer = [0; 16 * 1024];
            loop {
                let count = from.read(&mut buffer).unwrap_or(0);
                let mut tls = tls.lock().expect("TLS connection");
                tls.writer().write_all(&buffer[..count])?;
                if count == 0 {
                    tls.send_close_notify();
                }
                while tls.wants_write() {
                    tls.write_tls(&mut to)?;
                }
                if count == 0 {
                    return to.shutdown(Shutdown::Write);
                }
            }
        }
    });
    std::thread::spawn(move || {
        let mut buffer = [0; 16 * 1024];
        let mut pass_on = || -> std::io::Result<bool> {
            let count = client.read(&mut buffer)?;
            let mut read = &buffer[..count];
            let mut data = Vec::new();
            let mut tls = tls.lock().expect("TLS connection");
            while !read.is_empty() {
                tls.read_tls(&mut read)?;
                let state = tls.process_new_packets().map_err(std::io::Error::other)?;
                let start = data.len();
                data.resize(start + state.plaintext_bytes_to_read(), 0);
                tls.reader().read_exact(&mut data[start..])?;
            }
            while tls.wants_write() {
                tls.write_tls(&mut client)?;
            }
            drop(tls);
            inner.write_all(&data)?;
            Ok(count != 0)
        };
        while pass_on().unwrap_or(false) {}
        inner.shutdown(Shutdown::Write).ok();
    });
    Ok(plain)
}

/// Serve one connection.
fn serve(shared: &Shared, mut client: TcpStream) -> Option<()> {
    let log = |what: String, login: Option<String>| {
        let mut asked = shared.asked.lock().expect("proxy log");
        asked.push(Asked { what, login });
    };
    let connect = |port: u16| TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok();
    let (server, answer, first) = match byte(&mut client)? {
        4 => {
            byte(&mut client)?;
            let port = exactly(&mut client, 2)?;
            let port = u16::from_be_bytes([port[0], port[1]]);
            let ip = exactly(&mut client, 4)?;
            until(&mut client, &[0])?;
            let what = if ip[..3] == [0, 0, 0] {
                format!("SOCKS4a {}:{port}", text(until(&mut client, &[0])?))
            } else {
                format!("SOCKS4 {}.{}.{}.{}:{port}", ip[0], ip[1], ip[2], ip[3])
            };
            log(what, None);
            (connect(port)?, vec![0, 90, 0, 0, 0, 0, 0, 0], Vec::new())
        }
        5 => {
            let count = byte(&mut client)?;
            let methods = exactly(&mut client, count)?;
            let mut login = None;
            if shared.login.is_some() {
                if !methods.contains(&2) {
                    client.write_all(&[5, 255]).ok()?;
                    return None;
                }
                client
                    .write_all(&[5, 2])
                    .and_then(|()| client.flush())
                    .ok()?;
                byte(&mut client)?;
                let count = byte(&mut client)?;
                let user = text(exactly(&mut client, count)?);
                let count = byte(&mut client)?;
                let password = text(exactly(&mut client, count)?);
                login = Some(format!("{user}:{password}"));
                let refused = u8::from(login != shared.login);
                client.write_all(&[1, refused]).ok()?;
            } else {
                client.write_all(&[5, 0]).ok()?;
            }
            client.flush().ok()?;
            let head = exactly(&mut client, 4)?;
            let host = match head[3] {
                1 => {
                    let ip = exactly(&mut client, 4)?;
                    format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3])
                }
                3 => {
                    let count = byte(&mut client)?;
                    text(exactly(&mut client, count)?)
                }
                _ => return None,
            };
            let port = exactly(&mut client, 2)?;
            let port = u16::from_be_bytes([port[0], port[1]]);
            log(format!("SOCKS5 {host}:{port}"), login);
            let answer = vec![5, 0, 0, 1, 0, 0, 0, 0, 0, 0];
            (connect(port)?, answer, Vec::new())
        }
        first => {
            let mut head = vec![first];
            head.extend(until(&mut client, b"\r\n\r\n")?);
            let head = text(head);
            let (line, headers) = head.split_once("\r\n")?;
            let mut words = line.split(' ');
            let (method, url) = (words.next()?, words.next()?);
            let header = |line: &&str| {
                let name = line.split(':').next().unwrap_or_default();
                name.eq_ignore_ascii_case("Proxy-Authorization")
            };
            let sent = headers.lines().find(header).map(|line| {
                let (_, value) = line.split_once(':').unwrap_or_default();
                value.trim().to_owned()
            });
            // Only the one it asks for is made readable.
            let wanted = shared.login.as_ref();
            let wanted = wanted.map(|login| (format!("Basic {}", base64(login)), login));
            let accepted = wanted
                .as_ref()
                .is_none_or(|(value, _)| sent.as_ref() == Some(value));
            let login = match &wanted {
                Some((_, login)) if accepted => Some((*login).clone()),
                _ => sent,
            };
            let (host, path) = match method {
                "CONNECT" => (url, ""),
                _ => {
                    let rest = url.strip_prefix("http://")?;
                    rest.split_at(rest.find('/')?)
                }
            };
            log(format!("{method} {host}"), login);
            if !accepted {
                let answer = "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: \
                              Basic realm=\"test\"\r\nContent-Length: 0\r\nConnection: \
                              close\r\n\r\n";
                client.write_all(answer.as_bytes()).ok()?;
                return client.flush().ok();
            }
            let port = host.rsplit_once(':').map_or("80", |(_, port)| port);
            let server = connect(port.parse().ok()?)?;
            match method {
                "CONNECT" => (server, b"HTTP/1.1 200 OK\r\n\r\n".to_vec(), Vec::new()),
                _ => {
                    // One request for each connection, as another may be for another host.
                    let keep = |line: &&str| {
                        let name = line.split(':').next().unwrap_or_default();
                        let name = name.to_ascii_lowercase();
                        !name.starts_with("proxy-") && name != "connection"
                    };
                    let mut request = format!("{method} {path} HTTP/1.1\r\n");
                    for line in headers.lines().filter(keep) {
                        request.push_str(line);
                        request.push_str("\r\n");
                    }
                    request.push_str("Connection: close\r\n\r\n");
                    (server, Vec::new(), request.into_bytes())
                }
            }
        }
    };
    client
        .write_all(&answer)
        .and_then(|()| client.flush())
        .ok()?;
    let mut server = server;
    server.write_all(&first).ok()?;
    server.set_read_timeout(Some(IDLE)).ok()?;
    let (mut from, mut to) = (client.try_clone().ok()?, server.try_clone().ok()?);
    std::thread::spawn(move || {
        std::io::copy(&mut from, &mut to).ok();
        to.shutdown(Shutdown::Write).ok();
    });
    std::io::copy(&mut server, &mut client).ok();
    client.shutdown(Shutdown::Write).ok()
}
