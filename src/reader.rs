use anyhow::{Context, bail};
use blitz_dom::{DocumentConfig, StyleThreading};
use blitz_html::HtmlDocument;
use blitz_traits::net::{Bytes, Method, NetHandler, NetProvider, Request, Url};
use reqwest::{
    Client, StatusCode,
    header::{CONTENT_LENGTH, CONTENT_TYPE, RETRY_AFTER},
    redirect::Policy,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, watch};

use crate::{configure_page_document, viewport_for_reader_terminal};

static RESOURCE_COMPLETION_GENERATION: AtomicU64 = AtomicU64::new(0);
static HTTP_CLIENT: OnceLock<Result<Client, ()>> = OnceLock::new();
static HTTP_RUNTIME: OnceLock<Result<tokio::runtime::Runtime, ()>> = OnceLock::new();

pub const MAX_HTTP_BODY_BYTES: usize = 32 * 1024 * 1024;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_WORKERS: usize = 4;
const MAX_GET_ATTEMPTS: u8 = 2;
const DEFAULT_RETRY_DELAY: Duration = Duration::from_millis(500);
const RETRY_SLEEP_SLICE: Duration = Duration::from_secs(24 * 60 * 60);

pub fn resource_completion_generation() -> u64 {
    RESOURCE_COMPLETION_GENERATION.load(Ordering::Relaxed)
}

fn resource_completed() {
    RESOURCE_COMPLETION_GENERATION.fetch_add(1, Ordering::Relaxed);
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
}

impl HttpResponseStream {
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

    pub async fn read_all(mut self) -> Result<(HttpResponseHead, Vec<u8>), HttpRequestError> {
        let mut body = Vec::new();
        while let Some(chunk) = self.next_chunk().await? {
            body.extend_from_slice(&chunk);
        }
        Ok((self.head, body))
    }
}

fn shared_http_client() -> Result<&'static Client, HttpRequestError> {
    match HTTP_CLIENT.get_or_init(|| {
        Client::builder()
            .user_agent(concat!("BlitzTuiBrowser/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .timeout(HTTP_REQUEST_TIMEOUT)
            .read_timeout(HTTP_REQUEST_TIMEOUT)
            .redirect(Policy::limited(5))
            .build()
            .map_err(|_| ())
    }) {
        Ok(client) => Ok(client),
        Err(()) => Err(HttpRequestError::ClientConfiguration),
    }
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

fn response_stream(response: reqwest::Response) -> HttpResponseStream {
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

async fn open_http_response_cancellable(
    url: &Url,
    cancellation: &mut watch::Receiver<bool>,
) -> Result<HttpResponseStream, HttpRequestError> {
    ensure_http_scheme(url)?;
    if *cancellation.borrow() {
        return Err(HttpRequestError::Cancelled);
    }
    let request = shared_http_client()?.get(url.clone()).send();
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
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).is_err() || header == "\r\n" || header.is_empty() {
                break;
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
}
