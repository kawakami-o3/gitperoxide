//! Connecting to a remote over HTTP(S), for pushes and fetches.
//!
//! The rules for credentials and redirects are the same for both: credentials are only sent over
//! https, to the host and port of the URL the operation started with, and no helper or prompt is
//! run unless the caller asks for it.

use std::sync::{Arc, Mutex};

use gix::bstr::{BStr, BString, ByteSlice};
use gix::protocol::transport::client::blocking_io::{Transport, http};
use gix::protocol::transport::{Protocol, Service};

use crate::{redact, remote_config};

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
    crate::git_config::check_ref_storage(config).map_err(Error::Unsupported)?;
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
    repo: &gix::Repository,
    config: &gix::config::File,
    written: BString,
    remote_name: Option<&BStr>,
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
    let mut options = match repo
        .transport_options(url.to_bstring().as_bstr(), remote_name)
        // The error of gix has the value in it, such as a proxy URL with its password.
        .map_err(|_| Error::Configure("an http or proxy setting that gix cannot read".into()))?
    {
        Some(options) => match options.downcast::<http::Options>() {
            Ok(options) => *options,
            Err(_) => http::Options::default(),
        },
        None => http::Options::default(),
    };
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
    Ok(Target {
        written,
        url,
        options,
    })
}

/// A connection after the handshake.
pub(crate) struct Connection {
    pub(crate) transport: Box<dyn Transport + Send>,
    pub(crate) handshake: gix::protocol::Handshake,
}

/// Connect to `url` and receive the remote's refs.
pub(crate) fn connect(
    purpose: Purpose,
    version: Protocol,
    Target { url, options, .. }: Target,
    authenticate: &mut gix::remote::AuthenticateFn<'static>,
    configure_client: Option<SharedConfigureClientFn>,
    progress: &mut dyn gix::DynNestedProgress,
) -> Result<Connection, Error> {
    let url = &url;
    let mut transport = gix::protocol::transport::client::blocking_io::connect::connect(
        url.clone(),
        gix::protocol::transport::client::blocking_io::connect::Options {
            version,
            ..Default::default()
        },
    )
    .map_err(|err| Error::Connect(redact::error(err)))?;
    configure_transport(purpose, &mut *transport, options, configure_client)?;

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
                        authenticate(action).inspect_err(|_| auth_failed = true)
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
                Action::Store(_) | Action::Erase(_) => Ok(authenticate(action).ok().flatten()),
            }
        },
        Vec::new(),
        &mut handshake_progress,
    )
    .map_err(|err| {
        if redirected_userinfo {
            Error::Unsupported(REDIRECT_USERINFO.into())
        } else if auth_failed || err.is_unauthenticated() {
            Error::Authentication(redact::error(err))
        } else {
            Error::Handshake(redact::error(err))
        }
    })?;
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

impl Credentials {
    pub(crate) fn into_fn(self, repo: &gix::Repository) -> gix::remote::AuthenticateFn<'static> {
        match self {
            Credentials::None => Box::new(|_action| Ok(None)),
            Credentials::Callback(authenticate) => authenticate,
            Credentials::Helpers => configured_helpers(repo.clone()),
        }
    }
}

/// Run the credential helpers configured for the URL of each `Get` action, never prompting.
///
/// This follows gix's default for fetches, which selects the helpers by the URL the request
/// went to, but disables the terminal and askpass prompts.
fn configured_helpers(repo: gix::Repository) -> gix::remote::AuthenticateFn<'static> {
    use gix::credentials::helper::{Action, Cascade};
    let mut cascade: Option<Cascade> = None;
    let no_prompt = gix::prompt::Options {
        askpass: None,
        mode: gix::prompt::Mode::Disable,
    };
    Box::new(move |action| {
        if let Action::Get(context) = &action {
            let url = context
                .url
                .clone()
                .or_else(|| context.to_url())
                .ok_or_else(|| {
                    gix::error::message("the credential request has no URL").validation_error()
                })?;
            let url = gix::url::parse(url.as_bstr())?;
            let (helpers, _, _) = repo.config_snapshot().credential_helpers(url)?;
            cascade = Some(helpers);
        }
        match cascade.as_mut() {
            Some(cascade) => cascade.invoke(action, no_prompt.clone()),
            None => Ok(None),
        }
    })
}

fn configure_transport(
    purpose: Purpose,
    transport: &mut dyn Transport,
    mut options: http::Options,
    configure_client: Option<SharedConfigureClientFn>,
) -> Result<(), Error> {
    let reqwest_options = http::reqwest::Options {
        configure_client: Some(Box::new(move |builder| {
            let builder = match purpose {
                // Sending a pack may take arbitrarily long.
                Purpose::Push => builder.timeout(None),
                Purpose::Fetch => builder,
            };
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
