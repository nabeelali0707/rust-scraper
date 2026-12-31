//! `sitemap.xml` support: read `<loc>` entries from a sitemap or a sitemap
//! index and turn them into crawl seeds.
//!
//! Sitemaps are fetched with the same client as pages, so SSRF protection,
//! proxies, timeouts, retries and rate limits apply. A broken or missing
//! sitemap is logged and skipped; it never aborts the crawl.

use std::collections::{HashSet, VecDeque};
use std::sync::LazyLock;

use tokio_util::sync::CancellationToken;
use url::Url;

use crate::fetcher::{FetchOptions, FetchOutcome, Fetcher};

/// Largest sitemap body kept; longer bodies are cut. The sitemap protocol
/// limits one file to 50 MB uncompressed.
pub const MAX_SITEMAP_BYTES: u64 = 50 * 1024 * 1024;

/// Most sitemap files read for one crawl, so an index cannot run away.
pub const MAX_SITEMAP_FETCHES: usize = 100;

/// How deep sitemap indexes may nest.
pub const MAX_SITEMAP_DEPTH: u8 = 3;

static LOC: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?is)<loc[^>]*>(.*?)</loc>").expect("valid regex"));
static SITEMAP_INDEX: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)<sitemapindex[\s>]").expect("valid regex"));
static ENTITY: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"&(lt|gt|quot|apos|amp|#x[0-9a-fA-F]{1,6}|#[0-9]{1,7});")
        .expect("valid regex")
});

/// True when `xml` is a sitemap index (a list of other sitemaps). The tag name
/// must end at whitespace or `>`, so the same text inside a URL or a comment
/// does not count.
pub fn is_index(xml: &str) -> bool {
    SITEMAP_INDEX.is_match(xml)
}

/// The URLs listed in `xml`, in document order, with XML entities decoded and
/// `<![CDATA[...]]>` wrappers removed.
pub fn locations(xml: &str) -> Vec<String> {
    LOC.captures_iter(xml)
        .map(|capture| unescape(strip_cdata(capture[1].trim())))
        .filter(|url| !url.is_empty())
        .collect()
}

/// Removes a `<![CDATA[` ... `]]>` wrapper around a location value.
fn strip_cdata(text: &str) -> &str {
    text.strip_prefix("<![CDATA[")
        .and_then(|rest| rest.strip_suffix("]]>"))
        .unwrap_or(text)
        .trim()
}

/// Decodes the five predefined XML entities and numeric character references
/// (`&#38;`, `&#x26;`). Anything else, and any invalid code point, is left as
/// is. Everything is decoded in one pass, so a doubly escaped value such as
/// `&amp;lt;` becomes `&lt;` and not `<`.
fn unescape(text: &str) -> String {
    ENTITY
        .replace_all(text, |captures: &regex::Captures| {
            let whole = &captures[0];
            let name = &captures[1];
            let decoded = match name {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "amp" => Some('&'),
                numeric => {
                    let code = match numeric.strip_prefix("#x") {
                        Some(hex) => u32::from_str_radix(hex, 16).ok(),
                        None => numeric
                            .strip_prefix('#')
                            .and_then(|dec| dec.parse::<u32>().ok()),
                    };
                    code.and_then(char::from_u32).filter(|c| *c != '\0')
                }
            };
            decoded.map_or_else(|| whole.to_owned(), String::from)
        })
        .into_owned()
}

/// Reads `roots` and every sitemap index below them, and returns the page URLs
/// (at most `max_urls`). Failed sitemaps are logged and skipped.
pub async fn collect(
    fetcher: &Fetcher,
    roots: &[Url],
    cancel: &CancellationToken,
    max_urls: usize,
) -> Vec<String> {
    let mut queue: VecDeque<(Url, u8)> = roots.iter().cloned().map(|url| (url, 0)).collect();
    let mut seen = HashSet::new();
    // Page URLs already taken, so a repeated entry does not use up the cap.
    let mut seen_urls = HashSet::new();
    let mut urls = Vec::new();
    let mut fetches = 0usize;
    let mut limited = false;

    while let Some((url, depth)) = queue.pop_front() {
        if cancel.is_cancelled() || urls.len() >= max_urls {
            break;
        }
        if fetches >= MAX_SITEMAP_FETCHES {
            // A sitemap is still queued, so this limit is what stops the loop.
            limited = true;
            break;
        }
        if !seen.insert(url.to_string()) {
            continue;
        }
        fetches += 1;
        let options = FetchOptions {
            max_body_bytes: MAX_SITEMAP_BYTES,
            accept_content_types: Vec::new(),
            truncate_oversized: true,
        };
        let xml = match fetcher.fetch(&url, &options, cancel).await.result {
            Ok(FetchOutcome::Body(body)) => String::from_utf8_lossy(&body.bytes).into_owned(),
            Ok(FetchOutcome::Redirect { location, .. }) => {
                tracing::warn!(sitemap = %url, %location, "sitemap redirects; add the target URL with --sitemap");
                continue;
            }
            Err(err) => {
                tracing::warn!(sitemap = %url, %err, "cannot read sitemap");
                continue;
            }
        };
        let index = is_index(&xml);
        let found = locations(&xml);
        tracing::info!(
            sitemap = %url,
            kind = if index { "index" } else { "urlset" },
            entries = found.len(),
            "read sitemap"
        );
        for entry in found {
            let Ok(child) = Url::parse(&entry) else {
                tracing::debug!(entry, "skipping invalid sitemap URL");
                continue;
            };
            if index {
                if depth < MAX_SITEMAP_DEPTH {
                    queue.push_back((child, depth + 1));
                }
            } else if urls.len() < max_urls && seen_urls.insert(child.to_string()) {
                urls.push(entry);
            }
        }
    }

    if limited {
        tracing::warn!(
            limit = MAX_SITEMAP_FETCHES,
            "sitemap limit reached; further sitemaps were skipped"
        );
    }
    urls
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_locations_in_order() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
            <urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
              <url><loc>https://example.com/a</loc></url>
              <url>
                <loc> https://example.com/b?x=1&amp;y=2 </loc>
                <lastmod>2026-01-01</lastmod>
              </url>
            </urlset>"#;
        assert!(!is_index(xml));
        assert_eq!(
            locations(xml),
            [
                "https://example.com/a".to_owned(),
                "https://example.com/b?x=1&y=2".to_owned()
            ]
        );
    }

    #[test]
    fn detects_a_sitemap_index() {
        let xml = r#"<sitemapindex><sitemap><loc>https://example.com/s1.xml</loc></sitemap></sitemapindex>"#;
        assert!(is_index(xml));
        assert_eq!(locations(xml), ["https://example.com/s1.xml"]);
    }

    #[test]
    fn decodes_entities_and_ignores_empty_locations() {
        assert_eq!(locations("<loc>&lt;a&gt;</loc><loc> </loc>"), ["<a>"]);
        assert_eq!(
            locations("<loc>&quot;q&quot; &apos;s&apos;</loc>"),
            ["\"q\" 's'"]
        );
        assert_eq!(locations("<loc>&amp;amp;</loc>"), ["&amp;"]);
        assert_eq!(locations("no loc here"), Vec::<String>::new());
    }

    #[test]
    fn decodes_numeric_character_references() {
        assert_eq!(
            locations("<loc>https://example.com/?a&#61;1&#38;b&#x3D;2</loc>"),
            ["https://example.com/?a=1&b=2"]
        );
        // A numeric reference is decoded once, so its result is not decoded again.
        assert_eq!(
            locations("<loc>https://example.com/&#38;lt;</loc>"),
            ["https://example.com/&lt;"]
        );
        // Malformed or out-of-range references stay as text.
        assert_eq!(
            locations("<loc>https://example.com/&#xZZ;&#x110000;&#0;</loc>"),
            ["https://example.com/&#xZZ;&#x110000;&#0;"]
        );
    }

    #[test]
    fn strips_cdata_wrappers_from_locations() {
        let xml = r#"<urlset>
            <url><loc><![CDATA[https://example.com/a?x=1&y=2]]></loc></url>
            <url><loc><![CDATA[ https://example.com/b ]]></loc></url>
        </urlset>"#;
        assert_eq!(
            locations(xml),
            ["https://example.com/a?x=1&y=2", "https://example.com/b"]
        );
    }

    #[test]
    fn an_index_tag_must_be_a_real_tag() {
        assert!(is_index(
            "<sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">"
        ));
        assert!(is_index("<sitemapindex>"));
        let urlset =
            r#"<urlset><url><loc>https://example.com/&lt;sitemapindex</loc></url></urlset>"#;
        assert!(!is_index(urlset));
        let raw = r#"<urlset><url><loc>https://example.com/<sitemapindex</loc></url></urlset>"#;
        assert!(!is_index(raw));
    }
}
