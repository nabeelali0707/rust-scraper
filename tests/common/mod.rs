//! Shared test helpers: an in-process mock website built on axum, plus config
//! and output helpers.
#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use rust_scraper::{Config, CrawlReport, Crawler, FieldConfig, Settings};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// What the mock server answers for a path.
#[derive(Debug, Clone)]
pub enum Reply {
    /// `200 text/html; charset=utf-8`.
    Html(String),
    /// A redirect with a `Location` header.
    Redirect(u16, String),
    /// Arbitrary status, headers and body (`Content-Length` is set automatically).
    Custom {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Chunked body without `Content-Length`.
    Stream {
        chunk: Vec<u8>,
        chunks: usize,
        content_type: String,
    },
    /// The n-th request gets the n-th reply; the last reply repeats.
    Sequence(Vec<Reply>),
}

impl Reply {
    pub fn status(status: u16) -> Self {
        Self::Custom {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn text(content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self::Custom {
            status: 200,
            headers: vec![("content-type".into(), content_type.into())],
            body: body.into(),
        }
    }
}

/// One request received by the mock server.
#[derive(Debug, Clone)]
pub struct Hit {
    pub path: String,
    pub at: Instant,
    pub user_agent: Option<String>,
    /// Lower-case name → value, as the server saw them.
    pub headers: Vec<(String, String)>,
}

impl Hit {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    }
}

struct Route {
    reply: Reply,
    delay: Duration,
}

struct Trigger {
    prefix: String,
    hits: usize,
    token: CancellationToken,
}

#[derive(Default)]
struct SiteState {
    routes: Mutex<HashMap<String, Route>>,
    hits: Mutex<Vec<Hit>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    trigger: Mutex<Option<Trigger>>,
}

/// Decrements the in-flight counter even if the client disconnects mid-request.
struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A mock website on `127.0.0.1:<random port>`. Unknown paths return 404.
pub struct MockSite {
    pub addr: SocketAddr,
    state: Arc<SiteState>,
}

impl MockSite {
    pub async fn start() -> Self {
        Self::start_on("127.0.0.1").await
    }

    pub async fn start_on(ip: &str) -> Self {
        let state = Arc::new(SiteState::default());
        let listener = tokio::net::TcpListener::bind((ip, 0))
            .await
            .expect("bind mock server");
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("mock server failed");
        });
        Self { addr, state }
    }

    /// Absolute URL for `path` (which may include a query string).
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }

    pub fn route(&self, path: &str, reply: Reply) -> &Self {
        self.route_delayed(path, reply, Duration::ZERO)
    }

    pub fn route_delayed(&self, path: &str, reply: Reply, delay: Duration) -> &Self {
        self.state
            .routes
            .lock()
            .unwrap()
            .insert(path.to_owned(), Route { reply, delay });
        self
    }

    pub fn html(&self, path: &str, html: impl Into<String>) -> &Self {
        self.route(path, Reply::Html(html.into()))
    }

    /// Cancels `token` as soon as `hits` requests whose path starts with `prefix` arrived.
    pub fn cancel_after(&self, prefix: &str, hits: usize, token: CancellationToken) {
        *self.state.trigger.lock().unwrap() = Some(Trigger {
            prefix: prefix.to_owned(),
            hits,
            token,
        });
    }

    pub fn clear_trigger(&self) {
        *self.state.trigger.lock().unwrap() = None;
    }

    pub fn hits(&self) -> Vec<Hit> {
        self.state.hits.lock().unwrap().clone()
    }

    pub fn hits_for(&self, path: &str) -> usize {
        self.hits().iter().filter(|hit| hit.path == path).count()
    }

    /// Arrival times of requests for paths starting with `prefix`, in order.
    pub fn times_for(&self, prefix: &str) -> Vec<Instant> {
        let mut times: Vec<Instant> = self
            .hits()
            .iter()
            .filter(|hit| hit.path.starts_with(prefix))
            .map(|hit| hit.at)
            .collect();
        times.sort();
        times
    }

    pub fn max_in_flight(&self) -> usize {
        self.state.max_in_flight.load(Ordering::SeqCst)
    }
}

async fn handle(State(state): State<Arc<SiteState>>, request: Request) -> Response {
    let path = request
        .uri()
        .path_and_query()
        .map_or_else(|| "/".to_owned(), |pq| pq.as_str().to_owned());
    let user_agent = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let headers = request
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();

    let nth = {
        let mut hits = state.hits.lock().unwrap();
        hits.push(Hit {
            path: path.clone(),
            at: Instant::now(),
            user_agent,
            headers,
        });
        let nth = hits.iter().filter(|hit| hit.path == path).count();
        if let Some(trigger) = state.trigger.lock().unwrap().as_ref() {
            let matching = hits
                .iter()
                .filter(|hit| hit.path.starts_with(&trigger.prefix))
                .count();
            if matching >= trigger.hits {
                trigger.token.cancel();
            }
        }
        nth
    };

    let route = {
        let routes = state.routes.lock().unwrap();
        routes
            .get(&path)
            .map(|route| (route.reply.clone(), route.delay))
    };
    let Some((reply, delay)) = route else {
        return build(Reply::status(404), nth);
    };

    let current = state.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    let _guard = InFlight(&state.in_flight);
    state.max_in_flight.fetch_max(current, Ordering::SeqCst);
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    build(reply, nth)
}

fn build(reply: Reply, nth: usize) -> Response {
    match reply {
        Reply::Html(html) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(Body::from(html))
            .unwrap(),
        Reply::Redirect(status, location) => Response::builder()
            .status(StatusCode::from_u16(status).unwrap())
            .header(header::LOCATION, location)
            .body(Body::empty())
            .unwrap(),
        Reply::Custom {
            status,
            headers,
            body,
        } => {
            let mut builder = Response::builder().status(StatusCode::from_u16(status).unwrap());
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            builder.body(Body::from(body)).unwrap()
        }
        Reply::Stream {
            chunk,
            chunks,
            content_type,
        } => {
            let chunk = Bytes::from(chunk);
            let stream = futures_util::stream::iter(
                (0..chunks).map(move |_| Ok::<_, std::io::Error>(chunk.clone())),
            );
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, content_type)
                .body(Body::from_stream(stream))
                .unwrap()
        }
        Reply::Sequence(replies) => {
            let index = nth.saturating_sub(1).min(replies.len() - 1);
            build(replies[index].clone(), nth)
        }
    }
}

/// A small HTML page.
pub fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html><head><title>{title}</title></head><body><h1>{title}</h1>{body}</body></html>"
    )
}

/// HTML anchor list.
pub fn links(hrefs: &[String]) -> String {
    hrefs
        .iter()
        .map(|href| format!(r#"<a href="{href}">{href}</a>"#))
        .collect()
}

/// Fast, hermetic defaults for tests: loopback allowed only for 127.0.0.1,
/// no delays, short backoffs, no environment proxies.
pub fn test_config(dir: &Path, seeds: Vec<String>) -> Config {
    let mut config = Config {
        seeds,
        ..Config::default()
    };
    config.http.use_env_proxy = false;
    config.http.timeout_secs = 10;
    config.http.backoff_base_ms = 20;
    config.http.backoff_max_ms = 200;
    config.crawl.delay_ms = 0;
    config.crawl.per_origin_concurrency = 4;
    config.security.allowed_ips = vec!["127.0.0.1/32".into()];
    config.output.jsonl = Some(dir.join("items.jsonl"));
    config.extract.fields = vec![FieldConfig::new("title", "h1").required()];
    config
}

pub async fn crawl(config: Config) -> CrawlReport {
    crawl_with(config, CancellationToken::new()).await
}

pub async fn crawl_with(config: Config, cancel: CancellationToken) -> CrawlReport {
    let settings = Settings::from_config(config).expect("valid test config");
    Crawler::new(settings)
        .run(cancel)
        .await
        .expect("crawl should not hit a fatal error")
}

/// Parses a JSON Lines file (missing file = no lines).
pub fn read_jsonl(path: &Path) -> Vec<Value> {
    match std::fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .map(|line| {
                serde_json::from_str(line)
                    .unwrap_or_else(|err| panic!("invalid JSONL line {line:?}: {err}"))
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// `page_url`s of the records in a JSONL file, sorted.
pub fn record_urls(path: &Path) -> Vec<String> {
    let mut urls: Vec<String> = read_jsonl(path)
        .iter()
        .map(|record| record["page_url"].as_str().unwrap().to_owned())
        .collect();
    urls.sort();
    urls
}

/// Failure entries of a given kind.
pub fn failures_of(dir: &Path, kind: &str) -> Vec<Value> {
    read_jsonl(&dir.join("failures.jsonl"))
        .into_iter()
        .filter(|entry| entry["kind"] == kind)
        .collect()
}

/// Gaps between consecutive instants.
pub fn gaps(times: &[Instant]) -> Vec<Duration> {
    times.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

/// A local port with nothing listening on it.
pub fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}
