//! HTML parsing: field extraction, text normalization, link discovery and
//! record validation.
//!
//! Everything here is synchronous on purpose. `scraper::Html` is `!Send`, so the
//! pipeline runs [`parse_page`] on a blocking thread and only owned results
//! (strings and URLs) ever cross back into async code. Static selectors are
//! compiled once via `LazyLock`; user selectors are compiled once while the
//! configuration is loaded (see [`crate::config`]).

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use scraper::{ElementRef, Html, Selector};
use serde::{Deserialize, Serialize};
use url::Url;

/// Default selector for link discovery.
pub const DEFAULT_LINK_SELECTOR: &str = "a[href], area[href]";

static BASE_HREF: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("base[href]").expect("static selector is valid"));
static META_NAMED: LazyLock<Selector> =
    LazyLock::new(|| Selector::parse("meta[name]").expect("static selector is valid"));
static META_CHARSET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<meta[^>]*?charset\s*=\s*["']?\s*([a-z0-9_:.\-]+)"#)
        .expect("static regex is valid")
});

/// What to extract from an element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    /// Whitespace-normalized text content (default).
    Text,
    /// Outer HTML of the element.
    Html,
    /// Inner HTML of the element.
    InnerHtml,
    /// The value of an attribute (`attr`).
    Attribute,
}

/// A compiled field rule.
#[derive(Debug, Clone)]
pub struct FieldRule {
    pub name: String,
    /// `None` targets the scope element itself (the item, or `<html>`).
    pub selector: Option<Selector>,
    pub kind: FieldKind,
    pub attribute: Option<String>,
    pub required: bool,
    pub multiple: bool,
    /// Resolve attribute values against the page URL.
    pub absolute_url: bool,
}

/// Compiled extraction rules.
#[derive(Debug, Clone)]
pub struct ExtractRules {
    /// Each element matching `item` yields one record; `None` = one record per page.
    pub item: Option<Selector>,
    pub item_source: Option<String>,
    pub fields: Vec<FieldRule>,
    /// Only pages whose URL matches one of these regexes are extracted (empty = all).
    pub page_filter: Vec<Regex>,
}

impl ExtractRules {
    pub fn applies_to(&self, url: &Url) -> bool {
        self.page_filter.is_empty() || self.page_filter.iter().any(|re| re.is_match(url.as_str()))
    }
}

/// One extracted value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FieldValue {
    Missing,
    Text(String),
    List(Vec<String>),
}

impl FieldValue {
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Missing)
    }
}

/// Outcome of running extraction rules on one page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Extraction {
    /// Valid records; each holds one value per configured field, in order.
    pub records: Vec<Vec<FieldValue>>,
    /// Elements matched by the item selector (1 when there is no item selector).
    pub items_matched: usize,
    /// Items dropped by validation.
    pub invalid_items: usize,
    /// Required fields that were missing on at least one dropped item.
    pub missing_required: BTreeSet<String>,
}

impl Extraction {
    /// Explains why a page produced no records.
    pub fn miss_reason(&self, item_source: Option<&str>) -> String {
        if self.items_matched == 0 {
            match item_source {
                Some(selector) => format!("item selector `{selector}` matched no elements"),
                None => "no fields matched".to_owned(),
            }
        } else if !self.missing_required.is_empty() {
            format!(
                "{} item(s) missing required field(s): {}",
                self.invalid_items,
                self.missing_required
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else {
            format!(
                "{} item(s) matched but none of the fields had a value",
                self.items_matched
            )
        }
    }
}

/// What [`parse_page`] should look for.
#[derive(Debug, Clone, Copy, Default)]
pub struct ParseRequest<'a> {
    pub extract: Option<&'a ExtractRules>,
    pub links: Option<&'a Selector>,
    pub pagination: Option<&'a Selector>,
    /// Honor `<meta name="robots" content="nofollow">` for link discovery.
    pub respect_nofollow: bool,
    /// `X-Robots-Tag` response headers, one per line.
    pub x_robots_tag: Option<&'a str>,
    /// Product token that may also be used as a meta tag name (e.g. `<meta name="rust-scraper">`).
    pub robots_token: &'a str,
}

/// Everything learned from one HTML document.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedPage {
    /// `None` when extraction was not requested for this page.
    pub extraction: Option<Extraction>,
    pub links: Vec<Url>,
    pub next_pages: Vec<Url>,
    /// `href`s that could not be resolved to a URL.
    pub invalid_links: usize,
    pub nofollow: bool,
    /// The page asked not to be indexed, so extraction was skipped.
    pub noindex: bool,
}

/// Parses an HTML document. Pure and synchronous; call it from a blocking thread.
pub fn parse_page(html: &str, page_url: &Url, request: &ParseRequest<'_>) -> ParsedPage {
    let document = Html::parse_document(html);
    let base = document_base(&document, page_url);
    let mut page = ParsedPage {
        extraction: request
            .extract
            .map(|rules| extract(&document, &base, rules)),
        ..ParsedPage::default()
    };

    if request.respect_nofollow {
        page.nofollow = header_directive(request.x_robots_tag, request.robots_token, "nofollow")
            || meta_directive(&document, request.robots_token, "nofollow");
        let noindex = header_directive(request.x_robots_tag, request.robots_token, "noindex")
            || meta_directive(&document, request.robots_token, "noindex");
        if noindex {
            page.noindex = true;
            page.extraction = None;
        }
    }
    if page.nofollow {
        return page;
    }
    if let Some(selector) = request.links {
        page.links = collect_links(&document, &base, selector, &mut page.invalid_links);
    }
    if let Some(selector) = request.pagination {
        page.next_pages = collect_links(&document, &base, selector, &mut page.invalid_links);
    }
    page
}

fn extract(document: &Html, base: &Url, rules: &ExtractRules) -> Extraction {
    let scopes: Vec<ElementRef<'_>> = match &rules.item {
        Some(item) => document.select(item).collect(),
        None => vec![document.root_element()],
    };
    let mut out = Extraction {
        items_matched: scopes.len(),
        ..Extraction::default()
    };
    for scope in scopes {
        let values: Vec<FieldValue> = rules
            .fields
            .iter()
            .map(|field| extract_field(scope, field, base))
            .collect();
        let missing: Vec<&str> = rules
            .fields
            .iter()
            .zip(&values)
            .filter(|(field, value)| field.required && value.is_missing())
            .map(|(field, _)| field.name.as_str())
            .collect();
        let has_any_value = values.iter().any(|v| !v.is_missing());
        if missing.is_empty() && has_any_value {
            out.records.push(values);
        } else {
            out.invalid_items += 1;
            out.missing_required
                .extend(missing.into_iter().map(str::to_owned));
        }
    }
    out
}

fn extract_field(scope: ElementRef<'_>, rule: &FieldRule, base: &Url) -> FieldValue {
    let mut values = Vec::new();
    let mut push = |element: ElementRef<'_>| -> bool {
        if let Some(value) = field_value(element, rule, base) {
            values.push(value);
            return !rule.multiple; // stop after the first value for single fields
        }
        false
    };
    match &rule.selector {
        Some(selector) => {
            for element in scope.select(selector) {
                if push(element) {
                    break;
                }
            }
        }
        None => {
            push(scope);
        }
    }
    match (rule.multiple, values.len()) {
        (_, 0) => FieldValue::Missing,
        (true, _) => FieldValue::List(values),
        (false, _) => FieldValue::Text(values.swap_remove(0)),
    }
}

fn field_value(element: ElementRef<'_>, rule: &FieldRule, base: &Url) -> Option<String> {
    let value = match rule.kind {
        FieldKind::Text => normalize_text(element.text()),
        FieldKind::Html => element.html().trim().to_owned(),
        FieldKind::InnerHtml => element.inner_html().trim().to_owned(),
        FieldKind::Attribute => {
            let raw = normalize_text([element.attr(rule.attribute.as_deref()?)?]);
            if rule.absolute_url && !raw.is_empty() {
                base.join(&raw).ok()?.to_string()
            } else {
                raw
            }
        }
    };
    (!value.is_empty()).then_some(value)
}

/// Collapses runs of whitespace into single spaces, trims, and drops control
/// characters.
pub fn normalize_text<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for part in parts {
        for ch in part.chars() {
            if ch.is_whitespace() || ch == '\u{200b}' {
                pending_space = !out.is_empty();
            } else if !ch.is_control() {
                if pending_space {
                    out.push(' ');
                    pending_space = false;
                }
                out.push(ch);
            }
        }
    }
    out
}

/// The URL relative links resolve against: `<base href>` if present and valid.
fn document_base(document: &Html, page_url: &Url) -> Url {
    document
        .select(&BASE_HREF)
        .next()
        .and_then(|el| el.attr("href"))
        .and_then(|href| page_url.join(href.trim()).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .unwrap_or_else(|| page_url.clone())
}

/// True when an `X-Robots-Tag` value contains `wanted` (`nofollow` or
/// `noindex`). Each header line starts with no agent. An agent prefix
/// (`googlebot: noindex, nofollow`) applies to every rule after it on the same
/// line, and only the generic form and rules for our own token apply.
fn header_directive(value: Option<&str>, robots_token: &str, wanted: &str) -> bool {
    let Some(value) = value else {
        return false;
    };
    value.lines().any(|line| {
        let mut agents: Option<&str> = None;
        line.split(',').any(|directive| {
            let directive = directive.trim();
            let rule = match directive.split_once(':') {
                Some((agent, rule)) => {
                    agents = Some(agent.trim());
                    rule.trim()
                }
                None => directive,
            };
            let applies = match agents {
                None => true,
                Some(agents) => agents.split_whitespace().any(|agent| {
                    !robots_token.is_empty() && agent.eq_ignore_ascii_case(robots_token)
                }),
            };
            applies && robots_directive_matches(rule, wanted)
        })
    })
}

/// `none` is shorthand for both `noindex` and `nofollow`.
fn robots_directive_matches(rule: &str, wanted: &str) -> bool {
    rule.eq_ignore_ascii_case(wanted)
        || (rule.eq_ignore_ascii_case("none") && matches!(wanted, "nofollow" | "noindex"))
}

fn meta_directive(document: &Html, robots_token: &str, wanted: &str) -> bool {
    document.select(&META_NAMED).any(|meta| {
        let name = meta.attr("name").unwrap_or_default().trim();
        let applies = name.eq_ignore_ascii_case("robots")
            || (!robots_token.is_empty() && name.eq_ignore_ascii_case(robots_token));
        applies
            && meta.attr("content").is_some_and(|content| {
                content
                    .split(',')
                    .any(|directive| robots_directive_matches(directive.trim(), wanted))
            })
    })
}

fn collect_links(
    document: &Html,
    base: &Url,
    selector: &Selector,
    invalid: &mut usize,
) -> Vec<Url> {
    let mut seen = HashSet::new();
    let mut links = Vec::new();
    for element in document.select(selector) {
        let Some(href) = element.attr("href").or_else(|| element.attr("src")) else {
            continue;
        };
        match resolve_link(base, href) {
            Ok(Some(url)) => {
                if seen.insert(url.as_str().to_owned()) {
                    links.push(url);
                }
            }
            Ok(None) => {}
            Err(_) => *invalid += 1,
        }
    }
    links
}

/// Resolves an `href` against `base`. Returns `Ok(None)` for links that are not
/// crawlable (fragments, `mailto:`, `javascript:`, other schemes).
pub fn resolve_link(base: &Url, href: &str) -> Result<Option<Url>, url::ParseError> {
    let href = href.trim();
    if href.is_empty() || href.starts_with('#') {
        return Ok(None);
    }
    let url = base.join(href)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Ok(None);
    }
    Ok(Some(normalize_url(url)))
}

/// Canonical form used for de-duplication: fragment removed. (The `url` crate
/// already lower-cases scheme and host, drops default ports and resolves dot
/// segments.)
pub fn normalize_url(mut url: Url) -> Url {
    url.set_fragment(None);
    url
}

/// Origin key used for robots.txt caching and rate limiting (`scheme://host:port`).
pub fn origin_key(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// The MIME essence of a `Content-Type` value (`text/html; charset=x` -> `text/html`).
pub fn mime_essence(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Cheap check used when a response has no `Content-Type`.
pub fn looks_like_html(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
    head.trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with('<')
}

/// Decodes an HTML body: BOM, then `Content-Type` charset, then `<meta charset>`
/// in the first KiB, then UTF-8. Invalid sequences become U+FFFD.
pub fn decode_html(bytes: &[u8], content_type: Option<&str>) -> String {
    let label = content_type
        .and_then(charset_param)
        .or_else(|| sniff_meta_charset(bytes));
    let encoding = label
        .and_then(|label| encoding_rs::Encoding::for_label(label.as_bytes()))
        .unwrap_or(encoding_rs::UTF_8);
    // `decode` performs BOM sniffing, which takes precedence over the label.
    let (text, _, _) = encoding.decode(bytes);
    text.into_owned()
}

fn charset_param(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (key, value) = param.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches(['"', '\'']).to_owned())
    })
}

fn sniff_meta_charset(bytes: &[u8]) -> Option<String> {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]);
    META_CHARSET
        .captures(&head)
        .map(|captures| captures[1].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sel(css: &str) -> Selector {
        Selector::parse(css).unwrap()
    }

    fn field(name: &str, selector: Option<&str>) -> FieldRule {
        FieldRule {
            name: name.into(),
            selector: selector.map(sel),
            kind: FieldKind::Text,
            attribute: None,
            required: false,
            multiple: false,
            absolute_url: false,
        }
    }

    fn page_url() -> Url {
        Url::parse("https://shop.example/catalog/page-1.html").unwrap()
    }

    const LISTING: &str = r##"
        <html><head><title>Shop</title></head><body>
          <article class="product" data-id="1">
            <h2><a href="/p/widget">  Super
                Widget </a></h2>
            <span class="price">$9.99</span>
            <ul><li class="tag">blue</li><li class="tag">new</li></ul>
          </article>
          <article class="product" data-id="2">
            <h2><a href="../p/gadget#reviews">Gadget</a></h2>
            <span class="price"> </span>
          </article>
          <article class="product" data-id="3">
            <h2><a href="https://other.example/p/thing">Thing</a></h2>
            <span class="price">$1.00</span>
          </article>
          <a class="next" href="page-2.html">Next</a>
          <a href="mailto:hi@shop.example">Mail</a>
          <a href="javascript:void(0)">JS</a>
          <a href="#top">Top</a>
          <a href="http://[::1">Broken</a>
        </body></html>"##;

    fn product_rules() -> ExtractRules {
        let mut title = field("title", Some("h2 a"));
        title.required = true;
        let mut price = field("price", Some(".price"));
        price.required = true;
        let mut url = field("url", Some("h2 a"));
        url.kind = FieldKind::Attribute;
        url.attribute = Some("href".into());
        url.absolute_url = true;
        let mut tags = field("tags", Some(".tag"));
        tags.multiple = true;
        let mut id = field("id", None);
        id.kind = FieldKind::Attribute;
        id.attribute = Some("data-id".into());
        ExtractRules {
            item: Some(sel("article.product")),
            item_source: Some("article.product".into()),
            fields: vec![title, price, url, tags, id],
            page_filter: vec![],
        }
    }

    #[test]
    fn extracts_items_with_validation() {
        let rules = product_rules();
        let page = parse_page(
            LISTING,
            &page_url(),
            &ParseRequest {
                extract: Some(&rules),
                ..ParseRequest::default()
            },
        );
        let extraction = page.extraction.unwrap();
        assert_eq!(extraction.items_matched, 3);
        assert_eq!(extraction.invalid_items, 1, "item 2 has an empty price");
        assert_eq!(
            extraction.missing_required,
            BTreeSet::from(["price".to_owned()])
        );
        assert_eq!(
            extraction.records[0],
            vec![
                FieldValue::Text("Super Widget".into()),
                FieldValue::Text("$9.99".into()),
                FieldValue::Text("https://shop.example/p/widget".into()),
                FieldValue::List(vec!["blue".into(), "new".into()]),
                FieldValue::Text("1".into()),
            ]
        );
        assert_eq!(extraction.records[1][3], FieldValue::Missing);
        assert_eq!(
            extraction.records[1][2],
            FieldValue::Text("https://other.example/p/thing".into())
        );
    }

    #[test]
    fn single_record_mode_and_html_kinds() {
        let mut heading = field("heading", Some("h2"));
        heading.kind = FieldKind::InnerHtml;
        let mut outer = field("outer", Some(".price"));
        outer.kind = FieldKind::Html;
        let rules = ExtractRules {
            item: None,
            item_source: None,
            fields: vec![field("title", Some("title")), heading, outer],
            page_filter: vec![],
        };
        let page = parse_page(
            LISTING,
            &page_url(),
            &ParseRequest {
                extract: Some(&rules),
                ..Default::default()
            },
        );
        let extraction = page.extraction.unwrap();
        assert_eq!(extraction.records.len(), 1);
        let record = &extraction.records[0];
        assert_eq!(record[0], FieldValue::Text("Shop".into()));
        assert!(
            matches!(&record[1], FieldValue::Text(html) if html.starts_with("<a href=\"/p/widget\">"))
        );
        assert_eq!(
            record[2],
            FieldValue::Text(r#"<span class="price">$9.99</span>"#.into())
        );
    }

    #[test]
    fn reports_parse_misses() {
        let mut rules = product_rules();
        rules.item = Some(sel("div.nothing"));
        let page = parse_page(
            LISTING,
            &page_url(),
            &ParseRequest {
                extract: Some(&rules),
                ..Default::default()
            },
        );
        let extraction = page.extraction.unwrap();
        assert!(extraction.records.is_empty());
        assert_eq!(
            extraction.miss_reason(Some("div.nothing")),
            "item selector `div.nothing` matched no elements"
        );

        let all_missing = Extraction {
            items_matched: 2,
            invalid_items: 2,
            missing_required: BTreeSet::from(["price".to_owned()]),
            ..Extraction::default()
        };
        assert_eq!(
            all_missing.miss_reason(None),
            "2 item(s) missing required field(s): price"
        );
    }

    #[test]
    fn discovers_links_and_pagination() {
        let links = sel(DEFAULT_LINK_SELECTOR);
        let next = sel("a.next");
        let page = parse_page(
            LISTING,
            &page_url(),
            &ParseRequest {
                links: Some(&links),
                pagination: Some(&next),
                ..ParseRequest::default()
            },
        );
        let urls: Vec<&str> = page.links.iter().map(Url::as_str).collect();
        assert_eq!(
            urls,
            [
                "https://shop.example/p/widget",
                "https://shop.example/p/gadget",
                "https://other.example/p/thing",
                "https://shop.example/catalog/page-2.html",
            ]
        );
        assert_eq!(page.invalid_links, 1);
        assert_eq!(
            page.next_pages[0].as_str(),
            "https://shop.example/catalog/page-2.html"
        );
    }

    #[test]
    fn honors_base_href_and_meta_nofollow() {
        let html = r#"<html><head><base href="https://cdn.example/root/"></head>
            <body><a href="a.html">A</a></body></html>"#;
        let links = sel(DEFAULT_LINK_SELECTOR);
        let request = ParseRequest {
            links: Some(&links),
            respect_nofollow: true,
            robots_token: "rust-scraper",
            ..ParseRequest::default()
        };
        let page = parse_page(html, &page_url(), &request);
        assert_eq!(page.links[0].as_str(), "https://cdn.example/root/a.html");

        let nofollow = r#"<html><head><meta name="ROBOTS" content="noindex, NoFollow"></head>
            <body><a href="a.html">A</a></body></html>"#;
        let page = parse_page(nofollow, &page_url(), &request);
        assert!(page.nofollow);
        assert!(page.links.is_empty());

        let ignored = ParseRequest {
            respect_nofollow: false,
            ..request
        };
        assert_eq!(parse_page(nofollow, &page_url(), &ignored).links.len(), 1);
    }

    #[test]
    fn honors_noindex_by_skipping_extraction() {
        let links = sel(DEFAULT_LINK_SELECTOR);
        let rules = ExtractRules {
            item: None,
            item_source: None,
            fields: vec![FieldRule {
                name: "title".into(),
                selector: Some(sel("h1")),
                kind: FieldKind::Text,
                attribute: None,
                required: true,
                multiple: false,
                absolute_url: false,
            }],
            page_filter: Vec::new(),
        };
        let html = r#"<html><head><meta name="robots" content="noindex"></head>
            <body><h1>Hidden</h1><a href="a.html">A</a></body></html>"#;
        let request = ParseRequest {
            extract: Some(&rules),
            links: Some(&links),
            respect_nofollow: true,
            robots_token: "rust-scraper",
            ..ParseRequest::default()
        };

        let page = parse_page(html, &page_url(), &request);
        assert!(page.noindex);
        assert!(!page.nofollow, "noindex alone does not stop link discovery");
        assert!(page.extraction.is_none(), "extraction is skipped");
        assert_eq!(page.links.len(), 1);

        let page = parse_page(
            html,
            &page_url(),
            &ParseRequest {
                x_robots_tag: Some("noindex"),
                respect_nofollow: false,
                ..request
            },
        );
        assert!(
            !page.noindex,
            "without respect_nofollow the directive is ignored"
        );
        assert!(page.extraction.is_some());
    }

    #[test]
    fn honors_x_robots_tag_nofollow() {
        let links = sel(DEFAULT_LINK_SELECTOR);
        let html = r#"<html><body><a href="a.html">A</a></body></html>"#;
        let request = |tag: &'static str| ParseRequest {
            links: Some(&links),
            respect_nofollow: true,
            x_robots_tag: Some(tag),
            robots_token: "rust-scraper",
            ..ParseRequest::default()
        };

        let page = parse_page(html, &page_url(), &request("noindex, NOFOLLOW"));
        assert!(page.nofollow);
        assert!(page.links.is_empty(), "links are not followed");

        let page = parse_page(html, &page_url(), &request("none"));
        assert!(page.nofollow);

        let page = parse_page(html, &page_url(), &request("googlebot: nofollow"));
        assert!(!page.nofollow, "a rule for another agent does not apply");

        let page = parse_page(html, &page_url(), &request("googlebot: noindex, nofollow"));
        assert!(
            !page.nofollow,
            "an agent prefix covers every rule after it on the line"
        );

        let page = parse_page(
            html,
            &page_url(),
            &request("rust-scraper: noindex, nofollow"),
        );
        assert!(page.nofollow, "our own prefix covers every rule");

        let page = parse_page(
            html,
            &page_url(),
            &request("googlebot: nofollow\nnoindex, nofollow"),
        );
        assert!(
            page.nofollow,
            "an agent prefix on one header line does not apply to the next"
        );

        let page = parse_page(
            html,
            &page_url(),
            &request("otherbot: nofollow, rust-scraper: nofollow"),
        );
        assert!(page.nofollow, "a rule for our token applies");

        let page = parse_page(html, &page_url(), &request("googlebot: nofollow"));
        assert_eq!(page.links.len(), 1);
    }

    #[test]
    fn resolves_protocol_relative_and_unicode_links() {
        let links = sel(DEFAULT_LINK_SELECTOR);
        // The base href is not an http(s) URL, so it is ignored.
        let html = r#"<html><head><base href="mailto:base@shop.example"></head><body>
            <a href="//cdn.example/a">A</a>
            <a href="/café/меню?q=1">B</a>
            <a href="?page=2">C</a>
        </body></html>"#;
        let page = parse_page(
            html,
            &page_url(),
            &ParseRequest {
                links: Some(&links),
                ..ParseRequest::default()
            },
        );
        let urls: Vec<&str> = page.links.iter().map(Url::as_str).collect();
        assert_eq!(
            urls,
            [
                "https://cdn.example/a",
                "https://shop.example/caf%C3%A9/%D0%BC%D0%B5%D0%BD%D1%8E?q=1",
                "https://shop.example/catalog/page-1.html?page=2",
            ]
        );
        assert_eq!(page.invalid_links, 0);
    }

    #[test]
    fn normalizes_whitespace_and_control_characters() {
        assert_eq!(
            normalize_text(["  a \n\t b\u{a0}c\u{200b}d \u{7} "]),
            "a b c d"
        );
        assert_eq!(normalize_text(["", "  "]), "");
        assert_eq!(normalize_text(["x", " ", "y"]), "x y");
    }

    #[test]
    fn decodes_charsets() {
        // "café" in ISO-8859-1.
        let latin1 = b"<html><body>caf\xe9</body></html>";
        assert!(decode_html(latin1, Some("text/html; charset=ISO-8859-1")).contains("café"));
        let meta = b"<html><head><meta charset=\"windows-1252\"></head><body>caf\xe9</body></html>";
        assert!(decode_html(meta, Some("text/html")).contains("café"));
        let http_equiv =
            b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=iso-8859-1\">caf\xe9";
        assert!(decode_html(http_equiv, None).contains("café"));
        assert_eq!(decode_html("ok ✓".as_bytes(), None), "ok ✓");
        // A UTF-8 BOM wins over a wrong label.
        let bom = b"\xef\xbb\xbfcaf\xc3\xa9";
        assert_eq!(
            decode_html(bom, Some("text/html; charset=iso-8859-1")),
            "café"
        );
    }

    #[test]
    fn url_helpers() {
        let base = page_url();
        assert_eq!(resolve_link(&base, "  "), Ok(None));
        assert_eq!(resolve_link(&base, "#x"), Ok(None));
        assert_eq!(resolve_link(&base, "tel:123"), Ok(None));
        assert!(resolve_link(&base, "http://[::1").is_err());
        assert_eq!(
            resolve_link(&base, "../a/./b/../c?q=1#frag")
                .unwrap()
                .unwrap()
                .as_str(),
            "https://shop.example/a/c?q=1"
        );
        assert_eq!(
            origin_key(&Url::parse("HTTP://Example.COM:80/x").unwrap()),
            "http://example.com"
        );
        assert_eq!(
            origin_key(&Url::parse("https://e.com:8443/").unwrap()),
            "https://e.com:8443"
        );
        assert_eq!(mime_essence("Text/HTML; charset=utf-8"), "text/html");
        assert!(looks_like_html(b"\n  <!doctype html><html>"));
        assert!(!looks_like_html(b"\x89PNG\r\n"));
    }
}
