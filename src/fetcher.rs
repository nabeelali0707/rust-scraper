//! HTTP fetching: one shared `reqwest::Client`, retries with exponential
//! backoff and jitter, `Retry-After`, response limits and SSRF enforcement.
//!
//! Redirects are *not* followed by the client. A 3xx response is returned as
//! [`FetchOutcome::Redirect`] so the pipeline can run every hop through the same
//! checks as any other URL (SSRF policy, crawl scope, robots.txt, rate limits,
//! de-duplication and the redirect cap).

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue, LOCATION, RETRY_AFTER};

/// Robots directives sent as a response header (RFC 9309).
const X_ROBOTS_TAG: HeaderName = HeaderName::from_static("x-robots-tag");
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::config::{ProxyScope, Settings};
use crate::parser::{looks_like_html, mime_essence, origin_key};
use crate::rate_limit::{self, HostLimiter};
use crate::ssrf::{self, Blocked, GuardedResolver, NetPolicy};

/// Classified network failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkErrorKind {
    Timeout,
    Connect,
    Dns,
    Body,
    Other,
}

impl std::fmt::Display for NetworkErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Timeout => "timed out",
            Self::Connect => "connection failed",
            Self::Dns => "DNS resolution failed",
            Self::Body => "connection failed while reading the body",
            Self::Other => "request failed",
        })
    }
}

/// Why a fetch did not produce a usable response.
#[derive(Debug, Clone, thiserror::Error)]
pub enum FetchError {
    #[error("blocked by network policy: {0}")]
    Blocked(#[from] Blocked),
    #[error("invalid redirect: {0}")]
    InvalidRedirect(String),
    #[error("{kind}: {message}")]
    Network {
        kind: NetworkErrorKind,
        message: String,
    },
    #[error("HTTP {status}")]
    HttpStatus {
        status: u16,
        retry_after: Option<Duration>,
    },
    #[error(
        "HTTP {status}: server asked to retry after {}s, more than the {}s limit",
        .retry_after.as_secs(),
        .limit.as_secs()
    )]
    RetryAfterTooLong {
        status: u16,
        retry_after: Duration,
        limit: Duration,
    },
    #[error("response body exceeds the {limit}-byte limit")]
    BodyTooLarge { limit: u64 },
    #[error("unsupported content type `{0}`")]
    UnsupportedContentType(String),
    #[error("cancelled by shutdown")]
    Cancelled,
}

impl FetchError {
    /// HTTP status associated with the error, if any.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::HttpStatus { status, .. } | Self::RetryAfterTooLong { status, .. } => {
                Some(*status)
            }
            _ => None,
        }
    }
}

/// Per-request knobs.
#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub max_body_bytes: u64,
    /// Accepted MIME essences; empty accepts anything.
    pub accept_content_types: Vec<String>,
    /// Keep the first `max_body_bytes` of an oversized body instead of failing
    /// (used for robots.txt).
    pub truncate_oversized: bool,
}

/// A successfully downloaded body.
#[derive(Debug, Clone)]
pub struct FetchedBody {
    pub status: u16,
    pub content_type: Option<String>,
    /// All `X-Robots-Tag` values, one per line.
    pub x_robots_tag: Option<String>,
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

/// What a single URL produced.
#[derive(Debug, Clone)]
pub enum FetchOutcome {
    Body(FetchedBody),
    /// A redirect the caller decides whether to follow.
    Redirect {
        status: u16,
        location: Url,
    },
}

/// Result of [`Fetcher::fetch`] plus the number of HTTP attempts made.
#[derive(Debug)]
pub struct FetchReport {
    pub result: Result<FetchOutcome, FetchError>,
    pub attempts: u32,
}

/// Retry configuration.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Retries after the first attempt.
    pub max_retries: u32,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub max_retry_after: Duration,
}

impl RetryPolicy {
    /// Exponential backoff with "equal jitter": half the exponential delay is
    /// fixed, the other half random, which de-synchronizes workers while keeping
    /// a meaningful minimum wait. `retry` starts at 1.
    pub fn backoff(&self, retry: u32) -> Duration {
        let exp = self
            .base_backoff
            .saturating_mul(2u32.saturating_pow(retry.saturating_sub(1)))
            .min(self.max_backoff);
        let half = exp / 2;
        let jitter_ms = u64::try_from(half.as_millis()).unwrap_or(u64::MAX);
        half + Duration::from_millis(fastrand::u64(0..=jitter_ms))
    }
}

/// Status codes worth retrying: timeouts, "too early", rate limiting and
/// transient server errors.
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

/// Statuses whose back-off applies to the whole origin, not just one URL.
fn is_origin_wide(status: u16) -> bool {
    matches!(status, 429 | 503)
}

/// Parses `Retry-After` as delta-seconds or an HTTP date.
pub fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let when = httpdate::parse_http_date(value).ok()?;
    Some(when.duration_since(now).unwrap_or(Duration::ZERO))
}

/// HTTP client shared by every worker.
#[derive(Debug)]
pub struct Fetcher {
    client: reqwest::Client,
    policy: Arc<NetPolicy>,
    limiter: Arc<HostLimiter>,
    retry: RetryPolicy,
    proxied: bool,
}

impl Fetcher {
    /// Builds the client from validated settings.
    pub fn new(settings: &Settings, limiter: Arc<HostLimiter>) -> Result<Self> {
        let http = &settings.config.http;
        let mut headers = settings.request_headers.clone();
        // The scraper's own Accept is only a default: an explicit header wins.
        headers.entry(ACCEPT).or_insert(HeaderValue::from_static(
            "text/html,application/xhtml+xml;q=0.9,*/*;q=0.5",
        ));

        let mut builder = reqwest::Client::builder()
            .user_agent(http.user_agent.as_str())
            .default_headers(headers)
            .timeout(Duration::from_secs(http.timeout_secs))
            .connect_timeout(Duration::from_secs(http.connect_timeout_secs))
            .redirect(reqwest::redirect::Policy::none())
            .referer(false)
            .gzip(true)
            .brotli(true)
            .deflate(true)
            .cookie_store(http.cookies)
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(settings.config.crawl.per_origin_concurrency)
            // Only explicitly configured proxies are used (no OS-level discovery).
            .no_proxy();

        // NO_PROXY comes from the environment too, so --no-env-proxy
        // (http.use_env_proxy = false) turns it off as well.
        let no_proxy = if http.use_env_proxy {
            reqwest::NoProxy::from_env()
        } else {
            None
        };
        let mut exempt_hosts = Vec::new();
        for spec in &settings.proxies {
            let proxy = match spec.scope {
                ProxyScope::All => reqwest::Proxy::all(spec.url.as_str()),
                ProxyScope::Http => reqwest::Proxy::http(spec.url.as_str()),
                ProxyScope::Https => reqwest::Proxy::https(spec.url.as_str()),
            }
            .with_context(|| format!("invalid proxy {}", spec.redacted()))?
            .no_proxy(no_proxy.clone());
            tracing::info!(proxy = %spec.redacted(), source = %spec.source, "using proxy");
            if let Some(host) = spec.url.host_str() {
                exempt_hosts.push(host.to_owned());
            }
            builder = builder.proxy(proxy);
        }
        let resolver = GuardedResolver::new(Arc::clone(&settings.net_policy), exempt_hosts);
        let client = builder
            .dns_resolver(Arc::new(resolver))
            .build()
            .context("failed to build the HTTP client")?;

        Ok(Self {
            client,
            policy: Arc::clone(&settings.net_policy),
            limiter,
            retry: RetryPolicy {
                max_retries: http.retries,
                base_backoff: Duration::from_millis(http.backoff_base_ms),
                max_backoff: Duration::from_millis(http.backoff_max_ms),
                max_retry_after: Duration::from_secs(http.max_retry_after_secs),
            },
            proxied: !settings.proxies.is_empty(),
        })
    }

    pub fn limiter(&self) -> &HostLimiter {
        &self.limiter
    }

    pub fn policy(&self) -> &NetPolicy {
        &self.policy
    }

    /// Fetches `url` once (plus retries), honoring the origin's rate limit and
    /// in-flight cap. Never follows redirects.
    ///
    /// Permits are held for as little as possible: the origin permit covers the
    /// whole fetch (so one origin cannot exceed its in-flight cap), while a
    /// global permit is taken only after the origin's time slot has arrived and
    /// is dropped before any retry back-off.
    pub async fn fetch(
        &self,
        url: &Url,
        options: &FetchOptions,
        cancel: &CancellationToken,
    ) -> FetchReport {
        let report = |result: Result<FetchOutcome, FetchError>, attempts: u32| FetchReport {
            result,
            attempts,
        };
        if let Err(blocked) = self.policy.check_url(url) {
            return report(Err(blocked.into()), 0);
        }
        if self.proxied
            && let Err(blocked) = self.policy.precheck_resolved(url).await
        {
            return report(Err(blocked.into()), 0);
        }

        let origin = origin_key(url);
        let _permit = match self.limiter.acquire(&origin, cancel).await {
            Ok(permit) => permit,
            Err(_) => return report(Err(FetchError::Cancelled), 0),
        };

        let mut attempts = 0;
        loop {
            // The origin's time slot is reserved before any global permit is
            // taken: a request that is only sleeping through its politeness
            // delay must not hold a slot that another origin could use.
            if self.limiter.wait_turn(&origin, cancel).await.is_err() {
                return report(Err(FetchError::Cancelled), attempts);
            }
            attempts += 1;
            let result = {
                let _total = match self.limiter.acquire_total(cancel).await {
                    Ok(permit) => permit,
                    Err(_) => return report(Err(FetchError::Cancelled), attempts),
                };
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(FetchError::Cancelled),
                    result = self.attempt(url, options) => result,
                }
            };
            let error = match result {
                Ok(outcome) => return report(Ok(outcome), attempts),
                Err(error) => error,
            };
            let retries_used = attempts - 1;
            let (delay, origin_wide) = match &error {
                _ if retries_used >= self.retry.max_retries => return report(Err(error), attempts),
                FetchError::HttpStatus {
                    status,
                    retry_after,
                } if is_retryable_status(*status) => {
                    let backoff = self.retry.backoff(attempts);
                    match *retry_after {
                        Some(wait) if wait > self.retry.max_retry_after => {
                            // Respect the server for as long as we are willing to wait.
                            self.limiter
                                .defer(&origin, Instant::now() + self.retry.max_retry_after);
                            let error = FetchError::RetryAfterTooLong {
                                status: *status,
                                retry_after: wait,
                                limit: self.retry.max_retry_after,
                            };
                            return report(Err(error), attempts);
                        }
                        Some(wait) => (backoff.max(wait), true),
                        None => (backoff, is_origin_wide(*status)),
                    }
                }
                FetchError::Network { .. } => (self.retry.backoff(attempts), false),
                _ => return report(Err(error), attempts),
            };
            tracing::debug!(
                url = %url,
                attempt = attempts,
                delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                error = %error,
                "retrying"
            );
            if origin_wide {
                // Delays the whole origin; the next `wait_turn` sleeps until then.
                self.limiter.defer(&origin, Instant::now() + delay);
            } else if rate_limit::sleep(delay, cancel).await.is_err() {
                return report(Err(FetchError::Cancelled), attempts);
            }
        }
    }

    /// One HTTP request, no retries.
    async fn attempt(&self, url: &Url, options: &FetchOptions) -> Result<FetchOutcome, FetchError> {
        let response = self
            .client
            .get(url.clone())
            .send()
            .await
            .map_err(classify_error)?;

        // Defense in depth: the resolver validated the address before connecting;
        // re-check the peer that actually answered (skipped behind a proxy).
        if !self.proxied
            && let Some(peer) = response.remote_addr()
        {
            self.policy.check_ip(peer.ip())?;
        }

        let status = response.status();
        if status.is_redirection() {
            let Some(location) = response.headers().get(LOCATION) else {
                return Err(FetchError::HttpStatus {
                    status: status.as_u16(),
                    retry_after: None,
                });
            };
            let location = String::from_utf8_lossy(location.as_bytes()).into_owned();
            let target = url.join(location.trim()).map_err(|err| {
                FetchError::InvalidRedirect(format!("Location `{location}`: {err}"))
            })?;
            return Ok(FetchOutcome::Redirect {
                status: status.as_u16(),
                location: target,
            });
        }
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| parse_retry_after(value, SystemTime::now()));
            return Err(FetchError::HttpStatus {
                status: status.as_u16(),
                retry_after,
            });
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if let Some(content_type) = &content_type {
            let essence = mime_essence(content_type);
            if !options.accept_content_types.is_empty()
                && !options
                    .accept_content_types
                    .iter()
                    .any(|accepted| accepted.eq_ignore_ascii_case(&essence))
            {
                // Dropping the response here avoids downloading the body.
                return Err(FetchError::UnsupportedContentType(essence));
            }
        }

        let x_robots_tag = {
            let values: Vec<&str> = response
                .headers()
                .get_all(X_ROBOTS_TAG)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .collect();
            // One header value per line keeps an agent prefix on one header
            // from leaking into the next header.
            (!values.is_empty()).then(|| values.join("\n"))
        };
        let (bytes, truncated) = read_body(response, options).await?;
        if content_type.is_none()
            && !options.accept_content_types.is_empty()
            && !looks_like_html(&bytes)
        {
            return Err(FetchError::UnsupportedContentType(
                "unknown (no Content-Type)".to_owned(),
            ));
        }
        Ok(FetchOutcome::Body(FetchedBody {
            status: status.as_u16(),
            content_type,
            x_robots_tag,
            bytes,
            truncated,
        }))
    }
}

/// Streams the body, enforcing `max_body_bytes` on the decompressed size.
async fn read_body(
    mut response: reqwest::Response,
    options: &FetchOptions,
) -> Result<(Vec<u8>, bool), FetchError> {
    let limit = options.max_body_bytes;
    let limit_usize = usize::try_from(limit).unwrap_or(usize::MAX);
    if let Some(declared) = response.content_length()
        && declared > limit
        && !options.truncate_oversized
    {
        return Err(FetchError::BodyTooLarge { limit });
    }
    let initial = response
        .content_length()
        .unwrap_or(0)
        .min(limit)
        .min(1 << 20);
    let mut body = Vec::with_capacity(usize::try_from(initial).unwrap_or(0));
    while let Some(chunk) = response.chunk().await.map_err(classify_error)? {
        let room = limit_usize - body.len();
        if chunk.len() > room {
            if options.truncate_oversized {
                body.extend_from_slice(&chunk[..room]);
                return Ok((body, true));
            }
            return Err(FetchError::BodyTooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}

/// Maps a reqwest error to a [`FetchError`], surfacing SSRF blocks from the resolver.
fn classify_error(err: reqwest::Error) -> FetchError {
    if let Some(blocked) = ssrf::find_blocked(&err) {
        return FetchError::Blocked(blocked.clone());
    }
    let kind = if err.is_timeout() {
        NetworkErrorKind::Timeout
    } else if err.is_dns() {
        NetworkErrorKind::Dns
    } else if err.is_connect() {
        NetworkErrorKind::Connect
    } else if err.is_body() || err.is_decode() {
        NetworkErrorKind::Body
    } else {
        NetworkErrorKind::Other
    };
    FetchError::Network {
        kind,
        message: error_chain(&err.without_url()),
    }
}

/// Joins an error and its sources into one line, skipping repeated messages.
fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current = Some(err);
    while let Some(error) = current {
        let message = error.to_string();
        if !parts.iter().any(|part| part.contains(&message)) {
            parts.push(message);
        }
        current = error.source();
    }
    parts.join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(
            parse_retry_after("120", now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(parse_retry_after(" 0 ", now), Some(Duration::ZERO));
        let later = httpdate::fmt_http_date(now + Duration::from_secs(30));
        assert_eq!(
            parse_retry_after(&later, now),
            Some(Duration::from_secs(30))
        );
        let past = httpdate::fmt_http_date(now - Duration::from_secs(30));
        assert_eq!(parse_retry_after(&past, now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("soon", now), None);
        assert_eq!(parse_retry_after("-5", now), None);
    }

    #[test]
    fn backoff_grows_exponentially_with_bounded_jitter() {
        let policy = RetryPolicy {
            max_retries: 5,
            base_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_millis(1000),
            max_retry_after: Duration::from_secs(60),
        };
        for _ in 0..200 {
            let first = policy.backoff(1);
            assert!((50..=100).contains(&first.as_millis()), "{first:?}");
            let third = policy.backoff(3);
            assert!((200..=400).contains(&third.as_millis()), "{third:?}");
            let capped = policy.backoff(10);
            assert!((500..=1000).contains(&capped.as_millis()), "{capped:?}");
        }
    }

    #[test]
    fn classifies_retryable_statuses() {
        for status in [408, 425, 429, 500, 502, 503, 504] {
            assert!(is_retryable_status(status), "{status}");
        }
        for status in [400, 401, 403, 404, 410, 501, 505] {
            assert!(!is_retryable_status(status), "{status}");
        }
        assert!(is_origin_wide(429) && is_origin_wide(503) && !is_origin_wide(500));
    }
}
