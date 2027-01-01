//! Which proxy a connection goes through: `remote.<name>.proxy`, `http.proxy` and the variables
//! that curl has for it.

use std::ffi::OsString;
use std::net::{IpAddr, Ipv6Addr};

use gix::bstr::{BStr, BString, ByteSlice};

use super::{Failure, Given, given};
use crate::remote_config::{self, Remote};
use crate::url_match;

/// The values of `http.*` about proxies that apply to a URL.
#[derive(Default)]
pub(crate) struct Collected {
    proxy: Option<BString>,
    auth_method: Option<BString>,
    /// A setting of TLS for proxies.
    tls: Option<&'static str>,
}

impl Collected {
    /// Take the value of `http.<key>`, after the values on which git fails as it reads them were
    /// refused.
    pub(crate) fn set(&mut self, key: &str, value: Option<&BStr>) {
        match key {
            "proxy" => self.proxy = value.map(ToOwned::to_owned),
            "proxyauthmethod" => self.auth_method = value.map(ToOwned::to_owned),
            // A key without a certificate is not used.
            "proxysslcert" => self.tls = Some("http.proxySSLCert"),
            "proxysslcainfo" => self.tls = Some("http.proxySSLCAInfo"),
            _ => {}
        }
    }

    /// Choose the proxy for a connection to `url` as git does (`get_curl_handle`), and for where
    /// it is redirected to as curl does.
    ///
    /// This is also why no redirect may be followed, if there is a reason.
    pub(crate) fn choose(
        self,
        config: &gix::config::File,
        url: &gix::Url,
        remote: Option<&Remote>,
        var: &dyn Fn(&str) -> Option<OsString>,
    ) -> Result<(Settings, Option<String>), Failure> {
        let variable = |subsection, key| given(config, subsection, key, var);
        let text = |given: Given, name: &str| match given {
            Given::Caller(None) => Err(Failure::Configure(format!("{name} without a value"))),
            Given::Caller(value) => Ok(value),
            Given::Variables(mut values) => Ok(values.pop().flatten()),
        };
        let first = |subsection, key, name: &str| {
            text(variable(subsection, key).map_err(Failure::Configure)?, name)
        };
        let secure = url.scheme == gix::url::Scheme::Https;

        let named = |remote: &Remote, key: &str| {
            format!(
                "remote.{}.{key}",
                remote_config::shown(remote.name.as_bstr())
            )
        };
        let mut found = None;
        if let Some(remote) = remote
            && let Some(proxy) = &remote.proxy
        {
            found = Some((named(remote, "proxy"), proxy.0.clone()));
        } else if let Some(proxy) = self.proxy {
            found = Some(("http.proxy".to_owned(), proxy));
        } else {
            let (subsection, name) = match secure {
                true => ("https", "https_proxy"),
                false => ("http", "http_proxy"),
            };
            for (subsection, key, name) in [
                (subsection, "proxy", name),
                ("http", "allproxy", "all_proxy"),
            ] {
                if let Some(proxy) = first(subsection, key, name)? {
                    found = Some((format!("the variable {name}"), proxy));
                    break;
                }
            }
        }

        let method = match first("http", "proxyauthmethod", "gitoxide.http.proxyAuthMethod")? {
            Some(method) => Some(("GIT_HTTP_PROXY_AUTHMETHOD".to_owned(), method)),
            None => remote
                .and_then(|remote| {
                    let method = remote.proxy_auth_method.clone()?;
                    Some((named(remote, "proxyAuthMethod"), method))
                })
                .or_else(|| Some(("http.proxyAuthMethod".to_owned(), self.auth_method?))),
        };
        let only_basic = matches!(&method, Some((_, method)) if method == "basic");
        let server = |name: &str, value: &BStr| -> Result<Server, Failure> {
            let server = Server::parse(name, value)?;
            if let Some((setting, method)) = &method
                && matches!(method.as_bytes(), b"digest" | b"negotiate" | b"ntlm")
                && server.login.is_some()
                && !server.is_socks()
            {
                return Err(Failure::Unsupported(format!(
                    "{setting}={method} with a user name for the proxy, to which the HTTP client \
                     can only send it with the method basic"
                )));
            }
            Ok(server)
        };

        let mut not_followed = None;
        let (way, no_proxy) = match found {
            // An empty value is for no proxy, also none of a variable.
            Some((_, proxy)) if proxy.is_empty() => (Way::Direct, None),
            Some((name, proxy)) => {
                let server = server(&name, proxy.as_bstr())?;
                let no_proxy = first("http", "noproxy", "gitoxide.http.noProxy")?;
                (Way::Proxy(server), no_proxy)
            }
            None if secure => (Way::Direct, None),
            // git leaves the proxy to curl then, which looks at the variables again for the URL it
            // is redirected to, and takes an empty one for none.
            None => {
                let set = |subsection, key, name: &str| {
                    Ok(
                        match variable(subsection, key).map_err(Failure::Configure)? {
                            Given::Variables(values) => values
                                .into_iter()
                                .flatten()
                                .rfind(|value| !value.is_empty()),
                            given => text(given, name)?.filter(|value| !value.is_empty()),
                        },
                    )
                };
                let name = "https_proxy";
                let way = match set("https", "proxy", name)? {
                    None => Way::Direct,
                    Some(proxy) => match server("the variable https_proxy", proxy.as_bstr()) {
                        // curl would send an empty password.
                        Ok(server) if server.needs_password() => {
                            not_followed =
                                Some(format!("a user name without a password in {name}"));
                            Way::Direct
                        }
                        Ok(server) => Way::Redirected(server),
                        Err(failure) => {
                            not_followed = Some(failure.message().to_owned());
                            Way::Direct
                        }
                    },
                };
                (way, set("http", "noproxy", "gitoxide.http.noProxy")?)
            }
        };
        let settings = Settings {
            way,
            no_proxy: NoProxy(no_proxy.unwrap_or_default()),
            only_basic,
        };

        let tls = self.tls.or_else(|| {
            [
                ("GIT_PROXY_SSL_CERT", "http.proxySSLCert"),
                ("GIT_PROXY_SSL_CAINFO", "http.proxySSLCAInfo"),
            ]
            .into_iter()
            .find(|(name, _)| var(name).is_some())
            .map(|(_, setting)| setting)
        });
        if let Some(setting) = tls {
            let reason =
                format!("{setting}, as the HTTP client has no settings of TLS for a proxy alone");
            match settings.over_tls(url) {
                Some(Use::Remote) => return Err(Failure::Unsupported(reason)),
                Some(Use::Redirects) => {
                    not_followed.get_or_insert(reason);
                }
                None => {}
            }
        }
        Ok((settings, not_followed))
    }
}

/// The proxy of a connection.
///
/// This does not have the types of the HTTP client, except in [`Settings::apply()`]. There is no
/// `Debug`, as it has a password.
pub(crate) struct Settings {
    way: Way,
    no_proxy: NoProxy,
    /// Whether the settings say that the login is for the method basic.
    only_basic: bool,
}

enum Way {
    /// Without a proxy, whatever the variables say.
    Direct,
    /// Also to where a redirect leads.
    Proxy(Server),
    /// Only to where a redirect leads, if that is https.
    Redirected(Server),
}

/// What a proxy may be used for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Use {
    Remote,
    /// Only for where a redirect may lead.
    Redirects,
}

impl Settings {
    /// What a proxy to which the connection is over TLS is used for, if `url` is that of the
    /// remote.
    pub(crate) fn over_tls(&self, url: &gix::Url) -> Option<Use> {
        // The client normalizes the host, such as `127.1`, before it chooses the way.
        let is_direct = || {
            reqwest::Url::parse(&url.to_bstring().to_str_lossy())
                .is_ok_and(|url| self.no_proxy.has(&url))
        };
        match &self.way {
            Way::Proxy(server) | Way::Redirected(server) if server.scheme != "https" => None,
            Way::Proxy(_) if !is_direct() => Some(Use::Remote),
            Way::Proxy(_) | Way::Redirected(_) => Some(Use::Redirects),
            Way::Direct => None,
        }
    }

    /// Whether a connection may go through a proxy.
    pub(crate) fn has_proxy(&self) -> bool {
        !matches!(self.way, Way::Direct)
    }

    /// Whether a refusal by the proxy says that the login is wrong, as it may otherwise want
    /// another method, which git would use.
    pub(crate) fn only_basic(&self) -> bool {
        self.only_basic
    }

    /// The proxy if it has a user name without a password, for which git asks before it connects,
    /// also if the proxy is not used for the remote.
    pub(crate) fn without_password(&mut self) -> Option<&mut Server> {
        match &mut self.way {
            Way::Proxy(server) if server.needs_password() => Some(server),
            _ => None,
        }
    }

    /// Have the client use this proxy and no other, neither of the environment nor of the system.
    pub(crate) fn apply(
        &self,
        builder: reqwest::blocking::ClientBuilder,
    ) -> reqwest::blocking::ClientBuilder {
        let builder = builder.no_proxy();
        let (server, only_https) = match &self.way {
            Way::Direct => return builder,
            Way::Proxy(server) => (server, false),
            Way::Redirected(server) => (server, true),
        };
        let proxy = server.url();
        let no_proxy = self.no_proxy.clone();
        builder.proxy(reqwest::Proxy::custom(move |to| {
            let direct = (only_https && to.scheme() != "https") || no_proxy.has(to);
            (!direct).then(|| proxy.clone())
        }))
    }
}

/// A proxy.
///
/// There is no `Debug`, as it has a password.
pub(crate) struct Server {
    /// As the HTTP client knows it.
    scheme: &'static str,
    /// As it is written, which helpers are given.
    protocol: String,
    /// With the port if one is written, as helpers are given it.
    host: String,
    /// The host and the port.
    address: String,
    login: Option<Login>,
}

struct Login {
    user: String,
    password: Option<String>,
}

impl Server {
    /// Read `value` of `setting` as git and curl read it.
    ///
    /// The client connects without a proxy, and without an error, if it cannot read the URL of a
    /// proxy. So everything is checked here, and [`Server::url()`] is made of the parts.
    ///
    /// Errors do not show the value, which may have a password.
    fn parse(setting: &str, value: &BStr) -> Result<Server, Failure> {
        let invalid = |what: &str| Failure::Configure(format!("{setting} {what}"));
        let unsupported = |what: &str| Failure::Unsupported(format!("{setting} {what}"));
        let url = match value.contains_str("://") {
            true => value.to_owned(),
            false => [b"http://", value.as_bytes()].concat().into(),
        };
        let fields =
            url_match::partial_credential(url.as_bstr()).ok_or_else(|| invalid("has a newline"))?;
        let protocol = fields.protocol.unwrap_or_default().to_string();
        let scheme = match protocol.as_str() {
            "http" => "http",
            "https" => "https",
            "socks" | "socks4" => "socks4",
            "socks4a" => "socks4a",
            "socks5" => "socks5",
            "socks5h" => "socks5h",
            _ => return Err(invalid("has a scheme that is not one of a proxy")),
        };
        let socks = scheme.starts_with("socks");
        if fields.path.is_some() {
            return Err(match socks {
                true => unsupported("has a path, which names a Unix socket"),
                false => invalid("has a path"),
            });
        }
        let host = fields.host.ok_or_else(|| invalid("has no host"))?;
        if !host.is_ascii() {
            return Err(unsupported("has a host that is not ASCII"));
        }
        let host = host.to_string();
        let (name, port) = match host.rfind(':') {
            Some(colon) if !host[colon..].contains(']') => (&host[..colon], &host[colon + 1..]),
            _ => (host.as_str(), ""),
        };
        let is_name = |name: &str| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte))
        };
        let is_ipv6 = |name: &str| {
            name.strip_prefix('[')
                .and_then(|name| name.strip_suffix(']'))
                .is_some_and(|name| name.parse::<Ipv6Addr>().is_ok())
        };
        if !is_name(name) && !is_ipv6(name) {
            return Err(invalid("has an invalid host"));
        }
        let port = match port {
            // The defaults of curl.
            "" if scheme == "https" => 443,
            "" => 1080,
            port => port
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| port.parse::<u16>().ok())
                .flatten()
                .filter(|port| *port != 0)
                .ok_or_else(|| invalid("has an invalid port"))?,
        };
        let text = |value: BString| {
            String::from_utf8(value.into())
                .map_err(|_| unsupported("has a user name or password that is not UTF-8"))
        };
        let login = match fields.username {
            None => None,
            Some(_) if scheme.starts_with("socks4") => {
                return Err(unsupported(
                    "has a user name for SOCKS 4, which the HTTP client does not send",
                ));
            }
            Some(user) => Some(Login {
                user: text(user)?,
                password: fields.password.map(text).transpose()?,
            }),
        };
        let server = Server {
            scheme,
            protocol,
            address: format!("{name}:{port}"),
            host,
            login,
        };
        // A name made of numbers that is no address, for example.
        if reqwest::Url::parse(&server.url()).is_err() {
            return Err(invalid("has an invalid host"));
        }
        match server.is_too_long() {
            true => Err(invalid(TOO_LONG)),
            false => Ok(server),
        }
    }

    /// Whether the client may not read the URL, which it does as `http::Uri`, with a limit of
    /// 65534 bytes.
    fn is_too_long(&self) -> bool {
        self.url().len() > 60_000
    }

    fn is_socks(&self) -> bool {
        self.scheme.starts_with("socks")
    }

    fn needs_password(&self) -> bool {
        (self.login.as_ref()).is_some_and(|login| login.password.is_none())
    }

    /// The URL that git asks helpers about, without a password.
    pub(crate) fn credential_url(&self) -> BString {
        let user = self.login.as_ref().map_or("", |login| &login.user);
        format!("{}://{}@{}", self.protocol, encoded(user), self.host).into()
    }

    /// Use the login that a helper gave.
    pub(crate) fn set_login(&mut self, user: String, password: String) -> Result<(), Failure> {
        self.login = Some(Login {
            user,
            password: Some(password),
        });
        match self.is_too_long() {
            true => Err(Failure::Configure(format!("the proxy {TOO_LONG}"))),
            false => Ok(()),
        }
    }

    /// The URL for the client. The login is in it, as that of SOCKS is taken from there only.
    fn url(&self) -> String {
        let login = match &self.login {
            Some(Login { user, password }) => {
                let password = password.as_deref().unwrap_or_default();
                format!("{}:{}@", encoded(user), encoded(password))
            }
            None => String::new(),
        };
        format!("{}://{login}{}", self.scheme, self.address)
    }
}

const TOO_LONG: &str = "has a user name and password that are too long";

fn encoded(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// The value of `no_proxy`: the hosts to connect to without a proxy.
#[derive(Debug, Clone, Default)]
struct NoProxy(BString);

impl NoProxy {
    /// Whether the host of `url`, as the client reads it, is among them.
    fn has(&self, url: &reqwest::Url) -> bool {
        url.host_str().is_some_and(|host| self.matches(host))
    }

    /// Whether `host` is among them, as curl 8.14 finds it (`Curl_check_noproxy`).
    ///
    /// Unlike with curl, an IPv6 address may also be in brackets, in any of its forms, or a
    /// network.
    fn matches(&self, host: &str) -> bool {
        let list = self.0.as_bytes();
        if list == b"*" {
            return true;
        }
        let bare = host.trim_start_matches('[').trim_end_matches(']');
        let address = bare.parse::<IpAddr>().ok();
        let name = host.strip_suffix('.').unwrap_or(host);
        let is_blank = |byte: &u8| matches!(byte, b' ' | b'\t');
        let mut rest = list;
        loop {
            rest = &rest[rest.iter().take_while(|byte| is_blank(byte)).count()..];
            let end = rest
                .iter()
                .position(|byte| is_blank(byte) || *byte == b',')
                .unwrap_or(rest.len());
            let (item, after) = rest.split_at(end);
            let matched = match address {
                Some(address) => matches_address(address, item),
                None => matches_name(name.as_bytes(), item),
            };
            if matched {
                return true;
            }
            // What follows a blank is another item only after a comma.
            rest = &after[after.iter().take_while(|byte| is_blank(byte)).count()..];
            if rest.first() != Some(&b',') {
                return false;
            }
            rest = &rest[rest.iter().take_while(|byte| **byte == b',').count()..];
        }
    }
}

/// Whether `name` is `item` or below it.
fn matches_name(name: &[u8], item: &[u8]) -> bool {
    let item = item.strip_suffix(b".").unwrap_or(item);
    let item = item.strip_prefix(b".").unwrap_or(item);
    let Some(start) = name.len().checked_sub(item.len()) else {
        return false;
    };
    !item.is_empty()
        && name[start..].eq_ignore_ascii_case(item)
        && (start == 0 || name[start - 1] == b'.')
}

/// Whether `address` is `item` or in the network that it names.
fn matches_address(address: IpAddr, item: &[u8]) -> bool {
    let Ok(item) = std::str::from_utf8(item) else {
        return false;
    };
    let (network, bits) = match item.split_once('/') {
        // curl reads the number with `atoi`.
        Some((network, bits)) => {
            let bits = bits.strip_prefix('+').unwrap_or(bits);
            let end = bits.bytes().take_while(u8::is_ascii_digit).count();
            match (bits.starts_with('-'), bits[..end].parse::<u32>()) {
                (false, Ok(bits)) => (network, Some(bits)),
                (false, Err(_)) if end == 0 => (network, None),
                _ => return false,
            }
        }
        None => (item, None),
    };
    let network = network
        .strip_prefix('[')
        .and_then(|network| network.strip_suffix(']'))
        .unwrap_or(network);
    let (address, network, width) = match (address, network.parse()) {
        (IpAddr::V4(a), Ok(IpAddr::V4(b))) => (u32::from(a).into(), u32::from(b).into(), 32),
        (IpAddr::V6(a), Ok(IpAddr::V6(b))) => (u128::from(a), u128::from(b), 128),
        _ => return false,
    };
    match bits {
        // curl takes no bits for all of them.
        None | Some(0) => address == network,
        Some(bits) if bits <= width => address >> (width - bits) == network >> (width - bits),
        Some(_) => false,
    }
}

#[cfg(test)]
mod tests;
