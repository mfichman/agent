//! Structured classification of provider failures.
//!
//! Classification is derived first from the HTTP status and the structured
//! fields providers return (`error.code` / `error.type` / `error.status` /
//! `error.message`), and only falls back to keyword matching over the raw
//! body when no structured field decides the outcome. Keyword matching
//! never overrides a 5xx status, so a transient outage that merely mentions
//! billing is not mistaken for an empty account.
use crate::tools;
use serde_json::Value;
use std::time::Duration;

/// How a provider failure should be handled by the agent loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderErrorKind {
    /// The account has no credit/quota left; waiting will not fix it. The
    /// agent moves the chat to a fallback provider.
    OutOfCredits,
    /// Rate limited; retrying after a delay may succeed.
    RateLimited,
    /// A transient server/network-style failure; a bounded retry may succeed.
    Transient,
    /// Anything else (bad request, auth, not found, ...); do not retry.
    Fatal,
}

/// A classified provider failure. This replaces ad-hoc keyword checks at
/// call sites: callers match on [`ProviderError::kind`] instead of text.
#[derive(Debug, Clone)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    /// HTTP status, when the failure came from an HTTP response.
    pub status: Option<u16>,
    /// The provider's structured error code/type/status string, if any.
    pub code: Option<String>,
    /// Human-readable provider message (or a clipped body when unstructured).
    pub message: String,
    /// Server-suggested delay (`Retry-After` header or a structured field).
    pub retry_after: Option<Duration>,
}

impl ProviderError {
    pub fn new(kind: ProviderErrorKind, status: Option<u16>, message: String) -> Self {
        Self { kind, status, code: None, message, retry_after: None }
    }

    pub fn is_out_of_credits(&self) -> bool {
        matches!(self.kind, ProviderErrorKind::OutOfCredits)
    }

    /// Rate-limited and transient failures are worth a bounded retry;
    /// out-of-credits moves to a fallback instead, and fatal fails fast.
    pub fn is_retryable(&self) -> bool {
        matches!(self.kind, ProviderErrorKind::RateLimited | ProviderErrorKind::Transient)
    }

    pub fn is_transient(&self) -> bool {
        matches!(self.kind, ProviderErrorKind::Transient)
    }

    pub fn is_rate_limited(&self) -> bool {
        matches!(self.kind, ProviderErrorKind::RateLimited)
    }
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "Provider {status}: {}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for ProviderError {}

/// Legacy error type kept for compatibility: a provider that ran out of
/// credit, holding what the provider said. New code should produce and
/// match [`ProviderError`]; the agent loop still accepts this type.
#[derive(Debug)]
pub struct OutOfCredits(pub String);

impl std::fmt::Display for OutOfCredits {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OutOfCredits {}

impl From<ProviderError> for OutOfCredits {
    fn from(error: ProviderError) -> Self {
        OutOfCredits(error.to_string())
    }
}

/// Maximum number of attempts (initial try plus retries) for one logical
/// provider call before a retryable failure is surfaced.
pub const MAX_PROVIDER_ATTEMPTS: usize = 3;
/// Base delay for exponential backoff between attempts.
const BACKOFF_BASE: Duration = Duration::from_millis(500);
/// Upper bound for any single backoff sleep, whatever the server suggests.
const BACKOFF_CAP: Duration = Duration::from_secs(30);

/// Delay before retry number `attempt` (1 for the first retry).
/// Honors a server-suggested `retry_after` (bounded by [`BACKOFF_CAP`]),
/// otherwise exponential backoff (`BACKOFF_BASE * 2^(attempt-1)`, capped)
/// plus up to 25% jitter derived from `jitter_seed` so concurrent runs do
/// not retry in lockstep. `jitter_seed` keeps the function pure/testable.
pub fn retry_backoff(attempt: u32, retry_after: Option<Duration>, jitter_seed: u64) -> Duration {
    if let Some(delay) = retry_after {
        return delay.min(BACKOFF_CAP);
    }
    let shift = attempt.saturating_sub(1).min(16);
    let base = BACKOFF_BASE.checked_mul(1u32 << shift).unwrap_or(BACKOFF_CAP).min(BACKOFF_CAP);
    let quarter = base / 4;
    let jitter = if quarter.is_zero() {
        Duration::ZERO
    } else {
        quarter.mul_f64(((jitter_seed % 1009) as f64) / 1009.0)
    };
    (base + jitter).min(BACKOFF_CAP)
}

/// A cheap jitter seed from the wall clock; retries are not security-sensitive.
pub fn backoff_jitter_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// The message inside a provider's JSON error, or the start of the body when there is none.
pub fn provider_message(body: &str) -> String {
    structured_fields(body).and_then(|f| f.message).unwrap_or_else(|| tools::clip(body, 300))
}

struct StructuredFields {
    code: Option<String>,
    kind: Option<String>,
    status_text: Option<String>,
    message: Option<String>,
}

/// Extract `error.code`/`type`/`status`/`message` (and top-level
/// `code`/`status`/`message`/`detail`) from a JSON error body, tolerating
/// the shapes used by OpenAI, Anthropic, Google and compatible servers.
fn structured_fields(body: &str) -> Option<StructuredFields> {
    let value: Value = serde_json::from_str(body).ok()?;
    let error = value.get("error").filter(|e| e.is_object()).unwrap_or(&value);
    let text = |key: &str| {
        error
            .get(key)
            .and_then(|v| v.as_str().map(str::to_string).or_else(|| v.as_u64().map(|n| n.to_string())))
    };
    let fields = StructuredFields {
        code: text("code"),
        kind: text("type"),
        status_text: text("status"),
        message: text("message").or_else(|| text("detail")),
    };
    if fields.code.is_none()
        && fields.kind.is_none()
        && fields.status_text.is_none()
        && fields.message.is_none()
    {
        return None;
    }
    Some(fields)
}

fn parse_retry_after_value(value: &Value) -> Option<Duration> {
    if let Some(secs) = value.as_u64() {
        return Some(Duration::from_secs(secs));
    }
    if let Some(secs) = value.as_f64() {
        if secs >= 0.0 {
            return Some(Duration::from_secs_f64(secs));
        }
    }
    if let Some(text) = value.as_str() {
        return parse_retry_after_text(text);
    }
    None
}

/// Parse a `Retry-After` value: whole seconds, fractional seconds, or a
/// Google-style duration such as `"1.5s"`. HTTP-date values are not parsed
/// (no date dependency); callers fall back to exponential backoff.
pub fn parse_retry_after_text(text: &str) -> Option<Duration> {
    let text = text.trim();
    if let Ok(secs) = text.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs) = text.parse::<f64>() {
        if secs >= 0.0 {
            return Some(Duration::from_secs_f64(secs));
        }
        return None;
    }
    let seconds = text.strip_suffix('s')?;
    let secs: f64 = seconds.trim().parse().ok()?;
    (secs >= 0.0).then(|| Duration::from_secs_f64(secs))
}

/// `Retry-After` suggested inside an error body: `error.retry_after`,
/// `error.retryAfter`, `error.retry_after_seconds`, or a Google
/// `details[].retryDelay` entry.
fn body_retry_after(body: &str) -> Option<Duration> {
    let value: Value = serde_json::from_str(body).ok()?;
    let error = value.get("error").filter(|e| e.is_object()).unwrap_or(&value);
    for key in ["retry_after", "retryAfter", "retry_after_seconds", "retryDelay"] {
        if let Some(delay) = error.get(key).and_then(parse_retry_after_value) {
            return Some(delay);
        }
    }
    if let Some(details) = error.get("details").and_then(Value::as_array) {
        for detail in details {
            if let Some(delay) = detail.get("retryDelay").and_then(parse_retry_after_value) {
                return Some(delay);
            }
        }
    }
    None
}

/// Free-text phrases used only as a last-resort fallback when no structured
/// field classified the error (see [`classify_provider_error`]).
const CREDIT_PHRASES: [&str; 6] = [
    "credit balance",
    "insufficient_quota",
    "insufficient balance",
    "exceeded_current_quota",
    "billing",
    "insufficient credits",
];

fn has_credit_code(fields: &StructuredFields) -> bool {
    // `quota_exceeded` alone is generic Google RESOURCE_EXHAUSTED-style
    // quota (usually rate limiting), so it is excluded from the code list
    // actually consulted here; billing/quota-empty codes are decisive.
    let decisive = [
        "insufficient_quota",
        "exceeded_current_quota",
        "credit_balance_low",
        "insufficient_balance",
        "billing_not_active",
        "resource_exhausted_billing",
        "payment_required",
    ];
    [fields.code.as_deref(), fields.kind.as_deref(), fields.status_text.as_deref()].into_iter().flatten().any(
        |candidate| {
            let candidate = candidate.trim().to_lowercase();
            decisive.iter().any(|code| candidate == *code || candidate.contains(code))
                && !candidate.is_empty()
        },
    )
}

fn has_credit_phrase(text: &str) -> bool {
    let text = text.to_lowercase();
    CREDIT_PHRASES.iter().any(|phrase| text.contains(phrase))
}

/// Classify an HTTP error response. `retry_after_header` is the raw
/// `Retry-After` header value, when a real HTTP response carried one.
///
/// Order of decision:
/// 1. `402` is out-of-credits (DeepSeek-style "Payment Required").
/// 2. A recognized structured credit code/type/status (below 500) is
///    out-of-credits — OpenAI `insufficient_quota` arrives as a 429, so
///    this must precede the 429 rule.
/// 3. `429`, or a structured rate-limit/overloaded marker
///    (`rate_limit_*`, `RESOURCE_EXHAUSTED`, `overloaded`), is rate-limited.
/// 4. `408`/`425` and any `5xx` are transient.
/// 5. Keyword matching over the body, as a last resort, below 500 only.
/// 6. Everything else is fatal.
pub fn classify_provider_error(status: u16, body: &str, retry_after_header: Option<&str>) -> ProviderError {
    let fields = structured_fields(body);
    let message = fields.as_ref().and_then(|f| f.message.clone()).unwrap_or_else(|| tools::clip(body, 300));
    let structured_text = fields.as_ref().map_or_else(String::new, |f| {
        [f.code.as_deref(), f.kind.as_deref(), f.status_text.as_deref(), f.message.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    });
    let retry_after = retry_after_header.and_then(parse_retry_after_text).or_else(|| body_retry_after(body));
    let mut error = ProviderError {
        kind: ProviderErrorKind::Fatal,
        status: Some(status),
        code: fields.as_ref().and_then(|f| f.code.clone().or_else(|| f.kind.clone())),
        message,
        retry_after,
    };
    let credit_code = fields.as_ref().is_some_and(has_credit_code);
    if status == 402 {
        error.kind = ProviderErrorKind::OutOfCredits;
        return error;
    }
    if credit_code && status < 500 {
        error.kind = ProviderErrorKind::OutOfCredits;
        return error;
    }
    let rate_limited_marker =
        ["rate_limit", "ratelimit", "resource_exhausted", "overloaded", "too_many_requests"]
            .iter()
            .any(|marker| structured_text.contains(marker));
    if status == 429 || rate_limited_marker && status < 500 {
        // A 429 whose structured fields name an empty account was handled
        // above; remaining credit *phrases* in the message (Anthropic's
        // "credit balance is too low" arrives with a non-credit type) are
        // still decisive for a 429, but not for other statuses.
        let phrase_credit = status == 429
            && fields.as_ref().and_then(|f| f.message.as_deref()).is_some_and(has_credit_phrase);
        error.kind =
            if phrase_credit { ProviderErrorKind::OutOfCredits } else { ProviderErrorKind::RateLimited };
        return error;
    }
    if matches!(status, 408 | 425) || status >= 500 {
        error.kind = ProviderErrorKind::Transient;
        return error;
    }
    // Last-resort keyword fallback over the raw body (non-5xx only):
    // providers that return no usable structured code.
    if matches!(status, 400 | 403 | 429) && has_credit_phrase(body) {
        error.kind = ProviderErrorKind::OutOfCredits;
        return error;
    }
    error
}

/// Backwards-compatible predicate used by earlier callers/tests: true when
/// [`classify_provider_error`] would call this out-of-credits.
pub fn out_of_credits(status: u16, body: &str) -> bool {
    classify_provider_error(status, body, None).is_out_of_credits()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(status: u16, body: &str) -> ProviderErrorKind {
        classify_provider_error(status, body, None).kind
    }

    #[test]
    fn openai_insufficient_quota_is_out_of_credits_even_on_429() {
        let body = r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","code":"insufficient_quota"}}"#;
        assert_eq!(kind(429, body), ProviderErrorKind::OutOfCredits);
        assert_eq!(kind(400, body), ProviderErrorKind::OutOfCredits);
        let moonshot = r#"{"error":{"message":"quota","code":"exceeded_current_quota"}}"#;
        assert_eq!(kind(429, moonshot), ProviderErrorKind::OutOfCredits);
    }

    #[test]
    fn anthropic_credit_balance_message_is_out_of_credits() {
        // Anthropic returns a generic invalid_request type; the message is the signal.
        let body = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#;
        assert_eq!(kind(400, body), ProviderErrorKind::OutOfCredits);
        assert_eq!(provider_message(body), "Your credit balance is too low to access the Anthropic API.");
    }

    #[test]
    fn status_402_is_out_of_credits() {
        assert_eq!(kind(402, "Insufficient Balance"), ProviderErrorKind::OutOfCredits);
        assert_eq!(kind(402, r#"{"error":{"message":"payment required"}}"#), ProviderErrorKind::OutOfCredits);
    }

    #[test]
    fn plain_429_is_rate_limited_and_retryable() {
        let anthropic = r#"{"type":"error","error":{"type":"rate_limit_error","message":"Number of requests per minute"}}"#;
        let error = classify_provider_error(429, anthropic, Some("7"));
        assert_eq!(error.kind, ProviderErrorKind::RateLimited);
        assert!(error.is_retryable());
        assert_eq!(error.retry_after, Some(Duration::from_secs(7)));
        let openai = r#"{"error":{"message":"Rate limit reached","code":"rate_limit_exceeded"}}"#;
        assert_eq!(kind(429, openai), ProviderErrorKind::RateLimited);
        // Google RESOURCE_EXHAUSTED without a billing signal is rate limiting.
        let google = r#"{"error":{"code":429,"message":"Quota exceeded","status":"RESOURCE_EXHAUSTED"}}"#;
        assert_eq!(kind(429, google), ProviderErrorKind::RateLimited);
    }

    #[test]
    fn server_errors_are_transient_even_when_they_mention_billing() {
        assert_eq!(kind(500, "billing service unavailable"), ProviderErrorKind::Transient);
        assert_eq!(kind(503, r#"{"error":{"message":"overloaded"}}"#), ProviderErrorKind::Transient);
        assert_eq!(kind(502, "bad gateway"), ProviderErrorKind::Transient);
        assert_eq!(kind(408, "request timeout"), ProviderErrorKind::Transient);
        assert!(classify_provider_error(500, "boom", None).is_retryable());
    }

    #[test]
    fn other_4xx_are_fatal() {
        assert_eq!(
            kind(400, r#"{"error":{"message":"messages.0.content: field required"}}"#),
            ProviderErrorKind::Fatal
        );
        assert_eq!(kind(401, r#"{"error":{"message":"invalid api key"}}"#), ProviderErrorKind::Fatal);
        assert_eq!(kind(404, r#"{"error":{"message":"model not found"}}"#), ProviderErrorKind::Fatal);
        assert!(!classify_provider_error(401, "bad key", None).is_retryable());
    }

    #[test]
    fn keyword_matching_is_only_a_fallback_below_500() {
        // No structured credit code: the older keyword behavior still applies to 400/403.
        assert_eq!(kind(403, "billing account has insufficient balance"), ProviderErrorKind::OutOfCredits);
        assert_eq!(kind(400, "plain text mentioning billing"), ProviderErrorKind::OutOfCredits);
        // ...but on a 5xx the status wins and it stays transient.
        assert_eq!(kind(500, "billing service unavailable"), ProviderErrorKind::Transient);
    }

    #[test]
    fn retry_after_comes_from_header_then_body_shapes() {
        assert_eq!(parse_retry_after_text("3"), Some(Duration::from_secs(3)));
        assert_eq!(parse_retry_after_text("1.5s"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_retry_after_text(" 2 "), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after_text("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        let google = r#"{"error":{"code":429,"message":"slow down","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2.5s"}]}}"#;
        let error = classify_provider_error(429, google, None);
        assert_eq!(error.retry_after, Some(Duration::from_millis(2500)));
        // Header wins over the body when both are present.
        let error = classify_provider_error(429, google, Some("9"));
        assert_eq!(error.retry_after, Some(Duration::from_secs(9)));
    }

    #[test]
    fn backoff_is_bounded_exponential_and_honors_retry_after() {
        assert_eq!(retry_backoff(1, Some(Duration::from_secs(5)), 0), Duration::from_secs(5));
        // Server-suggested delays are capped.
        assert_eq!(retry_backoff(1, Some(Duration::from_secs(600)), 0), Duration::from_secs(30));
        let first = retry_backoff(1, None, 0);
        let second = retry_backoff(2, None, 0);
        let third = retry_backoff(3, None, 0);
        assert!(first < second && second < third, "{first:?} {second:?} {third:?}");
        // With a zero jitter seed there is no jitter: exactly base * 2^(n-1).
        assert_eq!(first, Duration::from_millis(500));
        assert_eq!(second, Duration::from_millis(1000));
        // Jitter stays within the documented band and the cap.
        for seed in [1u64, 42, 10_000, u64::MAX] {
            let delay = retry_backoff(9, None, seed);
            assert!(delay <= Duration::from_secs(30), "{delay:?}");
            assert!(retry_backoff(1, None, seed) <= Duration::from_millis(625));
        }
    }

    #[test]
    fn credit_errors_are_told_apart_from_rate_limits() {
        // The pre-existing expectations, now through the classifier.
        assert!(out_of_credits(400, r#"{"error":{"message":"Your credit balance is too low"}}"#));
        assert!(out_of_credits(429, r#"{"error":{"code":"insufficient_quota"}}"#));
        assert!(out_of_credits(402, "Insufficient Balance"));
        assert!(!out_of_credits(429, r#"{"error":{"type":"rate_limit_error"}}"#));
        assert!(!out_of_credits(500, "billing service unavailable"));
        assert_eq!(provider_message("Insufficient Balance"), "Insufficient Balance");
    }
}
