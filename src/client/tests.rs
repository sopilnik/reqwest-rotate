//! Unit tests of the client and its builder: clamping, redacted output and the retry helpers.

use super::attempt::remember_limited;
use super::*;

#[test]
fn backoff_base_and_max_are_clamped_to_a_year() {
    let client = RotatingClient::builder()
        .backoff(Duration::MAX, Duration::MAX)
        .build()
        .unwrap();
    assert_eq!(client.inner.backoff_base, crate::MAX_DURATION);
    assert_eq!(client.inner.backoff_max, crate::MAX_DURATION);
}

/// reqwest prints a built `Client`'s per-attempt timeout in its `Debug`
/// output (as `reqwest::config::TotalTimeout`), so the documented
/// default can be checked without waiting it out. The connect timeout
/// leaves no such trace: a built `Client` hands it to its connector and
/// keeps no field for it, so only `DEFAULT_CONNECT_TIMEOUT` pins it.
#[test]
fn default_timeout_is_set_on_the_underlying_client() {
    let client = RotatingClient::builder().build().unwrap();
    let debug = format!("{:?}", client.inner.direct_client);
    assert!(debug.contains("TotalTimeout: 30s"), "{debug}");
}

#[test]
fn builder_debug_hides_credentials() {
    let debug = format!(
        "{:?}",
        RotatingClient::builder().proxies([
            "user:pass@proxy.example:3128",
            "http://user:p@ss@proxy.example:3128",
        ])
    );
    assert!(!debug.contains("pass"), "{debug}");
    assert!(!debug.contains("ss@proxy"), "{debug}");
    assert!(debug.contains("***@proxy.example:3128"), "{debug}");
}

#[test]
fn builder_debug_prints_the_pool_and_a_placeholder_for_the_hook() {
    let debug = format!(
        "{:?}",
        RotatingClient::builder()
            .proxy_list(ProxyList::new(["proxy.example:3128"]).unwrap())
            .configure(|builder| builder)
    );
    assert!(
        debug.contains(
            r#"proxy_list: Some(ProxyList { proxies: ["http://proxy.example:3128/"], in_cooldown: [] })"#
        ),
        "{debug}"
    );
    assert!(debug.contains(r#"configure: Some("<fn>")"#), "{debug}");
}

/// reqwest's own `Debug` leaves a proxy's userinfo out today. If a
/// release ever stops doing that, this fails.
#[test]
fn client_debug_hides_proxy_credentials() {
    let client = RotatingClient::builder()
        .proxies(["http://alice:s3cretpw@proxy.example:3128"])
        .build()
        .unwrap();
    let debug = format!("{client:?}");
    assert!(!debug.contains("s3cretpw"), "{debug}");
    assert!(!debug.contains("YWxpY2U6czNjcmV0cHc="), "{debug}"); // base64("alice:s3cretpw")
    assert!(debug.contains("***@proxy.example:3128"), "{debug}");
}

/// The README also promises credentials never reach error messages.
/// Port 1 is a reserved TCP port nothing listens on, so the connect
/// through the (bad) credentialed proxy fails immediately with no
/// server needed; walking the whole `source()` chain, not just the
/// top-level message, is the point: `reqwest::Error`'s own `Display`
/// is a layer or two above the connect failure that would actually
/// carry proxy details if reqwest ever started including them.
#[tokio::test]
async fn proxy_failure_error_chain_hides_credentials() {
    let client = RotatingClient::builder()
        .proxies(["http://alice:s3cretpw@127.0.0.1:1"])
        .retries(0)
        .build()
        .unwrap();
    let err = client.get("http://example.invalid/").await.unwrap_err();

    let mut chain = err.to_string();
    let mut source = std::error::Error::source(&err);
    while let Some(e) = source {
        chain.push_str(" <- ");
        chain.push_str(&e.to_string());
        source = e.source();
    }

    assert!(!chain.contains("s3cretpw"), "{chain}");
    assert!(!chain.contains("YWxpY2U6czNjcmV0cHc="), "{chain}"); // base64("alice:s3cretpw")
    assert!(!chain.contains("alice"), "{chain}");
}

#[test]
fn proxies_accepts_a_slice_of_str_refs() {
    // Compiling is the test: `&Vec<&str>` must be accepted, as
    // `ProxyList::new` accepts it.
    let proxies: Vec<&str> = vec!["http://a", "http://b"];
    let client = RotatingClient::builder().proxies(&proxies).build().unwrap();
    assert_eq!(client.proxies().len(), 2);
    assert_eq!(proxies.len(), 2);
}

#[test]
fn max_retry_after_is_clamped_to_a_year() {
    let client = RotatingClient::builder()
        .max_retry_after(Duration::MAX)
        .build()
        .unwrap();
    assert_eq!(client.inner.max_retry_after, crate::MAX_DURATION);
}

#[test]
fn drain_budget_always_shrinks() {
    assert_eq!(spend(10, 0), 9);
    assert_eq!(spend(10, 4), 6);
    assert_eq!(spend(1, 0), 0);
    assert_eq!(spend(3, 10), 0);
}

fn stalled_response(version: reqwest::Version) -> Response {
    let body = reqwest::Body::wrap_stream(futures_util::stream::pending::<
        Result<&'static [u8], std::io::Error>,
    >());
    let mut response = http::Response::new(body);
    *response.version_mut() = version;
    Response::from(response)
}

#[tokio::test(start_paused = true)]
async fn drain_gives_up_on_a_stalled_body_at_its_time_limit() {
    let start = tokio::time::Instant::now();
    drain(
        stalled_response(reqwest::Version::HTTP_11),
        DRAIN_TIME_FLOOR,
    )
    .await;
    assert_eq!(start.elapsed(), DRAIN_TIME_FLOOR);
}

#[tokio::test(start_paused = true)]
async fn drain_skips_an_http2_body() {
    let start = tokio::time::Instant::now();
    drain(stalled_response(reqwest::Version::HTTP_2), DRAIN_TIME_FLOOR).await;
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn drain_stops_pulling_chunks_once_the_budget_is_spent() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Twice as many one-byte chunks as the budget allows: reading past
    // the budget would pull all of them instead of stopping at it.
    let pulled = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&pulled);
    let items = (0..DRAIN_BUDGET * 2).map(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok::<&'static [u8], std::io::Error>(b"x")
    });
    let response = Response::from(http::Response::new(reqwest::Body::wrap_stream(
        futures_util::stream::iter(items),
    )));

    drain(response, Duration::from_secs(60)).await;

    assert_eq!(pulled.load(Ordering::SeqCst), DRAIN_BUDGET);
}

#[test]
fn log_url_keeps_only_scheme_host_port_path() {
    assert_eq!(
        log_url(&reqwest::Url::parse("http://u:p@h:8080/v1/data?api_key=SECRET#f").unwrap()),
        "http://h:8080/v1/data"
    );
    assert_eq!(
        log_url(&reqwest::Url::parse("http://h/path").unwrap()),
        "http://h/path"
    );
    assert_eq!(
        log_url(&reqwest::Url::parse("https://h:443/").unwrap()),
        "https://h/"
    );
    assert_eq!(
        log_url(&reqwest::Url::parse("http://[::1]:8080/p").unwrap()),
        "http://[::1]:8080/p"
    );
}

#[test]
fn remember_limited_does_not_repeat_a_proxy_already_there() {
    let mut limited = vec![0];

    remember_limited(&mut limited, Some(0));

    assert_eq!(limited, [0]);
}
