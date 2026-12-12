use anyhow::{Context, bail};
use blitz_dom::{DeferredMutations, DocumentConfig, DocumentMutator, NodeId, QualName, StyleThreading};
use blitz_html::HtmlDocument;
use blitz_traits::net::{Bytes, Method, NetHandler, NetProvider, Request, Url};
use html5ever::{
    ParseOpts,
    tendril::{ByteTendril, StrTendril, TendrilSink, fmt::Bytes as TendrilBytes, stream::Utf8LossyDecoder},
    tokenizer::TokenizerOpts,
    tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeBuilderOpts, TreeSink},
};
use reqwest::{
    Client, StatusCode,
    cookie::{CookieStore as ReqwestCookieStore, Jar},
    header::{
        ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HeaderValue,
        RANGE, RETRY_AFTER,
    },
    redirect::Policy,
};
use std::{
    borrow::Cow,
    cell::{Cell, Ref, RefCell},
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

use crate::{SharedDocument, configure_page_document, viewport_for_reader_terminal};

static RESOURCE_COMPLETION_GENERATION: AtomicU64 = AtomicU64::new(0);
static HTTP_CLIENT: OnceLock<Result<Client, ()>> = OnceLock::new();
static HTTP_RESOURCE_CLIENT: OnceLock<Result<Client, ()>> = OnceLock::new();
static HTTP_COOKIE_STORE: OnceLock<Arc<HostIsolatedCookieStore>> = OnceLock::new();
static HTTP_ORIGIN_CLIENT: OnceLock<Mutex<Option<(url::Origin, Client)>>> = OnceLock::new();
static HTTP_RUNTIME: OnceLock<Result<tokio::runtime::Runtime, ()>> = OnceLock::new();

pub const MAX_HTTP_BODY_BYTES: usize = 32 * 1024 * 1024;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
pub const HTTP_MEDIA_ACTIVE_READ_TIMEOUT: Duration = HTTP_REQUEST_TIMEOUT;
const HTTP_WORKERS: usize = 4;
const MAX_GET_ATTEMPTS: u8 = 2;
const DEFAULT_RETRY_DELAY: Duration = Duration::from_millis(500);
const RETRY_SLEEP_SLICE: Duration = Duration::from_secs(24 * 60 * 60);

pub fn resource_completion_generation() -> u64 {
    RESOURCE_COMPLETION_GENERATION.load(Ordering::Acquire)
}

fn resource_completed() {
    RESOURCE_COMPLETION_GENERATION.fetch_add(1, Ordering::Release);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpTransportCategory {
    Timeout,
    Connection,
    Body,
    Decode,
    Other,
}

impl std::fmt::Display for HttpTransportCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::Timeout => "timeout",
            Self::Connection => "connection failure",
            Self::Body => "response body failure",
            Self::Decode => "response decoding failure",
            Self::Other => "request failure",
        };
        f.write_str(label)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpRequestError {
    ClientConfiguration,
    UnsupportedScheme,
    HttpStatus(u16),
    Transport(HttpTransportCategory),
    ResponseTooLarge,
    Cancelled,
}

impl std::fmt::Display for HttpRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClientConfiguration => f.write_str("HTTP client configuration failed"),
            Self::UnsupportedScheme => f.write_str("unsupported HTTP resource scheme"),
            Self::HttpStatus(status) => write!(f, "{}", format_http_status(*status)),
            Self::Transport(category) => write!(f, "Transport {category}"),
            Self::ResponseTooLarge => write!(
                f,
                "HTTP response exceeded the {} MiB limit",
                MAX_HTTP_BODY_BYTES / (1024 * 1024)
            ),
            Self::Cancelled => f.write_str("HTTP request cancelled"),
        }
    }
}

impl std::error::Error for HttpRequestError {}

#[derive(Clone, Debug)]
pub struct HttpResponseHead {
    pub status: u16,
    pub final_url: Url,
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
    pub retry_after: Option<Duration>,
}

/// A response head plus a bounded, incrementally readable body.
///
/// Dropping this value cancels an incomplete body transfer. `next_chunk` counts
/// decoded response bytes, so compressed responses are subject to the same cap.
pub struct HttpResponseStream {
    pub head: HttpResponseHead,
    response: reqwest::Response,
    body_bytes: usize,
    content_range: Option<String>,
    accepts_byte_ranges: bool,
}

impl HttpResponseStream {
    pub fn content_range(&self) -> Option<&str> {
        self.content_range.as_deref()
    }

    pub fn accepts_byte_ranges(&self) -> bool {
        self.accepts_byte_ranges
    }

    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>, HttpRequestError> {
        if self
            .head
            .content_length
            .is_some_and(|length| length > MAX_HTTP_BODY_BYTES as u64)
        {
            return Err(HttpRequestError::ResponseTooLarge);
        }
        let Some(chunk) = self
            .response
            .chunk()
            .await
            .map_err(classify_reqwest_error)?
        else {
            return Ok(None);
        };
        let Some(next_total) = self.body_bytes.checked_add(chunk.len()) else {
            return Err(HttpRequestError::ResponseTooLarge);
        };
        if next_total > MAX_HTTP_BODY_BYTES {
            return Err(HttpRequestError::ResponseTooLarge);
        }
        self.body_bytes = next_total;
        Ok(Some(chunk))
    }

    /// Wait for the next body chunk with a deadline that starts only while the
    /// consumer is actively reading. Callers may safely apply backpressure
    /// between calls without expiring a long-lived media response.
    pub async fn next_chunk_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<Bytes>, HttpRequestError> {
        tokio::time::timeout(timeout, self.next_chunk())
            .await
            .map_err(|_| HttpRequestError::Transport(HttpTransportCategory::Timeout))?
    }

    pub async fn read_all(mut self) -> Result<(HttpResponseHead, Vec<u8>), HttpRequestError> {
        let mut body = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            body.extend_from_slice(&chunk);
        }
        Ok((self.head, body))
    }
}

#[derive(Default)]
struct HostIsolatedCookieStore {
    jars: RwLock<HashMap<String, Arc<Jar>>>,
}

impl ReqwestCookieStore for HostIsolatedCookieStore {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        let Some(host) = url.host_str() else {
            return;
        };
        let Ok(mut jars) = self.jars.write() else {
            return;
        };
        let jar = Arc::clone(
            jars.entry(host.to_owned())
                .or_insert_with(|| Arc::new(Jar::default())),
        );
        drop(jars);
        jar.set_cookies(cookie_headers, url);
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        let host = url.host_str()?;
        let jar = self.jars.read().ok()?.get(host).cloned()?;
        jar.cookies(url)
    }
}

struct OriginBoundCookieStore {
    origin: url::Origin,
    store: Arc<HostIsolatedCookieStore>,
}

impl OriginBoundCookieStore {
    fn permits(&self, url: &Url) -> bool {
        self.origin == url.origin()
    }
}

impl ReqwestCookieStore for OriginBoundCookieStore {
    fn set_cookies(&self, cookie_headers: &mut dyn Iterator<Item = &HeaderValue>, url: &Url) {
        if self.permits(url) {
            self.store.set_cookies(cookie_headers, url);
        }
    }

    fn cookies(&self, url: &Url) -> Option<HeaderValue> {
        self.permits(url).then(|| self.store.cookies(url)).flatten()
    }
}

fn shared_http_client() -> Result<&'static Client, HttpRequestError> {
    match HTTP_CLIENT.get_or_init(|| {
        base_http_client_builder()
            .cookie_provider(Arc::clone(shared_http_cookie_store()))
            .build()
            .map_err(|_| ())
    }) {
        Ok(client) => Ok(client),
        Err(()) => Err(HttpRequestError::ClientConfiguration),
    }
}

fn shared_http_resource_client() -> Result<&'static Client, HttpRequestError> {
    match HTTP_RESOURCE_CLIENT.get_or_init(|| {
        base_http_client_builder().build().map_err(|_| ())
    }) {
        Ok(client) => Ok(client),
        Err(()) => Err(HttpRequestError::ClientConfiguration),
    }
}

fn shared_http_cookie_store() -> &'static Arc<HostIsolatedCookieStore> {
    HTTP_COOKIE_STORE.get_or_init(|| Arc::new(HostIsolatedCookieStore::default()))
}

fn http_client_for_origin(origin: &Url) -> Result<Client, HttpRequestError> {
    let origin_key = origin.origin();
    let client_cache = HTTP_ORIGIN_CLIENT.get_or_init(|| Mutex::new(None));
    let mut client_cache = client_cache
        .lock()
        .map_err(|_| HttpRequestError::ClientConfiguration)?;
    if let Some((cached_origin, client)) = client_cache.as_ref()
        && *cached_origin == origin_key
    {
        return Ok(client.clone());
    }
    let client = base_http_client_builder()
        .cookie_provider(Arc::new(OriginBoundCookieStore {
            origin: origin_key.clone(),
            store: Arc::clone(shared_http_cookie_store()),
        }))
        .build()
        .map_err(|_| HttpRequestError::ClientConfiguration)?;
    *client_cache = Some((origin_key, client.clone()));
    Ok(client)
}

fn base_http_client_builder() -> reqwest::ClientBuilder {
    base_http_client_builder_with_total_timeout(Some(HTTP_REQUEST_TIMEOUT))
}

fn base_http_client_builder_with_total_timeout(
    total_timeout: Option<Duration>,
) -> reqwest::ClientBuilder {
    let builder = Client::builder()
        .user_agent(concat!("BlitzTuiBrowser/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(HTTP_CONNECT_TIMEOUT);
    let builder = if let Some(timeout) = total_timeout {
        builder.timeout(timeout)
    } else {
        builder
    };
    builder
        .read_timeout(HTTP_REQUEST_TIMEOUT)
        .redirect(Policy::limited(5))
}

fn shared_http_runtime() -> Result<&'static tokio::runtime::Runtime, HttpRequestError> {
    match HTTP_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("blitz-http")
            .enable_all()
            .build()
            .map_err(|_| ())
    }) {
        Ok(runtime) => Ok(runtime),
        Err(()) => Err(HttpRequestError::ClientConfiguration),
    }
}

pub async fn open_http_response(url: &Url) -> Result<HttpResponseStream, HttpRequestError> {
    ensure_http_scheme(url)?;
    let response = shared_http_client()?
        .get(url.clone())
        .send()
        .await
        .map_err(classify_reqwest_error)?;
    Ok(response_stream(response))
}

/// Open an HTTP media response with host-isolated cookies and the browser's
/// transport timeouts. Redirects are followed only while they remain on the
/// source origin. `range` requests one inclusive byte interval.
pub async fn open_http_media_response(
    url: &Url,
    range: Option<(u64, u64)>,
) -> Result<HttpResponseStream, HttpRequestError> {
    ensure_http_scheme(url)?;
    let expected_origin = url.origin();
    let redirect_origin = expected_origin.clone();
    let client = base_http_client_builder_with_total_timeout(None)
        .redirect(Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 || attempt.url().origin() != redirect_origin {
                attempt.stop()
            } else {
                attempt.follow()
            }
        }))
        .cookie_provider(Arc::new(OriginBoundCookieStore {
            origin: expected_origin,
            store: Arc::clone(shared_http_cookie_store()),
        }))
        .build()
        .map_err(|_| HttpRequestError::ClientConfiguration)?;
    let mut request = client
        .get(url.clone())
        .header(ACCEPT_ENCODING, "identity");
    if let Some((start, end)) = range {
        request = request.header(RANGE, format!("bytes={start}-{end}"));
    }
    let response = tokio::time::timeout(HTTP_REQUEST_TIMEOUT, request.send())
        .await
        .map_err(|_| HttpRequestError::Transport(HttpTransportCategory::Timeout))?
        .map_err(classify_reqwest_error)?;
    Ok(response_stream(response))
}

fn response_stream(response: reqwest::Response) -> HttpResponseStream {
    let content_range = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let accepts_byte_ranges = response
        .headers()
        .get(ACCEPT_RANGES)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("bytes"))
        });
    let head = HttpResponseHead {
        status: response.status().as_u16(),
        final_url: response.url().clone(),
        content_type: response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        content_length: response
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok()),
        retry_after: parse_retry_after(response.headers()),
    };
    HttpResponseStream {
        head,
        response,
        body_bytes: 0,
        content_range,
        accepts_byte_ranges,
    }
}

fn ensure_http_scheme(url: &Url) -> Result<(), HttpRequestError> {
    if matches!(url.scheme(), "http" | "https") {
        Ok(())
    } else {
        Err(HttpRequestError::UnsupportedScheme)
    }
}

fn classify_reqwest_error(error: reqwest::Error) -> HttpRequestError {
    let category = if error.is_timeout() {
        HttpTransportCategory::Timeout
    } else if error.is_connect() {
        HttpTransportCategory::Connection
    } else if error.is_body() {
        HttpTransportCategory::Body
    } else if error.is_decode() {
        HttpTransportCategory::Decode
    } else {
        HttpTransportCategory::Other
    };
    HttpRequestError::Transport(category)
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let retry_at = httpdate::parse_http_date(value).ok()?;
    Some(
        retry_at
            .duration_since(SystemTime::now())
            .unwrap_or_default(),
    )
}

fn format_http_status(status: u16) -> String {
    let reason = StatusCode::from_u16(status)
        .ok()
        .and_then(|status| status.canonical_reason())
        .unwrap_or("HTTP error");
    format!("HTTP {status} {reason}")
}

fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

fn retryable_transport(error: &HttpRequestError) -> bool {
    matches!(
        error,
        HttpRequestError::Transport(
            HttpTransportCategory::Timeout
                | HttpTransportCategory::Connection
                | HttpTransportCategory::Body
        )
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct PageLocation {
    pub url: Url,
    pub resource_root: Option<PathBuf>,
}

impl PageLocation {
    pub fn from_path(path: &Path) -> anyhow::Result<Self> {
        let path = path
            .canonicalize()
            .with_context(|| format!("resolve page {}", path.display()))?;
        if !path.is_file() {
            bail!("{} is not a file", path.display());
        }

        if let Some((host_dir, resource_root, host)) = mirrored_host_dir(&path) {
            let relative = path
                .strip_prefix(&host_dir)
                .context("page is outside its snapshot host directory")?;
            let mut url = Url::parse(&format!("https://{host}/"))?;
            url.set_path(&format!(
                "/{}",
                relative.to_string_lossy().replace('\\', "/")
            ));
            Ok(Self {
                url,
                resource_root: Some(resource_root),
            })
        } else {
            let resource_root = path
                .parent()
                .context("page has no parent directory")?
                .to_path_buf();
            let url = Url::from_file_path(&path)
                .map_err(|_| anyhow::anyhow!("cannot form a file URL for {}", path.display()))?;
            Ok(Self {
                url,
                resource_root: Some(resource_root),
            })
        }
    }

    pub fn from_url(url: Url) -> anyhow::Result<Self> {
        if !matches!(url.scheme(), "http" | "https") {
            bail!("browser URLs must use http or https");
        }
        Ok(Self {
            url,
            resource_root: None,
        })
    }

    pub fn resolve_link(&self, href: &str) -> LinkTarget {
        let Ok(url) = self.url.join(href.trim()) else {
            return LinkTarget::Blocked;
        };
        let mut current_without_fragment = self.url.clone();
        current_without_fragment.set_fragment(None);
        let mut target_without_fragment = url.clone();
        target_without_fragment.set_fragment(None);
        if current_without_fragment == target_without_fragment {
            return LinkTarget::Fragment(url.fragment().unwrap_or_default().to_string());
        }

        let same_origin = url.scheme() == self.url.scheme()
            && url.host_str() == self.url.host_str()
            && url.port_or_known_default() == self.url.port_or_known_default();
        let supported = match url.scheme() {
            "file" => self.url.scheme() == "file",
            "http" | "https" => self.resource_root.is_none() || same_origin,
            _ => false,
        };
        if supported {
            LinkTarget::Page(Self {
                url,
                resource_root: self.resource_root.clone(),
            })
        } else {
            LinkTarget::Blocked
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
    Page(PageLocation),
    Fragment(String),
    Blocked,
}

#[derive(Clone, Debug)]
pub struct HistoryEntry {
    pub location: PageLocation,
    pub scroll_y: f64,
    pub scroll_nodes: Vec<(u64, f64)>,
}

#[derive(Clone, Debug)]
pub struct BrowserHistory {
    entries: Vec<HistoryEntry>,
    current: usize,
}

impl BrowserHistory {
    pub fn new(location: PageLocation) -> Self {
        Self {
            entries: vec![HistoryEntry {
                location,
                scroll_y: 0.0,
                scroll_nodes: Vec::new(),
            }],
            current: 0,
        }
    }

    pub fn current(&self) -> &HistoryEntry {
        &self.entries[self.current]
    }

    pub fn current_mut(&mut self) -> &mut HistoryEntry {
        &mut self.entries[self.current]
    }

    pub fn can_go_back(&self) -> bool {
        self.current > 0
    }

    pub fn can_go_forward(&self) -> bool {
        self.current + 1 < self.entries.len()
    }

    pub fn navigate(&mut self, location: PageLocation) {
        if self.current().location.url == location.url {
            return;
        }
        self.entries.truncate(self.current + 1);
        self.entries.push(HistoryEntry {
            location,
            scroll_y: 0.0,
            scroll_nodes: Vec::new(),
        });
        self.current = self.entries.len() - 1;
    }

    pub fn back(&mut self) -> Option<&HistoryEntry> {
        if self.current == 0 {
            return None;
        }
        self.current -= 1;
        Some(self.current())
    }

    pub fn forward(&mut self) -> Option<&HistoryEntry> {
        if self.current + 1 >= self.entries.len() {
            return None;
        }
        self.current += 1;
        Some(self.current())
    }
}

const HTML_STREAM_BATCH_MAX_BYTES: usize = 128 * 1024;
const HTML_STREAM_BATCH_MAX_DURATION: Duration = Duration::from_millis(12);

fn reader_document_config(
    location: &PageLocation,
    cols: u16,
    rows: u16,
) -> anyhow::Result<DocumentConfig> {
    let provider: Arc<dyn NetProvider> = if let Some(root) = &location.resource_root {
        Arc::new(LocalSnapshotProvider::new(root)?)
    } else {
        Arc::new(HttpNetProvider::new()?)
    };
    Ok(configure_page_document(DocumentConfig {
        viewport: Some(viewport_for_reader_terminal(cols, rows)),
        base_url: Some(location.url.as_str().to_string()),
        net_provider: Some(provider),
        style_threading: StyleThreading::Parallel,
        ..DocumentConfig::default()
    }))
}

/// Create an empty reader document configured for incremental HTML parsing.
pub fn empty_reader_document(
    location: &PageLocation,
    cols: u16,
    rows: u16,
) -> anyhow::Result<HtmlDocument> {
    let config = reader_document_config(location, cols, rows)?;
    let mut document = HtmlDocument::from_html("", config);
    crate::configure_terminal_text_layout(&mut document);
    let root_id = document.root_node().id;
    document.mutate().remove_and_drop_all_children(root_id);
    Ok(document)
}

/// Return whether the document has completed an initial style/layout pass with
/// no pending critical `<head>` stylesheets.
pub fn document_has_resolved_layout(document: &HtmlDocument) -> bool {
    !document.has_pending_critical_resources()
        && document.root_node().first_element_child().is_some()
        && document.root_element().try_layout_data().is_some()
}

struct StreamingHtmlSink {
    document: SharedDocument,
    deferred: RefCell<DeferredMutations>,
    errors: RefCell<Vec<Cow<'static, str>>>,
    quirks_mode: Cell<QuirksMode>,
}

impl StreamingHtmlSink {
    fn new(document: SharedDocument) -> Self {
        Self {
            document,
            deferred: RefCell::new(DeferredMutations::default()),
            errors: RefCell::new(Vec::new()),
            quirks_mode: Cell::new(QuirksMode::NoQuirks),
        }
    }

    fn with_mutator<R>(&self, f: impl FnOnce(&mut DocumentMutator<'_>) -> R) -> R {
        let mut doc = self.document.borrow_mut();
        let mut mutator = doc.mutate();
        let deferred = std::mem::take(&mut *self.deferred.borrow_mut());
        mutator.restore_deferred(deferred);
        let result = f(&mut mutator);
        *self.deferred.borrow_mut() = mutator.take_deferred();
        result
    }

    fn flush(&self) {
        let mut doc = self.document.borrow_mut();
        let mut mutator = doc.mutate();
        let deferred = std::mem::take(&mut *self.deferred.borrow_mut());
        mutator.restore_deferred(deferred);
    }
}

fn convert_html5ever_attr(attr: html5ever::Attribute) -> blitz_dom::Attribute {
    blitz_dom::Attribute {
        name: attr.name,
        value: attr.value.to_string(),
    }
}

impl TreeSink for StreamingHtmlSink {
    type Output = ();
    type Handle = NodeId;
    type ElemName<'a>
        = Ref<'a, QualName>
    where
        Self: 'a;

    fn finish(self) -> Self::Output {
        self.flush();
    }

    fn parse_error(&self, msg: Cow<'static, str>) {
        self.errors.borrow_mut().push(msg);
    }

    fn get_document(&self) -> Self::Handle {
        self.document.borrow().root_node().id
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        Ref::map(self.document.borrow(), |doc| {
            doc.get_node(*target)
                .and_then(|node| node.element_data())
                .map(|element| &element.name)
                .expect("TreeSink::elem_name called on a non-element node")
        })
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<html5ever::Attribute>,
        _flags: ElementFlags,
    ) -> Self::Handle {
        let attrs = attrs.into_iter().map(convert_html5ever_attr).collect();
        self.with_mutator(|mutr| mutr.create_element(name, attrs))
    }

    fn create_comment(&self, text: StrTendril) -> Self::Handle {
        self.with_mutator(|mutr| mutr.create_comment_node(&text))
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        self.with_mutator(|mutr| mutr.create_comment_node(""))
    }

    fn append(&self, parent_id: &Self::Handle, child: NodeOrText<Self::Handle>) {
        self.with_mutator(|mutr| match child {
            NodeOrText::AppendNode(id) => mutr.append_children(*parent_id, &[id]),
            NodeOrText::AppendText(text) => {
                let last_child_id = mutr.last_child_id(*parent_id);
                let appended = last_child_id
                    .is_some_and(|id| mutr.append_text_to_node(id, &text).is_ok());
                if !appended {
                    let new_child_id = mutr.create_text_node(&text);
                    mutr.append_children(*parent_id, &[new_child_id]);
                }
            }
        });
    }

    fn append_before_sibling(&self, sibling_id: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        self.with_mutator(|mutr| match new_node {
            NodeOrText::AppendNode(id) => mutr.insert_nodes_before(*sibling_id, &[id]),
            NodeOrText::AppendText(text) => {
                let previous_sibling_id = mutr.previous_sibling_id(*sibling_id);
                let appended = previous_sibling_id
                    .is_some_and(|id| mutr.append_text_to_node(id, &text).is_ok());
                if !appended {
                    let new_child_id = mutr.create_text_node(&text);
                    mutr.insert_nodes_before(*sibling_id, &[new_child_id]);
                }
            }
        });
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.with_mutator(|mutr| mutr.node_has_parent(*element));
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        self.with_mutator(|mutr| mutr.template_contents(*target))
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.quirks_mode.set(mode);
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<html5ever::Attribute>) {
        let attrs = attrs.into_iter().map(convert_html5ever_attr).collect();
        self.with_mutator(|mutr| mutr.add_attrs_if_missing(*target, attrs));
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        self.with_mutator(|mutr| mutr.remove_node(*target));
    }

    fn reparent_children(&self, old_parent_id: &Self::Handle, new_parent_id: &Self::Handle) {
        self.with_mutator(|mutr| mutr.reparent_children(*old_parent_id, *new_parent_id));
    }
}

struct IncrementalHtmlParser {
    decoder: Option<Utf8LossyDecoder<html5ever::Parser<StreamingHtmlSink>>>,
}

impl IncrementalHtmlParser {
    fn new(document: SharedDocument) -> Self {
        let opts = ParseOpts {
            tokenizer: TokenizerOpts::default(),
            tree_builder: TreeBuilderOpts {
                exact_errors: false,
                scripting_enabled: true,
                iframe_srcdoc: false,
                drop_doctype: true,
                quirks_mode: QuirksMode::NoQuirks,
            },
        };
        let parser = html5ever::parse_document(StreamingHtmlSink::new(document), opts).from_utf8();
        Self {
            decoder: Some(parser),
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(decoder) = self.decoder.as_mut() {
            let mut tendril = ByteTendril::new();
            tendril.push_slice(bytes);
            <Utf8LossyDecoder<_> as TendrilSink<TendrilBytes>>::process(decoder, tendril);
        }
    }

    fn flush(&mut self) {
        if let Some(decoder) = self.decoder.as_ref() {
            decoder.inner_sink.tokenizer.sink.sink.flush();
        }
    }

    fn finish(&mut self) {
        if let Some(decoder) = self.decoder.take() {
            <Utf8LossyDecoder<_> as TendrilSink<TendrilBytes>>::finish(decoder);
        }
    }
}

enum DocumentStreamMessage {
    Head {
        effective_location: PageLocation,
        is_xml: bool,
    },
    Chunk(Bytes),
    Finished,
    Error(HttpRequestError),
}

fn is_xml_content_type(content_type: Option<&str>) -> bool {
    let Some(content_type) = content_type else {
        return false;
    };
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        mime.as_str(),
        "application/xhtml+xml" | "application/xml" | "text/xml"
    )
}

struct StreamCancellation(watch::Sender<bool>);

impl StreamCancellation {
    fn cancel(&self) {
        let _ = self.0.send(true);
    }
}

impl Drop for StreamCancellation {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub struct PendingHttpNavigation {
    receiver: mpsc::UnboundedReceiver<DocumentStreamMessage>,
    cancellation: StreamCancellation,
}

pub enum NavigationPoll {
    Ready {
        document: SharedDocument,
        effective_location: PageLocation,
        stream: ActiveHtmlStream,
    },
    Error(String),
}

#[derive(Clone, Debug)]
pub struct HttpRequestBody {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

impl PendingHttpNavigation {
    pub fn start(location: PageLocation) -> anyhow::Result<Self> {
        Self::start_request(location, None, None)
    }

    pub fn start_post(
        location: PageLocation,
        content_type: String,
        body: Vec<u8>,
    ) -> anyhow::Result<Self> {
        let cookie_origin = Some(location.url.clone());
        Self::start_post_with_cookie_origin(location, content_type, body, cookie_origin)
    }

    pub fn start_post_with_cookie_origin(
        location: PageLocation,
        content_type: String,
        body: Vec<u8>,
        cookie_origin: Option<Url>,
    ) -> anyhow::Result<Self> {
        let request_client = match cookie_origin.as_ref() {
            Some(origin) => {
                ensure_http_scheme(origin).map_err(anyhow::Error::new)?;
                Some(http_client_for_origin(origin).map_err(anyhow::Error::new)?)
            }
            None => Some(shared_http_resource_client()?.clone()),
        };
        Self::start_request(
            location,
            Some(HttpRequestBody {
                content_type,
                bytes: body,
            }),
            request_client,
        )
    }

    fn start_request(
        location: PageLocation,
        body: Option<HttpRequestBody>,
        request_client: Option<Client>,
    ) -> anyhow::Result<Self> {
        let runtime = shared_http_runtime().map_err(anyhow::Error::new)?;
        let (sender, receiver) = mpsc::unbounded_channel();
        let (cancellation, mut cancellation_rx) = watch::channel(false);
        let base_location = location.clone();

        runtime.spawn(async move {
            let mut response = match open_http_request_cancellable(
                &location.url,
                body.as_ref(),
                request_client.as_ref(),
                &mut cancellation_rx,
            )
            .await
            {
                Ok(response) => response,
                Err(HttpRequestError::Cancelled) => return,
                Err(error) => {
                    let _ = sender.send(DocumentStreamMessage::Error(error));
                    return;
                }
            };

            if !(200..300).contains(&response.head.status) {
                let _ = sender.send(DocumentStreamMessage::Error(
                    HttpRequestError::HttpStatus(response.head.status),
                ));
                return;
            }

            let mut effective_location = base_location;
            effective_location.url = response.head.final_url.clone();
            if effective_location.url.fragment().is_none() {
                let requested_fragment = location.url.fragment().map(str::to_owned);
                if let Some(fragment) = requested_fragment.as_deref() {
                    effective_location.url.set_fragment(Some(fragment));
                }
            }
            let is_xml = is_xml_content_type(response.head.content_type.as_deref());
            if sender
                .send(DocumentStreamMessage::Head {
                    effective_location,
                    is_xml,
                })
                .is_err()
            {
                return;
            }

            loop {
                match next_chunk_cancellable(&mut response, &mut cancellation_rx).await {
                    Ok(Some(chunk)) => {
                        if sender.send(DocumentStreamMessage::Chunk(chunk)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        let _ = sender.send(DocumentStreamMessage::Finished);
                        return;
                    }
                    Err(HttpRequestError::Cancelled) => return,
                    Err(error) => {
                        let _ = sender.send(DocumentStreamMessage::Error(error));
                        return;
                    }
                }
            }
        });

        Ok(Self {
            receiver,
            cancellation: StreamCancellation(cancellation),
        })
    }

    pub fn poll(mut self, cols: u16, rows: u16) -> Result<NavigationPoll, Self> {
        match self.receiver.try_recv() {
            Ok(DocumentStreamMessage::Head {
                effective_location,
                is_xml,
            }) => {
                let document = match empty_reader_document(&effective_location, cols, rows) {
                    Ok(doc) => Rc::new(RefCell::new(doc)),
                    Err(error) => return Ok(NavigationPoll::Error(error.to_string())),
                };
                let parser = (!is_xml).then(|| IncrementalHtmlParser::new(Rc::clone(&document)));
                let xml_buffer = is_xml.then(Vec::new);
                let stream = ActiveHtmlStream {
                    receiver: self.receiver,
                    cancellation: self.cancellation,
                    document: Rc::clone(&document),
                    effective_location: effective_location.clone(),
                    cols,
                    rows,
                    parser,
                    xml_buffer,
                    finished: false,
                };
                Ok(NavigationPoll::Ready {
                    document,
                    effective_location,
                    stream,
                })
            }
            Ok(DocumentStreamMessage::Error(error)) => {
                Ok(NavigationPoll::Error(error.to_string()))
            }
            Ok(DocumentStreamMessage::Chunk(_)) | Ok(DocumentStreamMessage::Finished) => {
                Ok(NavigationPoll::Error("HTTP stream missing response head".into()))
            }
            Err(mpsc::error::TryRecvError::Empty) => Err(self),
            Err(mpsc::error::TryRecvError::Disconnected) => {
                Ok(NavigationPoll::Error("HTTP navigation disconnected".into()))
            }
        }
    }

    pub fn cancel(self) {
        self.cancellation.cancel();
    }
}

#[derive(Default, Debug)]
pub struct StreamPollResult {
    pub changed: bool,
    pub finished: bool,
    pub error: Option<String>,
}

pub struct ActiveHtmlStream {
    receiver: mpsc::UnboundedReceiver<DocumentStreamMessage>,
    cancellation: StreamCancellation,
    document: SharedDocument,
    effective_location: PageLocation,
    cols: u16,
    rows: u16,
    parser: Option<IncrementalHtmlParser>,
    xml_buffer: Option<Vec<u8>>,
    finished: bool,
}

impl ActiveHtmlStream {
    pub fn set_terminal_size(&mut self, cols: u16, rows: u16) {
        self.cols = cols;
        self.rows = rows;
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn cancel(self) {
        self.cancellation.cancel();
    }

    pub fn poll_batch(&mut self) -> StreamPollResult {
        if self.finished {
            return StreamPollResult::default();
        }
        let mut result = StreamPollResult::default();
        let mut fed_chunks = false;
        let mut batch_bytes = 0usize;
        let batch_started = Instant::now();

        loop {
            match self.receiver.try_recv() {
                Ok(DocumentStreamMessage::Chunk(chunk)) => {
                    batch_bytes += chunk.len();
                    if let Some(parser) = self.parser.as_mut() {
                        parser.feed(&chunk);
                        fed_chunks = true;
                    } else if let Some(xml) = self.xml_buffer.as_mut() {
                        xml.extend_from_slice(&chunk);
                    }
                    if batch_bytes >= HTML_STREAM_BATCH_MAX_BYTES
                        || batch_started.elapsed() >= HTML_STREAM_BATCH_MAX_DURATION
                    {
                        break;
                    }
                }
                Ok(DocumentStreamMessage::Finished) => {
                    if let Some(parser) = self.parser.as_mut() {
                        parser.finish();
                        result.changed = true;
                    } else if let Some(xml) = self.xml_buffer.take() {
                        let text = String::from_utf8_lossy(&xml);
                        if let Ok(config) =
                            reader_document_config(&self.effective_location, self.cols, self.rows)
                        {
                            let mut parsed = HtmlDocument::from_xml(&text, config);
                            crate::configure_terminal_text_layout(&mut parsed);
                            *self.document.borrow_mut() = parsed;
                            result.changed = true;
                        }
                    }
                    self.finished = true;
                    result.finished = true;
                    return result;
                }
                Ok(DocumentStreamMessage::Error(error)) => {
                    if let Some(parser) = self.parser.as_mut() {
                        parser.flush();
                    }
                    self.finished = true;
                    result.changed = fed_chunks;
                    result.finished = true;
                    result.error = Some(error.to_string());
                    return result;
                }
                Ok(DocumentStreamMessage::Head { .. }) => {}
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    if let Some(parser) = self.parser.as_mut() {
                        parser.finish();
                        result.changed = true;
                    }
                    self.finished = true;
                    result.finished = true;
                    return result;
                }
            }
        }

        if fed_chunks {
            if let Some(parser) = self.parser.as_mut() {
                parser.flush();
            }
            result.changed = true;
        }
        result
    }
}

pub fn load_page(path: &Path, cols: u16, rows: u16) -> anyhow::Result<HtmlDocument> {
    load_location(&PageLocation::from_path(path)?, cols, rows)
}

pub fn load_location(
    location: &PageLocation,
    cols: u16,
    rows: u16,
) -> anyhow::Result<HtmlDocument> {
    load_location_with_final_url(location, cols, rows).map(|(document, _)| document)
}

pub fn load_location_with_final_url(
    location: &PageLocation,
    cols: u16,
    rows: u16,
) -> anyhow::Result<(HtmlDocument, PageLocation)> {
    let html = if let Some(root) = &location.resource_root {
        let page_path = local_resource_path(&location.url, root, true)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("find saved page for {}", safe_url(&location.url)))?;
        (
            fs::read_to_string(&page_path)
                .with_context(|| format!("read HTML page {}", page_path.display()))?,
            location.url.clone(),
        )
    } else {
        let response = fetch_http_response(&location.url).map_err(anyhow::Error::new)?;
        (
            String::from_utf8(response.body).context("decode HTTP page as UTF-8")?,
            response.effective_url,
        )
    };
    let provider: Arc<dyn NetProvider> = if let Some(root) = &location.resource_root {
        Arc::new(LocalSnapshotProvider::new(root)?)
    } else {
        Arc::new(HttpNetProvider::new()?)
    };
    let config = configure_page_document(DocumentConfig {
        viewport: Some(viewport_for_reader_terminal(cols, rows)),
        base_url: Some(html.1.as_str().to_string()),
        net_provider: Some(provider),
        style_threading: StyleThreading::Parallel,
        ..DocumentConfig::default()
    });
    let mut document = HtmlDocument::from_html(&html.0, config);
    crate::configure_terminal_text_layout(&mut document);
    // Resource callbacks are delivered to Blitz's message queue. A few
    // synchronous settle passes let it ingest linked stylesheets, discover
    // their imports/images, and then ingest those saved resources as well.
    for _ in 0..4 {
        document.resolve(0.0);
    }
    let mut final_location = location.clone();
    final_location.url = html.1;
    Ok((document, final_location))
}

pub fn load_local_script(url: &Url, root: &Path) -> Result<String, String> {
    let path = local_resource_path(url, root, false)?;
    fs::read_to_string(&path).map_err(|error| format!("read script {}: {error}", path.display()))
}

pub fn fetch_http_script_async(
    url: Url,
    on_done: impl FnOnce(Result<String, String>) + Send + 'static,
) {
    const MAX_SCRIPT_BYTES: usize = 2 * 1024 * 1024;
    const SCRIPT_TIMEOUT: Duration = Duration::from_secs(5);

    if let Err(error) = ensure_http_scheme(&url) {
        on_done(Err(error.to_string()));
        return;
    }
    let Ok(runtime) = shared_http_runtime() else {
        on_done(Err("HTTP runtime unavailable".into()));
        return;
    };
    let Ok(client) = shared_http_resource_client() else {
        on_done(Err("HTTP client unavailable".into()));
        return;
    };
    runtime.spawn(async move {
        let result = tokio::time::timeout(SCRIPT_TIMEOUT, async {
            let mut response = client
                .get(url.clone())
                .send()
                .await
                .map_err(|err| format!("fetch script: {err}"))?;
            if !response.status().is_success() {
                return Err(format!("HTTP {}", response.status().as_u16()));
            }
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|err| format!("read script body: {err}"))?
            {
                if body.len().saturating_add(chunk.len()) > MAX_SCRIPT_BYTES {
                    return Err("script exceeds 2 MiB size limit".into());
                }
                body.extend_from_slice(&chunk);
            }
            String::from_utf8(body).map_err(|err| format!("invalid UTF-8 script: {err}"))
        })
        .await
        .unwrap_or_else(|_| Err("script fetch timed out".into()));
        on_done(result);
    });
}

struct LocalSnapshotProvider {
    root: PathBuf,
}

impl LocalSnapshotProvider {
    fn new(root: &Path) -> anyhow::Result<Self> {
        Ok(Self {
            root: root
                .canonicalize()
                .with_context(|| format!("resolve resource root {}", root.display()))?,
        })
    }
}

impl NetProvider for LocalSnapshotProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        if request.method != Method::GET {
            handler.error(request.url.to_string(), "saved pages allow GET only".into());
            resource_completed();
            return;
        }
        let result = local_resource_path(&request.url, &self.root, false)
            .and_then(|path| fs::read(&path).map_err(|error| error.to_string()));
        match result {
            Ok(bytes) => handler.bytes(request.url.to_string(), Bytes::from(bytes)),
            Err(error) => handler.error(request.url.to_string(), error),
        }
        resource_completed();
    }
}

struct HttpJob {
    url: Url,
    handler: Box<dyn NetHandler>,
    attempt: u8,
}

struct HttpNetProvider {
    sender: mpsc::UnboundedSender<HttpJob>,
    cancellation: watch::Sender<bool>,
}

impl HttpNetProvider {
    fn new() -> anyhow::Result<Self> {
        let runtime = shared_http_runtime().map_err(anyhow::Error::new)?;
        let (sender, receiver) = mpsc::unbounded_channel::<HttpJob>();
        let receiver = Arc::new(AsyncMutex::new(receiver));
        let (cancellation, _) = watch::channel(false);
        for _ in 0..HTTP_WORKERS {
            let receiver = Arc::clone(&receiver);
            let sender_for_retry = sender.clone();
            let cancellation_tx = cancellation.clone();
            let mut cancellation_rx = cancellation.subscribe();
            runtime.spawn(async move {
                loop {
                    let job = {
                        let mut receiver = receiver.lock().await;
                        tokio::select! {
                            biased;
                            _ = cancellation_rx.changed() => None,
                            job = receiver.recv() => job,
                        }
                    };
                    let Some(job) = job else {
                        break;
                    };
                    if *cancellation_rx.borrow() {
                        break;
                    }
                    let request_cancellation = cancellation_tx.subscribe();
                    process_http_job(job, sender_for_retry.clone(), request_cancellation).await;
                }
            });
        }
        Ok(Self {
            sender,
            cancellation,
        })
    }
}

impl Drop for HttpNetProvider {
    fn drop(&mut self) {
        let _ = self.cancellation.send(true);
    }
}

impl NetProvider for HttpNetProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url;
        if request.method != Method::GET {
            handler.error(url.to_string(), "HTTP method is not supported".into());
            resource_completed();
            return;
        }
        if let Err(error) = ensure_http_scheme(&url) {
            handler.error(url.to_string(), error.to_string());
            resource_completed();
            return;
        }
        if *self.cancellation.borrow() {
            return;
        }
        if let Err(error) = self.sender.send(HttpJob {
            url: url.clone(),
            handler,
            attempt: 1,
        }) {
            let job = error.0;
            job.handler.error(
                job.url.to_string(),
                "HTTP request queue is unavailable".into(),
            );
            resource_completed();
        }
    }
}

async fn process_http_job(
    job: HttpJob,
    retry_sender: mpsc::UnboundedSender<HttpJob>,
    mut cancellation: watch::Receiver<bool>,
) {
    if *cancellation.borrow() {
        return;
    }
    let mut response = match open_http_response_cancellable(&job.url, &mut cancellation).await {
        Ok(response) => response,
        Err(HttpRequestError::Cancelled) => return,
        Err(error) if retryable_transport(&error) && job.attempt < MAX_GET_ATTEMPTS => {
            schedule_retry(job, DEFAULT_RETRY_DELAY, retry_sender, cancellation);
            return;
        }
        Err(error) => {
            job.handler.error(job.url.to_string(), error.to_string());
            resource_completed();
            return;
        }
    };

    if !(200..300).contains(&response.head.status) {
        if retryable_status(response.head.status) && job.attempt < MAX_GET_ATTEMPTS {
            let delay = response.head.retry_after.unwrap_or(DEFAULT_RETRY_DELAY);
            schedule_retry(job, delay, retry_sender, cancellation);
            return;
        }
        job.handler.error(
            job.url.to_string(),
            format_http_status(response.head.status),
        );
        resource_completed();
        return;
    }

    let mut body = Vec::with_capacity(
        response
            .head
            .content_length
            .unwrap_or_default()
            .min(1024 * 1024) as usize,
    );
    loop {
        match next_chunk_cancellable(&mut response, &mut cancellation).await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) => {
                job.handler.bytes(job.url.to_string(), Bytes::from(body));
                resource_completed();
                return;
            }
            Err(HttpRequestError::Cancelled) => return,
            Err(error) if retryable_transport(&error) && job.attempt < MAX_GET_ATTEMPTS => {
                schedule_retry(job, DEFAULT_RETRY_DELAY, retry_sender, cancellation);
                return;
            }
            Err(error) => {
                job.handler.error(job.url.to_string(), error.to_string());
                resource_completed();
                return;
            }
        }
    }
}

fn schedule_retry(
    mut job: HttpJob,
    delay: Duration,
    sender: mpsc::UnboundedSender<HttpJob>,
    mut cancellation: watch::Receiver<bool>,
) {
    job.attempt += 1;
    tokio::spawn(async move {
        if !wait_retry_delay(delay, &mut cancellation).await {
            return;
        }
        if *cancellation.borrow() {
            return;
        }
        if let Err(error) = sender.send(job) {
            let job = error.0;
            job.handler.error(
                job.url.to_string(),
                "HTTP request queue is unavailable".into(),
            );
            resource_completed();
        }
    });
}

async fn wait_retry_delay(delay: Duration, cancellation: &mut watch::Receiver<bool>) -> bool {
    let mut remaining = delay;
    while !remaining.is_zero() {
        if *cancellation.borrow() {
            return false;
        }
        let slice = remaining.min(RETRY_SLEEP_SLICE);
        tokio::select! {
            biased;
            _ = cancellation.changed() => return false,
            _ = tokio::time::sleep(slice) => {}
        }
        remaining = remaining.saturating_sub(slice);
    }
    !*cancellation.borrow()
}

async fn open_http_request_cancellable(
    url: &Url,
    body: Option<&HttpRequestBody>,
    request_client: Option<&Client>,
    cancellation: &mut watch::Receiver<bool>,
) -> Result<HttpResponseStream, HttpRequestError> {
    ensure_http_scheme(url)?;
    if *cancellation.borrow() {
        return Err(HttpRequestError::Cancelled);
    }
    let client = match request_client {
        Some(client) => client.clone(),
        None => shared_http_client()?.clone(),
    };
    let request = match body {
        Some(payload) => client
            .post(url.clone())
            .header(CONTENT_TYPE, payload.content_type.as_str())
            .body(payload.bytes.clone())
            .send(),
        None => client.get(url.clone()).send(),
    };
    let response = tokio::select! {
        biased;
        _ = cancellation.changed() => return Err(HttpRequestError::Cancelled),
        response = request => response.map_err(classify_reqwest_error)?,
    };
    Ok(response_stream(response))
}

async fn open_http_response_cancellable(
    url: &Url,
    cancellation: &mut watch::Receiver<bool>,
) -> Result<HttpResponseStream, HttpRequestError> {
    ensure_http_scheme(url)?;
    if *cancellation.borrow() {
        return Err(HttpRequestError::Cancelled);
    }
    let request = shared_http_resource_client()?.get(url.clone()).send();
    let response = tokio::select! {
        biased;
        _ = cancellation.changed() => return Err(HttpRequestError::Cancelled),
        response = request => response.map_err(classify_reqwest_error)?,
    };
    Ok(response_stream(response))
}

async fn next_chunk_cancellable(
    response: &mut HttpResponseStream,
    cancellation: &mut watch::Receiver<bool>,
) -> Result<Option<Bytes>, HttpRequestError> {
    if *cancellation.borrow() {
        return Err(HttpRequestError::Cancelled);
    }
    tokio::select! {
        biased;
        _ = cancellation.changed() => Err(HttpRequestError::Cancelled),
        chunk = response.next_chunk() => chunk,
    }
}

struct HttpResponse {
    body: Vec<u8>,
    effective_url: Url,
}

fn fetch_http_response(url: &Url) -> Result<HttpResponse, HttpRequestError> {
    shared_http_runtime()?.block_on(async {
        let response = open_http_response(url).await?;
        if !(200..300).contains(&response.head.status) {
            return Err(HttpRequestError::HttpStatus(response.head.status));
        }
        let effective_url = response.head.final_url.clone();
        let (_, body) = response.read_all().await?;
        Ok(HttpResponse {
            body,
            effective_url,
        })
    })
}

fn safe_url(url: &Url) -> String {
    format!(
        "{}://{}{}",
        url.scheme(),
        url.host_str().unwrap_or("unknown-host"),
        url.path()
    )
}

fn local_resource_path(url: &Url, root: &Path, is_document: bool) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    match url.scheme() {
        "file" => {
            let path = url
                .to_file_path()
                .map_err(|_| format!("invalid local file URL: {url}"))?;
            candidates.push(path);
        }
        "http" | "https" => {
            let host = url
                .host_str()
                .ok_or_else(|| format!("saved resource URL has no host: {url}"))?;
            let mut path = root.join(host);
            if let Some(segments) = url.path_segments() {
                for segment in segments.filter(|segment| !segment.is_empty()) {
                    let decoded = decode_url_component(segment);
                    if decoded == "." || decoded == ".." {
                        return Err(format!("saved resource path escapes its origin: {url}"));
                    }
                    path.push(decoded);
                }
            }
            if let Some(query) = url.query() {
                let mut with_query = path.clone();
                if let Some(name) = with_query.file_name().and_then(|name| name.to_str()) {
                    with_query.set_file_name(format!("{name}?{}", decode_url_component(query)));
                    candidates.push(with_query);
                }
            }
            candidates.push(path.clone());
            if is_document && path.extension().is_none() {
                candidates.push(path.with_extension("html"));
            }
            candidates.push(path.join("index.html"));
        }
        _ => {
            return Err(format!(
                "saved resources cannot load URL scheme: {}",
                url.scheme()
            ));
        }
    }

    for candidate in candidates {
        let Ok(canonical) = candidate.canonicalize() else {
            continue;
        };
        if !canonical.starts_with(root) {
            return Err(format!(
                "saved resource is outside the selected folder: {url}"
            ));
        }
        if canonical.is_file() {
            return Ok(canonical);
        }
    }
    Err(format!("saved resource is missing: {url}"))
}

fn decode_url_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                decoded.push((high << 4) | low);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn mirrored_host_dir(path: &Path) -> Option<(PathBuf, PathBuf, String)> {
    let mut directories = path
        .ancestors()
        .filter(|ancestor| ancestor.is_dir())
        .collect::<Vec<_>>();
    directories.reverse();
    for directory in directories {
        let Some(host) = directory.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if host.starts_with('.') || host.matches('.').count() == 0 {
            continue;
        }
        let labels = host.split('.').collect::<Vec<_>>();
        if labels.len() < 2 || labels.iter().any(|label| label.is_empty()) {
            continue;
        }
        if Url::parse(&format!("https://{host}/")).is_err() {
            continue;
        }
        return Some((
            directory.to_path_buf(),
            directory.parent()?.to_path_buf(),
            host.to_string(),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{element_rect, renderer};
    use blitz_dom::ScrollBehavior;
    use flate2::{Compression, write::GzEncoder};
    use std::{
        collections::HashMap,
        io::{BufRead, BufReader, Cursor, Read, Write},
        net::{SocketAddr, TcpListener, TcpStream},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        thread::JoinHandle,
        time::{Duration, Instant},
    };

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct FixtureDir(PathBuf);

    impl FixtureDir {
        fn new() -> Self {
            let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("blitz-reader-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for FixtureDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone)]
    struct TestReply {
        status: u16,
        content_type: &'static str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        delay: Duration,
        chunked: bool,
    }

    impl TestReply {
        fn ok(content_type: &'static str, body: Vec<u8>) -> Self {
            Self {
                status: 200,
                content_type,
                headers: Vec::new(),
                body,
                delay: Duration::ZERO,
                chunked: false,
            }
        }

        fn status(
            status: u16,
            content_type: &'static str,
            body: Vec<u8>,
            headers: &[(&str, &str)],
        ) -> Self {
            Self {
                status,
                content_type,
                headers: headers
                    .iter()
                    .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                    .collect(),
                body,
                delay: Duration::ZERO,
                chunked: false,
            }
        }

        fn delayed(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        fn chunked(mut self) -> Self {
            self.chunked = true;
            self
        }
    }

    #[derive(Default)]
    struct RequestCounts {
        counts: HashMap<String, usize>,
        times: HashMap<String, Vec<Instant>>,
        headers: HashMap<String, Vec<Vec<(String, String)>>>,
        bodies: HashMap<String, Vec<Vec<u8>>>,
    }

    type TestResponder = Arc<dyn Fn(&str, usize) -> TestReply + Send + Sync>;

    struct LoopbackServer {
        address: SocketAddr,
        stopping: Arc<AtomicBool>,
        requests: Arc<Mutex<RequestCounts>>,
        accept_thread: Option<JoinHandle<()>>,
    }

    struct KeepAliveServer {
        address: SocketAddr,
        connections: Arc<AtomicU64>,
        paths: Arc<Mutex<Vec<String>>>,
        stopping: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl KeepAliveServer {
        fn new() -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let connections = Arc::new(AtomicU64::new(0));
            let paths = Arc::new(Mutex::new(Vec::new()));
            let stopping = Arc::new(AtomicBool::new(false));
            let connections_for_thread = Arc::clone(&connections);
            let paths_for_thread = Arc::clone(&paths);
            let stopping_for_thread = Arc::clone(&stopping);
            let thread = std::thread::spawn(move || {
                while !stopping_for_thread.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            connections_for_thread.fetch_add(1, Ordering::Release);
                            serve_keep_alive_connection(stream, &paths_for_thread);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                address,
                connections,
                paths,
                stopping,
                thread: Some(thread),
            }
        }

        fn url(&self, path: &str) -> Url {
            Url::parse(&format!("http://{}{}", self.address, path)).unwrap()
        }
    }

    impl Drop for KeepAliveServer {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.address);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    struct ActiveBodyServer {
        address: SocketAddr,
        body_started: Arc<AtomicBool>,
        peer_closed: Arc<AtomicBool>,
        stopping: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl ActiveBodyServer {
        fn new(page: Vec<u8>) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let body_started = Arc::new(AtomicBool::new(false));
            let peer_closed = Arc::new(AtomicBool::new(false));
            let stopping = Arc::new(AtomicBool::new(false));
            let body_started_for_thread = Arc::clone(&body_started);
            let peer_closed_for_thread = Arc::clone(&peer_closed);
            let stopping_for_thread = Arc::clone(&stopping);
            let thread = std::thread::spawn(move || {
                while !stopping_for_thread.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => serve_active_body_connection(
                            stream,
                            &page,
                            &body_started_for_thread,
                            &peer_closed_for_thread,
                            &stopping_for_thread,
                        ),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                address,
                body_started,
                peer_closed,
                stopping,
                thread: Some(thread),
            }
        }

        fn location(&self) -> PageLocation {
            PageLocation::from_url(
                Url::parse(&format!("http://{}/index.html", self.address)).unwrap(),
            )
            .unwrap()
        }
    }

    impl Drop for ActiveBodyServer {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.address);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl LoopbackServer {
        fn new(responder: impl Fn(&str, usize) -> TestReply + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let stopping = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(Mutex::new(RequestCounts::default()));
            let stopping_for_thread = Arc::clone(&stopping);
            let requests_for_thread = Arc::clone(&requests);
            let responder: TestResponder = Arc::new(responder);
            let accept_thread = std::thread::spawn(move || {
                while !stopping_for_thread.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let requests = Arc::clone(&requests_for_thread);
                            let responder = Arc::clone(&responder);
                            std::thread::spawn(move || {
                                serve_test_request(stream, requests, responder);
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                address,
                stopping,
                requests,
                accept_thread: Some(accept_thread),
            }
        }

        fn location(&self) -> PageLocation {
            PageLocation::from_url(
                Url::parse(&format!("http://{}/index.html", self.address)).unwrap(),
            )
            .unwrap()
        }

        fn count(&self, path: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .counts
                .get(path)
                .copied()
                .unwrap_or_default()
        }

        fn times(&self, path: &str) -> Vec<Instant> {
            self.requests
                .lock()
                .unwrap()
                .times
                .get(path)
                .cloned()
                .unwrap_or_default()
        }

        fn header(&self, path: &str, request_index: usize, name: &str) -> Option<String> {
            self.requests
                .lock()
                .unwrap()
                .headers
                .get(path)?
                .get(request_index)?
                .iter()
                .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        }

        fn body(&self, path: &str, request_index: usize) -> Option<Vec<u8>> {
            self.requests
                .lock()
                .unwrap()
                .bodies
                .get(path)?
                .get(request_index)
                .cloned()
        }
    }

    impl Drop for LoopbackServer {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.address);
            if let Some(thread) = self.accept_thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn serve_test_request(
        mut stream: TcpStream,
        requests: Arc<Mutex<RequestCounts>>,
        responder: TestResponder,
    ) {
        let Ok(reader_stream) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(reader_stream);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).is_err() {
            return;
        }
        let Some(path) = request_line.split_whitespace().nth(1) else {
            return;
        };
        let path = path.split('?').next().unwrap_or(path).to_string();
        let mut recorded_headers = Vec::new();
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).is_err() || header == "\r\n" || header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.trim_end().split_once(':') {
                recorded_headers.push((name.trim().to_owned(), value.trim().to_owned()));
            }
        }
        let body_length = recorded_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or_default();
        let mut recorded_body = vec![0; body_length];
        if body_length > 0 {
            if reader.read_exact(&mut recorded_body).is_err() {
                return;
            }
        }
        let count = {
            let mut requests = requests.lock().unwrap();
            let count = requests.counts.entry(path.clone()).or_default();
            *count += 1;
            let current = *count;
            requests
                .times
                .entry(path.clone())
                .or_default()
                .push(Instant::now());
            requests
                .headers
                .entry(path.clone())
                .or_default()
                .push(recorded_headers);
            requests
                .bodies
                .entry(path.clone())
                .or_default()
                .push(recorded_body);
            current
        };
        let reply = responder(&path, count);
        if !reply.delay.is_zero() {
            std::thread::sleep(reply.delay);
        }
        let reason = match reply.status {
            200 => "OK",
            404 => "Not Found",
            429 => "Too Many Requests",
            503 => "Service Unavailable",
            _ => "Test Response",
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nConnection: close\r\n",
            reply.status, reason, reply.content_type
        );
        if reply.chunked {
            let _ = write!(stream, "Transfer-Encoding: chunked\r\n");
        } else {
            let _ = write!(stream, "Content-Length: {}\r\n", reply.body.len());
        }
        for (name, value) in reply.headers {
            let _ = write!(stream, "{name}: {value}\r\n");
        }
        let _ = write!(stream, "\r\n");
        if reply.chunked {
            let _ = write!(stream, "{:X}\r\n", reply.body.len());
            let _ = stream.write_all(&reply.body);
            let _ = write!(stream, "\r\n0\r\n\r\n");
        } else {
            let _ = stream.write_all(&reply.body);
        }
        let _ = stream.flush();
    }

    fn serve_keep_alive_connection(mut stream: TcpStream, paths: &Arc<Mutex<Vec<String>>>) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let Ok(reader_stream) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(reader_stream);
        for index in 0..2 {
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or_default() == 0 {
                return;
            }
            let Some(path) = request_line.split_whitespace().nth(1) else {
                return;
            };
            let path = path.split('?').next().unwrap_or(path).to_string();
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).is_err() || header == "\r\n" || header.is_empty() {
                    break;
                }
            }
            paths.lock().unwrap().push(path.clone());
            let body = format!("served {path}");
            let connection = if index == 0 { "keep-alive" } else { "close" };
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: {}\r\n\r\n{}",
                body.len(),
                connection,
                body
            );
            let _ = stream.flush();
        }
    }

    fn serve_active_body_connection(
        mut stream: TcpStream,
        page: &[u8],
        body_started: &AtomicBool,
        peer_closed: &AtomicBool,
        stopping: &AtomicBool,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
        let Ok(reader_stream) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(reader_stream);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or_default() == 0 {
            return;
        }
        let Some(path) = request_line.split_whitespace().nth(1) else {
            return;
        };
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).is_err() || header == "\r\n" || header.is_empty() {
                break;
            }
        }
        if path == "/index.html" {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                page.len()
            );
            let _ = stream.write_all(page);
            let _ = stream.flush();
            return;
        }
        if path != "/active.png" {
            let _ = write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            return;
        }
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 100\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(b"\x89PNG\r\n");
        let _ = stream.flush();
        body_started.store(true, Ordering::Release);

        let mut byte = [0_u8; 1];
        loop {
            match reader.read(&mut byte) {
                Ok(0) => {
                    peer_closed.store(true, Ordering::Release);
                    return;
                }
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if stopping.load(Ordering::Acquire) {
                        return;
                    }
                }
                Err(_) => {
                    peer_closed.store(true, Ordering::Release);
                    return;
                }
            }
        }
    }

    fn test_png() -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(4, 3, image::Rgba([30, 80, 190, 255]))
            .write_to(&mut output, image::ImageFormat::Png)
            .unwrap();
        output.into_inner()
    }

    fn test_html(images: &str) -> Vec<u8> {
        format!(
            "<!doctype html><html><head><style>html,body{{margin:0}} #scrollbox{{height:48px;overflow:auto}} #scrollbox-inner{{height:600px}}</style></head><body><main id=article><p>ARTICLE READY</p>{images}<div id=scrollbox><div id=scrollbox-inner>scrollable article detail</div></div></main></body></html>"
        )
        .into_bytes()
    }

    fn wait_for_request(
        server: &LoopbackServer,
        path: &str,
        count: usize,
        timeout: Duration,
    ) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if server.count(path) >= count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        server.count(path) >= count
    }

    fn finish_pending_navigation(mut pending: PendingHttpNavigation) {
        let deadline = Instant::now() + Duration::from_secs(3);
        let document = loop {
            assert!(Instant::now() < deadline, "navigation timed out");
            match pending.poll(80, 24) {
                Ok(NavigationPoll::Ready {
                    document,
                    mut stream,
                    ..
                }) => {
                    while !stream.is_finished() && Instant::now() < deadline {
                        let result = stream.poll_batch();
                        assert!(result.error.is_none(), "unexpected stream error: {:?}", result.error);
                        if !stream.is_finished() {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    assert!(stream.is_finished(), "navigation body timed out");
                    document.borrow_mut().resolve(0.0);
                    break document;
                }
                Ok(NavigationPoll::Error(error)) => panic!("unexpected navigation error: {error}"),
                Err(still_pending) => {
                    pending = still_pending;
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        assert!(document.borrow().query_selector("body").unwrap().is_some());
    }

    fn wait_for_flag(flag: &AtomicBool, timeout: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            if flag.load(Ordering::Acquire) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        flag.load(Ordering::Acquire)
    }

    fn image_dimensions(document: &HtmlDocument, selector: &str) -> Option<(u32, u32)> {
        let id = document.query_selector(selector).ok().flatten()?;
        document
            .get_node(id)?
            .element_data()?
            .raster_image_data()
            .map(|image| (image.width, image.height))
    }

    fn wait_for_image(
        document: &mut HtmlDocument,
        selector: &str,
        timeout: Duration,
    ) -> Option<(u32, u32)> {
        let started = Instant::now();
        while started.elapsed() < timeout {
            document.resolve(0.0);
            if let Some(dimensions) = image_dimensions(document, selector) {
                return Some(dimensions);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        document.resolve(0.0);
        image_dimensions(document, selector)
    }

    #[test]
    fn local_html_uses_its_linked_stylesheet() {
        let fixture = FixtureDir::new();
        fs::write(
            fixture.0.join("index.html"),
            r##"<!doctype html><html><head><link rel="stylesheet" href="styles/site.css"></head><body>
                <main id="content">Saved documentation</main>
                <nav id="actions"><a id="trail" href="#trail-target">Trail notes</a><a id="species" href="#species-target">Species list</a><a id="safety" href="#safety-target">Safety guide</a></nav>
                <nav id="tight"><a id="tight-trail" href="#trail-target">Trail notes</a><a id="tight-species" href="#species-target">Species list</a><a id="tight-safety" href="#safety-target">Safety guide</a></nav>
                <p id="trail-target">Trail target</p><p id="species-target">Species target</p><p id="safety-target">Safety target</p>
            </body></html>"##,
        )
        .unwrap();
        fs::create_dir_all(fixture.0.join("styles")).unwrap();
        fs::write(
            fixture.0.join("styles/site.css"),
            "#content { width: 184px; height: 40px; color: #123456; } nav { display:flex; gap:8px; width:300px; font:16px/20px monospace; } nav a { display:block; flex:0 0 auto; white-space:nowrap; } #tight { width:272px; }",
        )
        .unwrap();

        let document = load_page(&fixture.0.join("index.html"), 147, 33).unwrap();
        let rect = element_rect(&document, "#content").unwrap();
        let id = document.query_selector("#content").unwrap().unwrap();
        assert_eq!(
            rect.width, 184.0,
            "the linked stylesheet must control layout"
        );
        assert_eq!(
            document.resolved_style_value(id, "color"),
            "rgb(18, 52, 86)"
        );

        assert!(
            document.stylesheet_generation() > 0,
            "linked CSS should settle"
        );
        let screen = renderer::render_document(&document, 80, 25, "reader stream");
        let links = [
            ("#trail", "Trail notes"),
            ("#species", "Species list"),
            ("#safety", "Safety guide"),
        ]
        .map(|(selector, label)| {
            let id = document.query_selector(selector).unwrap().unwrap();
            let row = (0..24)
                .find(|row| screen.row_text(*row).contains(label))
                .unwrap_or_else(|| panic!("reader stream lost {label:?}"));
            let hit_count = (0..80)
                .filter(|col| screen.link_at(*col, row) == Some(id))
                .count();
            assert_eq!(
                hit_count,
                label.len(),
                "all {label:?} cells remain clickable"
            );
            (row, id)
        });
        assert_eq!(
            [links[0].0, links[1].0, links[2].0],
            [links[0].0; 3],
            "the reader's settled stylesheet fits the terminal action row"
        );
        let tight_safety = document.query_selector("#tight-safety").unwrap().unwrap();
        let tight_safety_row = (0..24)
            .find(|row| (0..80).any(|col| screen.link_at(col, *row) == Some(tight_safety)))
            .unwrap();
        assert!(
            tight_safety_row > links[0].0,
            "the tighter reader row still wraps"
        );
    }

    #[test]
    fn wikipedia_snapshot_renders_article_infobox_and_toc_offline() {
        let page = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wikipedia/en.wikipedia.org/wiki/Philippines.html");
        let document = load_page(&page, 147, 33).unwrap();

        assert!(
            document.stylesheet_generation() > 0,
            "saved Wikipedia skin styles should load from the local snapshot"
        );
        let screen = renderer::render_document_at_scroll(&document, 147, 33, "Philippines", 0.0);
        let first_screen = (0..32)
            .map(|row| screen.row_text(row))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            first_screen.contains("The Philippines"),
            "the article lead should appear on the first screen"
        );
        assert!(
            first_screen.contains("Etymology"),
            "the article table of contents should appear on the first screen"
        );

        let infobox_id = document.query_selector(".infobox").unwrap().unwrap();
        assert_eq!(
            document.resolved_style_value(infobox_id, "float"),
            "right",
            "the local site stylesheet should float the infobox beside the lead"
        );
        for selector in [".infobox", "#vector-toc"] {
            let rect = element_rect(&document, selector)
                .unwrap_or_else(|| panic!("{selector} should have a visible layout box"));
            assert!(
                rect.y < 640.0 && rect.y + rect.height > 0.0,
                "{selector} should intersect the initial viewport: {rect:?}"
            );
        }
    }

    #[test]
    fn history_restores_the_saved_scroll_position_and_truncates_forward_entries() {
        let fixture = FixtureDir::new();
        fs::write(fixture.0.join("first.html"), "<p>first</p>").unwrap();
        fs::write(fixture.0.join("second.html"), "<p>second</p>").unwrap();
        let first = PageLocation::from_path(&fixture.0.join("first.html")).unwrap();
        let second = PageLocation::from_path(&fixture.0.join("second.html")).unwrap();
        let mut history = BrowserHistory::new(first.clone());
        history.current_mut().scroll_y = 960.0;
        history.navigate(second.clone());
        assert_eq!(history.current().location, second);
        assert_eq!(history.back().unwrap().scroll_y, 960.0);
        history.navigate(second);
        assert!(history.forward().is_none());
    }

    #[test]
    fn captured_site_paths_resolve_to_the_original_origin() {
        let fixture = FixtureDir::new();
        let page_path = fixture.0.join("docs.example.test/articles/reader.html");
        fs::create_dir_all(page_path.parent().unwrap()).unwrap();
        fs::write(&page_path, "<p>mirror</p>").unwrap();
        let location = PageLocation::from_path(&page_path).unwrap();
        assert_eq!(
            location.url.as_str(),
            "https://docs.example.test/articles/reader.html"
        );
        assert_eq!(location.resource_root, Some(fixture.0.clone()));
    }

    #[test]
    fn live_image_recovers_after_retry_after_without_blocking_article_or_scroll() {
        let png = test_png();
        let html = test_html(
            "<img id=retry src=/retry.png><img id=stall src=/stall.png><img id=fast src=/fast.png>",
        );
        let server = LoopbackServer::new(move |path, count| match path {
            "/index.html" => TestReply::ok("text/html; charset=utf-8", html.clone()),
            "/retry.png" if count == 1 => TestReply::status(
                429,
                "text/plain",
                b"rate limited".to_vec(),
                &[("Retry-After", "1")],
            ),
            "/retry.png" => TestReply::ok("image/png", png.clone()),
            "/stall.png" => {
                TestReply::ok("image/png", png.clone()).delayed(Duration::from_millis(1800))
            }
            "/fast.png" => TestReply::ok("image/png", png.clone()),
            _ => TestReply::status(404, "text/plain", Vec::new(), &[]),
        });

        let started = Instant::now();
        let mut document = load_location(&server.location(), 74, 14).unwrap();
        assert!(
            started.elapsed() < Duration::from_millis(1200),
            "the page load must not wait for its stalled image"
        );
        let screen = renderer::render_document_at_scroll(&document, 74, 14, "loopback", 0.0);
        let frame = (0..13)
            .map(|row| screen.row_text(row))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            frame.contains("ARTICLE READY"),
            "article should render while an image stalls: {frame}"
        );

        let scrollbox = document.query_selector("#scrollbox").unwrap().unwrap();
        document.scroll_to(scrollbox, 0.0, 120.0, ScrollBehavior::Instant);
        document.resolve(0.0);
        assert!(
            document.get_node(scrollbox).unwrap().scroll_offset().y > 0.0,
            "article scrolling should continue during the stalled image request"
        );

        assert_eq!(
            wait_for_image(&mut document, "#fast", Duration::from_millis(800)),
            Some((4, 3))
        );
        assert!(wait_for_request(
            &server,
            "/stall.png",
            1,
            Duration::from_millis(100)
        ));
        assert!(
            image_dimensions(&document, "#stall").is_none(),
            "the stalled resource should still be pending"
        );
        assert_eq!(
            wait_for_image(&mut document, "#retry", Duration::from_secs(2)),
            Some((4, 3))
        );
        let times = server.times("/retry.png");
        assert_eq!(times.len(), 2, "429 should cause one bounded retry");
        assert!(
            times[1].duration_since(times[0]) >= Duration::from_millis(900),
            "retry should honor Retry-After: 1"
        );
    }

    #[test]
    fn live_not_found_is_permanent_even_with_retry_after() {
        let html = test_html("<img id=missing src=/missing.png>");
        let server = LoopbackServer::new(move |path, _count| match path {
            "/index.html" => TestReply::ok("text/html; charset=utf-8", html.clone()),
            "/missing.png" => TestReply::status(
                404,
                "text/plain",
                b"not found".to_vec(),
                &[("Retry-After", "1")],
            ),
            _ => TestReply::status(404, "text/plain", Vec::new(), &[]),
        });
        let mut document = load_location(&server.location(), 74, 14).unwrap();
        assert!(wait_for_request(
            &server,
            "/missing.png",
            1,
            Duration::from_secs(1)
        ));
        std::thread::sleep(Duration::from_millis(1250));
        document.resolve(0.0);
        assert_eq!(
            server.count("/missing.png"),
            1,
            "permanent 404 must not retry"
        );
        assert!(image_dimensions(&document, "#missing").is_none());
    }

    #[test]
    fn shared_http_stream_exposes_redirected_head_and_incremental_body() {
        let server = LoopbackServer::new(|path, _count| match path {
            "/redirect" => {
                TestReply::status(302, "text/plain", Vec::new(), &[("Location", "/final")])
            }
            "/final" => TestReply::ok("text/plain; charset=utf-8", b"stream body".to_vec()),
            _ => TestReply::status(404, "text/plain", Vec::new(), &[]),
        });
        let mut url = server.location().url;
        url.set_path("/redirect");

        let runtime = shared_http_runtime().unwrap();
        let mut response = runtime.block_on(open_http_response(&url)).unwrap();
        assert_eq!(response.head.status, 200);
        assert_eq!(response.head.final_url.path(), "/final");
        assert_eq!(
            response.head.content_type.as_deref(),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(response.head.content_length, Some(11));
        assert_eq!(
            runtime
                .block_on(response.next_chunk())
                .unwrap()
                .unwrap()
                .as_ref(),
            b"stream body"
        );
        assert!(runtime.block_on(response.next_chunk()).unwrap().is_none());
    }

    #[test]
    fn top_level_redirect_without_fragment_preserves_requested_fragment() {
        let server = LoopbackServer::new(|path, _count| match path {
            "/start" => {
                TestReply::status(302, "text/plain", Vec::new(), &[("Location", "/final")])
            }
            "/final" => TestReply::ok(
                "text/html; charset=utf-8",
                b"<!doctype html><html><body>final</body></html>".to_vec(),
            ),
            _ => TestReply::status(404, "text/plain", Vec::new(), &[]),
        });
        let mut url = server.location().url;
        url.set_path("/start");
        url.set_fragment(Some("requested-section"));
        let location = PageLocation::from_url(url).unwrap();
        let mut pending = PendingHttpNavigation::start(location).unwrap();
        let effective_location = loop {
            match pending.poll(80, 24) {
                Ok(NavigationPoll::Ready {
                    effective_location,
                    ..
                }) => break effective_location,
                Ok(NavigationPoll::Error(error)) => panic!("navigation failed: {error}"),
                Err(next) => {
                    pending = next;
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };

        assert_eq!(effective_location.url.path(), "/final");
        assert_eq!(
            effective_location.url.fragment(),
            Some("requested-section"),
            "the requested fragment survives redirects without a fragment"
        );

    }

    #[test]
    fn top_level_redirect_cookies_round_trip_with_path_and_expiry_rules() {
        let server = LoopbackServer::new(|path, _count| match path {
            "/start" => TestReply::status(
                302,
                "text/plain",
                Vec::new(),
                &[
                    ("Location", "/after-redirect"),
                    ("Set-Cookie", "session=from-redirect; Path=/; HttpOnly; SameSite=Strict"),
                ],
            ),
            "/scope/set" => TestReply::status(
                200,
                "text/plain",
                b"set path cookie".to_vec(),
                &[("Set-Cookie", "scoped=path; Path=/scope; HttpOnly")],
            ),
            "/clear" => TestReply::status(
                200,
                "text/plain",
                b"cleared".to_vec(),
                &[("Set-Cookie", "session=; Max-Age=0; Path=/; HttpOnly")],
            ),
            _ => TestReply::ok("text/plain", b"ok".to_vec()),
        });

        let mut start = server.location().url;
        start.set_path("/start");
        let response = fetch_http_response(&start).unwrap();
        assert_eq!(response.effective_url.path(), "/after-redirect");
        assert!(server
            .header("/after-redirect", 0, "cookie")
            .is_some_and(|header| header.contains("session=from-redirect")));

        let mut check = start.clone();
        check.set_path("/check");
        fetch_http_response(&check).unwrap();
        assert!(server
            .header("/check", 0, "cookie")
            .is_some_and(|header| header.contains("session=from-redirect")));

        let mut set_path_cookie = start.clone();
        set_path_cookie.set_path("/scope/set");
        fetch_http_response(&set_path_cookie).unwrap();
        let mut scope_check = start.clone();
        scope_check.set_path("/scope/check");
        fetch_http_response(&scope_check).unwrap();
        assert!(server
            .header("/scope/check", 0, "cookie")
            .is_some_and(|header| header.contains("scoped=path")));
        let mut outside_check = start.clone();
        outside_check.set_path("/outside/check");
        fetch_http_response(&outside_check).unwrap();
        assert!(!server
            .header("/outside/check", 0, "cookie")
            .is_some_and(|header| header.contains("scoped=path")));

        let mut clear = start.clone();
        clear.set_path("/clear");
        fetch_http_response(&clear).unwrap();
        fetch_http_response(&check).unwrap();
        assert!(!server
            .header("/check", 1, "cookie")
            .is_some_and(|header| header.contains("session=from-redirect")));
    }

    #[test]
    fn origin_bound_post_redirect_suppresses_foreign_cookies_and_preserves_body() {
        let destination = LoopbackServer::new(|_, _| {
            TestReply::ok(
                "text/html",
                b"<!doctype html><html><body>redirected</body></html>".to_vec(),
            )
        });
        let mut destination_url = destination.location().url;
        destination_url.set_path("/receive");
        let destination_url = destination_url.to_string();
        let source = LoopbackServer::new(move |path, _count| match path {
            "/seed" => TestReply::status(
                200,
                "text/plain",
                b"seeded".to_vec(),
                &[("Set-Cookie", "origin_redirect_guard=source; Path=/; HttpOnly")],
            ),
            "/send" => TestReply::status(
                307,
                "text/plain",
                Vec::new(),
                &[("Location", destination_url.as_str())],
            ),
            _ => TestReply::ok("text/plain", b"ok".to_vec()),
        });

        let mut seed_url = source.location().url;
        seed_url.set_path("/seed");
        fetch_http_response(&seed_url).unwrap();

        let mut post_url = source.location().url;
        post_url.set_path("/send");
        let cookie_origin = source.location().url;
        finish_pending_navigation(
            PendingHttpNavigation::start_post_with_cookie_origin(
                PageLocation::from_url(post_url).unwrap(),
                "application/x-www-form-urlencoded".into(),
                b"redirect=body".to_vec(),
                Some(cookie_origin),
            )
            .unwrap(),
        );

        assert!(source
            .header("/send", 0, "cookie")
            .is_some_and(|header| header.contains("origin_redirect_guard=source")));
        assert!(!destination
            .header("/receive", 0, "cookie")
            .is_some_and(|header| header.contains("origin_redirect_guard=source")));
        assert_eq!(destination.body("/receive", 0).as_deref(), Some(&b"redirect=body"[..]));
    }

    #[test]
    fn cross_origin_form_post_is_cookie_free_across_redirect_chain() {
        let destination = LoopbackServer::new(|_, _| {
            TestReply::ok(
                "text/html",
                b"<!doctype html><html><body>redirected</body></html>".to_vec(),
            )
        });
        let mut destination_url = destination.location().url;
        destination_url.set_path("/receive");
        let destination_url = destination_url.to_string();
        let source = LoopbackServer::new(move |path, _count| match path {
            "/seed" => TestReply::status(
                200,
                "text/plain",
                b"seeded".to_vec(),
                &[("Set-Cookie", "cross_form_guard=source; Path=/; HttpOnly")],
            ),
            "/cross-form" => TestReply::status(
                307,
                "text/plain",
                Vec::new(),
                &[("Location", destination_url.as_str())],
            ),
            _ => TestReply::ok("text/plain", b"ok".to_vec()),
        });
        let mut seed_url = source.location().url;
        seed_url.set_path("/seed");
        fetch_http_response(&seed_url).unwrap();

        let mut post_url = source.location().url;
        post_url.set_path("/cross-form");
        finish_pending_navigation(
            PendingHttpNavigation::start_post_with_cookie_origin(
                PageLocation::from_url(post_url).unwrap(),
                "application/x-www-form-urlencoded".into(),
                b"cross=origin".to_vec(),
                None,
            )
            .unwrap(),
        );

        assert!(!source
            .header("/cross-form", 0, "cookie")
            .is_some_and(|header| header.contains("cross_form_guard=source")));
        assert!(!destination
            .header("/receive", 0, "cookie")
            .is_some_and(|header| header.contains("cross_form_guard=source")));
        assert_eq!(destination.body("/receive", 0).as_deref(), Some(&b"cross=origin"[..]));
    }

    #[test]
    fn cookie_domain_scope_is_isolated_to_the_response_host() {
        let store = HostIsolatedCookieStore::default();
        let source = Url::parse("https://www.example.test/path").unwrap();
        let sibling = Url::parse("https://shop.example.test/path").unwrap();
        let headers = [HeaderValue::from_static(
            "host_scope=www; Domain=example.test; Path=/; HttpOnly",
        )];
        let mut headers = headers.iter();
        store.set_cookies(&mut headers, &source);

        assert!(store
            .cookies(&source)
            .is_some_and(|header| header.to_str().unwrap().contains("host_scope=www")));
        assert!(!store
            .cookies(&sibling)
            .is_some_and(|header| header.to_str().unwrap().contains("host_scope=www")));
    }

    #[test]
    fn origin_bound_cookie_provider_blocks_port_and_scheme_redirect_targets() {
        let store = Arc::new(HostIsolatedCookieStore::default());
        let origin = Url::parse("http://example.test:8080/start").unwrap();
        let headers = [HeaderValue::from_static("origin=only; Path=/")];
        let mut headers = headers.iter();
        store.set_cookies(&mut headers, &origin);
        let provider = OriginBoundCookieStore {
            origin: origin.origin(),
            store,
        };
        let same_origin = Url::parse("http://example.test:8080/next").unwrap();
        let other_port = Url::parse("http://example.test:8081/next").unwrap();
        let other_scheme = Url::parse("https://example.test:8080/next").unwrap();

        assert!(provider.cookies(&same_origin).is_some());
        assert!(provider.cookies(&other_port).is_none());
        assert!(provider.cookies(&other_scheme).is_none());
    }

    #[test]
    fn http_subresources_and_external_scripts_do_not_receive_navigation_cookies() {
        let server = LoopbackServer::new(|path, _count| match path {
            "/page" => TestReply::status(
                200,
                "text/html",
                b"<!doctype html><html><head><link rel=stylesheet href=/style.css></head><body>Page</body></html>".to_vec(),
                &[("Set-Cookie", "resource-session=server; Path=/; HttpOnly")],
            ),
            "/style.css" => TestReply::ok("text/css", b"body { color: red }".to_vec()),
            "/external.js" => TestReply::ok("text/javascript", b"globalThis.externalLoaded = true;".to_vec()),
            _ => TestReply::ok("text/plain", b"ok".to_vec()),
        });
        let mut location = server.location();
        location.url.set_path("/page");
        let _document = load_location(&location, 80, 24).unwrap();
        assert!(wait_for_request(&server, "/style.css", 1, Duration::from_secs(2)));

        let mut cookie_check = location.url.clone();
        cookie_check.set_path("/cookie-check");
        fetch_http_response(&cookie_check).unwrap();
        assert!(server
            .header("/cookie-check", 0, "cookie")
            .is_some_and(|header| header.contains("resource-session=server")));
        assert!(server.header("/style.css", 0, "cookie").is_none());

        let (tx, rx) = std::sync::mpsc::channel();
        let mut script_url = location.url.clone();
        script_url.set_path("/external.js");
        fetch_http_script_async(script_url, move |result| {
            let _ = tx.send(result);
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap().unwrap(),
            "globalThis.externalLoaded = true;"
        );
        assert!(server.header("/external.js", 0, "cookie").is_none());
    }

    #[test]
    fn shared_http_client_reuses_a_keep_alive_connection() {
        let server = KeepAliveServer::new();
        let runtime = shared_http_runtime().unwrap();
        runtime.block_on(async {
            for path in ["/first", "/second"] {
                let response = open_http_response(&server.url(path)).await.unwrap();
                assert_eq!(response.head.status, 200);
                let (_, body) = response.read_all().await.unwrap();
                assert_eq!(body, format!("served {path}").as_bytes());
            }
        });

        assert_eq!(server.connections.load(Ordering::Acquire), 1);
        assert_eq!(
            *server.paths.lock().unwrap(),
            ["/first".to_string(), "/second".to_string()]
        );
    }

    #[test]
    fn dropping_provider_cancels_an_active_body_before_server_release() {
        let server = ActiveBodyServer::new(test_html("<img id=active src=/active.png>"));
        let document = load_location(&server.location(), 74, 14).unwrap();
        assert!(wait_for_flag(&server.body_started, Duration::from_secs(2)));
        std::thread::sleep(Duration::from_millis(100));

        drop(document);

        assert!(
            wait_for_flag(&server.peer_closed, Duration::from_secs(2)),
            "dropping the document should close the active response body socket"
        );
    }

    #[test]
    fn streaming_body_enforces_decoded_byte_limit_without_content_length() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder
            .write_all(&vec![0_u8; MAX_HTTP_BODY_BYTES + 1])
            .unwrap();
        let gzip = encoder.finish().unwrap();
        assert!(gzip.len() < MAX_HTTP_BODY_BYTES);
        let server = LoopbackServer::new(move |path, _count| match path {
            "/large" => {
                let mut reply = TestReply::ok("application/octet-stream", gzip.clone()).chunked();
                reply
                    .headers
                    .push(("Content-Encoding".into(), "gzip".into()));
                reply
            }
            _ => TestReply::status(404, "text/plain", Vec::new(), &[]),
        });
        let mut url = server.location().url;
        url.set_path("/large");
        let mut response = shared_http_runtime()
            .unwrap()
            .block_on(open_http_response(&url))
            .unwrap();
        assert_eq!(response.head.content_length, None);
        let result = shared_http_runtime().unwrap().block_on(async {
            while response.next_chunk().await?.is_some() {}
            Ok::<(), HttpRequestError>(())
        });
        assert_eq!(result, Err(HttpRequestError::ResponseTooLarge));
    }

    #[test]
    fn long_retry_after_is_not_sent_early_and_is_cancelled_when_provider_drops() {
        let html = test_html("<img id=long src=/long.png>");
        let png = test_png();
        let server = LoopbackServer::new(move |path, count| match path {
            "/index.html" => TestReply::ok("text/html; charset=utf-8", html.clone()),
            "/long.png" if count == 1 => TestReply::status(
                429,
                "text/plain",
                b"rate limited".to_vec(),
                &[("Retry-After", "3")],
            ),
            "/long.png" => TestReply::ok("image/png", png.clone()),
            _ => TestReply::status(404, "text/plain", Vec::new(), &[]),
        });
        let document = load_location(&server.location(), 74, 14).unwrap();
        assert!(wait_for_request(
            &server,
            "/long.png",
            1,
            Duration::from_secs(1)
        ));
        std::thread::sleep(Duration::from_millis(1250));
        assert_eq!(
            server.count("/long.png"),
            1,
            "Retry-After must not be clamped to an earlier retry"
        );
        drop(document);
        std::thread::sleep(Duration::from_millis(2200));
        assert_eq!(
            server.count("/long.png"),
            1,
            "dropping the document must cancel its scheduled retry"
        );
    }

    #[test]
    fn provider_drop_discards_queued_gets() {
        let html = test_html(
            "<img src=/slow1.png><img src=/slow2.png><img src=/slow3.png><img src=/slow4.png><img src=/queued.png>",
        );
        let png = test_png();
        let server = LoopbackServer::new(move |path, _count| match path {
            "/index.html" => TestReply::ok("text/html; charset=utf-8", html.clone()),
            "/slow1.png" | "/slow2.png" | "/slow3.png" | "/slow4.png" => {
                TestReply::ok("image/png", png.clone()).delayed(Duration::from_millis(1400))
            }
            "/queued.png" => TestReply::ok("image/png", png.clone()),
            _ => TestReply::status(404, "text/plain", Vec::new(), &[]),
        });
        let document = load_location(&server.location(), 74, 14).unwrap();
        for path in ["/slow1.png", "/slow2.png", "/slow3.png", "/slow4.png"] {
            assert!(
                wait_for_request(&server, path, 1, Duration::from_secs(1)),
                "{path} should start"
            );
        }
        assert_eq!(
            server.count("/queued.png"),
            0,
            "the fifth image should still be queued"
        );
        drop(document);
        std::thread::sleep(Duration::from_millis(1700));
        assert_eq!(
            server.count("/queued.png"),
            0,
            "provider drop must discard unstarted requests"
        );
    }

    struct Gate {
        open: AtomicBool,
    }

    impl Gate {
        fn closed() -> Arc<Self> {
            Arc::new(Self {
                open: AtomicBool::new(false),
            })
        }

        fn release(&self) {
            self.open.store(true, Ordering::Release);
        }

        fn wait(&self, stopping: &AtomicBool, peer_closed: Option<&AtomicBool>) -> bool {
            while !self.open.load(Ordering::Acquire) {
                if stopping.load(Ordering::Acquire) {
                    return false;
                }
                if peer_closed.is_some_and(|closed| closed.load(Ordering::Acquire)) {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            true
        }
    }

    struct GatedRoute {
        content_type: &'static str,
        prefix: Vec<u8>,
        tail: Vec<u8>,
        gate: Option<Arc<Gate>>,
        hold_before_head: bool,
        chunked: bool,
        on_served: Option<Arc<AtomicBool>>,
        on_peer_closed: Option<Arc<AtomicBool>>,
    }

    struct GatedServer {
        address: SocketAddr,
        stopping: Arc<AtomicBool>,
        requests: Arc<Mutex<HashMap<String, usize>>>,
        thread: Option<JoinHandle<()>>,
    }

    impl GatedServer {
        fn new(handler: impl Fn(&str) -> Option<GatedRoute> + Send + Sync + 'static) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let stopping = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(Mutex::new(HashMap::new()));
            let stopping_for_thread = Arc::clone(&stopping);
            let requests_for_thread = Arc::clone(&requests);
            let handler = Arc::new(handler);
            let thread = std::thread::spawn(move || {
                while !stopping_for_thread.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let stopping = Arc::clone(&stopping_for_thread);
                            let requests = Arc::clone(&requests_for_thread);
                            let handler = Arc::clone(&handler);
                            std::thread::spawn(move || {
                                serve_gated_connection(stream, stopping, requests, handler.as_ref());
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                address,
                stopping,
                requests,
                thread: Some(thread),
            }
        }

        fn location(&self, path: &str) -> PageLocation {
            PageLocation::from_url(
                Url::parse(&format!("http://{}{}", self.address, path)).unwrap(),
            )
            .unwrap()
        }

        fn count(&self, path: &str) -> usize {
            self.requests
                .lock()
                .unwrap()
                .get(path)
                .copied()
                .unwrap_or_default()
        }
    }

    impl Drop for GatedServer {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Release);
            let _ = TcpStream::connect(self.address);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn serve_gated_connection(
        mut stream: TcpStream,
        stopping: Arc<AtomicBool>,
        requests: Arc<Mutex<HashMap<String, usize>>>,
        handler: &(dyn Fn(&str) -> Option<GatedRoute> + Send + Sync),
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
        let Ok(reader_stream) = stream.try_clone() else {
            return;
        };
        let mut reader = BufReader::new(reader_stream);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or_default() == 0 {
            return;
        }
        let Some(raw_path) = request_line.split_whitespace().nth(1) else {
            return;
        };
        let path = raw_path.split('?').next().unwrap_or(raw_path).to_string();
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) if line == "\r\n" => break,
                Ok(_) => {}
            }
        }
        *requests.lock().unwrap().entry(path.clone()).or_default() += 1;

        let Some(route) = handler(&path) else {
            let _ = write!(
                stream,
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.flush();
            return;
        };

        if route.hold_before_head
            && let Some(gate) = &route.gate
            && !gate.wait(&stopping, None)
        {
            return;
        }

        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nConnection: close\r\n",
            route.content_type
        );
        if route.chunked {
            let _ = write!(stream, "Transfer-Encoding: chunked\r\n\r\n");
            if !route.prefix.is_empty() {
                let _ = write!(stream, "{:X}\r\n", route.prefix.len());
                let _ = stream.write_all(&route.prefix);
                let _ = write!(stream, "\r\n");
            }
        } else {
            let total = route.prefix.len() + route.tail.len();
            let _ = write!(stream, "Content-Length: {total}\r\n\r\n");
            let _ = stream.write_all(&route.prefix);
        }
        let _ = stream.flush();
        if let Some(flag) = &route.on_served {
            flag.store(true, Ordering::Release);
        }

        if !route.hold_before_head
            && let Some(gate) = &route.gate
        {
            while !gate.open.load(Ordering::Acquire) {
                if stopping.load(Ordering::Acquire) {
                    return;
                }
                let mut probe = [0_u8; 1];
                match reader.read(&mut probe) {
                    Ok(0) => {
                        if let Some(flag) = &route.on_peer_closed {
                            flag.store(true, Ordering::Release);
                        }
                        return;
                    }
                    Ok(_) => {}
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => {
                        if let Some(flag) = &route.on_peer_closed {
                            flag.store(true, Ordering::Release);
                        }
                        return;
                    }
                }
            }
        }

        if route.chunked {
            if !route.tail.is_empty() {
                let _ = write!(stream, "{:X}\r\n", route.tail.len());
                let _ = stream.write_all(&route.tail);
                let _ = write!(stream, "\r\n");
            }
            let _ = write!(stream, "0\r\n\r\n");
        } else {
            let _ = stream.write_all(&route.tail);
        }
        let _ = stream.flush();
    }

    fn open_streaming(
        location: PageLocation,
        cols: u16,
        rows: u16,
    ) -> (SharedDocument, ActiveHtmlStream) {
        let mut pending = PendingHttpNavigation::start(location).unwrap();
        let started = Instant::now();
        loop {
            match pending.poll(cols, rows) {
                Ok(NavigationPoll::Ready {
                    document, stream, ..
                }) => return (document, stream),
                Ok(NavigationPoll::Error(err)) => panic!("unexpected navigation error: {err}"),
                Err(next) => {
                    assert!(
                        started.elapsed() < Duration::from_secs(2),
                        "timed out waiting for response head"
                    );
                    pending = next;
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    fn pump_stream_until(
        document: &SharedDocument,
        stream: &mut ActiveHtmlStream,
        timeout: Duration,
        mut predicate: impl FnMut(&HtmlDocument, &ActiveHtmlStream) -> bool,
    ) -> bool {
        let started = Instant::now();
        while started.elapsed() < timeout {
            let batch = stream.poll_batch();
            if batch.changed {
                document.borrow_mut().resolve(0.0);
            } else {
                let mut doc = document.borrow_mut();
                doc.handle_messages();
                if !doc.has_pending_critical_resources() && doc.root_node().first_element_child().is_some() {
                    doc.resolve(0.0);
                }
            }
            if predicate(&document.borrow(), stream) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn progressive_plain_stream_paints_and_activates_early_link_before_tail() {
        let tail_gate = Gate::closed();
        let tail_gate_route = Arc::clone(&tail_gate);
        let peer_closed = Arc::new(AtomicBool::new(false));
        let peer_closed_route = Arc::clone(&peer_closed);

        let prefix = concat!(
            "<!doctype html><html><head><meta charset=\"utf-8\">",
            "<style>html,body{margin:0;background:#fff;color:#141e28}main{padding:20px}</style>",
            "</head><body><main>",
            "<h1 id=\"early-heading\">Progressive loading before the tail</h1>",
            "<p id=\"early-paragraph\">This paragraph arrived before the tail.</p>",
            "<a id=\"early-link\" href=\"/destination\">Open the early destination</a>"
        )
        .as_bytes()
        .to_vec();
        let tail = b"<p id=\"tail-paragraph\">The held tail arrived.</p></main></body></html>".to_vec();

        let server = GatedServer::new(move |path| match path {
            "/case/plain" => Some(GatedRoute {
                content_type: "text/html; charset=utf-8",
                prefix: prefix.clone(),
                tail: tail.clone(),
                gate: Some(Arc::clone(&tail_gate_route)),
                hold_before_head: false,
                chunked: true,
                on_served: None,
                on_peer_closed: Some(Arc::clone(&peer_closed_route)),
            }),
            _ => None,
        });

        let (document, mut stream) = open_streaming(server.location("/case/plain"), 127, 39);
        assert!(
            pump_stream_until(&document, &mut stream, Duration::from_secs(2), |doc, _| {
                document_has_resolved_layout(doc)
            }),
            "prefix should render before tail arrives"
        );
        assert!(!stream.is_finished(), "tail must still be held");

        let link_id = document
            .borrow()
            .query_selector("#early-link")
            .unwrap()
            .unwrap();
        let screen = renderer::render_document_at_scroll(&document.borrow(), 127, 39, "plain", 0.0);
        let text = (0..38)
            .map(|row| screen.row_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Progressive loading before the tail"), "{text}");
        assert!(text.contains("This paragraph arrived before the tail."), "{text}");
        assert!(text.contains("Open the early destination"), "{text}");
        assert!(
            (0..38).any(|row| (0..126).any(|col| screen.link_at(col, row) == Some(link_id))),
            "early link must have clickable cells before tail arrives:\n{text}"
        );

        // Keep focus and append tail cleanly.
        document.borrow_mut().set_focus_to(link_id);
        tail_gate.release();
        assert!(
            pump_stream_until(&document, &mut stream, Duration::from_secs(2), |doc, s| {
                s.is_finished() && doc.query_selector("#tail-paragraph").unwrap().is_some()
            }),
            "tail paragraph should stream into the same document"
        );
        assert_eq!(
            document.borrow().get_focussed_node_id(),
            Some(link_id),
            "streaming the tail must preserve existing focus"
        );
    }

    #[test]
    fn progressive_matching_css_and_import_block_first_paint_until_ready() {
        let matching_gate = Gate::closed();
        let discovered_gate = Gate::closed();
        let tail_gate = Gate::closed();
        let matching_gate_route = Arc::clone(&matching_gate);
        let discovered_gate_route = Arc::clone(&discovered_gate);
        let tail_gate_route = Arc::clone(&tail_gate);

        let prefix = concat!(
            "<!doctype html><html><head><meta charset=\"utf-8\">",
            "<style>html,body{margin:0;background:#fff;color:#141e28}</style>",
            "<link rel=\"stylesheet\" href=\"/gate/matching.css\">",
            "</head><body><main>",
            "<h1 id=\"early-heading\">Styled progressive heading</h1>",
            "<p id=\"early-paragraph\">Styled paragraph before tail.</p>"
        )
        .as_bytes()
        .to_vec();
        let tail = b"<p id=\"tail-paragraph\">Tail after CSS.</p></main></body></html>".to_vec();

        let server = GatedServer::new(move |path| match path {
            "/case/matching-css" => Some(GatedRoute {
                content_type: "text/html; charset=utf-8",
                prefix: prefix.clone(),
                tail: tail.clone(),
                gate: Some(Arc::clone(&tail_gate_route)),
                hold_before_head: false,
                chunked: true,
                on_served: None,
                on_peer_closed: None,
            }),
            "/gate/matching.css" => Some(GatedRoute {
                content_type: "text/css; charset=utf-8",
                prefix: b"@import url(\"/assets/discovered.css\");\nbody{background:rgb(255,238,238)}\n#early-paragraph{color:rgb(192,0,0)}".to_vec(),
                tail: Vec::new(),
                gate: Some(Arc::clone(&matching_gate_route)),
                hold_before_head: true,
                chunked: false,
                on_served: None,
                on_peer_closed: None,
            }),
            "/assets/discovered.css" => Some(GatedRoute {
                content_type: "text/css; charset=utf-8",
                prefix: b"#early-paragraph{font-weight:700}".to_vec(),
                tail: Vec::new(),
                gate: Some(Arc::clone(&discovered_gate_route)),
                hold_before_head: true,
                chunked: false,
                on_served: None,
                on_peer_closed: None,
            }),
            _ => None,
        });

        let (document, mut stream) =
            open_streaming(server.location("/case/matching-css"), 127, 39);
        assert!(
            pump_stream_until(&document, &mut stream, Duration::from_secs(2), |doc, _| {
                doc.query_selector("#early-paragraph").unwrap().is_some()
            }),
            "DOM nodes should parse while matching CSS is held"
        );
        assert!(
            document.borrow().has_pending_critical_resources(),
            "matching head stylesheet must hold critical status"
        );
        assert!(
            !document_has_resolved_layout(&document.borrow()),
            "first paint/layout must wait for matching head stylesheet"
        );

        matching_gate.release();
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(2) && server.count("/assets/discovered.css") == 0 {
            document.borrow_mut().handle_messages();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.count("/assets/discovered.css"), 1);
        document.borrow_mut().resolve(0.0);
        assert!(
            document.borrow().has_pending_critical_resources(),
            "critical @import discovered.css must continue blocking first paint until loaded"
        );
        assert!(!document_has_resolved_layout(&document.borrow()));

        discovered_gate.release();
        assert!(
            pump_stream_until(&document, &mut stream, Duration::from_secs(2), |doc, _| {
                document_has_resolved_layout(doc)
            }),
            "first layout should run once matching.css and @import discovered.css finish, while tail is held"
        );
        assert!(!stream.is_finished(), "tail should still be held");
        let p_id = document
            .borrow()
            .query_selector("#early-paragraph")
            .unwrap()
            .unwrap();
        assert_eq!(
            document.borrow().resolved_style_value(p_id, "color"),
            "rgb(192, 0, 0)"
        );
        assert_eq!(
            document.borrow().resolved_style_value(p_id, "font-weight"),
            "700"
        );
        tail_gate.release();
    }

    #[test]
    fn progressive_print_css_and_held_image_do_not_block_first_paint() {
        let print_gate = Gate::closed();
        let image_gate = Gate::closed();
        let tail_gate = Gate::closed();
        let print_gate_route = Arc::clone(&print_gate);
        let image_gate_route = Arc::clone(&image_gate);
        let tail_gate_route = Arc::clone(&tail_gate);

        let prefix = concat!(
            "<!doctype html><html><head><meta charset=\"utf-8\">",
            "<style>html,body{margin:0;background:#fff;color:#141e28}</style>",
            "<link rel=\"stylesheet\" media=\"print\" href=\"/gate/print.css\">",
            "</head><body><main>",
            "<p id=\"early-paragraph\">Nonblocking print CSS and held image.</p>",
            "<img id=\"held-image\" alt=\"Held local image\" src=\"/gate/image.svg\">"
        )
        .as_bytes()
        .to_vec();
        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"48\" height=\"32\"><rect width=\"48\" height=\"32\" fill=\"#284d76\"/></svg>".to_vec();

        let server = GatedServer::new(move |path| match path {
            "/case/nonblocking" => Some(GatedRoute {
                content_type: "text/html; charset=utf-8",
                prefix: prefix.clone(),
                tail: b"</main></body></html>".to_vec(),
                gate: Some(Arc::clone(&tail_gate_route)),
                hold_before_head: false,
                chunked: true,
                on_served: None,
                on_peer_closed: None,
            }),
            "/gate/print.css" => Some(GatedRoute {
                content_type: "text/css; charset=utf-8",
                prefix: b"#early-paragraph{color:rgb(0,140,0)}".to_vec(),
                tail: Vec::new(),
                gate: Some(Arc::clone(&print_gate_route)),
                hold_before_head: true,
                chunked: false,
                on_served: None,
                on_peer_closed: None,
            }),
            "/gate/image.svg" => Some(GatedRoute {
                content_type: "image/svg+xml",
                prefix: svg.clone(),
                tail: Vec::new(),
                gate: Some(Arc::clone(&image_gate_route)),
                hold_before_head: true,
                chunked: false,
                on_served: None,
                on_peer_closed: None,
            }),
            _ => None,
        });

        let (document, mut stream) =
            open_streaming(server.location("/case/nonblocking"), 127, 39);
        assert!(
            pump_stream_until(&document, &mut stream, Duration::from_secs(2), |doc, _| {
                document_has_resolved_layout(doc)
            }),
            "print-only CSS and held image must not delay first paint"
        );
        let p_id = document
            .borrow()
            .query_selector("#early-paragraph")
            .unwrap()
            .unwrap();
        assert_eq!(
            document.borrow().resolved_style_value(p_id, "color"),
            "rgb(20, 30, 40)"
        );

        print_gate.release();
        image_gate.release();
        tail_gate.release();
        assert!(
            pump_stream_until(&document, &mut stream, Duration::from_secs(2), |doc, s| {
                s.is_finished() && doc.stylesheet_generation() > 1 && {
                    let img = doc.query_selector("#held-image").unwrap().unwrap();
                    doc.get_node(img)
                        .and_then(|n| n.element_data())
                        .and_then(|e| e.svg_data())
                        .is_some()
                }
            }),
            "held print stylesheet and SVG should finish cleanly"
        );
        // Print stylesheet must not apply to screen device even after loading.
        assert_eq!(
            document.borrow().resolved_style_value(p_id, "color"),
            "rgb(20, 30, 40)"
        );
    }

    #[test]
    fn dropping_active_html_stream_cancels_held_response_promptly() {
        let tail_gate = Gate::closed();
        let tail_gate_route = Arc::clone(&tail_gate);
        let peer_closed = Arc::new(AtomicBool::new(false));
        let peer_closed_route = Arc::clone(&peer_closed);

        let server = GatedServer::new(move |path| match path {
            "/held" => Some(GatedRoute {
                content_type: "text/html; charset=utf-8",
                prefix: b"<!doctype html><html><body><p id=\"early\">Early</p>".to_vec(),
                tail: b"<p>Tail</p></body></html>".to_vec(),
                gate: Some(Arc::clone(&tail_gate_route)),
                hold_before_head: false,
                chunked: true,
                on_served: None,
                on_peer_closed: Some(Arc::clone(&peer_closed_route)),
            }),
            _ => None,
        });

        let (document, mut stream) = open_streaming(server.location("/held"), 80, 24);
        assert!(pump_stream_until(
            &document,
            &mut stream,
            Duration::from_secs(2),
            |doc, _| doc.query_selector("#early").unwrap().is_some()
        ));

        drop(stream);
        assert!(
            wait_for_flag(&peer_closed, Duration::from_secs(2)),
            "dropping an active HTML stream must close its server socket before tail release"
        );
    }

    #[test]
    fn streaming_handles_split_utf8_split_style_and_large_immediate_batch() {
        let large_comment = "x".repeat(1024 * 1024);
        let html = format!(
            "<!doctype html><html><head><style>#target{{color:rgb(18,52,86)}}</style></head><body><p id=\"target\">Café — early</p><!-- {large_comment} --><p id=\"tail-sentinel\">FINAL SENTINEL</p></body></html>"
        );
        let bytes = html.into_bytes();
        // Split right through a multi-byte UTF-8 character ("é" or "—") and through <style>.
        let split_at = bytes
            .windows(2)
            .position(|window| window == "é".as_bytes())
            .map(|index| index + 1)
            .unwrap();
        let prefix = bytes[..split_at].to_vec();
        let tail = bytes[split_at..].to_vec();

        let server = GatedServer::new(move |path| match path {
            "/large" => Some(GatedRoute {
                content_type: "text/html; charset=utf-8",
                prefix: prefix.clone(),
                tail: tail.clone(),
                gate: None,
                hold_before_head: false,
                chunked: true,
                on_served: None,
                on_peer_closed: None,
            }),
            _ => None,
        });

        let started = Instant::now();
        let (document, mut stream) = open_streaming(server.location("/large"), 80, 24);
        assert!(
            pump_stream_until(&document, &mut stream, Duration::from_secs(3), |doc, s| {
                s.is_finished() && doc.query_selector("#tail-sentinel").unwrap().is_some()
            }),
            "1 MiB immediate response should stream and resolve quickly"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "1 MiB response took too long: {:?}",
            started.elapsed()
        );
        let target = document
            .borrow()
            .query_selector("#target")
            .unwrap()
            .unwrap();
        assert_eq!(
            document.borrow().get_node(target).unwrap().text_content(),
            "Café — early"
        );
        assert_eq!(
            document.borrow().resolved_style_value(target, "color"),
            "rgb(18, 52, 86)"
        );
    }

    #[test]
    fn critical_import_404_does_not_block_first_paint_forever() {
        let server = GatedServer::new(move |path| match path {
            "/broken-import" => Some(GatedRoute {
                content_type: "text/html; charset=utf-8",
                prefix: b"<!doctype html><html><head><link rel=\"stylesheet\" href=\"/parent.css\"></head><body><p id=\"ok\">Readable</p></body></html>".to_vec(),
                tail: Vec::new(),
                gate: None,
                hold_before_head: false,
                chunked: false,
                on_served: None,
                on_peer_closed: None,
            }),
            "/parent.css" => Some(GatedRoute {
                content_type: "text/css; charset=utf-8",
                prefix: b"@import url(\"/missing.css\");\np{color:rgb(10,20,30)}".to_vec(),
                tail: Vec::new(),
                gate: None,
                hold_before_head: false,
                chunked: false,
                on_served: None,
                on_peer_closed: None,
            }),
            _ => None,
        });

        let (document, mut stream) =
            open_streaming(server.location("/broken-import"), 80, 24);
        assert!(
            pump_stream_until(&document, &mut stream, Duration::from_secs(2), |doc, _| {
                document_has_resolved_layout(doc)
            }),
            "404 on @import inside critical stylesheet must clear pending_critical_resources"
        );
    }

    #[test]
    fn noscript_content_with_scripting_enabled_is_hidden_in_layout_and_render() {
        let html = concat!(
            "<!doctype html><html><body style=\"margin:0\">",
            "<p id=\"before\">Heading above</p>",
            "<noscript id=\"ns-block\"><img src=\"https://example.test/pixel?a=1&amp;b=2\" width=\"1\" height=\"1\" alt=\"\"></noscript>",
            "<p id=\"after\">Before inline <noscript id=\"ns-inline\"><img src=\"https://example.test/inline.png\"></noscript> After inline</p>",
            "</body></html>",
        );

        let url = Url::parse("https://example.test/page").unwrap();
        let location = PageLocation::from_url(url).unwrap();
        let document = Rc::new(RefCell::new(empty_reader_document(&location, 100, 12).unwrap()));
        let mut parser = IncrementalHtmlParser::new(Rc::clone(&document));
        parser.feed(html.as_bytes());
        parser.flush();
        parser.finish();
        document.borrow_mut().resolve(0.0);

        let doc = document.borrow();
        for selector in ["#ns-block", "#ns-inline"] {
            let id = doc.query_selector(selector).unwrap().unwrap();
            assert_eq!(doc.resolved_style_value(id, "display"), "none");
            let rect = crate::element_rect(&doc, selector).unwrap();
            assert_eq!(rect.height, 0.0, "{selector} must not occupy vertical layout height");
        }
        let before = crate::element_rect(&doc, "#before").unwrap();
        let after = crate::element_rect(&doc, "#after").unwrap();
        assert!(
            after.y - (before.y + before.height) <= crate::LINE_HEIGHT_PX as f32 + 1.0,
            "hidden block <noscript> must not leave excessive vertical gap: before={before:?} after={after:?}"
        );

        let screen = crate::renderer::render_document(&doc, 100, 12, "noscript test");
        let frame = (0..11)
            .map(|row| screen.row_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!frame.contains("<img"), "raw <noscript> HTML leaked into frame:\n{frame}");
        assert!(!frame.contains("pixel"), "raw <noscript> URL leaked into frame:\n{frame}");
        assert!(frame.contains("Heading above"), "expected text before <noscript>:\n{frame}");
        assert!(
            frame.contains("Before inline") && frame.contains("After inline"),
            "expected surrounding inline text:\n{frame}"
        );
    }

    #[test]
    fn http_post_submits_content_type_and_body_to_server() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut set_stream, _) = listener.accept().unwrap();
            let mut set_request = Vec::new();
            let mut set_buf = [0u8; 1024];
            loop {
                let n = set_stream.read(&mut set_buf).unwrap();
                if n == 0 {
                    break;
                }
                set_request.extend_from_slice(&set_buf[..n]);
                if set_request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let set_body = "cookie set";
            let set_response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nSet-Cookie: formsession=from-server; Path=/; HttpOnly\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                set_body.len(),
                set_body
            );
            let _ = set_stream.write_all(set_response.as_bytes());

            let (mut stream, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut expected_total = None;
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if expected_total.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    let len = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    expected_total = Some(pos + 4 + len);
                }
                if let Some(total) = expected_total
                    && raw.len() >= total
                {
                    break;
                }
            }
            let req = String::from_utf8_lossy(&raw).into_owned();
            let _ = tx.send(req);
            let resp_body = "<!doctype html><html><head><title>Posted</title></head><body><p id=\"res\">OK</p></body></html>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let set_url = Url::parse(&format!("http://{addr}/set-cookie")).unwrap();
        let set_response = fetch_http_response(&set_url).unwrap();
        assert_eq!(set_response.body, b"cookie set");

        let location = PageLocation::from_url(
            Url::parse(&format!("http://{addr}/submit")).unwrap(),
        )
        .unwrap();
        let mut inflight = Some(
            PendingHttpNavigation::start_post(
                location,
                "application/x-www-form-urlencoded; charset=utf-8".into(),
                b"q=hello+world&n=2".to_vec(),
            )
            .unwrap(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut ready = None;
        while std::time::Instant::now() < deadline {
            match inflight.take().unwrap().poll(80, 24) {
                Ok(NavigationPoll::Ready {
                    document,
                    mut stream,
                    ..
                }) => {
                    while !stream.is_finished() && std::time::Instant::now() < deadline {
                        let res = stream.poll_batch();
                        if let Some(err) = res.error {
                            panic!("unexpected stream error: {err}");
                        }
                        if stream.is_finished() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    document.borrow_mut().resolve(0.0);
                    ready = Some(document);
                    break;
                }
                Ok(NavigationPoll::Error(err)) => panic!("unexpected POST error: {err}"),
                Err(still) => {
                    inflight = Some(still);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let doc = ready.expect("POST navigation should finish");
        let received = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(received.starts_with("POST /submit HTTP/1.1"), "req={received}");
        let lower = received.to_ascii_lowercase();
        assert!(
            lower.contains("content-type: application/x-www-form-urlencoded; charset=utf-8"),
            "req={received}"
        );
        assert!(lower.contains("cookie: formsession=from-server"), "req={received}");
        assert!(received.ends_with("q=hello+world&n=2"), "req={received}");
        let borrowed = doc.borrow();
        let res_id = borrowed.query_selector("#res").unwrap().unwrap();
        assert_eq!(borrowed.get_node(res_id).unwrap().text_content(), "OK");
        let _ = server.join();
    }
}
