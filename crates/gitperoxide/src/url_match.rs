//! URL-specific configuration as git reads it: a port of git's `urlmatch.c` (v2.56.1), and of the
//! partial-URL parse in `credential.c` that git uses for `credential.<url>.*` patterns that do
//! not normalize.
//!
//! git picks the values of `http.<url>.*` and `credential.<url>.*` by normalizing both the URL
//! and each pattern, matching them component by component, and keeping, per key, the most
//! specific match seen so far while reading the configuration in order. The result depends on
//! the order of the sections, and this module reproduces that, so a configuration taken from git
//! sends the same headers and runs the same credential helpers.

use std::cmp::Ordering;
use std::collections::HashMap;

use gix::bstr::{BStr, BString, ByteSlice};

use crate::git_config::{Entry, entries};
use crate::http_settings::is_variable;

const URL_ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const URL_DIGIT: &[u8] = b"0123456789";
/// `URL_SCHEME_CHARS`: alphanumerics and `+.-`.
const URL_SCHEME_EXTRA: &[u8] = b"+.-";
/// `URL_HOST_CHARS` besides alphanumerics; IPv6 literals need `[:]`.
const URL_HOST_EXTRA: &[u8] = b".-_[:]";
/// `URL_UNSAFE_CHARS`, plus 0x00-0x1F and 0x7F-0xFF, which are checked separately.
const URL_UNSAFE_CHARS: &[u8] = b" <>\"%{}|\\^`";
/// `URL_RESERVED`: `URL_GEN_RESERVED` and `URL_SUB_RESERVED`, the only allowed delimiters.
const URL_RESERVED: &[u8] = b":/?#[]@!$&'()*+,;=";

/// A URL in git's normal form, with the position of each component: git's `struct url_info`.
///
/// Offsets of 0 mean that the component is absent, as in git: no component can start at 0
/// because every normalized URL starts with `<scheme>://`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NormalizedUrl {
    url: BString,
    /// Length of the scheme name, without the final `:`.
    scheme_len: usize,
    /// Start of the user name, or 0 for none. With an offset but a length of 0, an empty user
    /// name was given.
    user_off: usize,
    user_len: usize,
    /// Start of the password, or 0 for none.
    passwd_off: usize,
    passwd_len: usize,
    /// Start of the host name, or 0 for none (only `file:` URLs may have no host).
    host_off: usize,
    host_len: usize,
    /// Start of the port number after the `:`, or 0 for none (the default port is dropped).
    port_off: usize,
    port_len: usize,
    /// Start of the path, which always points at a `/`.
    path_off: usize,
    /// Length of the path without any `?...` and `#...`; always at least 1.
    path_len: usize,
}

impl NormalizedUrl {
    /// The normalized URL.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn as_bstr(&self) -> &BStr {
        self.url.as_bstr()
    }

    fn scheme(&self) -> &[u8] {
        &self.url[..self.scheme_len]
    }

    fn user(&self) -> &[u8] {
        &self.url[self.user_off..self.user_off + self.user_len]
    }

    fn host(&self) -> &[u8] {
        &self.url[self.host_off..self.host_off + self.host_len]
    }

    fn port(&self) -> &[u8] {
        &self.url[self.port_off..self.port_off + self.port_len]
    }

    /// The path and everything after it, as git's matching sees it.
    fn path_and_rest(&self) -> &[u8] {
        &self.url[self.path_off..]
    }
}

/// The input as git sees it: a C string ends at the first NUL.
fn c_str(input: &BStr) -> &[u8] {
    let bytes = input.as_bytes();
    match bytes.find_byte(0) {
        Some(end) => &bytes[..end],
        None => bytes,
    }
}

/// `strspn`: the length of the leading run of `s` made of bytes in `accept`.
fn span(s: &[u8], accept: impl Fn(u8) -> bool) -> usize {
    s.iter().position(|&b| !accept(b)).unwrap_or(s.len())
}

/// `strcspn`: the length of the leading run of `s` made of bytes not in `reject`.
fn cspan(s: &[u8], reject: &[u8]) -> usize {
    s.iter().position(|b| reject.contains(b)).unwrap_or(s.len())
}

fn is_scheme_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || URL_SCHEME_EXTRA.contains(&b)
}

fn is_host_char(b: u8, allow_globs: bool) -> bool {
    b.is_ascii_alphanumeric() || URL_HOST_EXTRA.contains(&b) || (allow_globs && b == b'*')
}

/// The value of one hexadecimal digit: git's `hexval`.
fn hexval(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The byte written as two hexadecimal digits at the start of `s`: git's `hex2chr`.
fn hex2chr(s: &[u8]) -> Option<u8> {
    let high = hexval(*s.first()?)?;
    let low = hexval(*s.get(1)?)?;
    Some(high << 4 | low)
}

/// Append `from` to `buf`, unescaping what need not be escaped and escaping what must be:
/// git's `append_normalized_escapes`.
///
/// Escaped are the RFC 3986 unsafe characters (0x00-0x1F, 0x7F-0xFF and `URL_UNSAFE_CHARS`),
/// any byte in `esc_extra`, and any byte in `esc_ok` that was escaped in `from` (delimiters stay
/// escaped if they were, so the meaning of the URL does not change). Escapes are written in
/// upper case. Returns `false` for a `%` not followed by two hexadecimal digits.
fn append_normalized_escapes(
    buf: &mut BString,
    from: &[u8],
    esc_extra: &[u8],
    esc_ok: &[u8],
) -> bool {
    let mut i = 0;
    while i < from.len() {
        let mut ch = from[i];
        let mut was_esc = false;
        i += 1;
        if ch == b'%' {
            if from.len() - i < 2 {
                return false;
            }
            match hex2chr(&from[i..]) {
                Some(decoded) => ch = decoded,
                None => return false,
            }
            i += 2;
            was_esc = true;
        }
        if ch <= 0x1F
            || ch >= 0x7F
            || URL_UNSAFE_CHARS.contains(&ch)
            || esc_extra.contains(&ch)
            || (was_esc && esc_ok.contains(&ch))
        {
            buf.extend_from_slice(format!("%{ch:02X}").as_bytes());
        } else {
            buf.push(ch);
        }
    }
    true
}

/// Normalize `url`: git's `url_normalize_1`, which is `url_normalize` without globs and
/// `url_normalize_pattern` with them.
///
/// `allow_globs` is for patterns from the configuration, and lets `*` stand for a host label.
/// Returns `None` where git fails: a scheme without `://`, a bad `%` escape, a missing host for
/// another scheme than `file:`, invalid characters in the host, an invalid port, or a `..` above
/// the root of the path.
///
/// The rules (from RFC 3986): the scheme and the host are lowercased; `%` escapes are normalized
/// as `append_normalized_escapes` does; leading zeros and the default port of `http` and `https`
/// are dropped; the path gets a leading `/` and has its `.` and `..` segments resolved. IPv6
/// literals are passed through without being normalized or validated.
pub(crate) fn normalize(url: &BStr, allow_globs: bool) -> Option<NormalizedUrl> {
    let s = c_str(url);
    let at = |i: usize| s.get(i).copied().unwrap_or(0);

    // The scheme and `://`, lowercased; no `%` escapes, and the first character is a letter.
    let mut spanned = span(s, is_scheme_char);
    if spanned == 0
        || !URL_ALPHA.contains(&s[0])
        || spanned + 3 > s.len()
        || &s[spanned..spanned + 3] != b"://"
    {
        return None;
    }
    let scheme_len = spanned;
    spanned += 3;
    let mut norm = BString::from(s[..spanned].to_ascii_lowercase());
    let mut u = spanned;

    // `user[:password]@`, normalizing `%` escapes. git looks for the `@` in all the rest of the
    // URL and takes it when it comes before the end of the authority.
    let (mut user_off, mut user_len, mut passwd_off, mut passwd_len) = (0, 0, 0, 0);
    let slash = u + cspan(&s[u..], b"/?#");
    if let Some(at_ptr) = s[u..].find_byte(b'@').map(|i| u + i)
        && at_ptr < slash
    {
        user_off = norm.len();
        if at_ptr > u {
            if !append_normalized_escapes(&mut norm, &s[u..at_ptr], b"", URL_RESERVED) {
                return None;
            }
            let userinfo = scheme_len + 3;
            match norm[userinfo..].find_byte(b':') {
                Some(colon) => {
                    passwd_off = userinfo + colon + 1;
                    passwd_len = norm.len() - passwd_off;
                    user_len = passwd_off - 1 - userinfo;
                }
                None => user_len = norm.len() - userinfo,
            }
        }
        norm.push(b'@');
        u = at_ptr + 1;
    }

    // The host without the port; no `%` escapes.
    let mut host_off = 0;
    if u >= s.len() || b":/?#".contains(&s[u]) {
        // Only `file:` URLs may have no host.
        if !norm.starts_with(b"file:") {
            return None;
        }
    } else {
        host_off = norm.len();
    }
    // The last `:` of the authority that is not inside an IPv6 literal. git reads the byte
    // before the host when the authority is empty; that byte is `/` or `@`, never a `:`.
    let mut colon = slash;
    if slash > u {
        let mut c = slash - 1;
        while c > u && s[c] != b':' && s[c] != b']' {
            c -= 1;
        }
        if s[c] == b':' {
            colon = c;
        }
    }
    if colon < slash && host_off == 0 && colon + 1 != slash {
        // A `file:` URL may not have a port number.
        return None;
    }
    if span(&s[u..], |b| is_host_char(b, allow_globs)) < colon - u {
        return None;
    }
    norm.extend_from_slice(&s[u..colon].to_ascii_lowercase());
    u = colon;

    // The port, without leading zeros and unless it is the default; no `%` escapes.
    let mut port_off = 0;
    let mut port_len = 0;
    if colon < slash {
        // Skip the `:` and leading zeros, but not the last digit if all are zeros.
        u += 1;
        u += span(&s[u..], |b| b == b'0');
        if u == slash && s[u - 1] == b'0' {
            u -= 1;
        }
        let port = &s[u..slash];
        if port.is_empty()
            || (port == b"80" && norm.starts_with(b"http:"))
            || (port == b"443" && norm.starts_with(b"https:"))
        {
            // No number is the same as the default port.
        } else {
            // All digits, and in 1..=65535 as all the protocols git deals with have 16-bit port
            // numbers; 0 means "next available" and cannot be used.
            if span(port, |b| URL_DIGIT.contains(&b)) < port.len() {
                return None;
            }
            let number: u32 = if port.len() <= 5 {
                port.to_str().ok()?.parse().ok()?
            } else {
                0
            };
            if number == 0 || number > 65535 {
                return None;
            }
            norm.push(b':');
            port_off = norm.len();
            norm.extend_from_slice(port);
            port_len = port.len();
        }
        u = slash;
    }
    let host_len = if host_off != 0 {
        norm.len() - host_off - if port_len != 0 { port_len + 1 } else { 0 }
    } else {
        0
    };

    // The path: resolve `.` and `..` segments, add a leading `/` if it is missing, and
    // normalize `%` escapes without unescaping delimiters.
    let path_off = norm.len();
    norm.push(b'/');
    if at(u) == b'/' {
        u += 1;
    }
    loop {
        let seg_start = norm.len();
        let next_slash = u + cspan(&s[u..], b"/?#");
        let mut skip_add_slash = false;

        // RFC 3986 asks for `.` and `..` segments to be unescaped before they are checked.
        if !append_normalized_escapes(&mut norm, &s[u..next_slash], b"", URL_RESERVED) {
            return None;
        }
        let segment_len = norm.len() - seg_start;
        let is_dot = segment_len == 1 && norm[seg_start] == b'.';
        let is_dot_dot = segment_len == 2 && norm[seg_start..] == *b"..";
        if is_dot {
            // Ignore a `.` segment, keeping the initial `/`.
            if seg_start == path_off + 1 {
                norm.truncate(seg_start);
                skip_add_slash = true;
            } else {
                norm.truncate(seg_start - 1);
            }
        } else if is_dot_dot {
            // Ignore a `..` segment and remove the previous one, keeping the initial `/`.
            let mut prev_slash = norm.len() - 3;
            if prev_slash == path_off {
                // No previous segment to remove.
                return None;
            }
            prev_slash -= 1;
            while norm[prev_slash] != b'/' {
                prev_slash -= 1;
            }
            if prev_slash == path_off {
                norm.truncate(prev_slash + 1);
                skip_add_slash = true;
            } else {
                norm.truncate(prev_slash);
            }
        }
        u = next_slash;
        if at(u) != b'/' {
            break;
        }
        u += 1;
        if !skip_add_slash {
            norm.push(b'/');
        }
    }
    let path_len = norm.len() - path_off;

    // The query and fragment, only normalizing `%` escapes without unescaping delimiters.
    if u < s.len() && !append_normalized_escapes(&mut norm, &s[u..], b"", URL_RESERVED) {
        return None;
    }

    Some(NormalizedUrl {
        url: norm,
        scheme_len,
        user_off,
        user_len,
        passwd_off,
        passwd_len,
        host_off,
        host_len,
        port_off,
        port_len,
        path_off,
        path_len,
    })
}

/// How well a pattern matched a URL: git's `struct urlmatch_item`.
///
/// A key without a pattern, and a pattern matched by the fallback, match with all fields zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Specificity {
    /// The length of the host of the pattern, where a `*` label counts as one character.
    pub(crate) hostmatch_len: usize,
    /// The length of the path of the pattern that matched, including an implicit final `/`.
    pub(crate) pathmatch_len: usize,
    /// Whether the pattern had a user name, which matched the one of the URL.
    pub(crate) user_matched: bool,
}

/// Whether `pattern` matches the host of `url` label by label, where a label `*` matches any
/// label: git's `match_host`.
fn match_host(url: &NormalizedUrl, pattern: &NormalizedUrl) -> bool {
    let mut url = url.host();
    let mut pat = pattern.host();
    while !url.is_empty() && !pat.is_empty() {
        let url_next = url.find_byte(b'.').unwrap_or(url.len());
        let pat_next = pat.find_byte(b'.').unwrap_or(pat.len());
        if !(&pat[..pat_next] == b"*" || url[..url_next] == pat[..pat_next]) {
            return false;
        }
        url = &url[(url_next + 1).min(url.len())..];
        pat = &pat[(pat_next + 1).min(pat.len())..];
    }
    url.is_empty() && pat.is_empty()
}

/// The length of the match of `url_prefix` on `url`, or 0 for none: git's `url_match_prefix`.
///
/// The prefix matches if it is the same as `url`, or a prefix of it that ends on a `/`
/// boundary. Both have an implicit `/` at the end, which the length includes.
fn url_match_prefix(url: &[u8], url_prefix: &[u8]) -> usize {
    if url_prefix.is_empty() || url_prefix == b"/" {
        return usize::from(url.first().is_none_or(|&b| b == b'/'));
    }
    let url_prefix = url_prefix.strip_suffix(b"/").unwrap_or(url_prefix);
    if !url.starts_with(url_prefix) {
        return 0;
    }
    if url.len() == url_prefix.len() || url[url_prefix.len()] == b'/' {
        return url_prefix.len() + 1;
    }
    0
}

/// How `url_prefix` matches `url`, or `None` if it does not: git's `match_urls`.
///
/// The scheme, host (with `*` labels) and port must be the same, and the path of the pattern
/// must be the path of the URL or a prefix of it on a `/` boundary. A user name in the pattern
/// must be exactly the user name of the URL; a pattern without one matches any.
fn match_urls(url: &NormalizedUrl, url_prefix: &NormalizedUrl) -> Option<Specificity> {
    if url.scheme() != url_prefix.scheme() {
        return None;
    }
    let mut user_matched = false;
    if url_prefix.user_off != 0 {
        if url.user_off == 0 || url.user() != url_prefix.user() {
            return None;
        }
        user_matched = true;
    }
    if !match_host(url, url_prefix) {
        return None;
    }
    if url.port() != url_prefix.port() {
        return None;
    }
    let pathmatch_len = url_match_prefix(url.path_and_rest(), url_prefix.path_and_rest());
    if pathmatch_len == 0 {
        return None;
    }
    Some(Specificity {
        hostmatch_len: url_prefix.host_len,
        pathmatch_len,
        user_matched,
    })
}

/// Compare a new match `a` with the stored one `b`: git's `cmp_matches`. A longer host wins,
/// then a longer path, then a matched user name.
fn cmp_matches(a: &Specificity, b: &Specificity) -> Ordering {
    a.hostmatch_len
        .cmp(&b.hostmatch_len)
        .then(a.pathmatch_len.cmp(&b.pathmatch_len))
        .then(a.user_matched.cmp(&b.user_matched))
}

/// Which entries of a key `scan` passes on: git's `select_fn` of `struct urlmatch_config`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Select {
    /// Entries at least as specific as the last one passed on for the key: git's default,
    /// `cmp_matches`, which `http.<url>.*` uses.
    MostSpecific,
    /// Every matching entry: `select_all` in git's `credential.c`.
    All,
}

impl Select {
    fn compare(self, found: &Specificity, existing: &Specificity) -> Ordering {
        match self {
            Select::MostSpecific => cmp_matches(found, existing),
            Select::All => Ordering::Equal,
        }
    }
}

/// What `scan` passes each selected entry to: git's `collect_fn`, given the lowercased key and
/// the value (`None` without `=`).
pub(crate) type Collect<'a> = dyn FnMut(&str, Option<&BStr>) -> Result<(), String> + 'a;

/// Read the entries of `section` that apply to `url`: git's `urlmatch_config_entry`, called
/// for each entry of the configuration in order.
///
/// Entries are `<section>.<key>` (matching with all of [`Specificity`] zero) and
/// `<section>.<pattern>.<key>`, where the pattern is normalized with globs and matched against
/// `url`, and matches nothing where `url` is `None` because it did not normalize, as in git. A
/// pattern that does not normalize is given to `fallback` before each of its entries
/// if there is one (git's `fallback_match_fn`, used by credentials for partial URLs), and does
/// not match otherwise. As in git, the fallback may see what `collect` did with earlier entries,
/// even those of the same section.
///
/// For each key, git keeps the match of the entry it last passed on. A later match of the same
/// key that `select` finds worse is skipped; otherwise it replaces the stored one and the entry
/// is passed on to `collect` at once, with its key lowercased and without the section or
/// pattern, and `None` for a value without `=`. Values are interpreted while scanning, so the
/// result depends on the order of the sections as it does in git: with `[http]` before
/// `[http "<url>"]` both values of a key are passed on, in the other order only the second.
///
/// Sections that `gix::config::section::is_trusted` rejects are skipped, as gix skips them for
/// `http.extraHeader` and `credential.*`, and so are values that gix takes from variables such as
/// `GIT_SSL_CAINFO`, which are no configuration for git. The first error of `collect`
/// stops the scan.
pub(crate) fn scan(
    config: &gix::config::File,
    section: &str,
    url: Option<&NormalizedUrl>,
    select: Select,
    mut fallback: Option<&mut dyn FnMut(&BStr) -> bool>,
    collect: &mut Collect<'_>,
) -> Result<(), String> {
    // git's `vars`: the match last passed on, per key.
    let mut vars: HashMap<String, Specificity> = HashMap::new();
    for found in config.sections() {
        let header = found.header();
        if !header.name().eq_ignore_ascii_case(section.as_bytes())
            || !gix::config::section::is_trusted(found.meta())
        {
            continue;
        }
        // `subsection_name()` lowercases legacy `[http.Name]` subsections, as git does. An
        // empty subsection, `[credential ""]`, is a pattern too.
        let pattern = header.subsection_name();
        // What the pattern gives: `Normalized` matches the same way for every entry, while a
        // pattern that does not normalize is given to the fallback again for each entry, as git
        // does, because the fallback may look at what earlier entries set.
        enum Pattern<'a> {
            None,
            Normalized(Specificity),
            Partial(&'a BStr),
        }
        let pattern = match pattern {
            None => Pattern::None,
            Some(pattern) => match normalize(pattern, true) {
                Some(normalized) => match url.and_then(|url| match_urls(url, &normalized)) {
                    Some(specificity) => Pattern::Normalized(specificity),
                    None => continue,
                },
                None if fallback.is_some() => Pattern::Partial(pattern),
                None => continue,
            },
        };
        for Entry { key, value } in entries(&found)? {
            // gix writes variables to sections without a pattern only.
            let var = |name: &str| std::env::var_os(name);
            if header.subsection_name().is_none()
                && is_variable(found.meta(), (section, None), &key, value.as_ref(), &var)
            {
                continue;
            }
            let matched = match pattern {
                Pattern::None => Specificity::default(),
                Pattern::Normalized(specificity) => specificity,
                Pattern::Partial(pattern) => {
                    let matches = fallback.as_mut().is_some_and(|fallback| fallback(pattern));
                    if !matches {
                        continue;
                    }
                    Specificity::default()
                }
            };
            match vars.get_mut(&key) {
                Some(existing) => {
                    if select.compare(&matched, existing) == Ordering::Less {
                        continue;
                    }
                    *existing = matched;
                }
                None => {
                    vars.insert(key.clone(), matched);
                }
            }
            collect(&key, value.as_ref().map(|value| value.as_bstr()))?;
        }
    }
    Ok(())
}

/// The fields of a credential read from a URL that may be partial: git's
/// `credential_from_potentially_partial_url`. A missing part is `None`.
///
/// There is no `Debug`, as it has a password.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct PartialCredential {
    pub(crate) protocol: Option<BString>,
    pub(crate) host: Option<BString>,
    pub(crate) path: Option<BString>,
    pub(crate) username: Option<BString>,
    pub(crate) password: Option<BString>,
}

/// Percent-decode `url`: git's `url_decode_mem`.
///
/// Like git, this copies everything before the first `:` as it is, and decodes only from the
/// `:` on (it was written to skip a protocol). It leaves `%00` and invalid escapes as they are,
/// and stops at a NUL.
fn url_decode_mem(url: &[u8]) -> BString {
    let mut out = BString::default();
    let mut q = url;
    if let Some(colon) = url.find_byte(b':')
        && colon > 0
    {
        out.extend_from_slice(&url[..colon]);
        q = &url[colon..];
    }
    // git's `url_decode_internal` without a stop set and without decoding `+`.
    let mut i = 0;
    while i < q.len() {
        let c = q[i];
        if c == 0 {
            break;
        }
        if c == b'%'
            && q.len() - i >= 3
            && let Some(value) = hex2chr(&q[i + 1..])
            && value > 0
        {
            out.push(value);
            i += 3;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

/// How [`percent_encode`] encodes: git's `strbuf_add_percentencode` flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Encode {
    /// No flag: the characters of `URL_UNSAFE_CHARS`, controls and bytes from 0x7f on.
    Path,
    /// `STRBUF_ENCODE_SLASH`: as `Path`, and `/`.
    User,
    /// `STRBUF_ENCODE_HOST_AND_PORT`: all but letters, digits and `-.:[]`.
    HostAndPort,
}

/// Append `src` to `out`, percent-encoded as git's `strbuf_add_percentencode` encodes it.
pub(crate) fn percent_encode(out: &mut BString, src: &[u8], encode: Encode) {
    const URL_UNSAFE_CHARS: &[u8] = b" <>\"%{}|\\^`:?#[]@!$&'()*+,;=";
    for &ch in c_str(src.as_bstr()) {
        let escape = ch <= 0x1f
            || ch >= 0x7f
            || match encode {
                Encode::HostAndPort => !ch.is_ascii_alphanumeric() && !b"-.:[]".contains(&ch),
                Encode::User => ch == b'/' || URL_UNSAFE_CHARS.contains(&ch),
                Encode::Path => URL_UNSAFE_CHARS.contains(&ch),
            };
        if escape {
            out.extend_from_slice(format!("%{ch:02X}").as_bytes());
        } else {
            out.push(ch);
        }
    }
}

/// Read a credential from a URL that may be partial: git's `credential_from_url_1` with
/// `allow_partial_url`, which is `credential_from_potentially_partial_url`.
///
/// Any of `<protocol>://`, `<user>[:<password>]@`, the host, and `/<path>` may be missing;
/// `https://` gives only the protocol, `example.com` only the host, and `/git` only the path. An
/// empty host is missing. The path has leading and trailing `/` removed. Returns `None` where git
/// warns and skips the pattern: when a component, the password included, has a newline.
pub(crate) fn partial_credential(url: &BStr) -> Option<PartialCredential> {
    let url = c_str(url);
    let mut out = PartialCredential::default();

    // One of `proto://<host>/...`, `proto://<user>@<host>/...` and
    // `proto://<user>:<pass>@<host>/...`, where every part may be missing.
    let proto_end = url.find(b"://");
    let cp = proto_end.map_or(0, |end| end + 3);
    let at = url[cp..].find_byte(b'@').map(|i| cp + i);
    let colon = url[cp..].find_byte(b':').map(|i| cp + i);
    // A query or fragment marker before the slash ends the host too.
    let slash = cp + cspan(&url[cp..], b"/?#");

    let host = match at {
        Some(at) if at < slash => {
            match colon {
                Some(colon) if colon < at => {
                    out.username = Some(url_decode_mem(&url[cp..colon]));
                    out.password = Some(url_decode_mem(&url[colon + 1..at]));
                }
                _ => out.username = Some(url_decode_mem(&url[cp..at])),
            }
            at + 1
        }
        _ => cp,
    };

    if let Some(end) = proto_end
        && end > 0
    {
        out.protocol = Some(url[..end].into());
    }
    if slash > host {
        out.host = Some(url_decode_mem(&url[host..slash]));
    }
    // Trim leading and trailing slashes from the path, keeping at least one character.
    let path = &url[slash + span(&url[slash..], |b| b == b'/')..];
    if !path.is_empty() {
        let mut decoded = url_decode_mem(path);
        while decoded.len() > 1 && decoded.ends_with(b"/") {
            decoded.pop();
        }
        out.path = Some(decoded);
    }

    // git's `check_url_component`.
    let components = [
        &out.username,
        &out.password,
        &out.protocol,
        &out.host,
        &out.path,
    ];
    if components.iter().any(|component| {
        component
            .as_ref()
            .is_some_and(|value| value.contains(&b'\n'))
    }) {
        return None;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(url: &str) -> Option<String> {
        normalize(url.as_bytes().as_bstr(), false).map(|url| url.as_bstr().to_string())
    }

    fn norm_bytes(url: &[u8]) -> Option<BString> {
        normalize(url.as_bstr(), false).map(|url| url.as_bstr().to_owned())
    }

    fn normalizable(url: &str) -> bool {
        norm(url).is_some()
    }

    fn check(url: &str, expected: &str) {
        assert_eq!(norm(url).as_deref(), Some(expected), "{url}");
    }

    // The cases of git's t/unit-tests/u-urlmatch-normalization.c (formerly t0110) for
    // `url_normalize`. Its `url_parse` cases have no counterpart here.

    #[test]
    fn normalization_scheme() {
        for (url, ok) in [
            ("", false),
            ("_", false),
            ("scheme", false),
            ("scheme:", false),
            ("scheme:/", false),
            ("scheme://", false),
            ("file", false),
            ("file:", false),
            ("file:/", false),
            ("file://", true),
            ("://acme.co", false),
            ("x_test://acme.co", false),
            ("-test://acme.co", false),
            ("0test://acme.co", false),
            ("+test://acme.co", false),
            (".test://acme.co", false),
            ("schem%6e://", false),
            ("x-Test+v1.0://acme.co", true),
        ] {
            assert_eq!(normalizable(url), ok, "{url}");
        }
        check("AbCdeF://x.Y", "abcdef://x.y/");
    }

    #[test]
    fn normalization_authority() {
        for (url, ok) in [
            ("scheme://user:pass@", false),
            ("scheme://?", false),
            ("scheme://#", false),
            ("scheme:///", false),
            ("scheme://:", false),
            ("scheme://:555", false),
            ("file://user:pass@", true),
            ("file://?", true),
            ("file://#", true),
            ("file:///", true),
            ("file://:", true),
            ("file://:555", false),
            ("scheme://user:pass@host", true),
            ("scheme://@host", true),
            ("scheme://%00@host", true),
            ("scheme://%%@host", false),
            ("scheme://host_", true),
            ("scheme://user:pass@host/", true),
            ("scheme://@host/", true),
            ("scheme://host/", true),
            ("scheme://host?x", true),
            ("scheme://host#x", true),
            ("scheme://host/@", true),
            ("scheme://host?@x", true),
            ("scheme://host#@x", true),
            ("scheme://[::1]", true),
            ("scheme://[::1]/", true),
            ("scheme://hos%41/", false),
            ("scheme://[invalid....:/", true),
            ("scheme://invalid....:]/", true),
            ("scheme://invalid....:[/", false),
            ("scheme://invalid....:[", false),
        ] {
            assert_eq!(normalizable(url), ok, "{url}");
        }
    }

    #[test]
    fn normalization_port() {
        for (url, ok) in [
            ("xyz://q@some.host:", true),
            ("xyz://q@some.host:456/", true),
            ("xyz://q@some.host:0", false),
            ("xyz://q@some.host:0000000", false),
            ("xyz://q@some.host:0000001?", true),
            ("xyz://q@some.host:065535#", true),
            ("xyz://q@some.host:65535", true),
            ("xyz://q@some.host:65536", false),
            ("xyz://q@some.host:99999", false),
            ("xyz://q@some.host:100000", false),
            ("xyz://q@some.host:100001", false),
            ("http://q@some.host:80", true),
            ("https://q@some.host:443", true),
            ("http://q@some.host:80/", true),
            ("https://q@some.host:443?", true),
            ("http://q@:8008", false),
            ("http://:8080", false),
            ("http://:", false),
            ("xyz://q@some.host:456/", true),
            ("xyz://[::1]:456/", true),
            ("xyz://[::1]:/", true),
            ("xyz://[::1]:000/", false),
            ("xyz://[::1]:0%300/", false),
            ("xyz://[::1]:0x80/", false),
            ("xyz://[::1]:4294967297/", false),
            ("xyz://[::1]:030f/", false),
        ] {
            assert_eq!(normalizable(url), ok, "{url}");
        }
    }

    #[test]
    fn normalization_port_normalization() {
        check("http://x:800", "http://x:800/");
        check("http://x:0800", "http://x:800/");
        check("http://x:00000800", "http://x:800/");
        check("http://x:065535", "http://x:65535/");
        check("http://x:1", "http://x:1/");
        check("http://x:80", "http://x/");
        check("http://x:080", "http://x/");
        check("http://x:000000080", "http://x/");
        check("https://x:443", "https://x/");
        check("https://x:0443", "https://x/");
        check("https://x:000000443", "https://x/");
    }

    #[test]
    fn normalization_general_escape() {
        assert!(!normalizable("http://x.y?%fg"));
        check("X://W/%7e%41^%3a", "x://w/~A%5E%3A");
        check("X://W/:/?#[]@", "x://w/:/?#[]@");
        check("X://W/$&()*+,;=", "x://w/$&()*+,;=");
        check("X://W/'", "x://w/'");
        check("X://W?!", "x://w/?!");
    }

    #[test]
    fn normalization_high_bit() {
        let cases: [(&[u8], &str); 10] = [
            (
                b"x://q/\x01\x02\x03\x04\x05\x06\x07\x08\x0e\x0f\x10\x11\x12",
                "x://q/%01%02%03%04%05%06%07%08%0E%0F%10%11%12",
            ),
            (
                b"x://q/\x13\x14\x15\x16\x17\x18\x19\x1b\x1c\x1d\x1e\x1f\x7f",
                "x://q/%13%14%15%16%17%18%19%1B%1C%1D%1E%1F%7F",
            ),
            (
                b"x://q/\x80\x81\x82\x83\x84\x85\x86\x87\x88\x89\x8a\x8b\x8c\x8d\x8e\x8f",
                "x://q/%80%81%82%83%84%85%86%87%88%89%8A%8B%8C%8D%8E%8F",
            ),
            (
                b"x://q/\x90\x91\x92\x93\x94\x95\x96\x97\x98\x99\x9a\x9b\x9c\x9d\x9e\x9f",
                "x://q/%90%91%92%93%94%95%96%97%98%99%9A%9B%9C%9D%9E%9F",
            ),
            (
                b"x://q/\xa0\xa1\xa2\xa3\xa4\xa5\xa6\xa7\xa8\xa9\xaa\xab\xac\xad\xae\xaf",
                "x://q/%A0%A1%A2%A3%A4%A5%A6%A7%A8%A9%AA%AB%AC%AD%AE%AF",
            ),
            (
                b"x://q/\xb0\xb1\xb2\xb3\xb4\xb5\xb6\xb7\xb8\xb9\xba\xbb\xbc\xbd\xbe\xbf",
                "x://q/%B0%B1%B2%B3%B4%B5%B6%B7%B8%B9%BA%BB%BC%BD%BE%BF",
            ),
            (
                b"x://q/\xc0\xc1\xc2\xc3\xc4\xc5\xc6\xc7\xc8\xc9\xca\xcb\xcc\xcd\xce\xcf",
                "x://q/%C0%C1%C2%C3%C4%C5%C6%C7%C8%C9%CA%CB%CC%CD%CE%CF",
            ),
            (
                b"x://q/\xd0\xd1\xd2\xd3\xd4\xd5\xd6\xd7\xd8\xd9\xda\xdb\xdc\xdd\xde\xdf",
                "x://q/%D0%D1%D2%D3%D4%D5%D6%D7%D8%D9%DA%DB%DC%DD%DE%DF",
            ),
            (
                b"x://q/\xe0\xe1\xe2\xe3\xe4\xe5\xe6\xe7\xe8\xe9\xea\xeb\xec\xed\xee\xef",
                "x://q/%E0%E1%E2%E3%E4%E5%E6%E7%E8%E9%EA%EB%EC%ED%EE%EF",
            ),
            (
                b"x://q/\xf0\xf1\xf2\xf3\xf4\xf5\xf6\xf7\xf8\xf9\xfa\xfb\xfc\xfd\xfe\xff",
                "x://q/%F0%F1%F2%F3%F4%F5%F6%F7%F8%F9%FA%FB%FC%FD%FE%FF",
            ),
        ];
        for (url, expected) in cases {
            assert_eq!(norm_bytes(url), Some(BString::from(expected)), "{expected}");
        }
    }

    #[test]
    fn normalization_utf8_escape() {
        assert_eq!(
            norm_bytes(
                b"x://q/\xc2\x80\xdf\xbf\xe0\xa0\x80\xef\xbf\xbd\xf0\x90\x80\x80\xf0\xaf\xbf\xbd"
            ),
            Some(BString::from(
                "x://q/%C2%80%DF%BF%E0%A0%80%EF%BF%BD%F0%90%80%80%F0%AF%BF%BD"
            ))
        );
    }

    #[test]
    fn normalization_username_pass() {
        check("x://%41%62(^):%70+d@foo", "x://Ab(%5E):p+d@foo/");
    }

    #[test]
    fn normalization_length() {
        for (url, len) in [
            ("Http://%4d%65:%4d^%70@The.Host", 25),
            ("http://%41:%42@x.y/%61/", 17),
            ("http://@x.y/^", 15),
        ] {
            assert_eq!(norm(url).map(|url| url.len()), Some(len), "{url}");
        }
    }

    #[test]
    fn normalization_dots() {
        check("x://y/.", "x://y/");
        check("x://y/./", "x://y/");
        check("x://y/a/.", "x://y/a");
        check("x://y/a/./", "x://y/a/");
        check("x://y/.?", "x://y/?");
        check("x://y/./?", "x://y/?");
        check("x://y/a/.?", "x://y/a?");
        check("x://y/a/./?", "x://y/a/?");
        check("x://y/a/./b/.././../c", "x://y/c");
        check("x://y/a/./b/../.././c/", "x://y/c/");
        check("x://y/a/./b/.././../c/././.././.", "x://y/");
        assert!(!normalizable("x://y/a/./b/.././../c/././.././.."));
        check("x://y/a/./?/././..", "x://y/a/?/././..");
        check("x://y/%2e/", "x://y/");
        check("x://y/%2E/", "x://y/");
        check("x://y/a/%2e./", "x://y/");
        check("x://y/b/.%2E/", "x://y/");
        check("x://y/c/%2e%2E/", "x://y/");
    }

    /// `http://@foo` has an empty user name and no password; `http://foo` has neither, so the two
    /// are not equivalent.
    #[test]
    fn normalization_equivalents() {
        for (a, b, equal) in [
            ("httP://x", "Http://X/", true),
            (
                "Http://%4d%65:%4d^%70@The.Host",
                "hTTP://Me:%4D^p@the.HOST:80/",
                true,
            ),
            ("https://@x.y/^", "httpS://x.y:443/^", false),
            ("https://@x.y/^", "httpS://@x.y:0443/^", true),
            ("https://@x.y/^/../abc", "httpS://@x.y:0443/abc", true),
            ("https://@x.y/^/..", "httpS://@x.y:0443/", true),
        ] {
            let (a_norm, b_norm) = (norm(a).expect(a), norm(b).expect(b));
            assert_eq!(a_norm == b_norm, equal, "{a} {b}");
        }
    }

    #[test]
    fn normalization_components() {
        let url = normalize(b"HTTPS://Me:pw@Ex.COM:8443/a/b?q#f".as_bstr(), false).expect("valid");
        assert_eq!(url.as_bstr(), "https://Me:pw@ex.com:8443/a/b?q#f");
        assert_eq!(url.scheme(), b"https");
        assert_eq!(url.user(), b"Me");
        assert_eq!(&url.url[url.passwd_off..][..url.passwd_len], b"pw");
        assert_eq!(url.host(), b"ex.com");
        assert_eq!(url.port(), b"8443");
        assert_eq!(&url.url[url.path_off..][..url.path_len], b"/a/b");
    }

    #[test]
    fn normalization_globs_only_in_patterns() {
        assert_eq!(norm("https://*.example.com"), None);
        assert_eq!(
            normalize(b"https://*.Example.com".as_bstr(), true).map(|url| url.as_bstr().to_owned()),
            Some(BString::from("https://*.example.com/"))
        );
    }

    /// How `pattern` matches `url`, as `git config --get-urlmatch` decides it.
    fn matching(pattern: &str, url: &str) -> Option<Specificity> {
        let url = normalize(url.as_bytes().as_bstr(), false).expect("valid URL");
        let pattern = normalize(pattern.as_bytes().as_bstr(), true).expect("valid pattern");
        match_urls(&url, &pattern)
    }

    fn spec(hostmatch_len: usize, pathmatch_len: usize, user_matched: bool) -> Specificity {
        Specificity {
            hostmatch_len,
            pathmatch_len,
            user_matched,
        }
    }

    #[test]
    fn match_path_prefix_on_slash_boundaries() {
        let url = "https://h.example/grp/r.git";
        assert_eq!(matching("https://h.example", url), Some(spec(9, 1, false)));
        assert_eq!(matching("https://h.example/", url), Some(spec(9, 1, false)));
        assert_eq!(
            matching("https://h.example/grp", url),
            Some(spec(9, 5, false))
        );
        assert_eq!(
            matching("https://h.example/grp/", url),
            Some(spec(9, 5, false))
        );
        assert_eq!(
            matching("https://h.example/grp/r.git", url),
            Some(spec(9, 11, false))
        );
        assert_eq!(matching("https://h.example/gr", url), None);
        assert_eq!(matching("https://h.example/grp/r", url), None);
        assert_eq!(matching("https://h.example/GRP", url), None);
        assert_eq!(matching("https://h.example/grp/r.git/x", url), None);
    }

    #[test]
    fn match_scheme_host_and_globs() {
        let url = "https://git.h.example/r";
        assert_eq!(matching("http://git.h.example", url), None);
        assert_eq!(
            matching("https://GIT.h.example", url),
            Some(spec(13, 1, false))
        );
        assert_eq!(
            matching("https://*.h.example", url),
            Some(spec(11, 1, false))
        );
        assert_eq!(
            matching("https://*.*.example", url),
            Some(spec(11, 1, false))
        );
        assert_eq!(matching("https://*.example", url), None);
        assert_eq!(matching("https://h.example", url), None);
        assert_eq!(matching("https://git.h.example.org", url), None);
        assert_eq!(matching("https://g*.h.example", url), None);
    }

    #[test]
    fn match_ports() {
        // Explicit default ports are dropped on both sides.
        assert_eq!(
            matching("https://h.example:443", "https://h.example/r"),
            Some(spec(9, 1, false))
        );
        assert_eq!(
            matching("https://h.example", "https://h.example:443/r"),
            Some(spec(9, 1, false))
        );
        // Other ports must be the same.
        assert_eq!(
            matching("http://127.0.0.1", "http://127.0.0.1:18442/r"),
            None
        );
        assert_eq!(
            matching("http://127.0.0.1:18442", "http://127.0.0.1/r"),
            None
        );
        assert_eq!(
            matching("http://127.0.0.1:018442", "http://127.0.0.1:18442/r"),
            Some(spec(9, 1, false))
        );
        assert_eq!(
            matching("http://h.example:8080", "https://h.example:8080/"),
            None
        );
    }

    #[test]
    fn match_user_names() {
        let url = "https://alice@h.example/r";
        assert_eq!(matching("https://h.example", url), Some(spec(9, 1, false)));
        assert_eq!(
            matching("https://alice@h.example", url),
            Some(spec(9, 1, true))
        );
        assert_eq!(matching("https://bob@h.example", url), None);
        assert_eq!(matching("https://Alice@h.example", url), None);
        assert_eq!(
            matching("https://alice@h.example", "https://h.example/r"),
            None
        );
        // An empty user name in the pattern only matches an empty one.
        assert_eq!(matching("https://@h.example", url), None);
        assert_eq!(
            matching("https://@h.example", "https://@h.example/r"),
            Some(spec(9, 1, true))
        );
        // The password plays no part.
        assert_eq!(
            matching("https://alice:x@h.example", "https://alice:y@h.example/r"),
            Some(spec(9, 1, true))
        );
    }

    #[test]
    fn match_order_of_specificity() {
        let longer_host = spec(10, 1, false);
        let longer_path = spec(9, 20, true);
        assert_eq!(cmp_matches(&longer_host, &longer_path), Ordering::Greater);
        assert_eq!(
            cmp_matches(&spec(9, 5, false), &spec(9, 1, true)),
            Ordering::Greater
        );
        assert_eq!(
            cmp_matches(&spec(9, 5, false), &spec(9, 5, true)),
            Ordering::Less
        );
        assert_eq!(
            cmp_matches(&spec(9, 5, true), &spec(9, 5, true)),
            Ordering::Equal
        );
        assert_eq!(
            Select::All.compare(&spec(0, 0, false), &longer_host),
            Ordering::Equal
        );
    }

    fn config(text: &str) -> gix::config::File {
        gix::config::File::try_from(text).expect("valid configuration")
    }

    /// The `(key, value)` pairs `scan` passes on, with `<none>` for a value without `=`.
    fn scanned(
        config: &gix::config::File,
        section: &str,
        url: &str,
        select: Select,
    ) -> Vec<String> {
        let url = normalize(url.as_bytes().as_bstr(), false).expect("valid URL");
        let mut out = Vec::new();
        scan(
            config,
            section,
            Some(&url),
            select,
            None,
            &mut |key, value| {
                let value = value.map_or_else(|| "<none>".to_owned(), ToString::to_string);
                out.push(format!("{key}={value}"));
                Ok(())
            },
        )
        .expect("no error");
        out
    }

    const URL: &str = "https://h.example/grp/r.git";

    #[test]
    fn scan_general_then_specific_gives_both() {
        let config = config(
            "[http]\n\textraHeader = A: 1\n[http \"https://h.example\"]\n\textraHeader = B: 2\n",
        );
        assert_eq!(
            scanned(&config, "http", URL, Select::MostSpecific),
            ["extraheader=A: 1", "extraheader=B: 2"]
        );
    }

    #[test]
    fn scan_specific_then_general_gives_only_the_specific() {
        let config = config(
            "[http \"https://h.example\"]\n\textraHeader = B: 2\n[http]\n\textraHeader = A: 1\n",
        );
        assert_eq!(
            scanned(&config, "http", URL, Select::MostSpecific),
            ["extraheader=B: 2"]
        );
        assert_eq!(
            scanned(&config, "http", URL, Select::All),
            ["extraheader=B: 2", "extraheader=A: 1"]
        );
    }

    #[test]
    fn scan_shorter_then_longer_patterns() {
        let shorter_first = config(
            "[http \"https://h.example/grp\"]\n\textraHeader = A\n\
             [http \"https://h.example/grp/r.git\"]\n\textraHeader = B\n",
        );
        assert_eq!(
            scanned(&shorter_first, "http", URL, Select::MostSpecific),
            ["extraheader=A", "extraheader=B"]
        );
        let longer_first = config(
            "[http \"https://h.example/grp/r.git\"]\n\textraHeader = B\n\
             [http \"https://h.example/grp\"]\n\textraHeader = A\n",
        );
        assert_eq!(
            scanned(&longer_first, "http", URL, Select::MostSpecific),
            ["extraheader=B"]
        );
        // Equal specificity is accepted again.
        let same = config(
            "[http \"https://h.example/grp\"]\n\textraHeader = A\n\
             [http \"https://h.example/grp/\"]\n\textraHeader = B\n",
        );
        assert_eq!(
            scanned(&same, "http", URL, Select::MostSpecific),
            ["extraheader=A", "extraheader=B"]
        );
    }

    #[test]
    fn scan_keeps_a_match_per_key() {
        let config = config(
            "[http \"https://h.example/grp\"]\n\tfollowRedirects = false\n\
             [HTTP]\n\tExtraHeader = A\n\tfollowRedirects = true\n\
             [http \"https://other.example\"]\n\textraHeader = X\n\
             [http \"https://h.example/gr\"]\n\textraHeader = Y\n\
             [http]\n\tfollowRedirects\n",
        );
        assert_eq!(
            scanned(&config, "http", URL, Select::MostSpecific),
            ["followredirects=false", "extraheader=A"]
        );
        assert_eq!(
            scanned(&config, "http", URL, Select::All),
            [
                "followredirects=false",
                "extraheader=A",
                "followredirects=true",
                "followredirects=<none>"
            ]
        );
    }

    #[test]
    fn scan_values_without_equals_and_case() {
        let upper = config("[http \"HTTPS://H.example\"]\n\textraHeader\n\textraHeader =\n");
        assert_eq!(
            scanned(&upper, "http", URL, Select::MostSpecific),
            ["extraheader=<none>", "extraheader="]
        );
        // Subsection names in quotes keep their case, and the path is case-sensitive.
        let quoted = config("[http \"https://h.example/GRP\"]\n\textraHeader = A\n");
        assert!(scanned(&quoted, "http", URL, Select::MostSpecific).is_empty());
        assert!(scanned(&quoted, "https", URL, Select::MostSpecific).is_empty());
    }

    #[test]
    fn scan_lowercases_legacy_subsections() {
        // A legacy subsection cannot hold `://`, but it can hold a partial URL.
        let config = config("[credential.H.example]\n\thelper = a\n");
        let url = normalize(URL.as_bytes().as_bstr(), false).expect("valid URL");
        let mut asked = Vec::new();
        let mut fallback = |pattern: &BStr| {
            asked.push(pattern.to_string());
            true
        };
        let mut helpers = Vec::new();
        scan(
            &config,
            "credential",
            Some(&url),
            Select::All,
            Some(&mut fallback),
            &mut |key, value| {
                helpers.push(format!("{key}={}", value.expect("a value")));
                Ok(())
            },
        )
        .expect("no error");
        assert_eq!(asked, ["h.example"]);
        assert_eq!(helpers, ["helper=a"]);
    }

    #[test]
    fn scan_calls_the_fallback_only_for_patterns_that_do_not_normalize() {
        let config = config(
            "[credential \"https://h.example\"]\n\thelper = a\n\
             [credential \"h.example\"]\n\thelper = b\n\
             [credential \"alice@h.example\"]\n\thelper = c\n\
             [credential \"https://other.example\"]\n\thelper = d\n\
             [credential \"\"]\n\thelper = e\n\
             [credential]\n\thelper = f\n",
        );
        let url = normalize(URL.as_bytes().as_bstr(), false).expect("valid URL");
        let mut asked = Vec::new();
        let mut fallback = |pattern: &BStr| {
            asked.push(pattern.to_string());
            pattern != "alice@h.example"
        };
        let mut helpers = Vec::new();
        scan(
            &config,
            "credential",
            Some(&url),
            Select::All,
            Some(&mut fallback),
            &mut |key, value| {
                helpers.push(format!("{key}={}", value.expect("a value")));
                Ok(())
            },
        )
        .expect("no error");
        assert_eq!(asked, ["h.example", "alice@h.example", ""]);
        assert_eq!(helpers, ["helper=a", "helper=b", "helper=e", "helper=f"]);

        // Without a fallback, such patterns do not match.
        assert_eq!(
            scanned(&config, "credential", URL, Select::All),
            ["helper=a", "helper=f"]
        );
    }

    /// git asks the fallback before each entry, and it sees what earlier entries set: here the
    /// `username` of the partial-URL section stops its own `helper` from matching.
    #[test]
    fn scan_asks_the_fallback_for_each_entry() {
        use std::cell::RefCell;

        let config = config(
            "[credential]\n\tusername = alice\n\
             [credential \"alice@h.example\"]\n\tusername = bob\n\thelper = x\n",
        );
        let url = normalize(b"https://h.example/".as_bstr(), false).expect("valid URL");
        let username: RefCell<Option<BString>> = RefCell::new(None);
        let mut asked = 0;
        let mut fallback = |pattern: &BStr| {
            asked += 1;
            let want = partial_credential(pattern).expect("readable");
            want.username.is_none() || want.username == *username.borrow()
        };
        let mut collected = Vec::new();
        scan(
            &config,
            "credential",
            Some(&url),
            Select::All,
            Some(&mut fallback),
            &mut |key, value| {
                let value = value.expect("a value");
                if key == "username" {
                    *username.borrow_mut() = Some(value.to_owned());
                }
                collected.push(format!("{key}={value}"));
                Ok(())
            },
        )
        .expect("no error");
        assert_eq!(asked, 2);
        assert_eq!(collected, ["username=alice", "username=bob"]);
    }

    #[test]
    fn scan_stops_at_the_first_error() {
        let config = config("[http]\n\ta = 1\n\tb = 2\n\tc = 3\n");
        let url = normalize(URL.as_bytes().as_bstr(), false).expect("valid URL");
        let mut seen = Vec::new();
        let result = scan(
            &config,
            "http",
            Some(&url),
            Select::MostSpecific,
            None,
            &mut |key, _| {
                seen.push(key.to_owned());
                if key == "b" {
                    Err("bad b".into())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(result, Err("bad b".to_owned()));
        assert_eq!(seen, ["a", "b"]);
    }

    #[test]
    fn scan_skips_untrusted_sections() {
        use gix::config::file::Metadata;

        let mut config = config("[http]\n\textraHeader = A\n");
        let untrusted = gix::config::File::from_bytes_no_includes(
            b"[http]\n\textraHeader = U\n[http \"https://h.example\"]\n\textraHeader = V\n",
            Metadata {
                path: None,
                source: gix::config::Source::Local,
                level: 0,
                trust: gix::sec::Trust::Reduced,
            },
            Default::default(),
        )
        .expect("valid configuration");
        config.append(untrusted).expect("appended");
        let trusted = gix::config::File::try_from("[http]\n\textraHeader = B\n").expect("valid");
        config.append(trusted).expect("appended");
        assert_eq!(
            scanned(&config, "http", URL, Select::MostSpecific),
            ["extraheader=A", "extraheader=B"]
        );
    }

    fn partial(url: &str) -> Option<PartialCredential> {
        partial_credential(url.as_bytes().as_bstr())
    }

    fn cred(
        protocol: Option<&str>,
        host: Option<&str>,
        path: Option<&str>,
        username: Option<&str>,
    ) -> PartialCredential {
        PartialCredential {
            protocol: protocol.map(Into::into),
            host: host.map(Into::into),
            path: path.map(Into::into),
            username: username.map(Into::into),
            password: None,
        }
    }

    /// `found` may have a password, which is not compared.
    #[track_caller]
    fn same(found: Option<PartialCredential>, expected: Option<PartialCredential>) {
        let fields = |found: Option<PartialCredential>| {
            found.map(|found| (found.protocol, found.host, found.path, found.username))
        };
        assert_eq!(fields(found), fields(expected));
    }

    #[test]
    fn partial_credential_fields() {
        same(
            partial("h.example:8080"),
            Some(cred(None, Some("h.example:8080"), None, None)),
        );
        same(
            partial("alice@h.example"),
            Some(cred(None, Some("h.example"), None, Some("alice"))),
        );
        same(
            partial("https://h.example/grp/r.git/"),
            Some(cred(
                Some("https"),
                Some("h.example"),
                Some("grp/r.git"),
                None,
            )),
        );
        same(
            partial("https://"),
            Some(cred(Some("https"), None, None, None)),
        );
        same(partial("/git"), Some(cred(None, None, Some("git"), None)));
        same(partial(""), Some(PartialCredential::default()));
        same(
            partial("cert:///p/c.pem"),
            Some(cred(Some("cert"), None, Some("p/c.pem"), None)),
        );
        same(
            partial("https://a%40b:pw@h.example//x//"),
            Some(cred(
                Some("https"),
                Some("h.example"),
                Some("x"),
                Some("a@b"),
            )),
        );
        same(
            partial("@h.example"),
            Some(cred(None, Some("h.example"), None, Some(""))),
        );
        same(
            partial("://h.example"),
            Some(cred(None, Some("h.example"), None, None)),
        );
    }

    #[test]
    fn partial_credential_decoding_as_git() {
        // Before the first `:`, `url_decode_mem` copies without decoding.
        same(
            partial("h%41:1%32"),
            Some(cred(None, Some("h%41:12"), None, None)),
        );
        same(partial("h%41"), Some(cred(None, Some("hA"), None, None)));
        // `%00` and invalid escapes stay as they are.
        same(
            partial("/a%00%zz%4"),
            Some(cred(None, None, Some("a%00%zz%4"), None)),
        );
        // The `@` and `:` are found anywhere after the protocol; an `@` after the host ends
        // nothing.
        same(
            partial("h.example/a@b"),
            Some(cred(None, Some("h.example"), Some("a@b"), None)),
        );
        same(
            partial("a@h.example:1"),
            Some(cred(None, Some("h.example:1"), None, Some("a"))),
        );
    }

    #[test]
    fn partial_credential_rejects_newlines() {
        same(partial("h.example/a%0ab"), None);
        same(partial("alice:p%0a@h.example"), None);
        same(partial("a%0a@h.example"), None);
    }
}
