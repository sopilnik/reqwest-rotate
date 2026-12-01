//! Backoff/jitter calculation, retryable-status and transient-error
//! classification, and `Retry-After` parsing. Pure functions, kept separate
//! from [`crate::client`] so they can be unit-tested without network I/O.

use std::time::Duration;

use reqwest::header::HeaderMap;
use reqwest::{Method, StatusCode};

/// A uniform fraction in `[0, 1)` for backoff jitter. Spreading retries
/// apart is all this has to do, so it is a SplitMix64 step over one
/// atomic counter rather than a cryptographic generator. The seed comes
/// from `RandomState`, which the standard library already randomises per
/// process, so two processes started together do not retry in lockstep.
fn jitter_fraction() -> f64 {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
    static STATE: OnceLock<AtomicU64> = OnceLock::new();
    let state = STATE.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        let seed = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        AtomicU64::new(seed)
    });

    let mut z = state
        .fetch_add(GAMMA, Ordering::Relaxed)
        .wrapping_add(GAMMA);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // 53 bits of mantissa is the whole precision an f64 in [0, 1) has.
    (z >> 11) as f64 / (1u64 << 53) as f64
}

/// Computes the delay before a retry attempt using "full jitter" exponential
/// backoff: a delay sampled uniformly from `[0, min(max, base * 2^attempt)]`.
///
/// `attempt` is zero-based (0 = delay before the *first* retry, i.e. after
/// the initial request failed).
pub(crate) fn backoff_delay(attempt: u32, base: Duration, max: Duration) -> Duration {
    // Cap the shift so it cannot overflow for a large attempt count; by the
    // time the exponent is this big the delay is clamped to `max` anyway,
    // so the exact multiplier no longer matters.
    let multiplier = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
    let capped = base.saturating_mul(multiplier).min(max);
    capped.mul_f64(jitter_fraction())
}

/// Returns `true` for a status worth another attempt.
///
/// 408, 429 and 503 say the request was not processed, so they are retried
/// for every method. Other 5xx (except 501 and 505, which never get better
/// by asking again) are retried only for `idempotent` requests: a `POST`
/// the server processed and then failed to answer would be duplicated.
pub(crate) fn is_retryable_status(status: StatusCode, idempotent: bool) -> bool {
    match status.as_u16() {
        408 | 429 | 503 => true,
        501 | 505 => false,
        code => idempotent && (500..=599).contains(&code),
    }
}

/// `407 Proxy Authentication Required` is the proxy's own answer only when
/// the proxy forwarded the request itself: a plain `http://` target through
/// an `http://` or `https://` proxy. Through a `CONNECT` tunnel (an
/// `https://` target) or a SOCKS proxy, a refused handshake surfaces as a
/// connect error instead, so a `407` status there came from the origin and
/// belongs to the caller like any other.
pub(crate) fn is_proxy_failure_status(
    status: StatusCode,
    target_scheme: &str,
    proxy: &str,
) -> bool {
    status == StatusCode::PROXY_AUTHENTICATION_REQUIRED
        && target_scheme == "http"
        && (proxy.starts_with("http://") || proxy.starts_with("https://"))
}

/// Methods that can be repeated safely when it is unknown whether the
/// server processed the first try.
pub(crate) fn is_idempotent(method: &Method) -> bool {
    matches!(
        method.as_str(),
        "GET" | "HEAD" | "OPTIONS" | "PUT" | "DELETE" | "TRACE"
    )
}

/// Every error in the chain below a `reqwest::Error`.
fn sources(err: &reqwest::Error) -> impl Iterator<Item = &(dyn std::error::Error + 'static)> {
    std::iter::successors(std::error::Error::source(err), |inner| inner.source())
}

/// Returns `true` if the request failed at the connection level rather
/// than being answered: connect failure, timeout, a connection dropped or
/// reset before the response arrived, or an HTTP/2 stream/connection
/// error. Builder, redirect-policy, decode and body errors are not
/// transport errors.
///
/// This is what decides whether a *proxy* gets blamed: every one of these,
/// seen through a proxy, means the proxy did not deliver.
pub(crate) fn is_transport_error(err: &reqwest::Error) -> bool {
    if err.is_connect() || err.is_timeout() {
        return true;
    }
    if !err.is_request() {
        return false;
    }
    // The first hyper error in the chain decides: a user error, such as a
    // request body stream that failed on the caller's side, is not the
    // transport's fault even when an `io::Error` sits below it. hyper
    // wraps every HTTP/2 stream and connection error it does not treat as
    // IO as its own non-user, non-parse error, so an h2 error never needs
    // a downcast of its own here - the hyper branch has already matched
    // by the time the chain reaches it.
    for inner in sources(err) {
        if let Some(e) = inner.downcast_ref::<hyper::Error>() {
            return !e.is_user() && !e.is_parse();
        }
        if inner.downcast_ref::<std::io::Error>().is_some() {
            return true;
        }
    }
    false
}

/// Returns `true` for a transport error that proves the server never acted
/// on the request, so replaying it is safe even for a `POST`: a connect
/// failure (including a connect timeout), a request `hyper` cancelled
/// before dispatching it, an HTTP/2 `REFUSED_STREAM`, or a remote
/// `GOAWAY(NO_ERROR)` that left this stream unprocessed. A `GOAWAY` naming
/// an actual error code does not qualify. The same stream-id rule covers
/// it, but a server reporting its own fault may be wrong about what it
/// processed, and a `POST` is not worth that risk.
pub(crate) fn is_never_sent_error(err: &reqwest::Error) -> bool {
    if err.is_connect() {
        return true;
    }
    sources(err).any(|inner| {
        inner
            .downcast_ref::<hyper::Error>()
            .is_some_and(hyper::Error::is_canceled)
            || inner.downcast_ref::<h2::Error>().is_some_and(|e| {
                let unprocessed_go_away =
                    e.is_go_away() && e.is_remote() && e.reason() == Some(h2::Reason::NO_ERROR);
                e.reason() == Some(h2::Reason::REFUSED_STREAM) || unprocessed_go_away
            })
    })
}

/// Decides whether a transport error is worth another attempt: always when
/// the server provably never acted on the request, otherwise only for
/// `idempotent` requests, where a duplicate is harmless. A total request
/// timeout on a `POST` is therefore *not* retried: the server may be in
/// the middle of processing it.
pub(crate) fn should_retry_error(err: &reqwest::Error, idempotent: bool) -> bool {
    is_never_sent_error(err) || (idempotent && is_transport_error(err))
}

/// One retry about to happen, passed to
/// [`on_retry`](crate::RotatingClientBuilder::on_retry) before the client
/// waits and tries again.
///
/// More fields may be added later, so this cannot be constructed or matched
/// exhaustively outside the crate.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RetryEvent {
    /// The zero-based number of the attempt that failed; the retry this
    /// event announces is `attempt + 1`.
    pub attempt: u32,
    /// Why the attempt is being retried.
    pub reason: RetryReason,
    /// The proxy that carried the failed attempt as `scheme://host:port/`,
    /// with `***@` before the host when it has a user or a password, as
    /// [`ProxyList::iter_redacted`](crate::ProxyList::iter_redacted) shows
    /// it. `None` for a direct request.
    pub proxy: Option<String>,
    /// The host the failed attempt was sent to. `None` only if the request
    /// URL somehow carries no host, which a client built by this crate
    /// never sends.
    pub host: Option<String>,
    /// The backoff the client sleeps before the next attempt; the rate
    /// limiter may add its own wait on top. Zero when the next attempt goes
    /// through another proxy without waiting, and possible under full
    /// jitter as well.
    pub delay: Duration,
}

/// Why an attempt is being retried.
///
/// More variants may be added later, so this cannot be matched exhaustively
/// outside the crate. The derived `Ord` follows declaration order; new
/// variants are only ever added at the end, so an existing order does not
/// change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum RetryReason {
    /// A retryable answer from the origin: `408`, `429`, `503`, or, for
    /// idempotent requests, any other `5xx` except `501` and `505`.
    Status(StatusCode),
    /// A `407` from the proxy itself, on a plain `http://` request it
    /// forwarded; that proxy goes into cooldown.
    ProxyStatus(StatusCode),
    /// A per-attempt or connect timeout.
    Timeout,
    /// A connect failure: to the server on a direct request, to the proxy,
    /// through the proxy's `CONNECT` tunnel, or in the TLS handshake on
    /// top of any of these, a certificate that does not verify included.
    Connect,
    /// A failure that proves the server never acted on the request: a
    /// cancelled dispatch, an HTTP/2 `REFUSED_STREAM`, or an unprocessed
    /// graceful `GOAWAY`.
    NeverSent,
    /// Any other transport failure after the request was sent, retried
    /// only for idempotent requests.
    Transport,
}

impl RetryReason {
    /// A short, stable name for metric labels: `status`, `proxy_status`,
    /// `timeout`, `connect`, `never_sent` or `transport`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Status(_) => "status",
            Self::ProxyStatus(_) => "proxy_status",
            Self::Timeout => "timeout",
            Self::Connect => "connect",
            Self::NeverSent => "never_sent",
            Self::Transport => "transport",
        }
    }
}

/// Classifies an error already accepted by [`should_retry_error`] into the
/// [`RetryReason`] a caller sees. An accepted error that is not a timeout,
/// a connect failure or never sent can only be a transport error on an
/// idempotent request, so unlike `error_kind` this needs no `other` case.
pub(crate) fn retry_reason(err: &reqwest::Error) -> RetryReason {
    if err.is_timeout() {
        RetryReason::Timeout
    } else if err.is_connect() {
        RetryReason::Connect
    } else if is_never_sent_error(err) {
        RetryReason::NeverSent
    } else {
        RetryReason::Transport
    }
}

/// Short label for a transport failure, for log lines that must not
/// carry the error's own text (it embeds the request URL).
#[cfg_attr(
    all(not(test), not(feature = "tracing")),
    expect(dead_code, reason = "only the tracing events call this")
)]
pub(crate) fn error_kind(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect"
    } else if is_never_sent_error(err) {
        "never sent"
    } else if is_transport_error(err) {
        "transport"
    } else {
        "other"
    }
}

/// Combines a parsed `Retry-After` with the computed backoff: the header
/// may lengthen the wait, never shorten it. A server that keeps answering
/// `429` with `Retry-After: 0` would otherwise get every remaining retry
/// back to back, which defeats the point of backing off at all.
pub(crate) fn response_delay(asked: Option<Duration>, backoff: Duration) -> Duration {
    asked.map_or(backoff, |asked| asked.max(backoff))
}

/// Parses a `Retry-After` header value: either delta-seconds (`"120"`) or an
/// HTTP-date (`"Wed, 21 Oct 2015 07:28:00 GMT"`). Returns `None` if the
/// header is absent, unparseable, or names a time already in the past.
pub(crate) fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();

    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // More digits than a u64 holds still means "longer than any cap".
        return Some(
            value
                .parse::<u64>()
                .map_or(Duration::MAX, Duration::from_secs),
        );
    }

    let target = httpdate::parse_http_date(value).ok()?;
    target.duration_since(std::time::SystemTime::now()).ok()
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderValue, RETRY_AFTER};

    use super::*;

    #[test]
    fn backoff_never_exceeds_max() {
        let max = Duration::from_secs(10);
        for attempt in 0..40 {
            let delay = backoff_delay(attempt, Duration::from_millis(100), max);
            assert!(delay <= max, "attempt {attempt} produced {delay:?}");
        }
    }

    #[test]
    fn backoff_jitter_reaches_the_cap() {
        // Full jitter samples uniformly from [0, cap], so across enough
        // draws at least one should land close to the cap itself.
        let base = Duration::from_millis(100);
        let max = Duration::from_secs(10);
        let saw_a_large_sample = (0..1000)
            .map(|_| backoff_delay(0, base, max))
            .any(|d| d > base.mul_f64(0.9));
        assert!(saw_a_large_sample);
    }

    #[test]
    fn jitter_is_uniform_over_the_unit_interval() {
        let samples: Vec<f64> = (0..100_000).map(|_| jitter_fraction()).collect();
        for &sample in &samples {
            assert!((0.0..1.0).contains(&sample), "{sample}");
        }
        let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
        let max = samples.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        assert!(min < 0.01, "min {min}");
        assert!(max > 0.99, "max {max}");
        let mean = samples.iter().sum::<f64>() / samples.len() as f64;
        assert!((0.48..=0.52).contains(&mean), "mean {mean}");
    }

    #[test]
    fn jitter_bits_and_buckets_are_balanced() {
        const SAMPLES: usize = 100_000;
        const MANTISSA_BITS: usize = 53;
        const BUCKETS: usize = 16;
        // The limits are 6.3 standard deviations for a bit and 6.5 for a
        // bucket (normal approximation of the binomial). Over the 53 bits
        // and 16 buckets together a fair source fails about 1.4e-8 of the
        // runs, roughly once in 70 million.
        const BIT_TOLERANCE: f64 = 0.01;
        const BUCKET_TOLERANCE: f64 = 0.08;

        let mut ones = [0usize; MANTISSA_BITS];
        let mut buckets = [0usize; BUCKETS];
        #[expect(
            clippy::indexing_slicing,
            reason = "baseline: the one index in this loop is the bucket of a sample in [0, 1), so it is below BUCKETS"
        )]
        for _ in 0..SAMPLES {
            let sample = jitter_fraction();
            let bits = (sample * (1u64 << MANTISSA_BITS) as f64) as u64;
            for (bit, count) in ones.iter_mut().enumerate() {
                *count += usize::from((bits >> bit) & 1 == 1);
            }
            buckets[(sample * BUCKETS as f64) as usize] += 1;
        }

        for (bit, &count) in ones.iter().enumerate() {
            let share = count as f64 / SAMPLES as f64;
            assert!((share - 0.5).abs() < BIT_TOLERANCE, "bit {bit}: {share}");
        }
        let expected = SAMPLES as f64 / BUCKETS as f64;
        for (bucket, &count) in buckets.iter().enumerate() {
            let off_by = (count as f64 - expected).abs() / expected;
            assert!(off_by < BUCKET_TOLERANCE, "bucket {bucket}: {count}");
        }
    }

    #[test]
    fn idempotent_retries_408_429_and_5xx() {
        for status in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
            StatusCode::GATEWAY_TIMEOUT,
            // Cloudflare-style origin errors are 5xx too.
            StatusCode::from_u16(522).unwrap(),
        ] {
            assert!(is_retryable_status(status, true), "{status}");
        }
        for status in [
            StatusCode::NOT_IMPLEMENTED,
            StatusCode::HTTP_VERSION_NOT_SUPPORTED,
            StatusCode::NOT_FOUND,
            StatusCode::FORBIDDEN,
            StatusCode::OK,
        ] {
            assert!(!is_retryable_status(status, true), "{status}");
        }
    }

    #[test]
    fn non_idempotent_retries_only_unprocessed_statuses() {
        for status in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(is_retryable_status(status, false), "{status}");
        }
        for status in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::GATEWAY_TIMEOUT,
            StatusCode::NOT_IMPLEMENTED,
        ] {
            assert!(!is_retryable_status(status, false), "{status}");
        }
    }

    #[test]
    fn only_a_forwarding_proxy_can_answer_407() {
        let s407 = StatusCode::PROXY_AUTHENTICATION_REQUIRED;
        assert!(is_proxy_failure_status(s407, "http", "http://p:8080/"));
        assert!(is_proxy_failure_status(s407, "http", "https://p/"));
        assert!(!is_proxy_failure_status(s407, "https", "http://p:8080/"));
        assert!(!is_proxy_failure_status(s407, "http", "socks5h://p:1080/"));
        assert!(!is_proxy_failure_status(
            StatusCode::FORBIDDEN,
            "http",
            "http://p/"
        ));
        assert!(!is_proxy_failure_status(
            StatusCode::BAD_GATEWAY,
            "http",
            "http://p/"
        ));
    }

    #[test]
    fn as_str_covers_every_variant() {
        // The closure lists every variant with no wildcard arm, so a new
        // variant fails to compile here until this test names it and gives
        // it a label assertion below.
        let label = |reason: RetryReason| match reason {
            RetryReason::Status(_)
            | RetryReason::ProxyStatus(_)
            | RetryReason::Timeout
            | RetryReason::Connect
            | RetryReason::NeverSent
            | RetryReason::Transport => reason.as_str(),
        };
        assert_eq!(label(RetryReason::Status(StatusCode::OK)), "status");
        assert_eq!(
            label(RetryReason::ProxyStatus(StatusCode::OK)),
            "proxy_status"
        );
        assert_eq!(label(RetryReason::Timeout), "timeout");
        assert_eq!(label(RetryReason::Connect), "connect");
        assert_eq!(label(RetryReason::NeverSent), "never_sent");
        assert_eq!(label(RetryReason::Transport), "transport");
    }

    #[test]
    fn idempotent_methods() {
        for method in [
            Method::GET,
            Method::HEAD,
            Method::OPTIONS,
            Method::PUT,
            Method::DELETE,
            Method::TRACE,
        ] {
            assert!(is_idempotent(&method), "{method}");
        }
        assert!(!is_idempotent(&Method::POST));
        assert!(!is_idempotent(&Method::PATCH));
        assert!(!is_idempotent(&Method::CONNECT));
    }

    #[test]
    fn retry_after_parses_delta_seconds() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("120"));
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(120)));
    }

    #[test]
    fn retry_after_beyond_u64_saturates() {
        let mut headers = HeaderMap::new();
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("99999999999999999999"),
        );
        assert_eq!(retry_after(&headers), Some(Duration::MAX));
    }

    #[test]
    fn retry_after_parses_http_date() {
        let future = std::time::SystemTime::now() + Duration::from_secs(60);
        let formatted = httpdate::fmt_http_date(future);
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(&formatted).unwrap());
        let parsed = retry_after(&headers).unwrap();
        // httpdate has one-second resolution; allow a little tolerance.
        assert!((58..=60).contains(&parsed.as_secs()), "{parsed:?}");
    }

    #[test]
    fn retry_after_past_date_is_none() {
        let past = std::time::SystemTime::now() - Duration::from_secs(60);
        let formatted = httpdate::fmt_http_date(past);
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(&formatted).unwrap());
        assert_eq!(retry_after(&headers), None);
    }

    #[test]
    fn retry_after_missing_header_is_none() {
        let headers = HeaderMap::new();
        assert_eq!(retry_after(&headers), None);
    }

    #[tokio::test]
    async fn error_kind_labels_a_connect_failure() {
        let err = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .unwrap_err();
        assert_eq!(error_kind(&err), "connect");
        assert_eq!(retry_reason(&err), RetryReason::Connect);

        let builder_err = reqwest::Proxy::all("http://[").unwrap_err();
        assert_eq!(error_kind(&builder_err), "other");
    }

    #[tokio::test]
    async fn error_kind_labels_a_timeout() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Accept the connection but hold it open without ever writing a
        // response, so the client's request timeout fires instead of a
        // connect error.
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(30));
                drop(stream);
            }
        });

        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(1))
            .build()
            .unwrap();
        let err = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(error_kind(&err), "timeout");
        assert_eq!(retry_reason(&err), RetryReason::Timeout);
    }

    #[tokio::test]
    async fn error_kind_labels_a_truncated_body_as_other() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Answer with a Content-Length longer than what actually follows,
        // then drop the connection: the client reads the headers fine but
        // the body comes up short.
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::{Read, Write};
                // Drain the request first: closing a socket with unread
                // data queued sends a reset instead of a clean FIN, which
                // would surface as a connect-level error instead of the
                // truncated-body error this test wants.
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n");
                drop(stream);
            }
        });

        let response = reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap();
        let err = response.bytes().await.unwrap_err();
        // A short body surfaces as `kind: Decode`, not `kind: Request`, so
        // `is_transport_error`'s `!err.is_request()` guard skips it here.
        assert_eq!(error_kind(&err), "other");
    }

    #[tokio::test]
    async fn error_kind_labels_a_dropped_connection_as_transport() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        // Drop the connection before writing any response bytes: no header
        // line arrives, so this is `kind: Request`, squarely the case
        // `is_transport_error` exists for.
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                use std::io::Read;
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                drop(stream);
            }
        });

        let err = reqwest::Client::new()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(error_kind(&err), "transport");
        assert_eq!(retry_reason(&err), RetryReason::Transport);
    }

    #[tokio::test]
    async fn error_kind_labels_a_refused_stream_as_never_sent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Every stream gets refused, however many times reqwest's own
        // built-in retry-on-NACK re-sends the request: the final error
        // this test sees is still a REFUSED_STREAM either way.
        tokio::spawn(async move {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut conn) = h2::server::handshake(socket).await else {
                return;
            };
            while let Some(Ok((_request, mut respond))) = conn.accept().await {
                respond.send_reset(h2::Reason::REFUSED_STREAM);
            }
        });

        let client = reqwest::Client::builder()
            .http2_prior_knowledge()
            .build()
            .unwrap();
        let err = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .unwrap_err();
        assert_eq!(error_kind(&err), "never sent");
        assert_eq!(retry_reason(&err), RetryReason::NeverSent);
    }

    #[test]
    fn retry_after_zero_waits_the_backoff() {
        let backoff = Duration::from_millis(200);
        assert_eq!(response_delay(Some(Duration::ZERO), backoff), backoff);
    }

    #[test]
    fn retry_after_below_the_backoff_is_raised_to_it() {
        let backoff = Duration::from_secs(2);
        assert_eq!(
            response_delay(Some(Duration::from_millis(500)), backoff),
            backoff
        );
    }

    #[test]
    fn retry_after_above_the_backoff_wins() {
        let asked = Duration::from_secs(5);
        assert_eq!(
            response_delay(Some(asked), Duration::from_millis(200)),
            asked
        );
    }

    #[test]
    fn no_retry_after_means_the_backoff() {
        let backoff = Duration::from_millis(200);
        assert_eq!(response_delay(None, backoff), backoff);
    }

    #[test]
    fn retry_after_garbage_value_is_none() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("not-a-date"));
        assert_eq!(retry_after(&headers), None);
        headers.insert(RETRY_AFTER, HeaderValue::from_static("-5"));
        assert_eq!(retry_after(&headers), None);
    }
}
