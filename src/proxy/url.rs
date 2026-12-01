//! Parsing and checking of proxy URLs: their canonical form and why an entry is refused.

use super::{redact_unparsable, redact_url, split_scheme, without_ignored_characters};
use crate::error::Error;

pub(super) const PERCENT_ENCODE_HINT_SPECIAL: &str = "not a valid proxy URL; percent-encode `/`, `?`, `#` and `\\` in the password (`%2F`, `%3F`, `%23`, `%5C`)";
const PERCENT_ENCODE_HINT: &str =
    "not a valid proxy URL; percent-encode `/`, `?` and `#` in the password (`%2F`, `%3F`, `%23`)";
const SCHEME_HINT: &str = "not a valid proxy URL; a scheme is followed by `://`";

/// Validates a proxy URL and brings it into the canonical form `reqwest`
/// expects: lowercase scheme and host, default port dropped, trailing `/`.
///
/// Accepts `scheme://[user:pass@]host[:port]` for the supported schemes,
/// and a bare `[user:pass@]host[:port]`, which gets `http://` prepended.
/// An `@` after the host, in a path, query or fragment, is refused.
pub(super) fn canonical_proxy_url(raw: &str) -> Result<String, Error> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(Error::invalid_proxy(
            "(blank entry)",
            "proxy URL is empty; drop blank lines from the list",
        ));
    }

    // An explicit `scheme://` is taken at face value (and its scheme
    // checked below). Anything else (`host:port`, `1.2.3.4:8080`,
    // `user:pass@host:port`) is treated as an HTTP proxy. Trying to parse
    // those directly would misread `host` as a scheme, so do not.
    let has_scheme = raw.contains("://");
    let with_scheme = if has_scheme {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    // Never interpolate `raw` itself into an error message below: it may
    // carry `user:pass@`, and errors must not surface proxy credentials
    // any more than Debug output does. Input the parser rejects goes through
    // `redact_unparsable`, which assumes the worst about where the
    // credentials end; a URL it accepts is shown by `redact_url`.
    let url = reqwest::Url::parse(&with_scheme)
        .ok()
        .filter(reqwest::Url::has_host)
        .ok_or_else(|| {
            Error::invalid_proxy(redact_unparsable(raw), refusal_reason(raw, has_scheme))
        })?;

    // `http:/host:8080:user:pass` has the scheme of a proxy URL and one slash
    // too few, and would be read as a host named `http` that never answers.
    if let Some(name) = scheme_before_one_slash(raw, &url).filter(|_| !has_scheme) {
        return Err(Error::invalid_proxy(
            redact_unparsable(raw),
            scheme_reason(&name),
        ));
    }

    if has_at_after_authority(&with_scheme, url.scheme()) {
        // A user the parser already found is a proxy with credentials, and
        // nothing to encode would change which one.
        let reason = if url.username().is_empty() {
            refusal_reason(raw, has_scheme)
        } else {
            "not a valid proxy URL"
        };

        return Err(Error::invalid_proxy(redact_unparsable(raw), reason));
    }

    check_scheme(url.scheme(), &redact_url(&url))?;
    Ok(url.to_string())
}

/// Whether the entry, as written, holds an `@` after its authority, in a path,
/// query or fragment. Such an entry is credentials the parser read as
/// something else (`user:1234/secret@host` is host `user`, port 1234 and a
/// path), so it never reached the proxy the caller meant. It is decided on
/// the text, not on the parsed URL: normalisation drops the segment that
/// carries the `@` from `user:/secret/@x/../y`. `entry` is the text handed to
/// the parser, so its scheme ends at the first `:`, and `scheme` is the one
/// the parser found there.
fn has_at_after_authority(entry: &str, scheme: &str) -> bool {
    let text = without_ignored_characters(entry);
    let after_scheme = text.split_once(':').map_or("", |(_, rest)| rest);
    // The parser skips the slashes that follow a special scheme and ends the
    // authority at the first of these, a `\` included, so the text is read
    // the same way. Any other scheme has its `//` and nothing more.
    let (rest, delimiters): (&str, &[char]) = if is_special_scheme(scheme) {
        (
            after_scheme.trim_start_matches(['/', '\\']),
            &['/', '?', '#', '\\'],
        )
    } else {
        (
            after_scheme.strip_prefix("//").unwrap_or(after_scheme),
            &['/', '?', '#'],
        )
    };
    let end = rest.find(delimiters);

    #[expect(
        clippy::string_slice,
        reason = "baseline: end is the byte offset of an ASCII delimiter found in rest, so it is a char boundary"
    )]
    end.is_some_and(|end| rest[end..].contains('@'))
}

/// The schemes the URL standard calls special, whose authority ends at a `\`.
fn is_special_scheme(scheme: &str) -> bool {
    matches!(scheme, "http" | "https" | "ftp" | "ws" | "wss" | "file")
}

/// What to tell the caller about an entry that was refused for its spelling:
/// a hint when the entry has a known fix, the bare reason otherwise.
fn refusal_reason(raw: &str, has_scheme: bool) -> &'static str {
    let vendor_spelling = !has_scheme
        && !raw.contains('@')
        && raw.matches(':').count() == 3
        && raw
            .split(':')
            .nth(1)
            .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));

    if vendor_spelling {
        "not a valid proxy URL; write `host:port:user:pass` as `http://user:pass@host:port`"
    } else if !has_scheme && accepted_with_scheme_separator(raw) {
        SCHEME_HINT
    } else if let Some(hint) = delimiter_hint(raw) {
        hint
    } else {
        "not a valid proxy URL"
    }
}

/// Why an entry that starts with a scheme name and one slash is refused: the
/// hint only where writing `://` would be the fix.
fn scheme_reason(name: &str) -> String {
    if is_supported_scheme(name) {
        SCHEME_HINT.to_string()
    } else {
        format!("unsupported proxy scheme `{name}`")
    }
}

/// The name of a supported or special scheme when the entry, which has no
/// `://`, is that name and a `:` followed by a `/` or a `\`: a scheme followed
/// by one slash or a backslash, which the parser reads as a bare host of that
/// name (`http:/1.2.3.4:8080:user:pass`). It is decided on the parsed host, so
/// the name may be written with a character the host mapping drops or folds
/// (U+FEFF, U+00AD, U+200B, full-width letters). `http:8080`,
/// `http:secret@host` and `http-proxy.example:3128` have no slash right after
/// the name, and `ab@http:/x` has a user: they are not this typo.
fn scheme_before_one_slash(raw: &str, url: &reqwest::Url) -> Option<String> {
    let host = url.host_str().unwrap_or_default();
    let named = is_supported_scheme(host) || is_special_scheme(host);
    let bare = url.username().is_empty() && url.password().is_none();
    let text = without_ignored_characters(raw);
    // The `:` is the one right after the name: `http/a:/b` is a host and a
    // path, not this typo.
    let slash = text.split_once(':').is_some_and(|(name, rest)| {
        !name.contains(['/', '\\', '?', '#']) && rest.starts_with(['/', '\\'])
    });

    (named && bare && slash).then(|| host.to_string())
}

/// The schemes the crate accepts.
fn is_supported_scheme(scheme: &str) -> bool {
    matches!(
        scheme,
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    )
}

/// Whether the entry, which has no `://`, starts with a scheme and a single
/// `:` and would be accepted with `://` in its place: `http:host:8080`.
fn accepted_with_scheme_separator(raw: &str) -> bool {
    let text = without_ignored_characters(raw);
    let Some((scheme, rest)) = text.split_once(':') else {
        return false;
    };
    // The schemes the crate accepts; any other would be refused for its
    // scheme with or without the `://`.
    is_supported_scheme(&scheme.to_ascii_lowercase())
        && canonical_proxy_url(&format!("{scheme}://{rest}")).is_ok()
}

/// The hint for an entry that `canonical_proxy_url` would accept if the `/`,
/// `?` and `#` before its last `@` (and `\` for a special scheme) were
/// percent-encoded, which is the fix the hint names. Testing it by accepting
/// the encoded entry keeps the hint off entries that would still be refused,
/// for a port out of range or an unsupported scheme, say. It calls
/// `canonical_proxy_url` again, one level deep: the encoded entry has none of
/// those characters left before its last `@`.
fn delimiter_hint(raw: &str) -> Option<&'static str> {
    let text = without_ignored_characters(raw);
    let (scheme, rest) = split_scheme(&text);
    let special = scheme.is_none_or(|scheme| is_special_scheme(&scheme.to_ascii_lowercase()));
    let delimiters: &[char] = if special {
        &['/', '?', '#', '\\']
    } else {
        &['/', '?', '#']
    };
    let at = rest.rfind('@')?;
    let (userinfo, host) = rest.split_at(at);
    // Slashes right after the scheme are a typo the parser skips, not part of
    // the password; they stay as they are, so the entry is still refused.
    let password_start = userinfo
        .find(|c: char| !matches!(c, '/' | '\\'))
        .unwrap_or(userinfo.len());
    let (slashes, password) = userinfo.split_at(password_start);
    if !password.contains(delimiters) {
        return None;
    }

    let encoded = password
        .replace('/', "%2F")
        .replace('?', "%3F")
        .replace('#', "%23");
    let encoded = if special {
        encoded.replace('\\', "%5C")
    } else {
        encoded
    };
    let fixed = match scheme {
        Some(scheme) => format!("{scheme}://{slashes}{encoded}{host}"),
        None => format!("{slashes}{encoded}{host}"),
    };

    canonical_proxy_url(&fixed).ok()?;

    Some(if special {
        PERCENT_ENCODE_HINT_SPECIAL
    } else {
        PERCENT_ENCODE_HINT
    })
}

fn check_scheme(scheme: &str, shown: &str) -> Result<(), Error> {
    match scheme {
        "http" | "https" => Ok(()),
        "socks4" | "socks4a" | "socks5" | "socks5h" => {
            if cfg!(feature = "socks") {
                Ok(())
            } else {
                Err(Error::invalid_proxy(
                    shown,
                    "SOCKS proxies need the `socks` feature of reqwest-rotate",
                ))
            }
        }
        other => Err(Error::invalid_proxy(
            shown,
            format!("unsupported proxy scheme `{other}`"),
        )),
    }
}
