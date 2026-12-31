//! robots.txt support (RFC 9309): fetching, per-origin caching and
//! allow/disallow matching.
//!
//! * Groups are selected by the crawler's *product token* (case-insensitive);
//!   groups naming the same token are merged, and `*` groups apply only when no
//!   specific group matches.
//! * Rules support `*` wildcards and a trailing `$` anchor. The longest matching
//!   rule wins and `Allow` wins ties.
//! * `Crawl-delay` (a widely used extension) is honored by the pipeline.
//! * Fetch outcomes follow RFC 9309 §2.3.1: 2xx is parsed, 4xx means "no
//!   restrictions", 5xx / 429 / network errors mean "assume complete disallow",
//!   and up to five redirects are followed. At most 512 KiB is parsed.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::fetcher::{FetchError, FetchOptions, FetchOutcome, Fetcher};
use crate::lock;
use crate::parser::origin_key;
use crate::rate_limit::Cancelled;

/// Maximum robots.txt size that is parsed (RFC 9309 requires at least 500 KiB).
pub const ROBOTS_MAX_BYTES: u64 = 512 * 1024;
const ROBOTS_MAX_REDIRECTS: u32 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Rule {
    allow: bool,
    /// Normalized pattern (percent-escapes upper-cased, non-ASCII escaped).
    pattern: String,
}

/// The rules of one robots.txt file that apply to this crawler.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RobotsTxt {
    rules: Vec<Rule>,
    crawl_delay: Option<Duration>,
    sitemaps: Vec<String>,
}

#[derive(Default)]
struct Group {
    agents: Vec<String>,
    rules: Vec<Rule>,
    crawl_delay: Option<f64>,
}

impl RobotsTxt {
    /// Parses `body`, keeping only the rules that apply to `product_token`.
    pub fn parse(body: &str, product_token: &str) -> Self {
        let token = product_token.trim().to_ascii_lowercase();
        let body = body.strip_prefix('\u{feff}').unwrap_or(body);

        let mut groups: Vec<Group> = Vec::new();
        let mut sitemaps = Vec::new();
        // True while reading the consecutive `user-agent` lines that open a group.
        let mut in_agent_lines = false;

        for raw in body.split(['\n', '\r']) {
            let line = raw.split('#').next().unwrap_or_default().trim();
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "user-agent" | "useragent" | "user agent" => {
                    if !in_agent_lines {
                        groups.push(Group::default());
                        in_agent_lines = true;
                    }
                    if let Some(group) = groups.last_mut() {
                        group.agents.push(agent_token(value));
                    }
                }
                "allow" | "disallow" => {
                    in_agent_lines = false;
                    // Rules before the first user-agent line belong to no group.
                    if let Some(group) = groups.last_mut() {
                        // An empty pattern matches nothing (`Disallow:` = allow all).
                        if !value.is_empty() {
                            group.rules.push(Rule {
                                allow: key == "allow",
                                pattern: normalize_for_match(value),
                            });
                        }
                    }
                }
                "crawl-delay" => {
                    in_agent_lines = false;
                    if let Some(group) = groups.last_mut()
                        && let Ok(secs) = value.parse::<f64>()
                        && secs.is_finite()
                        && secs >= 0.0
                    {
                        group.crawl_delay = Some(secs);
                    }
                }
                // Sitemaps are global and do not affect grouping.
                "sitemap" => sitemaps.push(value.to_owned()),
                // Unknown lines neither open nor close a group.
                _ => {}
            }
        }

        let matching: Vec<&Group> = {
            let specific: Vec<&Group> = groups
                .iter()
                .filter(|g| g.agents.contains(&token))
                .collect();
            if specific.is_empty() {
                groups
                    .iter()
                    .filter(|g| g.agents.iter().any(|a| a == "*"))
                    .collect()
            } else {
                specific
            }
        };

        let rules = matching
            .iter()
            .flat_map(|g| g.rules.iter().cloned())
            .collect();
        // When several groups apply, the most conservative delay wins.
        let crawl_delay = matching
            .iter()
            .filter_map(|g| g.crawl_delay)
            .fold(None, |acc: Option<f64>, d| {
                Some(acc.map_or(d, |a| a.max(d)))
            })
            .and_then(|secs| Duration::try_from_secs_f64(secs).ok());

        Self {
            rules,
            crawl_delay,
            sitemaps,
        }
    }

    /// Whether a path (with optional `?query`) may be fetched.
    pub fn is_allowed(&self, path_and_query: &str) -> bool {
        let target = normalize_for_match(path_and_query);
        if target == "/robots.txt" {
            return true;
        }
        let mut best: Option<(usize, bool)> = None;
        for rule in &self.rules {
            if !pattern_matches(&rule.pattern, &target) {
                continue;
            }
            let len = rule.pattern.len();
            best = match best {
                Some((best_len, best_allow))
                    if len < best_len || (len == best_len && (best_allow || !rule.allow)) =>
                {
                    Some((best_len, best_allow))
                }
                _ => Some((len, rule.allow)),
            };
        }
        best.is_none_or(|(_, allow)| allow)
    }

    pub fn crawl_delay(&self) -> Option<Duration> {
        self.crawl_delay
    }

    pub fn sitemaps(&self) -> &[String] {
        &self.sitemaps
    }
}

/// Extracts the product token from a `User-agent` value (`Foo-Bot/1.2` -> `foo-bot`).
fn agent_token(value: &str) -> String {
    let token: String = value
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '*'))
        .collect();
    token.to_ascii_lowercase()
}

/// Upper-cases existing percent-escapes and escapes bytes outside printable
/// ASCII (and a stray `%` that does not start an escape), so that patterns and
/// URL paths compare consistently.
fn normalize_for_match(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
        {
            out.push('%');
            out.push(char::from(bytes[i + 1].to_ascii_uppercase()));
            out.push(char::from(bytes[i + 2].to_ascii_uppercase()));
            i += 3;
        } else {
            if b <= 0x20 || b >= 0x7f || b == b'%' {
                out.push_str(&format!("%{b:02X}"));
            } else {
                out.push(char::from(b));
            }
            i += 1;
        }
    }
    out
}

/// Matches a robots.txt pattern (`*` wildcard, trailing `$` anchor) against the
/// start of `path`.
fn pattern_matches(pattern: &str, path: &str) -> bool {
    let (pattern, anchored) = match pattern.strip_suffix('$') {
        Some(rest) => (rest, true),
        None => (pattern, false),
    };
    let p = pattern.as_bytes();
    let s = path.as_bytes();
    let (mut pi, mut si) = (0usize, 0usize);
    // Position after the most recent `*` and the input position it is trying.
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pi == p.len() {
            if !anchored || si == s.len() {
                return true;
            }
        } else if p[pi] == b'*' {
            pi += 1;
            star = Some((pi, si));
            continue;
        } else if si < s.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
            continue;
        }
        // Mismatch: let the last `*` absorb one more byte, if possible.
        match star {
            Some((star_pi, star_si)) if star_si < s.len() => {
                pi = star_pi;
                si = star_si + 1;
                star = Some((star_pi, star_si + 1));
            }
            _ => return false,
        }
    }
}

/// The path-and-query string robots rules are matched against.
pub fn match_target(url: &Url) -> String {
    match url.query() {
        Some(query) => format!("{}?{}", url.path(), query),
        None => url.path().to_owned(),
    }
}

/// The robots.txt state of one origin.
#[derive(Debug, Clone)]
pub enum RobotsPolicy {
    /// No robots.txt (4xx): no restrictions.
    AllowAll,
    /// robots.txt could not be fetched (5xx, 429, network error): RFC 9309
    /// requires assuming complete disallow.
    Unreachable(String),
    Rules(RobotsTxt),
}

/// Decision for one URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RobotsVerdict {
    Allowed,
    Disallowed,
    Unreachable(String),
}

impl RobotsPolicy {
    pub fn check(&self, url: &Url) -> RobotsVerdict {
        match self {
            Self::AllowAll => RobotsVerdict::Allowed,
            Self::Unreachable(reason) => RobotsVerdict::Unreachable(reason.clone()),
            Self::Rules(rules) if rules.is_allowed(&match_target(url)) => RobotsVerdict::Allowed,
            Self::Rules(_) => RobotsVerdict::Disallowed,
        }
    }

    pub fn crawl_delay(&self) -> Option<Duration> {
        match self {
            Self::Rules(rules) => rules.crawl_delay(),
            _ => None,
        }
    }
}

/// Fetches robots.txt at most once per origin and shares the result.
#[derive(Debug)]
pub struct RobotsCache {
    product_token: String,
    entries: Mutex<HashMap<String, Arc<OnceCell<Arc<RobotsPolicy>>>>>,
}

impl RobotsCache {
    pub fn new(product_token: impl Into<String>) -> Self {
        Self {
            product_token: product_token.into(),
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the robots policy for `url`'s origin, fetching it on first use.
    /// Concurrent callers for the same origin share a single fetch.
    pub async fn policy_for(
        &self,
        url: &Url,
        fetcher: &Fetcher,
        cancel: &CancellationToken,
    ) -> Result<Arc<RobotsPolicy>, Cancelled> {
        let cell = {
            let mut entries = lock(&self.entries);
            Arc::clone(entries.entry(origin_key(url)).or_default())
        };
        let policy = cell
            .get_or_try_init(|| async {
                let policy = self.fetch(url, fetcher, cancel).await?;
                Ok::<_, Cancelled>(Arc::new(policy))
            })
            .await?;
        Ok(Arc::clone(policy))
    }

    async fn fetch(
        &self,
        url: &Url,
        fetcher: &Fetcher,
        cancel: &CancellationToken,
    ) -> Result<RobotsPolicy, Cancelled> {
        let mut target = match url.join("/robots.txt") {
            Ok(target) => target,
            Err(err) => {
                return Ok(RobotsPolicy::Unreachable(format!(
                    "invalid robots.txt URL: {err}"
                )));
            }
        };
        let options = FetchOptions {
            max_body_bytes: ROBOTS_MAX_BYTES,
            accept_content_types: Vec::new(),
            truncate_oversized: true,
        };
        for _ in 0..=ROBOTS_MAX_REDIRECTS {
            let report = fetcher.fetch(&target, &options, cancel).await;
            match report.result {
                Ok(FetchOutcome::Body(body)) => {
                    let robots = RobotsTxt::parse(
                        &String::from_utf8_lossy(&body.bytes),
                        &self.product_token,
                    );
                    tracing::debug!(
                        robots_url = %target,
                        rules = robots.rules.len(),
                        crawl_delay = ?robots.crawl_delay,
                        "loaded robots.txt"
                    );
                    return Ok(RobotsPolicy::Rules(robots));
                }
                Ok(FetchOutcome::Redirect { location, .. }) => target = location,
                Err(FetchError::Cancelled) => return Err(Cancelled),
                Err(FetchError::HttpStatus { status, .. })
                    if (400..500).contains(&status) && status != 429 =>
                {
                    tracing::debug!(robots_url = %target, status, "no robots.txt; no restrictions apply");
                    return Ok(RobotsPolicy::AllowAll);
                }
                Err(err) => {
                    tracing::warn!(
                        robots_url = %target,
                        error = %err,
                        "robots.txt unreachable; treating the origin as fully disallowed"
                    );
                    return Ok(RobotsPolicy::Unreachable(format!(
                        "robots.txt unreachable: {err}"
                    )));
                }
            }
        }
        // RFC 9309 §2.3.1.2: after five redirects the file MAY be treated as unavailable.
        Ok(RobotsPolicy::AllowAll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "rust-scraper";

    fn robots(body: &str) -> RobotsTxt {
        RobotsTxt::parse(body, TOKEN)
    }

    #[test]
    fn applies_star_group_rules_and_crawl_delay() {
        let r = robots(
            "User-agent: *\nDisallow: /private/\nAllow: /private/public.html\nCrawl-delay: 2.5\n",
        );
        assert!(r.is_allowed("/"));
        assert!(r.is_allowed("/other/page"));
        assert!(!r.is_allowed("/private/secret"));
        assert!(r.is_allowed("/private/public.html"));
        assert_eq!(r.crawl_delay(), Some(Duration::from_millis(2500)));
    }

    #[test]
    fn specific_group_replaces_star_group() {
        let body = "User-agent: *\nDisallow: /\n\nUser-agent: Rust-Scraper\nDisallow: /admin\n";
        let ours = robots(body);
        assert!(ours.is_allowed("/page"));
        assert!(!ours.is_allowed("/admin/users"));
        let other = RobotsTxt::parse(body, "otherbot");
        assert!(!other.is_allowed("/page"));
    }

    #[test]
    fn merges_groups_and_multi_agent_groups() {
        let body = "User-agent: foo\nUser-agent: rust-scraper/1.0\nDisallow: /a\n\n\
                    User-agent: bar\nDisallow: /b\n\n\
                    User-agent: RUST-SCRAPER\nDisallow: /c\nCrawl-delay: 1\n";
        let r = robots(body);
        assert!(!r.is_allowed("/a"));
        assert!(r.is_allowed("/b"));
        assert!(!r.is_allowed("/c"));
        assert_eq!(r.crawl_delay(), Some(Duration::from_secs(1)));
    }

    #[test]
    fn longest_match_wins_and_allow_wins_ties() {
        let r = robots(
            "User-agent: *\nDisallow: /folder/\nAllow: /folder/page\nAllow: /same\nDisallow: /same\n",
        );
        assert!(r.is_allowed("/folder/page.html"));
        assert!(!r.is_allowed("/folder/other"));
        assert!(r.is_allowed("/same"));
    }

    #[test]
    fn supports_wildcards_and_end_anchor() {
        let r = robots(
            "User-agent: *\nDisallow: /*.php$\nDisallow: /search?*q=\nAllow: /search?q=ok\nDisallow: /*/tmp/\n",
        );
        assert!(!r.is_allowed("/index.php"));
        assert!(r.is_allowed("/index.php?x=1"));
        assert!(r.is_allowed("/index.phpx"));
        assert!(!r.is_allowed("/search?lang=en&q=rust"));
        assert!(r.is_allowed("/search?q=ok"));
        assert!(!r.is_allowed("/a/b/tmp/file"));
        assert!(r.is_allowed("/tmp/file"));
    }

    #[test]
    fn wildcards_span_segments_and_an_allow_breaks_a_tie() {
        // Both patterns are two bytes long, so the Allow wins for the root.
        let r = robots("User-agent: *\nDisallow: /*\nAllow: /$\n");
        assert!(r.is_allowed("/"));
        assert!(!r.is_allowed("/a"));

        let r = robots(
            "User-agent: *\nDisallow: /a*b*c$\nDisallow: /search/*/page\nDisallow: /**/private\n",
        );
        assert!(!r.is_allowed("/abc"));
        assert!(!r.is_allowed("/aXbYc"));
        assert!(r.is_allowed("/aXbYc/d"), "the $ anchor ends the pattern");
        assert!(r.is_allowed("/aXbY"));
        assert!(!r.is_allowed("/search/x/page"));
        assert!(!r.is_allowed("/search/x/page/2"));
        assert!(r.is_allowed("/search/page"));
        assert!(!r.is_allowed("/a/private/b"));
        assert!(r.is_allowed("/private"));
    }

    #[test]
    fn empty_disallow_and_missing_groups_allow_everything() {
        assert!(robots("User-agent: *\nDisallow:\n").is_allowed("/anything"));
        assert!(robots("").is_allowed("/anything"));
        assert!(robots("User-agent: googlebot\nDisallow: /\n").is_allowed("/x"));
        // Rules before any user-agent line are ignored.
        assert!(robots("Disallow: /\nUser-agent: *\nAllow: /\n").is_allowed("/x"));
    }

    #[test]
    fn tolerates_comments_bom_crlf_and_case() {
        let r = robots(
            "\u{feff}# comment\r\nUSER-AGENT: * # all bots\r\nDISALLOW: /x # no\r\nSitemap: https://e.com/s.xml\r\n",
        );
        assert!(!r.is_allowed("/x/y"));
        assert!(r.is_allowed("/y"));
        assert_eq!(r.sitemaps(), ["https://e.com/s.xml"]);
    }

    #[test]
    fn robots_txt_itself_is_always_allowed() {
        assert!(robots("User-agent: *\nDisallow: /\n").is_allowed("/robots.txt"));
    }

    #[test]
    fn normalizes_percent_encoding() {
        let r = robots("User-agent: *\nDisallow: /%7euser\nDisallow: /café\n");
        assert!(!r.is_allowed("/%7Euser/home"));
        assert!(!r.is_allowed("/caf%C3%A9/menu"));
        assert!(r.is_allowed("/cafe"));
    }

    #[test]
    fn escapes_a_stray_percent_sign() {
        // `%` without two hex digits is literal, so both sides must encode it
        // the same way to match.
        let r = robots("User-agent: *\nDisallow: /100%$\n");
        assert!(!r.is_allowed("/100%25"));
        assert!(!r.is_allowed("/100%"));
        assert!(r.is_allowed("/100%25x"));
    }

    #[test]
    fn ignores_invalid_crawl_delay() {
        assert_eq!(
            robots("User-agent: *\nCrawl-delay: soon\n").crawl_delay(),
            None
        );
        assert_eq!(
            robots("User-agent: *\nCrawl-delay: -3\n").crawl_delay(),
            None
        );
    }

    #[test]
    fn policy_verdicts_use_path_and_query() {
        let policy = RobotsPolicy::Rules(robots("User-agent: *\nDisallow: /*?session=\n"));
        let blocked = Url::parse("https://e.com/page?session=1").unwrap();
        let allowed = Url::parse("https://e.com/page?id=1").unwrap();
        assert_eq!(policy.check(&blocked), RobotsVerdict::Disallowed);
        assert_eq!(policy.check(&allowed), RobotsVerdict::Allowed);
        assert!(matches!(
            RobotsPolicy::Unreachable("x".into()).check(&allowed),
            RobotsVerdict::Unreachable(_)
        ));
    }
}
