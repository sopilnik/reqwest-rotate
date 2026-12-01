//! Round-robin proxy rotation with a cooldown for proxies that recently
//! failed.

mod url;

use std::collections::HashSet;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use self::url::canonical_proxy_url;
use crate::error::Error;

/// A pool of proxy URLs rotated round-robin, with a cooldown applied to
/// proxies that were recently marked bad (e.g. after a connect failure or a
/// `407` response from the proxy itself).
///
/// URLs are validated and canonicalised on construction: a bare
/// `host:port` becomes `http://host:port/`, scheme and host are lowercased,
/// default ports are dropped, duplicates (after canonicalisation) are
/// removed, and SOCKS schemes are rejected unless the `socks` feature is
/// enabled. [`pick`](Self::pick), [`as_slice`](Self::as_slice) and
/// [`iter`](Self::iter) return the canonical form;
/// [`mark_bad`](Self::mark_bad), [`mark_good`](Self::mark_good) and
/// [`in_cooldown`](Self::in_cooldown) accept either form.
///
/// All state lives behind an internal mutex that is never held across an
/// `.await`, so a single `ProxyList` can be used concurrently from many
/// tasks. Its `Debug` output hides proxy credentials.
///
/// # Examples
///
/// ```
/// use reqwest_rotate::ProxyList;
///
/// let proxies = ProxyList::new([
///     "http://proxy-a.example:8080",
///     "proxy-b.example:8080", // no scheme: treated as http://
/// ])
/// .unwrap();
///
/// assert_eq!(proxies.pick(), Some("http://proxy-a.example:8080/"));
/// assert_eq!(proxies.pick(), Some("http://proxy-b.example:8080/"));
/// assert_eq!(proxies.pick(), Some("http://proxy-a.example:8080/"));
/// ```
pub struct ProxyList {
    proxies: Vec<String>,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    next_index: usize,
    /// `bad_until[i]` is the end of proxy `i`'s cooldown, if it is in one.
    bad_until: Vec<Option<Instant>>,
}

impl ProxyList {
    /// Builds a proxy list from proxy URLs such as
    /// `"http://user:pass@host:port"`. An empty iterator is valid and means
    /// "no proxies": [`pick`](Self::pick) then always returns `None`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidProxy`] if an entry is blank, cannot be
    /// parsed as a URL, or uses an unsupported scheme.
    ///
    /// # Examples
    ///
    /// ```
    /// use reqwest_rotate::ProxyList;
    ///
    /// let empty = ProxyList::new(Vec::<String>::new()).unwrap();
    /// assert!(empty.is_empty());
    /// assert_eq!(empty.pick(), None);
    /// ```
    pub fn new<I, S>(proxies: I) -> Result<Self, Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut canonical: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for proxy in proxies {
            let url = canonical_proxy_url(proxy.as_ref())?;
            // Order is the rotation order, so the Vec stays; the set only
            // answers "have I taken this one already" in O(1) instead of
            // scanning.
            if seen.insert(url.clone()) {
                canonical.push(url);
            }
        }
        let bad_until = vec![None; canonical.len()];
        Ok(Self {
            proxies: canonical,
            state: Mutex::new(State {
                next_index: 0,
                bad_until,
            }),
        })
    }

    /// Returns `true` if no proxies were configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.proxies.is_empty()
    }

    /// Number of configured (distinct) proxies, regardless of cooldown state.
    #[must_use]
    pub fn len(&self) -> usize {
        self.proxies.len()
    }

    /// All configured proxy URLs, canonicalised, in rotation order.
    /// Prefer [`iter`](Self::iter); this stays available until 1.0.
    ///
    /// The URLs keep any `user:password@`, since that is what the client
    /// connects with; strip it before you log or print one, or use
    /// [`iter_redacted`](Self::iter_redacted) instead.
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.proxies
    }

    /// All configured proxy URLs, canonicalised, in rotation order.
    ///
    /// The URLs keep any `user:password@`, since that is what the client
    /// connects with; strip it before you log or print one, or use
    /// [`iter_redacted`](Self::iter_redacted) instead.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &str> + ExactSizeIterator {
        self.proxies.iter().map(String::as_str)
    }

    /// All configured proxies in rotation order as `scheme://host:port/`,
    /// with `***@` before the host when the URL has a user or a password.
    /// The path, query and fragment are left out, and so is a default port.
    /// It is the same form [`Debug`](std::fmt::Debug) output and `tracing`
    /// events use, safe to log or print directly.
    pub fn iter_redacted(&self) -> impl Iterator<Item = String> + '_ {
        self.proxies.iter().map(|p| redact_stored(p))
    }

    /// Index of `proxy`, accepting either the canonical form or anything
    /// that canonicalises to it.
    fn position(&self, proxy: &str) -> Option<usize> {
        self.proxies.iter().position(|p| p == proxy).or_else(|| {
            let canonical = canonical_proxy_url(proxy).ok()?;
            self.proxies.iter().position(|p| *p == canonical)
        })
    }

    /// The proxy at `idx` in the redacted form of
    /// [`iter_redacted`](Self::iter_redacted), for logs and for the proxy
    /// field of an `on_retry` event.
    pub(crate) fn redacted(&self, idx: usize) -> String {
        #[expect(
            clippy::indexing_slicing,
            reason = "baseline: callers pass an index this list picked, so it is below its length"
        )]
        redact_stored(&self.proxies[idx])
    }

    /// Picks the next proxy in round-robin order, skipping proxies that are
    /// still in cooldown when a healthy one is available. Returns `None`
    /// only if the list is empty.
    ///
    /// If every proxy is in cooldown, the one whose cooldown ends soonest
    /// is returned anyway: a proxy that might work beats no proxy at all.
    /// A proxy that then answers a request sent through a
    /// [`RotatingClient`](crate::RotatingClient) that rotates over this
    /// list is taken out of cooldown at once; the others stay marked until
    /// their own cooldown expires or [`mark_good`](Self::mark_good) clears
    /// it.
    ///
    /// The URL keeps any `user:password@`, since it is what the client
    /// connects with; strip it before you log or print it.
    pub fn pick(&self) -> Option<&str> {
        #[expect(
            clippy::indexing_slicing,
            reason = "baseline: pick_index returns an index below the length of the list it picked from"
        )]
        self.pick_index().map(|idx| self.proxies[idx].as_str())
    }

    /// Same as [`pick`](Self::pick) but returns the index into
    /// [`as_slice`](Self::as_slice), so the client can map it straight to a
    /// pre-built `reqwest::Client` without hashing or cloning the URL.
    pub(crate) fn pick_index(&self) -> Option<usize> {
        let len = self.proxies.len();
        if len == 0 {
            return None;
        }
        let mut state = self.lock();
        let now = Instant::now();
        let start = state.next_index;

        // One lap: return the first healthy proxy at once, and otherwise
        // track the one that recovers soonest, preferring rotation order
        // on ties, for the fallback below.
        let mut soonest: Option<(usize, Instant)> = None;
        for offset in 0..len {
            #[expect(
                clippy::arithmetic_side_effects,
                reason = "baseline: start and offset are both below len, so the sum cannot overflow, and len is not zero after the guard above"
            )]
            let idx = (start + offset) % len;
            #[expect(
                clippy::indexing_slicing,
                reason = "baseline: idx is reduced modulo len, and bad_until holds one entry per proxy"
            )]
            match state.bad_until[idx] {
                Some(until) if now < until => {
                    if soonest.is_none_or(|(_, best)| until < best) {
                        soonest = Some((idx, until));
                    }
                }
                #[expect(
                    clippy::indexing_slicing,
                    reason = "baseline: idx is reduced modulo len, and bad_until holds one entry per proxy"
                )]
                #[expect(
                    clippy::arithmetic_side_effects,
                    reason = "baseline: idx is below len, so idx + 1 cannot overflow, and len is not zero inside this loop"
                )]
                _ => {
                    state.bad_until[idx] = None;
                    state.next_index = (idx + 1) % len;
                    return Some(idx);
                }
            }
        }

        // Everything is cooling down: take the one that recovers first.
        let (idx, _) = soonest.expect("len > 0 and every proxy is cooling down");

        #[expect(
            clippy::arithmetic_side_effects,
            reason = "baseline: in the cursor update after the fallback, idx is below len, so idx + 1 cannot overflow, and len is not zero when a proxy was picked"
        )]
        {
            state.next_index = (idx + 1) % len;
        }

        Some(idx)
    }

    /// Whether a proxy other than `idx` is out of cooldown right now, i.e.
    /// whether the next [`pick`](Self::pick) can avoid the one that just
    /// failed. `false` when the list holds no other proxy.
    pub(crate) fn any_healthy_except(&self, idx: usize) -> bool {
        let state = self.lock();
        let now = Instant::now();
        state
            .bad_until
            .iter()
            .enumerate()
            .any(|(i, until)| i != idx && until.is_none_or(|until| now >= until))
    }

    /// Like [`pick_index`](Self::pick_index), but passes over the proxies
    /// in `avoid` while a healthy one outside it exists.
    pub(crate) fn pick_index_avoiding(&self, avoid: &[usize]) -> Option<usize> {
        if avoid.is_empty() {
            return self.pick_index();
        }
        let len = self.proxies.len();
        {
            let mut state = self.lock();
            let now = Instant::now();
            let start = state.next_index;
            for offset in 0..len {
                #[expect(
                    clippy::arithmetic_side_effects,
                    reason = "baseline: start and offset are both below len, so the sum cannot overflow, and the loop does not run when len is zero"
                )]
                let idx = (start + offset) % len;
                if avoid.contains(&idx) {
                    continue;
                }
                #[expect(
                    clippy::indexing_slicing,
                    reason = "baseline: the read and the write of bad_until[idx] here use idx reduced modulo len, and bad_until holds one entry per proxy"
                )]
                #[expect(
                    clippy::arithmetic_side_effects,
                    reason = "baseline: idx is below len, so idx + 1 cannot overflow, and len is not zero inside this loop"
                )]
                if state.bad_until[idx].is_none_or(|until| now >= until) {
                    state.bad_until[idx] = None;
                    state.next_index = (idx + 1) % len;
                    return Some(idx);
                }
            }
        }
        self.pick_index()
    }

    /// Whether a proxy outside `avoid` is out of cooldown right now.
    pub(crate) fn any_healthy_outside(&self, avoid: &[usize]) -> bool {
        let state = self.lock();
        let now = Instant::now();
        state
            .bad_until
            .iter()
            .enumerate()
            .any(|(i, until)| !avoid.contains(&i) && until.is_none_or(|until| now >= until))
    }

    /// Marks a proxy as bad for `cooldown`: [`pick`](Self::pick) will skip
    /// it, unless every proxy is unhealthy, until the cooldown expires, the
    /// proxy answers a request sent through a
    /// [`RotatingClient`](crate::RotatingClient), or
    /// [`mark_good`](Self::mark_good) is called for it, whichever comes
    /// first.
    ///
    /// `proxy` is matched in canonical form, so both what
    /// [`pick`](Self::pick) returned and what you originally configured
    /// work. Returns `false` if it is not in this list, in which case
    /// nothing changes.
    pub fn mark_bad(&self, proxy: &str, cooldown: Duration) -> bool {
        match self.position(proxy) {
            Some(idx) => {
                self.mark_bad_index(idx, cooldown);
                true
            }
            None => false,
        }
    }

    /// Takes a proxy out of cooldown before it expires: your own health
    /// check saw it answer, or you put it there with `mark_bad`.
    ///
    /// `proxy` is matched in canonical form, so both what
    /// [`pick`](Self::pick) returned and what you originally configured
    /// work. Returns `false` if it is not in this list, in which case
    /// nothing changes. A proxy that is not in cooldown is left as it is;
    /// this still returns `true`, since it is in the list either way.
    pub fn mark_good(&self, proxy: &str) -> bool {
        match self.position(proxy) {
            Some(idx) => {
                self.mark_good_index(idx);
                true
            }
            None => false,
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "baseline: callers pass an index of this list, and bad_until holds one entry per proxy"
    )]
    pub(crate) fn mark_bad_index(&self, idx: usize, cooldown: Duration) {
        let now = Instant::now();
        let until = now
            .checked_add(cooldown)
            // A cooldown that overflows `Instant` is capped rather than dropped.
            .or_else(|| now.checked_add(crate::MAX_DURATION))
            .unwrap_or(now);
        self.lock().bad_until[idx] = Some(until);
    }

    /// Takes a proxy out of cooldown: it just answered, so whatever put it
    /// there is stale. Recovery follows evidence rather than the clock.
    #[expect(
        clippy::indexing_slicing,
        reason = "baseline: callers pass an index of this list, and bad_until holds one entry per proxy"
    )]
    pub(crate) fn mark_good_index(&self, idx: usize) {
        self.lock().bad_until[idx] = None;
    }

    /// Returns `true` if `proxy` (in either form, see
    /// [`mark_bad`](Self::mark_bad)) is currently in cooldown.
    #[must_use]
    pub fn in_cooldown(&self, proxy: &str) -> bool {
        let Some(idx) = self.position(proxy) else {
            return false;
        };
        let state = self.lock();
        #[expect(
            clippy::indexing_slicing,
            reason = "baseline: position returns an index of this list, and bad_until holds one entry per proxy"
        )]
        state.bad_until[idx].is_some_and(|until| Instant::now() < until)
    }

    /// Locks the state, recovering from a poisoned mutex: the state is a
    /// few integers that are always left consistent, so a panic elsewhere
    /// must not take the whole pool down with it.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl fmt::Debug for ProxyList {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted: Vec<String> = self.proxies.iter().map(|p| redact_stored(p)).collect();
        let in_cooldown: Vec<&str> = {
            let state = self.lock();
            let now = Instant::now();
            redacted
                .iter()
                .zip(&state.bad_until)
                .filter(|(_, until)| until.is_some_and(|until| now < until))
                .map(|(url, _)| url.as_str())
                .collect()
        };
        f.debug_struct("ProxyList")
            .field("proxies", &redacted)
            .field("in_cooldown", &in_cooldown)
            .finish()
    }
}

/// The one form in which a parsed proxy appears in any text this crate
/// produces: `scheme://`, then `***@` when the URL has a user or a password,
/// the host, the port when it is not the scheme's default, and `/`. The path,
/// query and fragment are never shown: a proxy URL does not use them, and an
/// entry the parser read differently from how it was meant (a password after
/// a stray `/`, `?` or `#`) keeps its secret there.
pub(crate) fn redact_url(url: &reqwest::Url) -> String {
    let userinfo = if url.username().is_empty() && url.password().is_none() {
        ""
    } else {
        "***@"
    };
    let host = url.host_str().unwrap_or_default();
    let port = url
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();

    format!("{}://{userinfo}{host}{port}/", url.scheme())
}

/// [`redact_url`] for a URL kept as text, which `canonical_proxy_url` has
/// parsed once already.
pub(crate) fn redact_stored(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(url) => redact_url(&url),
        Err(_) => redact_unparsable(url),
    }
}

/// Redacts a proxy entry as the caller wrote it, which may not have been
/// checked yet: the redaction of the URL it parses to, the text of the error
/// that refused it (already redacted, and the same one the caller gets from
/// `ProxyList::new`), the worst-case redaction of [`redact_unparsable`] for
/// anything else.
pub(crate) fn redact_entry(raw: &str) -> String {
    match canonical_proxy_url(raw) {
        Ok(canonical) => redact_stored(&canonical),
        Err(Error::InvalidProxy { proxy, .. }) => proxy,
        Err(_) => redact_unparsable(raw),
    }
}

/// Redacts a proxy spelling that `Url::parse` rejected: the authority's
/// end is unknown, so everything up to the last `@` is treated as
/// credentials.
fn redact_unparsable(raw: &str) -> String {
    let raw = without_ignored_characters(raw);
    let Some(at) = raw.rfind('@') else {
        // No `@`, but a password can still be in there: the
        // `host:port:user:pass` export many proxy vendors use. Keep the
        // scheme and host, hide everything after them.
        let (scheme, rest) = split_scheme(&raw);
        let prefix = scheme.map_or_else(String::new, |scheme| format!("{scheme}://"));
        return match rest.split_once(':') {
            Some((host, _)) => format!("{prefix}{}:***", without_path(host)),
            None => format!("{prefix}{}", without_path(rest)),
        };
    };
    // What follows the last `@` is the host and port as far as the entry has
    // them. `host:port@user:pass`, as some vendors write it, puts a password
    // there, so anything after its first `:` that is not a port number is
    // hidden. A path, query or fragment is never shown, as for a parsed entry.
    #[expect(
        clippy::string_slice,
        reason = "baseline: at is the byte offset of an ASCII @, so at + 1 is a char boundary within the text"
    )]
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "baseline: at is below the length of the text, so at + 1 cannot overflow"
    )]
    let tail = &raw[at + 1..];
    let tail = match tail.split_once(':') {
        Some((host, port)) if !port.bytes().all(|b| b.is_ascii_digit()) => {
            format!("{host}:***")
        }
        _ => tail.to_string(),
    };
    let tail = without_path(&tail);
    // A scheme is only what comes before the first `://` when it is a valid
    // one; anything else there, an `@` or a `:` included, is credentials.
    #[expect(
        clippy::string_slice,
        reason = "baseline: at is the byte offset of an ASCII @, so it is a char boundary"
    )]
    let prefix = split_scheme(&raw[..at])
        .0
        .map_or_else(String::new, |scheme| format!("{scheme}://"));
    format!("{prefix}***@{tail}")
}

/// The text up to the first `/`, `?`, `#` or `\`: the host and port of an
/// entry without its path, query and fragment.
fn without_path(text: &str) -> &str {
    #[expect(
        clippy::string_slice,
        reason = "baseline: end is the byte offset of an ASCII delimiter, so it is a char boundary"
    )]
    text.find(['/', '?', '#', '\\'])
        .map_or(text, |end| &text[..end])
}

/// Splits `scheme://rest`, but only when what precedes the first `://`
/// is a valid URL scheme (RFC 3986: a letter, then letters, digits, `+`,
/// `-` or `.`). Otherwise the whole text is `rest`: a prefix such as
/// `user:password@host` is userinfo, not a scheme, however many `://` follow.
fn split_scheme(url: &str) -> (Option<&str>, &str) {
    let Some((scheme, rest)) = url.split_once("://") else {
        return (None, url);
    };
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    if valid {
        (Some(scheme), rest)
    } else {
        (None, url)
    }
}

/// The text as `canonical_proxy_url` and `Url::parse` read it: surrounding
/// whitespace, control characters and spaces dropped, tabs and newlines
/// removed anywhere. A redaction that looked at the raw text would see a
/// different scheme and authority than the parser did.
fn without_ignored_characters(text: &str) -> String {
    text.trim()
        .trim_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect()
}

#[cfg(test)]
mod tests;
