//! Optional, bounded GLM-lane HTTP diagnostics (Z.AI and OpenAI-compatible
//! GLM hosts). Never expose provider-controlled prose.
use serde::Deserialize;
use std::time::Duration;

/// The `DANSO_HTTP` v1 record. Its key set and `provider` value are pinned by
/// consumers (the CCC bridge drops the whole record otherwise and loses
/// `retry_after_seconds`), so it never changes shape: `provider` stays
/// `"zai"` even for an OpenAI-compatible host. The host family and the rate
/// limit evidence travel in the separate [`HttpLimits`] record (#252).
#[derive(Debug, serde::Serialize)]
pub struct HttpDiagnostic {
    #[serde(skip)]
    source: Option<anyhow::Error>,
    pub version: u8,
    pub provider: &'static str,
    pub http_status: u16,
    pub provider_code: Option<u16>,
    pub retry_after_seconds: Option<u32>,
    #[serde(skip)]
    pub limits: HttpLimits,
}

/// The `DANSO_HTTP_LIMITS` v1 record (#252): which host family answered and
/// what its allowlisted numeric rate-limit headers said, so a consumer can
/// tell "our key's limit" from "the provider is overloaded" without the
/// provider's prose. Every value is a bounded ASCII integer or absent.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct HttpLimits {
    pub version: u8,
    /// `"zai"` for the Z.AI API host, `"glm-compatible"` for any other host
    /// (an explicit `DANSO_GLM_BASE_URL`).
    pub provider: &'static str,
    pub http_status: u16,
    /// Only for 429; `None` for every other status.
    pub rate_limit_scope: Option<RateLimitScope>,
    /// `x-ratelimit-remaining-requests`
    pub remaining_requests: Option<u64>,
    /// `x-ratelimit-remaining-tokens`
    pub remaining_tokens: Option<u64>,
    /// `x-ratelimit-reset-requests`, passed through uninterpreted. Venice
    /// documents a Unix timestamp in milliseconds (request time plus the full
    /// window, whatever the usage), and has changed the documented unit of
    /// its reset headers before, so danso neither converts nor classifies it.
    pub reset_requests: Option<u64>,
    /// `x-ratelimit-remaining`: the per-key failed-request budget.
    pub remaining_error_budget: Option<u64>,
}

/// Who a 429 belongs to. `Key` means our key or account ran out (a numeric
/// header says 0, or Z.AI returned a quota/request-rate code). `Provider`
/// means the host refused while our key still had room (both the request and
/// the token headers are present and non-zero, or Z.AI 1305 overload).
/// Anything else — missing headers, only one of the two, a Z.AI 429 without a
/// documented code — is `Unknown`: a token-only shortfall cannot be ruled out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RateLimitScope {
    Key,
    Provider,
    Unknown,
}
impl std::fmt::Display for HttpDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Z.AI HTTP diagnostic")
    }
}
impl std::error::Error for HttpDiagnostic {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|e| e.as_ref())
    }
}
impl HttpDiagnostic {
    pub fn with_source(mut self, error: anyhow::Error) -> anyhow::Error {
        self.source = Some(error);
        anyhow::Error::new(self)
    }

    /// Z.AI quota/subscription exhaustion, per the official error table
    /// (docs.z.ai/api-reference/api-code): 1113 no resource package,
    /// 1308 usage-limit window, 1309 expired plan, 1310 weekly/monthly
    /// limit, 1311 plan lacks the model, 1313 fair-usage throttle,
    /// 1314/1315 enterprise package/key mismatch, 1316..=1321 5-hour/7-day
    /// windows. Each resets in hours or days — or needs account action —
    /// so the bounded retry schedule (waits capped at 60 s) cannot
    /// recover: the turn fails closed on the first response instead of
    /// burning retries against the wall clock. Transient 429s (1302
    /// request rate, 1305 overload) and 429s without an allowlisted code
    /// keep the normal retry schedule.
    pub fn quota_exhausted(&self) -> bool {
        matches!(self.provider_code, Some(1113 | 1308..=1311 | 1313..=1321))
    }
}

#[derive(Deserialize)]
struct Envelope {
    error: Code,
}
#[derive(Deserialize)]
struct Code {
    code: serde_json::Value,
}
fn code(bytes: &[u8]) -> Option<u16> {
    let value = serde_json::from_slice::<Envelope>(bytes).ok()?.error.code;
    let n = match value {
        serde_json::Value::Number(n) => u16::try_from(n.as_u64()?).ok()?,
        serde_json::Value::String(s) if s.len() == 4 && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse().ok()?
        }
        _ => return None,
    };
    matches!(n, 1113 | 1302 | 1305 | 1308..=1311 | 1313..=1321).then_some(n)
}
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<u32> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    // Preserve the advertised seconds, not the retry scheduler's 60-second cap.
    // Dates and noncanonical values are omitted; no untrusted header is printed.
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u32 = raw.parse().ok()?;
    (n <= 86400).then_some(n)
}

/// The Z.AI API host (both GLM endpoint presets). Any other host answering
/// the GLM lane is an OpenAI-compatible one reached through an explicit
/// `DANSO_GLM_BASE_URL`.
const ZAI_HOST: &str = "api.z.ai";

fn provider_label(url: &reqwest::Url) -> &'static str {
    if url.host_str() == Some(ZAI_HOST) {
        "zai"
    } else {
        "glm-compatible"
    }
}

/// Bounds for the numeric limit headers; larger values are omitted rather
/// than clamped, like an invalid `Retry-After`. Counters stay far below
/// 10^12; a millisecond timestamp stays below 10^14 until the year 5138.
const COUNT_MAX: u64 = 1_000_000_000_000;
const TIMESTAMP_MAX: u64 = 100_000_000_000_000;

/// One allowlisted header as a bounded ASCII integer. Absent, repeated,
/// non-ASCII, signed, fractional or out-of-range values are omitted; the raw
/// header text is never kept, so nothing provider-controlled is printed.
fn limit_header(headers: &reqwest::header::HeaderMap, name: &str, max: u64) -> Option<u64> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let raw = value.to_str().ok()?.trim();
    if raw.is_empty() || raw.len() > 15 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = raw.parse().ok()?;
    (n <= max).then_some(n)
}

fn scope(
    http_status: u16,
    provider_code: Option<u16>,
    limits: &HttpLimits,
) -> Option<RateLimitScope> {
    if http_status != 429 {
        return None;
    }
    // A documented Z.AI code already names the cause: 1305 is the provider's
    // overload; 1302 (request rate) and every quota/account code are ours.
    if let Some(code) = provider_code {
        return Some(if code == 1305 {
            RateLimitScope::Provider
        } else {
            RateLimitScope::Key
        });
    }
    let remaining = [
        limits.remaining_requests,
        limits.remaining_tokens,
        limits.remaining_error_budget,
    ];
    if remaining.contains(&Some(0)) {
        return Some(RateLimitScope::Key);
    }
    if limits.remaining_requests.is_some() && limits.remaining_tokens.is_some() {
        return Some(RateLimitScope::Provider);
    }
    Some(RateLimitScope::Unknown)
}

fn limits(
    url: &reqwest::Url,
    http_status: u16,
    headers: &reqwest::header::HeaderMap,
) -> HttpLimits {
    HttpLimits {
        version: 1,
        provider: provider_label(url),
        http_status,
        rate_limit_scope: None,
        remaining_requests: limit_header(headers, "x-ratelimit-remaining-requests", COUNT_MAX),
        remaining_tokens: limit_header(headers, "x-ratelimit-remaining-tokens", COUNT_MAX),
        reset_requests: limit_header(headers, "x-ratelimit-reset-requests", TIMESTAMP_MAX),
        remaining_error_budget: limit_header(headers, "x-ratelimit-remaining", COUNT_MAX),
    }
}

pub async fn capture(mut response: reqwest::Response) -> HttpDiagnostic {
    let status = response.status().as_u16();
    let retry_after_seconds = retry_after(response.headers());
    let mut limits = limits(response.url(), status, response.headers());
    // A diagnostic body cannot replace or indefinitely delay the known HTTP error.
    let provider_code = tokio::time::timeout(Duration::from_secs(1), async {
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if bytes.len() + chunk.len() > 16384 {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        code(&bytes)
    })
    .await
    .ok()
    .flatten();
    limits.rate_limit_scope = scope(status, provider_code, &limits);
    HttpDiagnostic {
        source: None,
        version: 1,
        provider: "zai",
        http_status: status,
        provider_code,
        retry_after_seconds,
        limits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codes_are_allowlisted_and_duplicates_rejected() {
        for n in [1113, 1302, 1305, 1308, 1313, 1321] {
            assert_eq!(
                code(format!(r#"{{"error":{{"code":"{n}","message":"SECRET"}}}}"#).as_bytes()),
                Some(n)
            );
        }
        for s in [
            r#"{"error":{"code":true}}"#,
            r#"{"error":{"code":1305.0}}"#,
            r#"{"error":{"code":9999}}"#,
            r#"{"error":{"code":"SECRET"}}"#,
            r#"{"error":{"code":1302,"code":1305}}"#,
            r#"{"error":{"code":1302},"error":{"code":1305}}"#,
        ] {
            assert_eq!(code(s.as_bytes()), None);
        }
    }
    #[test]
    fn retry_header_is_bounded_and_not_scheduler_clamped() {
        let mut h = reqwest::header::HeaderMap::new();
        for (s, want) in [
            ("120", Some(120)),
            ("0", Some(0)),
            ("86400", Some(86400)),
            ("86401", None),
            ("-1", None),
            ("SECRET", None),
        ] {
            h.insert(reqwest::header::RETRY_AFTER, s.parse().unwrap());
            assert_eq!(retry_after(&h), want);
        }
    }

    fn bare_limits(http_status: u16) -> HttpLimits {
        limits(
            &reqwest::Url::parse("https://api.venice.ai/api/v1/chat/completions").unwrap(),
            http_status,
            &reqwest::header::HeaderMap::new(),
        )
    }

    fn headers(pairs: &[(&'static str, &str)]) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        for (name, value) in pairs {
            h.append(*name, value.parse().unwrap());
        }
        h
    }

    #[test]
    fn provider_label_names_only_the_zai_host_zai() {
        // Both presets point at the one host the label keys on; a new preset
        // host must update ZAI_HOST, or Z.AI 429s would read as compatible.
        for preset in [
            super::super::glm::GLM_GENERAL_BASE_URL,
            super::super::glm::GLM_CODING_BASE_URL,
        ] {
            let url = reqwest::Url::parse(preset).unwrap();
            assert_eq!(url.host_str(), Some(ZAI_HOST), "{preset}");
            assert_eq!(provider_label(&url), "zai");
        }
        // Url lowercases the host, so case cannot split the label.
        for (url, want) in [
            ("https://API.Z.AI/api/paas/v4/chat/completions", "zai"),
            (
                "https://api.venice.ai/api/v1/chat/completions",
                "glm-compatible",
            ),
            ("https://api.z.ai.example.com/v4", "glm-compatible"),
            ("https://notapi.z.ai/v4", "glm-compatible"),
            ("https://proxy.api.z.ai/v4", "glm-compatible"),
            ("https://z.ai/v4", "glm-compatible"),
            (
                "http://127.0.0.1:8080/api/chat/completions",
                "glm-compatible",
            ),
        ] {
            assert_eq!(
                provider_label(&reqwest::Url::parse(url).unwrap()),
                want,
                "{url}"
            );
        }
    }

    #[test]
    fn limit_headers_are_allowlisted_bounded_integers() {
        let name = "x-ratelimit-remaining-requests";
        for (raw, want) in [
            ("0", Some(0)),
            ("199", Some(199)),
            (" 42 ", Some(42)),
            ("1000000000000", Some(COUNT_MAX)),
            ("1000000000001", None),
            ("99999999999999999999999", None),
            ("", None),
            ("-1", None),
            ("+1", None),
            ("1.5", None),
            ("1e3", None),
            ("SECRET", None),
        ] {
            assert_eq!(
                limit_header(&headers(&[(name, raw)]), name, COUNT_MAX),
                want,
                "{raw:?}"
            );
        }
        // A repeated header is ambiguous, so neither value is trusted.
        assert_eq!(
            limit_header(&headers(&[(name, "5"), (name, "0")]), name, COUNT_MAX),
            None
        );
        assert_eq!(
            limit_header(&reqwest::header::HeaderMap::new(), name, COUNT_MAX),
            None
        );
        // The reset header is a documented millisecond timestamp: today's
        // value passes its own bound but would fail the counter bound.
        let reset = "x-ratelimit-reset-requests";
        let now_ms = "1797470497865";
        assert_eq!(
            limit_header(&headers(&[(reset, now_ms)]), reset, TIMESTAMP_MAX),
            Some(1_797_470_497_865)
        );
        assert_eq!(
            limit_header(&headers(&[(reset, now_ms)]), reset, COUNT_MAX),
            None
        );
        assert_eq!(
            limit_header(
                &headers(&[(reset, "100000000000001")]),
                reset,
                TIMESTAMP_MAX
            ),
            None
        );
        // Only the four allowlisted names are read.
        let h = headers(&[
            ("x-ratelimit-remaining-requests", "195"),
            ("x-ratelimit-remaining-tokens", "3900000"),
            ("x-ratelimit-reset-requests", "1797470497865"),
            ("x-ratelimit-remaining", "48"),
            ("x-ratelimit-limit-requests", "200"),
            ("x-venice-secret", "7"),
        ]);
        let url = reqwest::Url::parse("https://api.venice.ai/api/v1/chat/completions").unwrap();
        assert_eq!(
            limits(&url, 429, &h),
            HttpLimits {
                version: 1,
                provider: "glm-compatible",
                http_status: 429,
                rate_limit_scope: None,
                remaining_requests: Some(195),
                remaining_tokens: Some(3_900_000),
                reset_requests: Some(1_797_470_497_865),
                remaining_error_budget: Some(48),
            }
        );
    }

    #[test]
    fn rate_limit_scope_separates_our_limit_from_provider_overload() {
        use RateLimitScope::{Key, Provider, Unknown};
        let with = |requests, tokens, budget| HttpLimits {
            remaining_requests: requests,
            remaining_tokens: tokens,
            remaining_error_budget: budget,
            ..bare_limits(429)
        };
        for (limits, want) in [
            // Any exhausted counter is our key's limit.
            (with(Some(0), Some(3_900_000), None), Key),
            (with(Some(150), Some(0), None), Key),
            (with(Some(150), Some(3_900_000), Some(0)), Key),
            (with(None, None, Some(0)), Key),
            // Room on both request and token counters: the host refused.
            (with(Some(150), Some(3_900_000), None), Provider),
            (with(Some(150), Some(3_900_000), Some(48)), Provider),
            // One counter alone cannot rule out the other one running out.
            (with(Some(150), None, None), Unknown),
            (with(None, Some(3_900_000), Some(48)), Unknown),
            (with(None, None, None), Unknown),
        ] {
            assert_eq!(scope(429, None, &limits), Some(want), "{limits:?}");
        }
        // A documented Z.AI code decides before the headers do.
        let roomy = with(Some(150), Some(3_900_000), None);
        assert_eq!(
            scope(429, Some(1305), &with(Some(0), None, None)),
            Some(Provider)
        );
        for code in [1302, 1113, 1308, 1310, 1313, 1321] {
            assert_eq!(scope(429, Some(code), &roomy), Some(Key), "{code}");
        }
        // Only a 429 is classified; 5xx and others carry the headers alone.
        for status in [400, 401, 500, 502, 503, 504] {
            assert_eq!(scope(status, None, &with(Some(0), Some(0), Some(0))), None);
            assert_eq!(scope(status, Some(1305), &roomy), None);
        }
    }

    #[test]
    fn records_keep_the_pinned_v1_shape_and_add_limits_separately() {
        let mut limits = limits(
            &reqwest::Url::parse("https://api.venice.ai/api/v1/chat/completions").unwrap(),
            429,
            &headers(&[
                ("x-ratelimit-remaining-requests", "195"),
                ("x-ratelimit-remaining-tokens", "3900000"),
            ]),
        );
        limits.rate_limit_scope = scope(429, None, &limits);
        let diagnostic = HttpDiagnostic {
            source: None,
            version: 1,
            provider: "zai",
            http_status: 429,
            provider_code: None,
            retry_after_seconds: Some(30),
            limits,
        };
        // DANSO_HTTP v1 is byte-for-byte what consumers already pin.
        assert_eq!(
            serde_json::to_string(&diagnostic).unwrap(),
            r#"{"version":1,"provider":"zai","http_status":429,"provider_code":null,"retry_after_seconds":30}"#
        );
        assert_eq!(
            serde_json::to_string(&diagnostic.limits).unwrap(),
            r#"{"version":1,"provider":"glm-compatible","http_status":429,"rate_limit_scope":"provider","remaining_requests":195,"remaining_tokens":3900000,"reset_requests":null,"remaining_error_budget":null}"#
        );
    }

    #[test]
    fn quota_exhaustion_covers_the_official_non_transient_429_family() {
        let diagnostic = |provider_code: Option<u16>| HttpDiagnostic {
            source: None,
            version: 1,
            provider: "zai",
            http_status: 429,
            provider_code,
            retry_after_seconds: None,
            limits: bare_limits(429),
        };
        // Official table (docs.z.ai/api-reference/api-code, rechecked
        // 2026-10-02): every 429 that resets in hours/days or needs account
        // action — the full 1316..=1321 window family included, so the
        // operator table in docs/providers.md cannot drift from the code.
        for code in [
            1113, 1308, 1309, 1310, 1311, 1313, 1314, 1315, 1316, 1317, 1318, 1319, 1320, 1321,
        ] {
            assert!(diagnostic(Some(code)).quota_exhausted(), "{code}");
        }
        // Transient 429s stay on the retry schedule; an unclassifiable
        // body (code omitted) must not fail fast either. 1312 is not in the
        // official table and sits inside the 1308..=1321 span, so it pins the
        // gap; 1307/1322 pin the span edges.
        for code in [
            None,
            Some(1302),
            Some(1305),
            Some(1214),
            Some(1307),
            Some(1312),
            Some(1322),
        ] {
            assert!(!diagnostic(code).quota_exhausted(), "{code:?}");
        }
        // The body parser only surfaces documented codes: an undocumented
        // 1312 is dropped before classification ever sees it.
        assert_eq!(code(br#"{"error":{"code":"1312","message":"x"}}"#), None);
        assert_eq!(
            code(br#"{"error":{"code":"1317","message":"x"}}"#),
            Some(1317)
        );
    }
}
