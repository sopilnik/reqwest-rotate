//! One attempt of the retry loop: what it knows, and how its answer or error is settled.

use std::time::Duration;

use reqwest::{Request, Response, StatusCode};

use super::{Inner, Spare, notify_retry, route, spare_proxy, status_delay, switch_delay};
use crate::error::Error;
#[cfg(feature = "tracing")]
use crate::retry::error_kind;
use crate::retry::{
    RetryReason, backoff_delay, is_proxy_failure_status, is_retryable_status, is_transport_error,
    retry_reason, should_retry_error,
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

/// What came back from the attempt.
pub(super) struct Answer<'a> {
    pub(super) status: StatusCode,
    pub(super) blamed_proxy: Option<usize>,
    pub(super) headers: &'a reqwest::header::HeaderMap,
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

impl AttemptFacts<'_> {
    /// The usual backoff before the next attempt.
    pub(super) fn backoff(&self) -> Duration {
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

/// The proxy a `429` should move this call away from, when switching
/// proxies on `429` is on. None when a proxy is blamed for the answer.
pub(super) fn proxy_to_leave(facts: &AttemptFacts, answer: &Answer) -> Option<usize> {
    facts.proxy_idx.filter(|_| {
        answer.blamed_proxy.is_none()
            && facts.inner.switch_proxy_on_429
            && answer.status == StatusCode::TOO_MANY_REQUESTS
    })
}

/// Adds the proxy being left to `limited`, unless it is already there.
pub(super) fn remember_limited(limited: &mut Vec<usize>, leaving: Option<usize>) {
    if let Some(idx) = leaving.filter(|idx| !limited.contains(idx)) {
        limited.push(idx);
    }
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
