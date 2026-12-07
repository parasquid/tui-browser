use anyhow::{Context, bail};
use blitz_dom::DocumentConfig;
use blitz_html::HtmlDocument;
use blitz_traits::net::{Bytes, Method, NetHandler, NetProvider, Request, Url};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};

use crate::viewport_for_reader_terminal;

static RESOURCE_COMPLETION_GENERATION: AtomicU64 = AtomicU64::new(0);

pub fn resource_completion_generation() -> u64 {
    RESOURCE_COMPLETION_GENERATION.load(Ordering::Relaxed)
}

fn resource_completed() {
    RESOURCE_COMPLETION_GENERATION.fetch_add(1, Ordering::Relaxed);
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
        let response = fetch_http_response(&location.url).map_err(anyhow::Error::msg)?;
        (
            String::from_utf8(response.body).context("decode HTTP page as UTF-8")?,
            response.effective_url,
        )
    };
    let provider: Arc<dyn NetProvider> = if let Some(root) = &location.resource_root {
        Arc::new(LocalSnapshotProvider::new(root)?)
    } else {
        Arc::new(HttpNetProvider::new())
    };
    let config = DocumentConfig {
        viewport: Some(viewport_for_reader_terminal(cols, rows)),
        base_url: Some(html.1.as_str().to_string()),
        net_provider: Some(provider),
        ..DocumentConfig::default()
    };
    let mut document = HtmlDocument::from_html(&html.0, config);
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

type HttpJob = (Url, Box<dyn NetHandler>);

struct HttpNetProvider {
    sender: mpsc::Sender<HttpJob>,
}

impl HttpNetProvider {
    fn new() -> Self {
        let (sender, receiver) = mpsc::channel::<HttpJob>();
        let receiver = Arc::new(Mutex::new(receiver));
        for worker in 0..4 {
            let receiver = Arc::clone(&receiver);
            let _ = thread::Builder::new()
                .name(format!("reader-http-{worker}"))
                .spawn(move || {
                    loop {
                        let job = match receiver.lock() {
                            Ok(receiver) => receiver.recv(),
                            Err(_) => return,
                        };
                        let Ok((url, handler)) = job else {
                            return;
                        };
                        match fetch_http_bytes(&url) {
                            Ok(bytes) => handler.bytes(url.to_string(), Bytes::from(bytes)),
                            Err(error) => handler.error(url.to_string(), error),
                        }
                        resource_completed();
                    }
                });
        }
        Self { sender }
    }
}

impl NetProvider for HttpNetProvider {
    fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
        let url = request.url;
        if request.method != Method::GET {
            handler.error(url.to_string(), "live pages allow GET only".into());
            resource_completed();
            return;
        }
        if !matches!(url.scheme(), "http" | "https") {
            handler.error(
                safe_url(&url),
                "live pages can only request HTTP or HTTPS resources".into(),
            );
            resource_completed();
            return;
        }
        if let Err(error) = self.sender.send((url.clone(), handler)) {
            let (url, handler) = error.0;
            handler.error(safe_url(&url), "HTTP resource workers have stopped".into());
            resource_completed();
        }
    }
}

fn fetch_http_bytes(url: &Url) -> Result<Vec<u8>, String> {
    fetch_http_response(url).map(|response| response.body)
}

struct HttpResponse {
    body: Vec<u8>,
    effective_url: Url,
}

fn fetch_http_response(url: &Url) -> Result<HttpResponse, String> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err("browser requests must use HTTP or HTTPS".into());
    }
    const RESPONSE_MARKER: &[u8] = b"\n__BLITZ_EFFECTIVE_URL__";
    let output = Command::new("curl")
        .args([
            "-q",
            "--fail",
            "--location",
            "--max-redirs",
            "5",
            "--connect-timeout",
            "6",
            "--max-time",
            "15",
            "--max-filesize",
            "33554432",
            "--proto",
            "=http,https",
            "--proto-redir",
            "=http,https",
            "--compressed",
            "--silent",
            "--show-error",
            "--write-out",
            "\n__BLITZ_EFFECTIVE_URL__%{url_effective}",
            "--",
        ])
        .arg(url.as_str())
        .output()
        .map_err(|error| format!("could not start curl ({})", error.kind()))?;
    if output.status.success() {
        let marker = output
            .stdout
            .windows(RESPONSE_MARKER.len())
            .rposition(|window| window == RESPONSE_MARKER)
            .ok_or_else(|| "HTTP response did not include its effective URL".to_string())?;
        let body = output.stdout[..marker].to_vec();
        let effective = std::str::from_utf8(&output.stdout[marker + RESPONSE_MARKER.len()..])
            .map_err(|_| "HTTP response effective URL is not valid UTF-8".to_string())?
            .trim();
        let effective_url = Url::parse(effective)
            .map_err(|_| "HTTP response effective URL is invalid".to_string())?;
        if !matches!(effective_url.scheme(), "http" | "https") {
            return Err("HTTP redirect resolved to a non-HTTP URL".into());
        }
        Ok(HttpResponse {
            body,
            effective_url,
        })
    } else {
        let status = output
            .status
            .code()
            .map(|code| code.to_string())
            .unwrap_or_else(|| "terminated".into());
        Err(format!("HTTP request failed (curl exit {status})"))
    }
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
    use std::sync::atomic::{AtomicU64, Ordering};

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

    #[test]
    fn local_html_uses_its_linked_stylesheet() {
        let fixture = FixtureDir::new();
        fs::write(
            fixture.0.join("index.html"),
            r#"<!doctype html><html><head><link rel="stylesheet" href="styles/site.css"></head><body><main id="content">Saved documentation</main></body></html>"#,
        )
        .unwrap();
        fs::create_dir_all(fixture.0.join("styles")).unwrap();
        fs::write(
            fixture.0.join("styles/site.css"),
            "#content { width: 184px; height: 40px; color: #123456; }",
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
}
