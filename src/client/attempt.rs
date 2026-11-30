//! One attempt of the retry loop: what it knows, and how its answer or error is settled.

use std::time::Duration;

use reqwest::{Request, Response, StatusCode};

use super::Inner;
use crate::error::Error;
#[cfg(feature = "tracing")]
use crate::retry::error_kind;
use crate::retry::{
    RetryEvent, RetryReason, backoff_delay, is_proxy_failure_status, is_retryable_status,
    is_transport_error, response_delay, retry_after, retry_reason, should_retry_error,
};
use crate::trace_log;

/// What one attempt of the retry loop knows before the request goes out.
pub(super) struct AttemptFacts<'a> {
    pub(super) inner: &'a Inner,
    pub(super) number: u32,
    pub(super) proxy_idx: Option<usize>,
    pub(super) host: Option<String>,
    pub(super) scheme: &'static str,
    pub(super) idempotent: bool,
    pub(super) is_last_attempt: bool,
}

/// What the retry loop does once an attempt is over.
pub(super) enum Step {
    /// The call is over: this is its result.
    Done(Result<Response, Error>),
    /// Wait `delay`, then make the next attempt. `response` is the answer
    /// being retried, whose body is drained during the wait.
    Retry {
        delay: Duration,
        response: Option<Response>,
    },
}

/// What came back from the attempt.
struct Answer<'a> {
    status: StatusCode,
    blamed_proxy: Option<usize>,
    headers: &'a reqwest::header::HeaderMap,
}

/// Where the next attempt goes after a retryable answer.
enum Route {
    /// A proxy is blamed for the answer.
    Blamed(Spare),
    /// A `429` moves this call away from the proxy `idx`.
    Leave { idx: usize, spare: Spare },
    /// The answer does not move the call to another proxy.
    Stay,
}

/// Whether another proxy can take the next attempt at once.
#[derive(Clone, Copy)]
enum Spare {
    Ready,
    Missing,
}

impl AttemptFacts<'_> {
    /// The usual backoff before the next attempt.
    fn backoff(&self) -> Duration {
        backoff_delay(self.number, self.inner.backoff_base, self.inner.backoff_max)
    }
}

impl Answer<'_> {
    fn reason(&self) -> RetryReason {
        if self.blamed_proxy.is_some() {
            RetryReason::ProxyStatus(self.status)
        } else {
            RetryReason::Status(self.status)
        }
    }
}

impl From<bool> for Spare {
    fn from(is_healthy: bool) -> Self {
        if is_healthy {
            Self::Ready
        } else {
            Self::Missing
        }
    }
}

/// Takes the request for one attempt out of `pending`: a clone while
/// attempts remain, the original on the last one. A body that cannot be
/// cloned makes this the last attempt as well. Returns the request and
/// whether this is the last attempt.
pub(super) fn take_request(
    pending: &mut Option<Request>,
    attempt: u32,
    retries: u32,
) -> (Request, bool) {
    const KEPT: &str = "request is kept until the last attempt";

    let is_last_attempt = attempt >= retries;
    let clone = if is_last_attempt {
        None
    } else {
        pending.as_ref().expect(KEPT).try_clone()
    };

    match clone {
        Some(clone) => (clone, false),
        None => (pending.take().expect(KEPT), true),
    }
}

/// The scheme [`is_proxy_failure_status`] judges a target by: `http`, or
/// `https` for every other URL.
pub(super) fn target_scheme(url: &reqwest::Url) -> &'static str {
    if url.scheme() == "http" {
        "http"
    } else {
        "https"
    }
}

/// Settles an attempt that got an answer: the answer goes back to the
/// caller, or the attempt is retried after a delay.
pub(super) fn on_response(
    facts: AttemptFacts,
    response: Response,
    limited: &mut Vec<usize>,
) -> Step {
    let status = response.status();
    let answer = Answer {
        status,
        blamed_proxy: blamed_by_status(&facts, status),
        headers: response.headers(),
    };

    record_outcome(&facts, &answer);

    if facts.is_last_attempt
        || !(answer.blamed_proxy.is_some() || is_retryable_status(status, facts.idempotent))
    {
        return Step::Done(Ok(response));
    }

    remember_limited(limited, proxy_to_leave(&facts, &answer));

    let route = route(&facts, &answer, limited);

    let Some(delay) = status_delay(&facts, &answer, route) else {
        return Step::Done(Ok(response));
    };

    notify_retry(facts, answer.reason(), delay);
    trace_log!("retrying after {delay:?}, status={status}");

    Step::Retry {
        delay,
        response: Some(response),
    }
}

/// Settles an attempt that failed: the error goes back to the caller, or
/// the attempt is retried after a delay.
pub(super) fn on_error(facts: AttemptFacts, err: reqwest::Error, limited: &[usize]) -> Step {
    let blamed_proxy = blamed_by_error(&facts, &err);

    cool_down_failed(&facts, blamed_proxy, &err);

    if facts.is_last_attempt || !should_retry_error(&err, facts.idempotent) {
        return Step::Done(Err(Error::Reqwest(err)));
    }

    let spare = blamed_proxy.map(|idx| spare_proxy(facts.inner, idx, limited));
    let delay = error_delay(&facts, spare);

    notify_retry(facts, retry_reason(&err), delay);
    trace_log!("retrying after {delay:?} ({} error)", error_kind(&err));

    Step::Retry {
        delay,
        response: None,
    }
}

/// Adds the proxy being left to `limited`, unless it is already there.
pub(super) fn remember_limited(limited: &mut Vec<usize>, leaving: Option<usize>) {
    if let Some(idx) = leaving.filter(|idx| !limited.contains(idx)) {
        limited.push(idx);
    }
}

/// The proxy a `429` should move this call away from, when switching
/// proxies on `429` is on. None when a proxy is blamed for the answer.
fn proxy_to_leave(facts: &AttemptFacts, answer: &Answer) -> Option<usize> {
    facts.proxy_idx.filter(|_| {
        answer.blamed_proxy.is_none()
            && facts.inner.switch_proxy_on_429
            && answer.status == StatusCode::TOO_MANY_REQUESTS
    })
}

/// The proxy a transport failure is blamed on, if any.
fn blamed_by_error(facts: &AttemptFacts, err: &reqwest::Error) -> Option<usize> {
    // A transport failure seen through a proxy is the proxy's fault,
    // whether or not this request can be retried.
    facts.proxy_idx.filter(|_| is_transport_error(err))
}

/// Cools the proxy blamed for a transport failure down, if there is one.
fn cool_down_failed(facts: &AttemptFacts, blamed_proxy: Option<usize>, _err: &reqwest::Error) {
    let Some(idx) = blamed_proxy else {
        return;
    };

    let inner = facts.inner;

    trace_log!(
        "proxy {} failed ({}): cooling it down",
        inner.proxies.redacted(idx),
        error_kind(_err)
    );
    inner.proxies.mark_bad_index(idx, inner.proxy_cooldown);
}

/// Delay before retrying after a transport failure: the switch delay when
/// a proxy was blamed, the usual backoff otherwise.
fn error_delay(facts: &AttemptFacts, spare: Option<Spare>) -> Duration {
    match spare {
        Some(spare) => switch_delay(facts, spare),
        None => facts.backoff(),
    }
}

/// The proxy that answered with its own failure status, if any.
fn blamed_by_status(facts: &AttemptFacts, status: StatusCode) -> Option<usize> {
    facts.proxy_idx.filter(|&idx| {
        #[expect(
            clippy::indexing_slicing,
            reason = "baseline: idx is the proxy this attempt picked from this list"
        )]
        is_proxy_failure_status(status, facts.scheme, &facts.inner.proxies.as_slice()[idx])
    })
}

/// Cools the blamed proxy down, or marks the proxy that carried the
/// request good.
fn record_outcome(facts: &AttemptFacts, answer: &Answer) {
    let proxies = &facts.inner.proxies;

    match (answer.blamed_proxy, facts.proxy_idx) {
        (Some(idx), _) => {
            trace_log!(
                "proxy {} answered {}: cooling it down",
                proxies.redacted(idx),
                answer.status
            );
            proxies.mark_bad_index(idx, facts.inner.proxy_cooldown);
        }
        // Any other status is the origin's answer, which means this proxy
        // forwarded the request: it works, whatever an older failure said.
        (None, Some(idx)) => proxies.mark_good_index(idx),
        _ => {}
    }
}

/// Reads the proxy health the delay after `answer` depends on.
fn route(facts: &AttemptFacts, answer: &Answer, limited: &[usize]) -> Route {
    let inner = facts.inner;

    if let Some(idx) = answer.blamed_proxy {
        return Route::Blamed(spare_proxy(inner, idx, limited));
    }

    let Some(idx) = proxy_to_leave(facts, answer) else {
        return Route::Stay;
    };

    Route::Leave {
        idx,
        spare: Spare::from(inner.proxies.any_healthy_outside(limited)),
    }
}

/// Delay before retrying a retryable answer, or `None` when the
/// server's `Retry-After` asks for more than `max_retry_after` and the
/// response goes back to the caller instead.
fn status_delay(facts: &AttemptFacts, answer: &Answer, route: Route) -> Option<Duration> {
    match route {
        Route::Blamed(spare) => Some(switch_delay(facts, spare)),
        Route::Leave {
            idx: _idx,
            spare: Spare::Ready,
        } => {
            trace_log!(
                "proxy {} answered 429: switching to another proxy without waiting",
                facts.inner.proxies.redacted(_idx)
            );

            Some(Duration::ZERO)
        }
        Route::Leave { .. } | Route::Stay => server_delay(facts, answer),
    }
}

/// Delay a `Retry-After` header asks for, or the usual backoff without one;
/// `None` when the header asks for more than `max_retry_after`.
fn server_delay(facts: &AttemptFacts, answer: &Answer) -> Option<Duration> {
    let asked = retry_after(answer.headers);

    match asked {
        Some(asked) if asked > facts.inner.max_retry_after => {
            trace_log!(
                "server asked to wait {asked:?}, above max_retry_after: returning {}",
                answer.status
            );

            None
        }
        _ => Some(response_delay(asked, facts.backoff())),
    }
}

/// Tells the `on_retry` hook, if any, about the retry that is about to
/// happen.
fn notify_retry(attempt: AttemptFacts, reason: RetryReason, delay: Duration) {
    let inner = attempt.inner;

    if let Some(hook) = &inner.on_retry {
        hook(&RetryEvent {
            attempt: attempt.number,
            reason,
            proxy: attempt.proxy_idx.map(|idx| inner.proxies.redacted(idx)),
            host: attempt.host,
            delay,
        });
    }
}

/// Whether a proxy other than `idx`, and outside `limited` (the proxies
/// this call already saw answer 429), is out of cooldown right now.
/// Excluding `idx` itself matters at a zero cooldown, where it would
/// otherwise count as its own healthy alternative.
fn spare_proxy(inner: &Inner, idx: usize, limited: &[usize]) -> Spare {
    if limited.is_empty() {
        return Spare::from(inner.proxies.any_healthy_except(idx));
    }

    let mut avoid = limited.to_vec();

    avoid.push(idx);

    Spare::from(inner.proxies.any_healthy_outside(&avoid))
}

/// Delay before the next attempt after blaming a proxy for this one. Zero
/// when a `spare` proxy is ready, since the next attempt then lands on
/// different hardware and there is nothing to wait for. The usual backoff
/// otherwise, so a lone dead proxy is not hammered back to back and a
/// limited one is not asked again at once.
fn switch_delay(facts: &AttemptFacts, spare: Spare) -> Duration {
    match spare {
        Spare::Ready => Duration::ZERO,
        Spare::Missing => facts.backoff(),
    }
}
