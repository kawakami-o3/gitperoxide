//! Connecting to a remote over HTTP(S), for pushes and fetches.
//!
//! The rules for credentials and redirects are the same for both: credentials are only sent over
//! https, to the host and port of the URL the operation started with, and no helper or prompt is
//! run unless the caller asks for it.

use std::sync::{Arc, Mutex};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::protocol::transport::client::blocking_io::{Transport, http};
use gix::protocol::transport::{Protocol, Service};

use crate::http_settings::{self, Collected, Context, Failure, proxy, tls};
use crate::{git_config, redact, remote_config, url_match};

type BoxError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A function that adjusts the `reqwest` client before it is built, for example to add a root
/// certificate, set a proxy or a timeout.
pub type ConfigureClientFn = http::reqwest::ConfigureClientFn;

pub(crate) type SharedConfigureClientFn = Arc<Mutex<Box<ConfigureClientFn>>>;

/// Why a connection could not be planned or made. Each operation has a public error with these
/// variants.
#[derive(Debug)]
pub(crate) enum Error {
    Unsupported(String),
    Connect(BoxError),
    Configure(BoxError),
    Authentication(BoxError),
    Handshake(BoxError),
    Protocol(String),
    ObjectFormatMismatch {
        local: gix::hash::Kind,
        remote: gix::hash::Kind,
    },
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Unsupported(what) => Error::Unsupported(what),
            Failure::Configure(message) => Error::Configure(message.into()),
        }
    }
}

/// Convert an [`Error`] into the public error type `$to`, which has variants of the same names.
macro_rules! impl_from_connection_error {
    ($to:ty) => {
        impl From<crate::connection::Error> for $to {
            fn from(err: crate::connection::Error) -> Self {
                use crate::connection::Error;
                match err {
                    Error::Unsupported(what) => Self::Unsupported(what),
                    Error::Connect(err) => Self::Connect(err),
                    Error::Configure(err) => Self::Configure(err),
                    Error::Authentication(err) => Self::Authentication(err),
                    Error::Handshake(err) => Self::Handshake(err),
                    Error::Protocol(message) => Self::Protocol(message),
                    Error::ObjectFormatMismatch { local, remote } => {
                        Self::ObjectFormatMismatch { local, remote }
                    }
                }
            }
        }
    };
}
pub(crate) use impl_from_connection_error;

/// What a connection is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Fetch,
    Push,
}

impl Purpose {
    fn doing(self) -> &'static str {
        match self {
            Purpose::Fetch => "fetching",
            Purpose::Push => "pushing",
        }
    }

    fn noun(self) -> &'static str {
        match self {
            Purpose::Fetch => "fetch",
            Purpose::Push => "push",
        }
    }
}

/// A URL to connect to.
pub(crate) struct Target {
    /// The URL as rewritten, before gix normalizes it.
    pub(crate) written: BString,
    pub(crate) url: gix::Url,
    pub(crate) options: http::Options,
    /// `http.version=HTTP/1.1`.
    http1_only: bool,
    tls: Option<tls::Client>,
    /// `None` to leave proxies to the client.
    proxies: Option<proxy::Settings>,
    /// Why redirects are not followed, if it is for settings of TLS or proxies that can be
    /// followed for the URL, or do not apply to it, but not for where it may lead.
    not_followed: Option<String>,
}

/// Refuse repositories that neither a push nor a fetch supports.
pub(crate) fn check_repository(
    repo: &gix::Repository,
    config: &gix::config::File,
) -> Result<(), Error> {
    if repo.git_dir_trust() != gix::sec::Trust::Full {
        return Err(Error::Unsupported(
            "a repository that gix does not fully trust, such as one owned by another user that \
             safe.directory does not list, where git refuses to work"
                .into(),
        ));
    }
    crate::git_config::check_storage(config).map_err(Error::Unsupported)?;
    if config.string("extensions.compatObjectFormat").is_some() {
        return Err(Error::Unsupported(
            "repositories with extensions.compatObjectFormat".into(),
        ));
    }
    Ok(())
}

/// Read and check what connecting to `written` needs.
pub(crate) fn target(
    purpose: Purpose,
    config: &gix::config::File,
    written: BString,
    context: &Context<'_>,
) -> Result<Target, Error> {
    use gix::url::Scheme;

    // The error of gix has the whole URL in it, with any password.
    let url = gix::url::parse(written.as_bstr()).map_err(|_| {
        Error::Unsupported(format!("a {} URL that gix cannot read", purpose.noun()))
    })?;
    let reachable: &[&str] = match url.scheme {
        Scheme::Https => &["https"],
        // A redirect may lead from http to https, but not back.
        Scheme::Http => &["http", "https"],
        _ => {
            return Err(Error::Unsupported(format!(
                "{} over the {} protocol",
                purpose.doing(),
                url.scheme
            )));
        }
    };
    // reqwest would send a user name or password from the URL as Basic credentials by itself,
    // on some requests only and also over plain http.
    if url.user().is_some() || url.password().is_some() {
        return Err(Error::Unsupported("credentials in the URL".into()));
    }
    let is_allowed = |scheme: &str, redirected| {
        remote_config::is_protocol_allowed(config, scheme, redirected)
            .map_err(|err| Error::Configure(err.into()))
    };
    if !is_allowed(url.scheme.as_str(), false)? {
        return Err(Error::Unsupported(format!(
            "{} over {}, which the configuration or GIT_ALLOW_PROTOCOL forbids",
            purpose.doing(),
            url.scheme
        )));
    }
    // gix reads `http.*` from `[http]` alone, and fails on values git passes over. The settings
    // are read here, by URL, as git reads them: the two the reqwest backend applies, and the
    // values of the others that git fails on.
    let HttpOptions {
        mut options,
        http1_only,
        tls,
        proxies,
    } = http_options(config, written.as_bstr(), context)?;
    // gix 0.91 sends the `Authorization` header to wherever an earlier POST was redirected, also to
    // another host. A fetch sends several POSTs, so only its first request may be redirected.
    if purpose == Purpose::Fetch && options.follow_redirects == http::options::FollowRedirects::All
    {
        options.follow_redirects = http::options::FollowRedirects::Initial;
    }
    // Where a redirect leads cannot be checked as it is followed, so none is followed if one of
    // the protocols it may lead to is not allowed.
    for scheme in reachable {
        if !is_allowed(scheme, true)? {
            options.follow_redirects = http::options::FollowRedirects::None;
        }
    }
    let var = |name: &str| std::env::var_os(name);
    let (proxies, mut not_followed) = match context.skip_proxy {
        true => (None, None),
        false => {
            let (proxies, reason) = proxies
                .choose(config, &url, context.remote, &var)
                .map_err(Error::from)?;
            (Some(proxies), reason)
        }
    };
    let tls = match tls_client(config, tls, context, proxies.as_ref(), &url) {
        Ok((tls, reason)) => {
            not_followed = not_followed.or(reason);
            tls
        }
        // git reads the files once it uses TLS, which it does not here unless it is redirected.
        // Where a redirect leads would be verified in another way than the settings say, so none is
        // followed.
        Err(failure) if url.scheme == Scheme::Http => {
            not_followed.get_or_insert(failure.message().to_owned());
            None
        }
        Err(failure) => return Err(failure.into()),
    };
    if not_followed.is_some() {
        options.follow_redirects = http::options::FollowRedirects::None;
    }
    Ok(Target {
        written,
        url,
        options,
        http1_only,
        tls,
        proxies,
        not_followed,
    })
}

/// Read the settings of TLS and the files they name, and check that a client can be built with
/// them. This is also why redirects are not followed, if there is a reason.
fn tls_client(
    config: &gix::config::File,
    mut tls: Collected,
    context: &Context<'_>,
    proxies: Option<&proxy::Settings>,
    url: &gix::Url,
) -> Result<(Option<tls::Client>, Option<String>), Failure> {
    if context.skip_tls {
        return Ok((None, None));
    }
    let var = |name: &str| std::env::var_os(name);
    tls.overlay(config, &var).map_err(Failure::Configure)?;
    let material = tls.material(context.base, cfg!(windows))?;
    if material.is_empty() {
        return Ok((None, None));
    }
    let mut not_followed = None;
    match proxies {
        None => http_settings::check_proxies(&material, &var)?,
        // The client would use the settings for the proxy too, where git has others.
        Some(proxies) => {
            let reason = || {
                format!(
                    "{} with a proxy over https, as the HTTP client would use the settings for \
                     the proxy too",
                    material.settings.join(", ")
                )
            };
            match proxies.over_tls(url) {
                Some(proxy::Use::Remote) => return Err(Failure::Unsupported(reason())),
                Some(proxy::Use::Redirects) => not_followed = Some(reason()),
                None => {}
            }
        }
    }
    Ok((Some(tls::Client::new(material)?), not_followed))
}

/// What [`http_options()`] reads.
struct HttpOptions {
    options: http::Options,
    http1_only: bool,
    tls: Collected,
    proxies: proxy::Collected,
}

/// The settings `http.*` for the URL `written`, chosen among the `[http]` and `[http "<url>"]`
/// sections as git chooses them (`urlmatch_config_entry` in `http_init`): a value counts only if
/// its section matches the URL at least as closely as the one before it for the same key. Values
/// git passes over are not checked, as git does not read them.
fn http_options(
    config: &gix::config::File,
    written: &BStr,
    context: &Context<'_>,
) -> Result<HttpOptions, Error> {
    use http::options::FollowRedirects;

    // Like git (`end_url_with_slash`), match the URL with a slash at its end.
    let mut url = written.to_owned();
    if !url.ends_with(b"/") {
        url.push(b'/');
    }
    // Where it does not normalize, git reads `[http]` alone.
    let url = url_match::normalize(url.as_bstr(), false);
    let mut options = http::Options::default();
    let mut follow_redirects = FollowRedirects::Initial;
    let mut http1_only = false;
    let mut resolves = false;
    let mut tls = Collected::default();
    let mut proxies = proxy::Collected::default();
    url_match::scan(
        config,
        "http",
        url.as_ref(),
        url_match::Select::MostSpecific,
        None,
        &mut |key, value| {
            match (key, value) {
                ("extraheader", None) => {
                    return Err("http.extraHeader without a value, on which git fails".into());
                }
                ("extraheader", Some(value)) if value.is_empty() => options.extra_headers.clear(),
                ("extraheader", Some(value)) => options.extra_headers.push(
                    value
                        .to_str()
                        .map_err(|_| "an http.extraHeader that is not UTF-8".to_owned())?
                        .to_owned(),
                ),
                ("followredirects", Some(value)) if value == "initial" => {
                    follow_redirects = FollowRedirects::Initial;
                }
                ("followredirects", value) => {
                    follow_redirects = match git_config::git_bool(value) {
                        Some(true) => FollowRedirects::All,
                        Some(false) => FollowRedirects::None,
                        None => {
                            return Err(
                                "a value of http.followRedirects that git does not read".into()
                            );
                        }
                    };
                }
                (key, value) => {
                    check_http_value(key, value)?;
                    match key {
                        // git warns about a value it does not know, and goes on.
                        "version" => http1_only = value == Some("HTTP/1.1".into()),
                        // An empty value takes back those before it.
                        "curloptresolve" => resolves = value.is_some_and(|value| !value.is_empty()),
                        "cookiefile" => http_settings::check_path(key, value, context.base)?,
                        _ if key.starts_with("proxy") => proxies.set(key, value),
                        _ if !context.skip_tls => tls.set(key, value, context.base)?,
                        _ => {}
                    }
                }
            }
            Ok(())
        },
    )
    .map_err(|err| Error::Configure(err.into()))?;
    options.follow_redirects = follow_redirects;
    if resolves {
        // Passing over it would send the request, with any `http.extraHeader`, to another server.
        return Err(Error::Unsupported(
            "http.curloptResolve, which says where to connect to. An empty \
             http.<url>.curloptResolve for the URL takes it back"
                .into(),
        ));
    }
    if !context.skip_tls {
        tls.check_backend(cfg!(windows))
            .map_err(|err| Error::Configure(err.into()))?;
    }
    Ok(HttpOptions {
        options,
        http1_only,
        tls,
        proxies,
    })
}

/// Fail on a value of `http.<key>` on which git fails as it reads it
/// (`http_options` in git's http.c). Values git only warns about are not checked.
fn check_http_value(key: &str, value: Option<&BStr>) -> Result<(), String> {
    const INTS: &[&str] = &[
        "minsessions",
        "maxrequests",
        "lowspeedlimit",
        "lowspeedtime",
        "keepaliveidle",
        "keepaliveinterval",
        "keepalivecount",
        "retryafter",
        "maxretries",
        "maxretrytime",
    ];
    const BOOLEANS: &[&str] = &[
        "sslverify",
        "sslcertpasswordprotected",
        "ssltry",
        "schannelcheckrevoke",
        "schannelusesslcainfo",
        "noepsv",
        "proxysslcertpasswordprotected",
        "savecookies",
    ];
    // Read with `git_config_string` or `git_config_pathname`, or otherwise refused without a
    // value.
    const WITH_VALUE: &[&str] = &[
        "version",
        "sslcipherlist",
        "sslversion",
        "sslcert",
        "sslcerttype",
        "sslkey",
        "sslkeytype",
        "sslcapath",
        "sslcainfo",
        "proxy",
        "proxyauthmethod",
        "proxysslcert",
        "proxysslkey",
        "proxysslcainfo",
        "cookiefile",
        "useragent",
        "delegation",
        "pinnedpubkey",
        "curloptresolve",
        "proactiveauth",
        "retrystatuscodes",
    ];
    let fails = if INTS.contains(&key) {
        git_config::git_signed(value, i64::from(i32::MAX)).is_none()
    } else if key == "postbuffer" {
        // `ssize_t`, on the 64-bit targets this is built for.
        git_config::git_signed(value, i64::MAX).is_none()
    } else if BOOLEANS.contains(&key) || (key == "emptyauth" && value != Some("auto".into())) {
        git_config::git_bool(value).is_none()
    } else {
        WITH_VALUE.contains(&key) && value.is_none()
    };
    if fails {
        return Err(format!("a value of http.{key} on which git fails"));
    }
    Ok(())
}

/// A connection after the handshake.
pub(crate) struct Connection {
    pub(crate) transport: Box<dyn Transport + Send>,
    pub(crate) handshake: gix::protocol::Handshake,
}

/// Connect to `url` and receive the remote's refs.
///
/// Credentials come from `credentials`, for a request git would read the `credential.*` settings
/// of `repo` for: those settings are read then, as git reads them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn connect(
    purpose: Purpose,
    version: Protocol,
    Target {
        written,
        url,
        options,
        http1_only,
        tls,
        mut proxies,
        mut not_followed,
    }: Target,
    repo: &gix::Repository,
    credentials: &mut Credentials,
    configure_client: Option<SharedConfigureClientFn>,
    progress: &mut dyn gix::DynNestedProgress,
) -> Result<Connection, Error> {
    let url = &url;
    let snapshot = repo.config_snapshot();
    let config = snapshot.plumbing();
    let mut helpers: Option<gix::credentials::helper::Cascade> = None;
    let mut config_error: Option<String> = None;
    // git asks for the password of a proxy before it connects.
    let mut proxy_login = match proxies.as_mut().and_then(proxy::Settings::without_password) {
        Some(server) => Some(ProxyLogin::get(config, server, credentials)?),
        None => None,
    };
    let only_basic = (proxies.as_ref()).is_some_and(proxy::Settings::only_basic);
    let has_proxy = (proxies.as_ref()).is_some_and(proxy::Settings::has_proxy);
    let mut transport = gix::protocol::transport::client::blocking_io::connect::connect(
        url.clone(),
        gix::protocol::transport::client::blocking_io::connect::Options {
            version,
            ..Default::default()
        },
    )
    .map_err(|err| Error::Connect(redact::error(err)))?;
    let defaults = move |builder: reqwest::blocking::ClientBuilder| {
        let builder = match purpose {
            // Sending a pack may take arbitrarily long.
            Purpose::Push => builder.timeout(None),
            Purpose::Fetch => builder,
        };
        let builder = match http1_only {
            true => builder.http1_only(),
            false => builder,
        };
        let builder = match &tls {
            Some(tls) => tls.apply(builder),
            None => builder,
        };
        match &proxies {
            Some(proxies) => proxies.apply(builder),
            None => builder,
        }
    };
    configure_transport(&mut *transport, options, defaults, configure_client)?;

    let mut auth_failed = false;
    let mut redirected_userinfo = false;
    let mut handshake_progress = progress.add_child("handshake".into());
    let handshake = gix::protocol::handshake(
        &mut transport,
        match purpose {
            Purpose::Fetch => Service::UploadPack,
            Purpose::Push => Service::ReceivePack,
        },
        |action: gix::credentials::helper::Action| -> gix::Result<_> {
            use gix::credentials::helper::Action;
            match action {
                Action::Get(ref context) => match credentials_target(url, context) {
                    CredentialsTarget::Allowed => {
                        let request = match credential_request(config, written.as_bstr(), context) {
                            Ok(request) => request,
                            Err(message) => {
                                config_error = Some(message);
                                return Err(gix::error::message(
                                    "the credential settings cannot be read",
                                )
                                .validation_error());
                            }
                        };
                        credentials
                            .get(context, request, &mut helpers)
                            .inspect_err(|_| auth_failed = true)
                    }
                    CredentialsTarget::Userinfo => {
                        redirected_userinfo = true;
                        Err(gix::error::message(REDIRECT_USERINFO).validation_error())
                    }
                    CredentialsTarget::Refused(reason) => {
                        auth_failed = true;
                        Err(gix::error::unauthenticated(reason).unauthenticated_error())
                    }
                },
                // Like git, do not fail because storing or erasing credentials failed.
                Action::Store(_) | Action::Erase(_) => {
                    Ok(credentials.finish(action, &mut helpers).ok().flatten())
                }
            }
        },
        Vec::new(),
        &mut handshake_progress,
    )
    .map_err(|err| {
        if let Some(message) = config_error.take() {
            Error::Configure(message.into())
        } else if redirected_userinfo {
            Error::Unsupported(REDIRECT_USERINFO.into())
        } else if auth_failed || err.is_unauthenticated() {
            Error::Authentication(redact::error(err))
        } else if has_proxy && let Some(refusal) = refusal_by_proxy(&err) {
            // Keep the password otherwise, which may be right: the proxy may want another method,
            // or reqwest did not send it again after a redirect to another host over http.
            if only_basic
                && refusal == Refusal::Tunnel
                && let Some(login) = proxy_login.take()
            {
                login.erase();
            }
            Error::Authentication(Box::new(RefusedByProxy(redact::error(err))))
        } else {
            let err = redact::error(err);
            Error::Handshake(match not_followed.take() {
                Some(reason) => Box::new(NotFollowed {
                    reason,
                    source: err,
                }),
                None => err,
            })
        }
    })?;
    if let Some(login) = proxy_login {
        login.store();
    }
    // After a redirect, gix sends later requests to the new location. reqwest would turn a
    // user name or password in it into Basic credentials on the following POST.
    if gix::url::parse(transport.to_url().as_ref())
        .is_ok_and(|url| url.user().is_some() || url.password().is_some())
    {
        return Err(Error::Unsupported(REDIRECT_USERINFO.into()));
    }
    Ok(Connection {
        transport,
        handshake,
    })
}

/// A failure on a connection where no redirects are followed.
#[derive(Debug)]
struct NotFollowed {
    reason: String,
    source: BoxError,
}

impl std::fmt::Display for NotFollowed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "could not connect, where a redirect would not be followed because of {}",
            self.reason
        )
    }
}

impl std::error::Error for NotFollowed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

/// The user name and password of a proxy, which helpers gave.
struct ProxyLogin {
    helpers: gix::credentials::helper::Cascade,
    next: gix::credentials::helper::NextAction,
}

impl ProxyLogin {
    /// Ask the helpers for the password of `server`, and give it to `server`.
    ///
    /// The callback of the caller is not asked: one that does not look at the URL would give what
    /// is for the remote to the proxy.
    fn get(
        config: &gix::config::File,
        server: &mut proxy::Server,
        credentials: &Credentials,
    ) -> Result<ProxyLogin, Error> {
        const MISSING: &str = "the proxy is configured with a user name without a password";
        if !matches!(credentials, Credentials::Helpers) {
            return Err(Error::Authentication(
                format!("{MISSING}, for which only credential helpers are asked").into(),
            ));
        }
        let request = credential_request_for(config, server.credential_url().as_bstr())
            .map_err(|err| Error::Configure(err.into()))?;
        let context = gix::credentials::protocol::Context::default();
        let (mut helpers, context) = request
            .helpers(context)
            .map_err(|err| Error::Configure(redact::error(err)))?;
        let outcome = helpers
            .invoke(gix::credentials::helper::Action::Get(context), no_prompt())
            .map_err(|err| Error::Authentication(redact::error(err)))?;
        match outcome {
            Some(gix::credentials::protocol::Outcome {
                credentials:
                    gix::sec::identity::Credentials::UsernamePassword {
                        username, password, ..
                    },
                next,
            }) => {
                server.set_login(username, password).map_err(Error::from)?;
                Ok(ProxyLogin { helpers, next })
            }
            Some(_) => Err(Error::Authentication(
                "a credential helper gave the proxy something else than a password".into(),
            )),
            None => Err(Error::Authentication(
                format!("{MISSING}, and no credential helper gave one").into(),
            )),
        }
    }

    /// Like git, do not fail because storing or erasing failed.
    fn store(mut self) {
        self.helpers.invoke(self.next.store(), no_prompt()).ok();
    }

    fn erase(mut self) {
        self.helpers.invoke(self.next.erase(), no_prompt()).ok();
    }
}

/// How a proxy answered with 407.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// When asked for a tunnel, which reqwest says only in its message.
    Tunnel,
    /// When asked for a URL.
    Request,
}

fn refusal_by_proxy(err: &(dyn std::error::Error + 'static)) -> Option<Refusal> {
    std::iter::successors(Some(err), |err| err.source()).find_map(|err| {
        let message = err.to_string();
        if message.contains("proxy authorization required") {
            Some(Refusal::Tunnel)
        } else if message.contains("HTTP status 407") {
            Some(Refusal::Request)
        } else {
            None
        }
    })
}

#[derive(Debug)]
struct RefusedByProxy(BoxError);

impl std::fmt::Display for RefusedByProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "a proxy refused the user name and password, got none, or does not take them with the \
             method basic",
        )
    }
}

impl std::error::Error for RefusedByProxy {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// The object format of the remote's repository.
pub(crate) fn object_format(
    capabilities: &gix::protocol::transport::client::Capabilities,
) -> Result<gix::hash::Kind, Error> {
    Ok(
        match capabilities
            .capability("object-format")
            .and_then(|c| c.value().map(|v| v.to_owned()))
        {
            Some(value) => value
                .to_str()
                .ok()
                .and_then(|v| v.parse::<gix::hash::Kind>().ok())
                .ok_or_else(|| {
                    Error::Protocol(format!("unknown object format advertised: {value:?}"))
                })?,
            None => gix::hash::Kind::Sha1,
        },
    )
}

/// Fail unless the remote's repository uses the object format `local`.
pub(crate) fn check_object_format(
    local: gix::hash::Kind,
    capabilities: &gix::protocol::transport::client::Capabilities,
) -> Result<(), Error> {
    let remote = object_format(capabilities)?;
    if remote != local {
        return Err(Error::ObjectFormatMismatch { local, remote });
    }
    Ok(())
}

const REDIRECT_USERINFO: &str = "credentials in the URL a redirect led to";

/// Whether credentials may be requested for, and sent to, the URL of a `Get` action.
enum CredentialsTarget {
    Allowed,
    /// The URL carries a user name or password, which a redirect put there.
    Userinfo,
    Refused(&'static str),
}

/// Decide on a `Get` action for a connection to `base`.
fn credentials_target(
    base: &gix::Url,
    context: &gix::credentials::protocol::Context,
) -> CredentialsTarget {
    let Some(target) = context
        .url
        .clone()
        .or_else(|| context.to_url())
        .and_then(|url| gix::url::parse(url.as_bstr()).ok())
    else {
        return CredentialsTarget::Refused("the credential request has no URL");
    };
    if target.user().is_some() || target.password().is_some() {
        return CredentialsTarget::Userinfo;
    }
    if target.scheme != gix::url::Scheme::Https {
        return CredentialsTarget::Refused("credentials are not sent over plain http");
    }
    if !same_authority(base, &target) {
        return CredentialsTarget::Refused(
            "credentials are not sent to a host or port other than the URL's",
        );
    }
    CredentialsTarget::Allowed
}

/// Whether `target` is the host and port of `base`, allowing an upgrade from http to https
/// on the same port or from port 80 to 443.
///
/// This is the rule gix-transport applies to keep credentials after a redirect
/// (`can_reuse_credentials`), which is not public.
fn same_authority(base: &gix::Url, target: &gix::Url) -> bool {
    use gix::url::Scheme;
    if base.host() != target.host() {
        return false;
    }
    let (base_port, target_port) = (base.port_or_default(), target.port_or_default());
    if base.scheme == target.scheme {
        return base_port == target_port;
    }
    base.scheme == Scheme::Http
        && target.scheme == Scheme::Https
        && (base_port == target_port || (base_port, target_port) == (Some(80), Some(443)))
}

/// Where credentials come from.
pub(crate) enum Credentials {
    None,
    Callback(gix::remote::AuthenticateFn<'static>),
    Helpers,
}

/// What git reads from the `credential.*` settings for a request (`credential_apply_config`).
struct CredentialRequest {
    protocol: String,
    /// The host as git has it, with a port if the URL names one.
    host: String,
    /// The path, unless `credential.useHttpPath` leaves it out.
    path: Option<BString>,
    /// `credential.username`, which may be empty.
    username: Option<String>,
    helpers: Vec<BString>,
    use_http_path: bool,
    protect_protocol: Option<bool>,
}

/// Read the `credential.*` settings for the request `context`, on a connection to the URL
/// `written`, as git reads them when it asks for credentials. The error names the setting git
/// fails on, without its value.
fn credential_request(
    config: &gix::config::File,
    written: &BStr,
    context: &gix::credentials::protocol::Context,
) -> Result<CredentialRequest, String> {
    let context_url = context
        .url
        .clone()
        .or_else(|| context.to_url())
        .ok_or_else(|| "a credential request without a URL".to_owned())?;
    credential_request_for(config, request_url(written, context_url.as_bstr()))
}

/// [`credential_request()`] for what git takes the credential from (`credential_from_url`).
fn credential_request_for(
    config: &gix::config::File,
    url: &BStr,
) -> Result<CredentialRequest, String> {
    let fields = url_match::partial_credential(url)
        .ok_or_else(|| "a credential URL with a newline".to_owned())?;
    let (Some(protocol), Some(host)) = (fields.protocol, fields.host) else {
        return Err("a credential URL without a protocol or host".to_owned());
    };
    let text = |value: BString, what: &str| {
        String::from_utf8(value.into())
            .map_err(|_| format!("a credential {what} that is not UTF-8"))
    };
    let protocol = text(protocol, "protocol")?;
    let host = text(host, "host")?;
    let path = fields.path;
    // That of a remote is empty, as another one is refused before connecting.
    let url_username = fields
        .username
        .map(|name| text(name, "user name"))
        .transpose()?;

    // Like git (`credential_format`), the URL to match is made of the credential's fields, encoded
    // again. Where it does not normalize, only patterns that are not whole URLs can match.
    let mut formatted = BString::from(format!("{protocol}://"));
    if let Some(name) = url_username.as_deref().filter(|name| !name.is_empty()) {
        url_match::percent_encode(&mut formatted, name.as_bytes(), url_match::Encode::User);
        formatted.push(b'@');
    }
    url_match::percent_encode(
        &mut formatted,
        host.as_bytes(),
        url_match::Encode::HostAndPort,
    );
    if let Some(path) = &path {
        formatted.push(b'/');
        url_match::percent_encode(&mut formatted, path, url_match::Encode::Path);
    }
    let normalized = url_match::normalize(formatted.as_bstr(), false);

    let has_username = url_username.as_ref().is_some_and(|name| !name.is_empty());
    let state = std::cell::RefCell::new(CredentialRequest {
        protocol,
        host,
        path,
        username: url_username,
        helpers: Vec::new(),
        use_http_path: false,
        protect_protocol: None,
    });
    // A pattern that is not a whole URL is compared with the credential as read so far, so a
    // `credential.username` before it counts (`match_partial_url`).
    let mut partial = |pattern: &BStr| {
        let Some(want) = url_match::partial_credential(pattern) else {
            return false;
        };
        let have = state.borrow();
        let check = |want: &Option<BString>, have: Option<&[u8]>| {
            want.as_ref()
                .is_none_or(|want| have.is_some_and(|have| want.as_slice() == have))
        };
        check(&want.protocol, Some(have.protocol.as_bytes()))
            && check(&want.host, Some(have.host.as_bytes()))
            && check(&want.path, have.path.as_ref().map(|path| path.as_slice()))
            && check(&want.username, have.username.as_ref().map(String::as_bytes))
    };
    url_match::scan(
        config,
        "credential",
        normalized.as_ref(),
        url_match::Select::All,
        Some(&mut partial),
        &mut |key, value| {
            let Some(value) = value else {
                return Err(format!(
                    "credential.{key} without a value, on which git fails"
                ));
            };
            let boolean = || {
                git_config::git_bool(Some(value))
                    .ok_or_else(|| format!("a value of credential.{key} that git does not read"))
            };
            let mut state = state.borrow_mut();
            match key {
                "helper" if value.is_empty() => state.helpers.clear(),
                "helper" => state.helpers.push(value.to_owned()),
                "username" if has_username => {}
                "username" => {
                    state.username = Some(
                        value
                            .to_str()
                            .map_err(|_| "a credential.username that is not UTF-8".to_owned())?
                            .to_owned(),
                    );
                }
                "usehttppath" => state.use_http_path = boolean()?,
                "protectprotocol" => state.protect_protocol = Some(boolean()?),
                "sanitizeprompt" => {
                    boolean()?;
                }
                _ => {}
            }
            Ok(())
        },
    )?;
    let mut request = state.into_inner();
    if !request.use_http_path && matches!(request.protocol.as_str(), "http" | "https") {
        request.path = None;
    }
    Ok(request)
}

impl CredentialRequest {
    /// The helpers to ask, and `context` with what to ask them for.
    fn helpers(
        self,
        mut context: gix::credentials::protocol::Context,
    ) -> gix::Result<(
        gix::credentials::helper::Cascade,
        gix::credentials::protocol::Context,
    )> {
        // The fields are set and the URL is left out, so that the user name reaches the helpers
        // also when it is empty, which a URL cannot carry.
        context.url = None;
        context.protocol = Some(self.protocol);
        context.host = Some(self.host);
        context.path = self.path;
        if self.username.is_some() {
            context.username = self.username;
        }
        let mut context_options = context.options;
        if let Some(protect) = self.protect_protocol {
            context_options.protect_protocol = protect;
            context.options.protect_protocol = protect;
        }
        let programs = self
            .helpers
            .into_iter()
            .map(gix::credentials::Program::from_custom_definition)
            .collect::<Result<Vec<_>, _>>()?;
        let cascade = gix::credentials::helper::Cascade {
            programs,
            stderr: true,
            use_http_path: self.use_http_path,
            context_options,
            query_user_only: false,
        };
        Ok((cascade, context))
    }
}

/// The URL git takes the credential from: `written` as it is written while the request goes there,
/// and the URL the request goes to after a redirect elsewhere.
fn request_url<'a>(written: &'a BStr, url: &'a BStr) -> &'a BStr {
    let same = |a: &gix::Url, b: &gix::Url| {
        let path = |url: &gix::Url| url.path.trim_end_with(|c| c == '/').to_owned();
        a.scheme == b.scheme
            && a.host() == b.host()
            && a.port_or_default() == b.port_or_default()
            && path(a) == path(b)
    };
    match (gix::url::parse(written), gix::url::parse(url)) {
        (Ok(a), Ok(b)) if same(&a, &b) => written,
        _ => url,
    }
}

impl Credentials {
    /// Answer a `Get` request on `context`, after `credentials_target` allowed it, with what
    /// the `credential.*` settings say in `request`.
    fn get(
        &mut self,
        context: &gix::credentials::protocol::Context,
        request: CredentialRequest,
        helpers: &mut Option<gix::credentials::helper::Cascade>,
    ) -> gix::Result<Option<gix::credentials::protocol::Outcome>> {
        use gix::credentials::helper::Action;
        match self {
            Credentials::None => Ok(None),
            Credentials::Callback(authenticate) => {
                let mut context = context.clone();
                if let Some(username) = &request.username {
                    context.username = Some(username.clone());
                    // gix's own helper code takes the user name from the URL again.
                    if !username.is_empty() {
                        context.url = context.url.take().map(|url| with_user(url, username));
                    }
                }
                authenticate(Action::Get(context))
            }
            Credentials::Helpers => {
                let (cascade, context) = request.helpers(context.clone())?;
                helpers
                    .insert(cascade)
                    .invoke(Action::Get(context), no_prompt())
            }
        }
    }

    /// Pass on a `Store` or `Erase` request to where the credentials came from.
    fn finish(
        &mut self,
        action: gix::credentials::helper::Action,
        helpers: &mut Option<gix::credentials::helper::Cascade>,
    ) -> gix::Result<Option<gix::credentials::protocol::Outcome>> {
        match self {
            Credentials::None => Ok(None),
            Credentials::Callback(authenticate) => authenticate(action),
            Credentials::Helpers => match helpers.as_mut() {
                Some(cascade) => cascade.invoke(action, no_prompt()),
                None => Ok(None),
            },
        }
    }
}

/// `url` with the user name `user`, percent-encoded as git encodes it (`credential_format`).
fn with_user(url: BString, user: &str) -> BString {
    let Some((scheme, rest)) = url.to_str().ok().and_then(|url| url.split_once("://")) else {
        return url;
    };
    let mut encoded = String::new();
    for byte in user.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{scheme}://{encoded}@{rest}").into()
}

/// Helpers run without the terminal and askpass prompts.
fn no_prompt() -> gix::prompt::Options {
    gix::prompt::Options {
        askpass: None,
        mode: gix::prompt::Mode::Disable,
    }
}

/// Have the client made by `defaults`, which follows the settings of git, and then by what the
/// caller gave.
fn configure_transport(
    transport: &mut dyn Transport,
    mut options: http::Options,
    defaults: impl Fn(reqwest::blocking::ClientBuilder) -> reqwest::blocking::ClientBuilder
    + Send
    + Sync
    + 'static,
    configure_client: Option<SharedConfigureClientFn>,
) -> Result<(), Error> {
    let reqwest_options = http::reqwest::Options {
        configure_client: Some(Box::new(move |builder| {
            let builder = defaults(builder);
            match &configure_client {
                Some(configure) => {
                    let mut configure = configure
                        .lock()
                        .map_err(|_| gix::error::message("an earlier call of it panicked"))?;
                    configure(builder)
                }
                None => Ok(builder),
            }
        })),
        configure_request: None,
    };
    options.backend = Some(Arc::new(Mutex::new(reqwest_options)));
    transport
        .configure(&options)
        .map_err(|err| Error::Configure(redact::error(err)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTEXT: Context<'_> = Context {
        base: None,
        skip_tls: false,
        skip_proxy: false,
        remote: None,
    };

    #[test]
    fn a_cookie_file_that_git_cannot_expand_fails() {
        for (path, works) in [("cookies", true), ("~no-such-user-here/x", false)] {
            let text = format!("[http]\ncookieFile = {path}\n");
            let config = gix::config::File::try_from(text.as_str()).expect("valid configuration");
            let read = http_options(&config, "https://h.example/r.git".into(), &CONTEXT);
            assert_eq!(read.is_ok(), works, "{path}");
        }
    }

    #[test]
    fn the_last_http_version_counts() {
        for (text, expected) in [
            ("", false),
            ("version = HTTP/1.1", true),
            ("version = HTTP/2", false),
            ("version = HTTP/1.1\nversion = HTTP/2", false),
            ("version = http/1.1", false),
        ] {
            let config = gix::config::File::try_from(format!("[http]\n{text}\n").as_str())
                .expect("valid configuration");
            let read = http_options(&config, "https://h.example/r.git".into(), &CONTEXT);
            assert_eq!(read.expect("read").http1_only, expected, "{text}");
        }
    }

    #[test]
    fn credentials_come_from_the_written_url_until_a_redirect_leads_elsewhere() {
        let written = "https://Example.COM:443/r.git";
        for (url, expected) in [
            ("https://example.com/r.git", written),
            ("https://example.com/r.git/", written),
            (
                "https://example.com/other.git",
                "https://example.com/other.git",
            ),
            (
                "https://example.com:8443/r.git",
                "https://example.com:8443/r.git",
            ),
            ("http://example.com/r.git", "http://example.com/r.git"),
        ] {
            assert_eq!(request_url(written.into(), url.into()), expected, "{url}");
        }
    }

    #[test]
    fn user_names_go_into_urls_percent_encoded() {
        assert_eq!(
            with_user("https://h.example/r.git".into(), "a b/c@d~e"),
            "https://a%20b%2Fc%40d~e@h.example/r.git"
        );
        assert_eq!(with_user("not a url".into(), "a"), "not a url");
    }

    /// The fields and settings git reads for a request to `url`, with `config`.
    fn request(config: &str, url: &str) -> Result<String, String> {
        let config = gix::config::File::try_from(config).expect("valid configuration");
        let context = gix::credentials::protocol::Context {
            url: Some(url.into()),
            ..Default::default()
        };
        credential_request(&config, url.into(), &context).map(|request| {
            format!(
                "{} {} {:?} {:?} {:?} {}",
                request.protocol,
                request.host,
                request.path,
                request.username,
                request.helpers,
                request.use_http_path
            )
        })
    }

    #[test]
    fn credential_requests_are_read_as_git_reads_them() {
        let cases: &[(&str, &str, Result<&str, ()>)] = &[
            // Leading and trailing slashes of the path are removed; it is left out unless
            // `useHttpPath`.
            (
                "[credential]\nuseHttpPath = true",
                "https://h.example//x/r.git/",
                Ok(r#"https h.example Some("x/r.git") None [] true"#),
            ),
            (
                "",
                "https://h.example/x/r.git",
                Ok("https h.example None None [] false"),
            ),
            // The path is matched encoded again, as git encodes it.
            (
                "[credential \"https://h.example/a%25zz\"]\nhelper = a",
                "https://h.example/a%25zz/r.git",
                Ok(r#"https h.example None None ["a"] false"#),
            ),
            (
                "[credential \"https://h.example/a+b\"]\nhelper = a",
                "https://h.example/a+b/r.git",
                Ok("https h.example None None [] false"),
            ),
            (
                "[credential \"https://h.example/q%2Bq\"]\nhelper = a",
                "https://h.example/q+q/r.git",
                Ok(r#"https h.example None None ["a"] false"#),
            ),
            // A host git encodes does not normalize, so only partial patterns match.
            (
                "[credential \"https://a_b.example\"]\nhelper = a\n\
                 [credential \"a_b.example\"]\nhelper = b",
                "https://a_b.example/r.git",
                Ok(r#"https a_b.example None None ["b"] false"#),
            ),
            // The port is kept as written.
            (
                "[credential \"h.example:443\"]\nhelper = a",
                "https://h.example:443/r.git",
                Ok(r#"https h.example:443 None None ["a"] false"#),
            ),
            // An empty user name in the URL is one.
            (
                "",
                "https://@h.example/r.git",
                Ok(r#"https h.example None Some("") [] false"#),
            ),
            (
                "[credential]\nusername = alice\nhelper = a\nhelper =\nhelper = b",
                "https://h.example/r.git",
                Ok(r#"https h.example None Some("alice") ["b"] false"#),
            ),
            // The user name of the URL counts more, unless it is empty.
            (
                "[credential]\nusername = alice",
                "https://bob@h.example/r.git",
                Ok(r#"https h.example None Some("bob") [] false"#),
            ),
            (
                "[credential]\nusername = alice",
                "https://@h.example/r.git",
                Ok(r#"https h.example None Some("alice") [] false"#),
            ),
            (
                "[credential]\nuseHttpPath = maybe",
                "https://h.example/r.git",
                Err(()),
            ),
            (
                "[credential]\nprotectProtocol = maybe",
                "https://h.example/r.git",
                Err(()),
            ),
            (
                "[credential]\nsanitizePrompt = maybe",
                "https://h.example/r.git",
                Err(()),
            ),
            (
                "[credential]\nsanitizePrompt = true",
                "https://h.example/r.git",
                Ok("https h.example None None [] false"),
            ),
            ("[credential]\nother", "https://h.example/r.git", Err(())),
            (
                "[credential \"https://other.example\"]\nother",
                "https://h.example/r.git",
                Ok("https h.example None None [] false"),
            ),
        ];
        for (config, url, expected) in cases {
            assert_eq!(
                request(config, url).map_err(|_| ()),
                expected.map(str::to_owned),
                "{config} {url}"
            );
        }
    }

    #[test]
    fn every_http_value_git_fails_on_is_refused() {
        // How git's `http_options` (http.c, v2.98.0-rc1) reads each key.
        enum Read {
            Int,
            SsizeT,
            Bool,
            NeedsValue,
            Anything,
        }
        use Read::*;
        let keys = [
            ("version", NeedsValue),
            ("sslverify", Bool),
            ("sslcipherlist", NeedsValue),
            ("sslversion", NeedsValue),
            ("sslcert", NeedsValue),
            ("sslcerttype", NeedsValue),
            ("sslkey", NeedsValue),
            ("sslkeytype", NeedsValue),
            ("sslcapath", NeedsValue),
            ("sslcainfo", NeedsValue),
            ("sslcertpasswordprotected", Bool),
            ("ssltry", Bool),
            ("sslbackend", Anything),
            ("schannelcheckrevoke", Bool),
            ("schannelusesslcainfo", Bool),
            ("minsessions", Int),
            ("maxrequests", Int),
            ("lowspeedlimit", Int),
            ("lowspeedtime", Int),
            ("noepsv", Bool),
            ("proxy", NeedsValue),
            ("proxyauthmethod", NeedsValue),
            ("proxysslcert", NeedsValue),
            ("proxysslkey", NeedsValue),
            ("proxysslcainfo", NeedsValue),
            ("proxysslcertpasswordprotected", Bool),
            ("cookiefile", NeedsValue),
            ("savecookies", Bool),
            ("postbuffer", SsizeT),
            ("useragent", NeedsValue),
            ("delegation", NeedsValue),
            ("pinnedpubkey", NeedsValue),
            ("curloptresolve", NeedsValue),
            ("proactiveauth", NeedsValue),
            ("keepaliveidle", Int),
            ("keepaliveinterval", Int),
            ("keepalivecount", Int),
            ("retryafter", Int),
            ("maxretries", Int),
            ("maxretrytime", Int),
            ("retrystatuscodes", NeedsValue),
            ("unknownkey", Anything),
        ];
        for (key, read) in keys {
            let (ok, fails): (&[Option<&str>], &[Option<&str>]) = match read {
                Int => (&[Some("2k"), Some("0x10")], &[None, Some("x"), Some("2g")]),
                SsizeT => (&[Some("3g")], &[None, Some("x"), Some("1kb")]),
                Bool => (&[None, Some("off"), Some("2")], &[Some("maybe")]),
                NeedsValue => (&[Some("v"), Some("")], &[None]),
                Anything => (&[None, Some("x")], &[]),
            };
            for (values, expected) in [(ok, true), (fails, false)] {
                for value in values {
                    assert_eq!(
                        check_http_value(key, value.map(Into::into)).is_ok(),
                        expected,
                        "http.{key} {value:?}"
                    );
                }
            }
        }
        // `auto` is read before the boolean.
        assert!(check_http_value("emptyauth", Some("auto".into())).is_ok());
        assert!(check_http_value("emptyauth", Some("maybe".into())).is_err());
    }

    #[test]
    fn only_general_http_settings_apply_to_urls_git_cannot_normalize() {
        let config = gix::config::File::try_from(
            "[http]\nextraHeader = A: 1\n[http \"https://a~b.example\"]\nextraHeader = B: 2",
        )
        .expect("valid configuration");
        let options = http_options(&config, "https://a~b.example/r.git".into(), &CONTEXT)
            .expect("read")
            .options;
        assert_eq!(options.extra_headers, ["A: 1"]);
    }

    #[test]
    fn http_settings_are_read_for_the_url_as_git_reads_them() {
        use http::options::FollowRedirects::{All, Initial, None as Never};
        let url = "https://h.example/grp/r.git";
        let read = |text: &str| {
            let config = gix::config::File::try_from(text).expect("valid configuration");
            http_options(&config, url.into(), &CONTEXT)
                .map(|read| (read.options.extra_headers, read.options.follow_redirects))
                .map_err(|_| ())
        };
        let headers = |list: &[&str]| list.iter().map(|header| header.to_string()).collect();
        type Read = Result<(Vec<String>, http::options::FollowRedirects), ()>;
        let cases: &[(&str, Read)] = &[
            ("", Ok((Vec::new(), Initial))),
            (
                "[http]\nfollowRedirects = initial\nextraHeader =",
                Ok((Vec::new(), Initial)),
            ),
            ("[http]\nfollowRedirects", Ok((Vec::new(), All))),
            ("[http]\nfollowRedirects =", Ok((Vec::new(), Never))),
            ("[http]\nfollowRedirects = maybe", Err(())),
            (
                "[http]\nfollowRedirects = maybe\nfollowRedirects = true",
                Err(()),
            ),
            ("[http]\nextraHeader", Err(())),
            // Other values on which git fails as it reads them.
            (
                "[http]\nlowSpeedLimit = 0x10\npostBuffer = 3g",
                Ok((Vec::new(), Initial)),
            ),
            ("[http]\nlowSpeedLimit = 2g", Err(())),
            ("[http]\npostBuffer = 1kb", Err(())),
            ("[http]\nsslVerify = maybe", Err(())),
            (
                "[http]\nemptyAuth = auto\nsslVersion = bogus",
                Ok((Vec::new(), Initial)),
            ),
            ("[http]\nemptyAuth = maybe", Err(())),
            ("[http]\nproxy", Err(())),
            ("[http]\nsslBackend", Ok((Vec::new(), Initial))),
            (
                "[http \"https://other.example\"]\nproxy",
                Ok((Vec::new(), Initial)),
            ),
            // A section for another URL is not read, as in git.
            (
                "[http \"https://other.example\"]\nfollowRedirects = maybe",
                Ok((Vec::new(), Initial)),
            ),
            (
                "[http \"https://h.example/grp\"]\nfollowRedirects = maybe",
                Err(()),
            ),
            // A value after a more specific one for the same key is passed over, unread.
            (
                "[http \"https://h.example\"]\nfollowRedirects = false\n\
                 [http]\nfollowRedirects = maybe",
                Ok((Vec::new(), Never)),
            ),
            // Headers add up in the order of the sections, if each is at least as specific.
            (
                "[http]\nextraHeader = A: 1\n[http \"https://h.example/grp\"]\nextraHeader = B: 2",
                Ok((headers(&["A: 1", "B: 2"]), Initial)),
            ),
            (
                "[http \"https://h.example/grp\"]\nextraHeader = B: 2\n[http]\nextraHeader = A: 1",
                Ok((headers(&["B: 2"]), Initial)),
            ),
            (
                "[http]\nextraHeader = A: 1\nextraHeader =\nextraHeader = C: 3",
                Ok((headers(&["C: 3"]), Initial)),
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(&read(text), expected, "{text}");
        }
    }

    #[test]
    fn credentials_go_only_to_the_url_they_were_asked_for() {
        let url = |u: &str| gix::url::parse(u).expect("valid URL");
        let cases = [
            ("https://h/a.git", "https://h/a.git", true),
            ("https://h/a.git", "https://h/b.git", true),
            ("https://h/a.git", "https://h:443/b.git", true),
            ("https://h:8443/a.git", "https://h:8443/b.git", true),
            ("https://h/a.git", "https://other/a.git", false),
            ("https://h/a.git", "https://h:8443/a.git", false),
            ("http://h/a.git", "https://h/a.git", true),
            ("http://h:8080/a.git", "https://h:8080/a.git", true),
            ("http://h/a.git", "https://h:8443/a.git", false),
            ("http://h/a.git", "https://other/a.git", false),
            ("https://h/a.git", "http://h/a.git", false),
        ];
        for (base, target, expected) in cases {
            assert_eq!(
                same_authority(&url(base), &url(target)),
                expected,
                "{base} -> {target}"
            );
        }
    }

    #[test]
    fn credentials_target_checks_scheme_userinfo_and_authority() {
        let base = gix::url::parse("http://h/a.git").expect("valid URL");
        let context = |u: &str| gix::credentials::protocol::Context {
            url: Some(u.into()),
            ..Default::default()
        };
        assert!(matches!(
            credentials_target(&base, &context("https://h/b.git")),
            CredentialsTarget::Allowed
        ));
        assert!(matches!(
            credentials_target(&base, &context("http://h/a.git")),
            CredentialsTarget::Refused(_)
        ));
        assert!(matches!(
            credentials_target(&base, &context("https://other/a.git")),
            CredentialsTarget::Refused(_)
        ));
        assert!(matches!(
            credentials_target(&base, &context("https://u:p@h/b.git")),
            CredentialsTarget::Userinfo
        ));
        assert!(matches!(
            credentials_target(&base, &context("https://u@other/b.git")),
            CredentialsTarget::Userinfo
        ));
    }
}
