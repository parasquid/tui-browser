use anyhow::Context;
use blitz_dom::{NodeId, ScrollBehavior, ScrollLogicalPosition, local_name};
use blitz_html::HtmlDocument;
use blitz_traits::net::Url;
#[cfg(test)]
use blitz_tui_browser::element_rect;
use blitz_tui_browser::{
    SharedDocument,
    chrome::{
        AddressBarAction, BrowserChrome, CHROME_BAR_ROWS, ChromeLayout, ChromeTarget,
        resolve_address_input,
    },
    diagnostics, forms, layout_position, load_document,
    media::{PlaybackTimeline, SeekPoint, VideoFrame, WebmVp9Decoder, initialization_prefix_end},
    reader::{
        ActiveHtmlStream, BrowserHistory, HttpResponseStream, LinkTarget, NavigationPoll,
        PageLocation, PendingHttpNavigation, document_has_resolved_layout,
        empty_reader_document, load_location, open_http_media_response,
        HTTP_MEDIA_ACTIVE_READ_TIMEOUT,
        load_location_with_final_url, resource_completion_generation,
    },
    renderer,
    runtime::PageRuntime,
    selection::{
        CellPos, SelectionBounds, TextSelection, copy_to_system_clipboard_best_effort, write_osc52,
    },
};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode,
    enable_raw_mode,
};
use crossterm::{event::DisableMouseCapture, event::EnableMouseCapture};
use std::fs::File;
use std::io::{self, Read, Write};
use std::{
    cell::RefCell,
    env,
    path::Path,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread,
    time::{Duration, Instant},
};

struct TerminalGuard {
    raw_mode_enabled: bool,
}

impl TerminalGuard {
    fn enter() -> anyhow::Result<Self> {
        let mut guard = Self {
            raw_mode_enabled: false,
        };
        enable_raw_mode().context("enable terminal raw mode")?;
        guard.raw_mode_enabled = true;
        execute!(io::stdout(), EnterAlternateScreen, EnableMouseCapture, Hide)
            .context("initialize terminal screen, mouse capture, and cursor visibility")?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let mut stdout = io::stdout();
        let _ = execute!(stdout, Show);
        let _ = execute!(stdout, DisableMouseCapture);
        let _ = execute!(stdout, LeaveAlternateScreen);
        if self.raw_mode_enabled {
            let _ = disable_raw_mode();
            self.raw_mode_enabled = false;
        }
    }
}

enum NavigationKind {
    Initial,
    FollowLink,
    Reload,
    History { backward: bool },
}

struct InflightNavigation {
    pending: PendingHttpNavigation,
    kind: NavigationKind,
    restore_scroll: Option<(f64, Vec<(u64, f64)>)>,
}

struct PendingFragmentScroll {
    fragment: String,
    applied: bool,
}

enum VideoWorkerMessage {
    Frame(VideoFrame),
    Failed(String),
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum VideoSource {
    LocalFile(std::path::PathBuf),
    Http(Url),
}

#[derive(Default)]
struct VideoSeekIndex {
    metadata_ready: bool,
    range_supported: bool,
    total_bytes: Option<u64>,
    cues: Vec<SeekPoint>,
    initialization_prefix: Option<Vec<u8>>,
}

#[derive(Clone)]
struct VideoSeekPlan {
    target_ms: i64,
    point: SeekPoint,
    total_bytes: u64,
    initialization_prefix: Vec<u8>,
}

struct LocalVideoPlayback {
    page_id: usize,
    node_id: NodeId,
    src: String,
    source: Option<VideoSource>,
    receiver: Option<Receiver<VideoWorkerMessage>>,
    cancelled: Arc<AtomicBool>,
    worker_error: Arc<Mutex<Option<String>>>,
    seek_index: Arc<Mutex<VideoSeekIndex>>,
    current_frame: Option<VideoFrame>,
    next_frame: Option<VideoFrame>,
    timeline: PlaybackTimeline,
    playing: bool,
    ended: bool,
    end_received: bool,
    error: Option<String>,
    buffering: bool,
    seek_unavailable: bool,
    active_control: bool,
}

impl LocalVideoPlayback {
    fn local_file(page_id: usize, node_id: NodeId, src: String, path: std::path::PathBuf) -> Self {
        let (sender, receiver) = mpsc::sync_channel(2);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker_error = Arc::new(Mutex::new(None));
        let seek_index = Arc::new(Mutex::new(VideoSeekIndex::default()));
        let worker_error_slot = Arc::clone(&worker_error);
        let worker_path = path.clone();
        let spawn_result = thread::Builder::new()
            .name("tui-video-decode".into())
            .spawn(move || {
                run_local_video_worker(worker_path, sender, worker_cancelled, worker_error_slot)
            });
        match spawn_result {
            Ok(_worker) => Self {
                page_id,
                node_id,
                src,
                source: Some(VideoSource::LocalFile(path)),
                receiver: Some(receiver),
                cancelled,
                worker_error,
                seek_index,
                current_frame: None,
                next_frame: None,
                timeline: PlaybackTimeline::new(0),
                playing: false,
                ended: false,
                end_received: false,
                error: None,
                buffering: false,
                seek_unavailable: false,
                active_control: false,
            },
            Err(error) => Self::failed(page_id, node_id, src, error.to_string()),
        }
    }

    fn failed(page_id: usize, node_id: NodeId, src: String, error: String) -> Self {
        Self {
            page_id,
            node_id,
            src,
            source: None,
            receiver: None,
            cancelled: Arc::new(AtomicBool::new(true)),
            worker_error: Arc::new(Mutex::new(None)),
            seek_index: Arc::new(Mutex::new(VideoSeekIndex::default())),
            current_frame: None,
            next_frame: None,
            timeline: PlaybackTimeline::new(0),
            playing: false,
            ended: false,
            end_received: true,
            error: Some(error),
            buffering: false,
            seek_unavailable: false,
            active_control: false,
        }
    }

    fn http(page_id: usize, node_id: NodeId, src: String, url: Url) -> Self {
        let seek_index = Arc::new(Mutex::new(VideoSeekIndex::default()));
        Self::start_http(page_id, node_id, src, url, None, seek_index)
    }

    fn start_http(
        page_id: usize,
        node_id: NodeId,
        src: String,
        url: Url,
        seek_plan: Option<VideoSeekPlan>,
        seek_index: Arc<Mutex<VideoSeekIndex>>,
    ) -> Self {
        let (sender, receiver) = mpsc::sync_channel(2);
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker_error = Arc::new(Mutex::new(None));
        let worker_error_slot = Arc::clone(&worker_error);
        let worker_index = Arc::clone(&seek_index);
        let worker_url = url.clone();
        let spawn_result = thread::Builder::new()
            .name("tui-http-video-decode".into())
            .spawn(move || {
                run_http_video_worker(
                    worker_url,
                    seek_plan,
                    sender,
                    worker_cancelled,
                    worker_index,
                    worker_error_slot,
                )
            });
        match spawn_result {
            Ok(_worker) => Self {
                page_id,
                node_id,
                src,
                source: Some(VideoSource::Http(url)),
                receiver: Some(receiver),
                cancelled,
                worker_error,
                seek_index,
                current_frame: None,
                next_frame: None,
                timeline: PlaybackTimeline::new(0),
                playing: false,
                ended: false,
                end_received: false,
                error: None,
                buffering: false,
                seek_unavailable: false,
                active_control: false,
            },
            Err(error) => Self::failed(page_id, node_id, src, error.to_string()),
        }
    }

    fn matches(&self, page_id: usize, node_id: NodeId, src: &str) -> bool {
        self.page_id == page_id && self.node_id == node_id && self.src == src
    }

    fn poll(&mut self) -> bool {
        let mut changed = false;
        if self.error.is_none()
            && let Ok(mut error) = self.worker_error.lock()
            && let Some(error) = error.take()
        {
            self.error = Some(error);
            self.playing = false;
            changed = true;
        }
        let mut received_frame = false;
        if self.current_frame.is_none() {
            match self.try_receive() {
                Some(VideoWorkerMessage::Frame(frame)) => {
                    let was_playing = self.playing;
                    self.timeline = PlaybackTimeline::new(frame.pts_ms);
                    if was_playing {
                        self.timeline.play_at(Instant::now());
                    }
                    self.current_frame = Some(frame);
                    received_frame = true;
                    changed = true;
                }
                Some(VideoWorkerMessage::Failed(error)) => {
                    self.error = Some(error);
                    self.playing = false;
                    changed = true;
                }
                Some(VideoWorkerMessage::End) => {
                    self.end_received = true;
                    self.ended = true;
                    changed = true;
                }
                None => {}
            }
        }

        if !self.playing {
            return changed;
        }
        let now = Instant::now();
        let target_ms = self.timeline.position_at(now);
        loop {
            if self.next_frame.is_none() && !self.end_received {
                match self.try_receive() {
                    Some(VideoWorkerMessage::Frame(frame)) => {
                        self.next_frame = Some(frame);
                        received_frame = true;
                    }
                    Some(VideoWorkerMessage::Failed(error)) => {
                        self.error = Some(error);
                        self.end_received = true;
                    }
                    Some(VideoWorkerMessage::End) => self.end_received = true,
                    None => break,
                }
            }
            let Some(next) = self.next_frame.as_ref() else {
                break;
            };
            if next.pts_ms > target_ms {
                break;
            }
            self.current_frame = self.next_frame.take();
            changed = true;
        }
        if self.end_received && self.next_frame.is_none() {
            self.timeline.pause_at(now);
            self.playing = false;
            self.ended = true;
            changed = true;
        }
        if received_frame && self.buffering {
            self.buffering = false;
            if self.playing {
                self.timeline.play_at(now);
            }
            changed = true;
        }
        if self.playing
            && self.next_frame.is_none()
            && !self.end_received
            && self.current_frame.as_ref().is_some_and(|frame| {
                target_ms.saturating_sub(frame.pts_ms) > 250
            })
            && !self.buffering
        {
            self.buffering = true;
            if let Some(frame) = self.current_frame.as_ref() {
                self.timeline = PlaybackTimeline::new(frame.pts_ms);
            }
            changed = true;
        }
        changed
    }

    fn try_receive(&mut self) -> Option<VideoWorkerMessage> {
        match self.receiver.as_ref()?.try_recv() {
            Ok(message) => Some(message),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.end_received = true;
                None
            }
        }
    }

    fn toggle(&mut self) {
        if self.ended {
            self.replay();
            return;
        }
        let now = Instant::now();
        self.playing = !self.playing;
        self.active_control = true;
        self.buffering = false;
        if self.playing {
            self.timeline.play_at(now);
        } else {
            self.timeline.pause_at(now);
        }
    }

    fn replay(&mut self) {
        let Some(source) = self.source.clone() else {
            return;
        };
        let page_id = self.page_id;
        let node_id = self.node_id;
        let src = self.src.clone();
        *self = match source {
            VideoSource::LocalFile(path) => Self::local_file(page_id, node_id, src, path),
            VideoSource::Http(url) => Self::http(page_id, node_id, src, url),
        };
        self.playing = true;
        self.active_control = true;
        self.timeline.replay_at(Instant::now());
    }

    fn seek_by(&mut self, delta_ms: i64) {
        let current_ms = self.current_frame.as_ref().map_or(0, |frame| frame.pts_ms);
        self.seek_to(current_ms.saturating_add(delta_ms).max(0));
    }

    fn seek_to(&mut self, target_ms: i64) -> bool {
        let plan = self.seek_index.lock().ok().and_then(|index| {
            if !index.range_supported {
                return None;
            }
            let total_bytes = index.total_bytes?;
            let initialization_prefix = index.initialization_prefix.clone()?;
            let point = index
                .cues
                .iter()
                .filter(|cue| cue.time_ms <= target_ms)
                .max_by_key(|cue| cue.time_ms)
                .copied()?;
            Some(VideoSeekPlan {
                target_ms,
                point,
                total_bytes,
                initialization_prefix,
            })
        });
        let (Some(plan), Some(VideoSource::Http(url))) = (plan, self.source.clone()) else {
            self.seek_unavailable = true;
            return false;
        };
        let page_id = self.page_id;
        let node_id = self.node_id;
        let src = self.src.clone();
        let index = Arc::clone(&self.seek_index);
        self.cancelled.store(true, Ordering::Release);
        *self = Self::start_http(page_id, node_id, src, url, Some(plan), index);
        self.playing = true;
        self.active_control = true;
        self.timeline.play_at(Instant::now());
        true
    }

    fn controls_label(&self) -> String {
        if let Some(error) = self.error.as_deref() {
            return format!("Video unavailable · {error}");
        }
        let action = if self.playing {
            "Ⅱ Pause"
        } else if self.ended {
            "↻ Replay"
        } else {
            "▶ Play"
        };
        let time = self.current_frame.as_ref().map_or(0, |frame| frame.pts_ms);
        let buffer = if self.buffering { " · Buffering" } else { "" };
        let seek = self.seek_index.lock().map_or("", |index| {
            if index.metadata_ready && !index.range_supported {
                " · sequential · no seek"
            } else if self.seek_unavailable {
                " · no seek"
            } else if index.range_supported
                && index.initialization_prefix.is_some()
                && !index.cues.is_empty()
            {
                " · ←/→ ±5s"
            } else {
                ""
            }
        });
        format!("{action} · {:.1}s{buffer}{seek}", time.max(0) as f64 / 1000.0)
    }
}

impl Drop for LocalVideoPlayback {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

fn resolve_video_source(location: &PageLocation, src: &str) -> anyhow::Result<VideoSource> {
    if location.url.scheme() == "file" {
        return resolve_local_video_path(location, src).map(VideoSource::LocalFile);
    }
    anyhow::ensure!(
        matches!(location.url.scheme(), "http" | "https")
            && is_loopback_url(&location.url)
            && location.url.username().is_empty()
            && location.url.password().is_none(),
        "HTTP video playback is limited to loopback pages"
    );
    let source = location.url.join(src.trim())?;
    anyhow::ensure!(
        matches!(source.scheme(), "http" | "https")
            && source.origin() == location.url.origin()
            && is_loopback_url(&source)
            && source.username().is_empty()
            && source.password().is_none(),
        "HTTP video source must stay on the loopback page origin"
    );
    Ok(VideoSource::Http(source))
}

fn is_loopback_url(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn run_local_video_worker(
    path: std::path::PathBuf,
    sender: SyncSender<VideoWorkerMessage>,
    cancelled: Arc<AtomicBool>,
    worker_error: Arc<Mutex<Option<String>>>,
) {
    let result = (|| -> anyhow::Result<()> {
        let mut source: Box<dyn Read + Send> = Box::new(File::open(path)?);
        let mut decoder = WebmVp9Decoder::new(160, 90);
        let mut buffer = [0u8; 16 * 1024];
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            let count = source.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            let mut receiver_closed = false;
            decoder.push(&buffer[..count], |frame| {
                if sender.send(VideoWorkerMessage::Frame(frame)).is_err() {
                    receiver_closed = true;
                    cancelled.store(true, Ordering::Release);
                }
            })?;
            if receiver_closed {
                return Ok(());
            }
        }
        let mut receiver_closed = false;
        decoder.finish(|frame| {
            if sender.send(VideoWorkerMessage::Frame(frame)).is_err() {
                receiver_closed = true;
                cancelled.store(true, Ordering::Release);
            }
        })?;
        if !receiver_closed {
            let _ = sender.send(VideoWorkerMessage::End);
        }
        Ok(())
    })();
    if let Err(error) = result
        && !cancelled.load(Ordering::Acquire)
    {
        if let Ok(mut slot) = worker_error.lock() {
            *slot = Some(error.to_string());
        }
        let _ = sender.try_send(VideoWorkerMessage::Failed(error.to_string()));
    }
}

const MAX_CACHED_VIDEO_PREFIX: usize = 2 * 1024 * 1024;
const MAX_VIDEO_RANGE_BYTES: u64 = 32 * 1024 * 1024;

struct HttpMediaReader {
    runtime: tokio::runtime::Runtime,
    response: HttpResponseStream,
    pending: Vec<u8>,
    pending_offset: usize,
    received: u64,
    expected_length: Option<u64>,
    cancelled: Arc<AtomicBool>,
}

impl HttpMediaReader {
    fn open(url: &Url, cancelled: Arc<AtomicBool>) -> anyhow::Result<(Self, bool, Option<u64>)> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let response = open_video_http_response(&runtime, url, None, Arc::clone(&cancelled))?;
        anyhow::ensure!(response.head.status == 200, "video request returned HTTP {}", response.head.status);
        anyhow::ensure!(
            response.head.final_url.origin() == url.origin(),
            "video redirect changed origin"
        );
        anyhow::ensure!(
            response.head.content_type.as_deref().is_some_and(|kind| kind
                .split(';')
                .next()
                .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("video/webm"))),
            "video response is not WebM"
        );
        if let Some(length) = response.head.content_length {
            anyhow::ensure!(
                length <= MAX_VIDEO_RANGE_BYTES,
                "video exceeds the 32 MiB playback limit"
            );
        }
        let length = response.head.content_length;
        let range_supported = response.accepts_byte_ranges() && length.is_some();
        Ok((
            Self {
                runtime,
                response,
                pending: Vec::new(),
                pending_offset: 0,
                received: 0,
                expected_length: length,
                cancelled,
            },
            range_supported,
            length,
        ))
    }
}

impl Read for HttpMediaReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.cancelled.load(Ordering::Acquire) {
            return Ok(0);
        }
        if self.pending_offset == self.pending.len() {
            let cancelled = Arc::clone(&self.cancelled);
            let response = &mut self.response;
            let result = self.runtime.block_on(async move {
                tokio::select! {
                    biased;
                    _ = wait_for_video_cancel(cancelled) => Ok(None),
                    result = response.next_chunk_with_timeout(HTTP_MEDIA_ACTIVE_READ_TIMEOUT) => result,
                }
            });
            match result {
                Ok(Some(chunk)) => {
                    self.pending = chunk.to_vec();
                    self.pending_offset = 0;
                }
                Ok(None) => {
                    if let Some(expected) = self.expected_length
                        && self.received != expected
                        && !self.cancelled.load(Ordering::Acquire)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "video response ended before Content-Length",
                        ));
                    }
                    return Ok(0);
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        let count = output.len().min(self.pending.len() - self.pending_offset);
        output[..count]
            .copy_from_slice(&self.pending[self.pending_offset..self.pending_offset + count]);
        self.pending_offset += count;
        self.received = self.received.saturating_add(count as u64);
        Ok(count)
    }
}

async fn wait_for_video_cancel(cancelled: Arc<AtomicBool>) {
    while !cancelled.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn open_video_http_response(
    runtime: &tokio::runtime::Runtime,
    url: &Url,
    range: Option<(u64, u64)>,
    cancelled: Arc<AtomicBool>,
) -> Result<HttpResponseStream, blitz_tui_browser::reader::HttpRequestError> {
    let url = url.clone();
    runtime.block_on(async move {
        tokio::select! {
            biased;
            _ = wait_for_video_cancel(cancelled) => {
                Err(blitz_tui_browser::reader::HttpRequestError::Cancelled)
            }
            result = open_http_media_response(&url, range) => result,
        }
    })
}

struct HttpRangeReader {
    runtime: tokio::runtime::Runtime,
    response: HttpResponseStream,
    pending: Vec<u8>,
    pending_offset: usize,
    received: u64,
    expected_length: u64,
    cancelled: Arc<AtomicBool>,
}

impl HttpRangeReader {
    fn open(
        url: &Url,
        start: u64,
        total_bytes: u64,
        cancelled: Arc<AtomicBool>,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(start < total_bytes, "video range starts past end of media");
        let requested_length = total_bytes - start;
        anyhow::ensure!(
            requested_length <= MAX_VIDEO_RANGE_BYTES,
            "video range exceeds the 32 MiB playback limit"
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let response = open_video_http_response(
            &runtime,
            url,
            Some((start, total_bytes - 1)),
            Arc::clone(&cancelled),
        )?;
        anyhow::ensure!(
            response.head.status == 206,
            "server did not honor the video byte range"
        );
        anyhow::ensure!(
            response.head.final_url.origin() == url.origin(),
            "video redirect changed origin"
        );
        let (range_start, range_end, range_total) = response
            .content_range()
            .and_then(parse_video_content_range)
            .ok_or_else(|| anyhow::anyhow!("video range response has invalid Content-Range"))?;
        anyhow::ensure!(
            range_start == start && range_total == total_bytes && range_end + 1 == total_bytes,
            "video range response did not match the requested byte interval"
        );
        let expected = range_end - range_start + 1;
        anyhow::ensure!(
            response.head.content_length == Some(expected),
            "video range Content-Length did not match Content-Range"
        );
        Ok(Self {
            runtime,
            response,
            pending: Vec::new(),
            pending_offset: 0,
            received: 0,
            expected_length: expected,
            cancelled,
        })
    }
}

impl Read for HttpRangeReader {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.cancelled.load(Ordering::Acquire) {
            return Ok(0);
        }
        if self.pending_offset == self.pending.len() {
            let cancelled = Arc::clone(&self.cancelled);
            let response = &mut self.response;
            let result = self.runtime.block_on(async move {
                tokio::select! {
                    biased;
                    _ = wait_for_video_cancel(cancelled) => Ok(None),
                    result = response.next_chunk_with_timeout(HTTP_MEDIA_ACTIVE_READ_TIMEOUT) => result,
                }
            });
            match result {
                Ok(Some(chunk)) => {
                    if self.received.saturating_add(chunk.len() as u64) > self.expected_length {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "video range body exceeded its declared interval",
                        ));
                    }
                    self.pending = chunk.to_vec();
                    self.pending_offset = 0;
                }
                Ok(None) => {
                    if self.received != self.expected_length
                        && !self.cancelled.load(Ordering::Acquire)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "video range body ended before its declared interval",
                        ));
                    }
                    return Ok(0);
                }
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        let count = output.len().min(self.pending.len() - self.pending_offset);
        output[..count]
            .copy_from_slice(&self.pending[self.pending_offset..self.pending_offset + count]);
        self.pending_offset += count;
        self.received = self.received.saturating_add(count as u64);
        Ok(count)
    }
}

fn parse_video_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let value = value.strip_prefix("bytes ")?;
    let (interval, total) = value.split_once('/')?;
    let (start, end) = interval.split_once('-')?;
    let start = start.parse().ok()?;
    let end = end.parse().ok()?;
    let total = total.parse().ok()?;
    (end >= start && total > end).then_some((start, end, total))
}

fn run_http_video_worker(
    url: Url,
    seek_plan: Option<VideoSeekPlan>,
    sender: SyncSender<VideoWorkerMessage>,
    cancelled: Arc<AtomicBool>,
    seek_index: Arc<Mutex<VideoSeekIndex>>,
    worker_error: Arc<Mutex<Option<String>>>,
) {
    let result = (|| -> anyhow::Result<()> {
        let mut decoder = WebmVp9Decoder::new(160, 90);
        let is_seek = seek_plan.is_some();
        let target_ms = seek_plan.as_ref().map(|plan| plan.target_ms);
        let mut source: Box<dyn Read + Send>;
        let mut cached_prefix = Vec::new();
        let mut capture_prefix = !is_seek;
        if let Some(plan) = seek_plan {
            decoder.push(&plan.initialization_prefix, |frame| {
                if target_ms.is_none_or(|target| frame.pts_ms >= target) {
                    let _ = sender.send(VideoWorkerMessage::Frame(frame));
                }
            })?;
            source = Box::new(HttpRangeReader::open(
                &url,
                plan.point.cluster_offset,
                plan.total_bytes,
                Arc::clone(&cancelled),
            )?);
        } else {
            let (reader, range_supported, total_bytes) =
                HttpMediaReader::open(&url, Arc::clone(&cancelled))?;
            if let Ok(mut index) = seek_index.lock() {
                index.metadata_ready = true;
                index.range_supported = range_supported;
                index.total_bytes = total_bytes;
            }
            source = Box::new(reader);
        }

        let mut buffer = [0u8; 16 * 1024];
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
            let count = source.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            if capture_prefix {
                if cached_prefix.len().saturating_add(count) <= MAX_CACHED_VIDEO_PREFIX {
                    cached_prefix.extend_from_slice(&buffer[..count]);
                    if let Some(end) = initialization_prefix_end(&cached_prefix) {
                        if let Ok(mut index) = seek_index.lock()
                            && index.initialization_prefix.is_none()
                        {
                            index.initialization_prefix = Some(cached_prefix[..end].to_vec());
                        }
                        capture_prefix = false;
                    }
                } else {
                    cached_prefix.clear();
                    capture_prefix = false;
                }
            }
            let mut receiver_closed = false;
            decoder.push(&buffer[..count], |frame| {
                if target_ms.is_none_or(|target| frame.pts_ms >= target)
                    && sender.send(VideoWorkerMessage::Frame(frame)).is_err()
                {
                    receiver_closed = true;
                    cancelled.store(true, Ordering::Release);
                }
            })?;
            if receiver_closed {
                return Ok(());
            }
            if let Ok(mut index) = seek_index.lock() {
                index.cues.clear();
                index
                    .cues
                    .extend(decoder.seek_points().iter().take(4096).copied());
            }
        }
        if !cancelled.load(Ordering::Acquire) {
            let mut receiver_closed = false;
            decoder.finish(|frame| {
                if target_ms.is_none_or(|target| frame.pts_ms >= target)
                    && sender.send(VideoWorkerMessage::Frame(frame)).is_err()
                {
                    receiver_closed = true;
                    cancelled.store(true, Ordering::Release);
                }
            })?;
            if !receiver_closed {
                let _ = sender.send(VideoWorkerMessage::End);
            }
        }
        Ok(())
    })();
    if let Err(error) = result
        && !cancelled.load(Ordering::Acquire)
    {
        if let Ok(mut slot) = worker_error.lock() {
            *slot = Some(error.to_string());
        }
        let _ = sender.try_send(VideoWorkerMessage::Failed(error.to_string()));
    }
}

#[derive(Default)]
struct StreamingState {
    inflight: Option<InflightNavigation>,
    active_stream: Option<ActiveHtmlStream>,
    pending_scroll_restore: Option<(f64, Vec<(u64, f64)>)>,
    pending_fragment_scroll: Option<PendingFragmentScroll>,
    pending_scroll_delta: f64,
    page_has_painted: bool,
    status_is_transient: bool,
    loading_stopped: bool,
    video_playback: Option<LocalVideoPlayback>,
}

impl StreamingState {
    fn reset_for_synchronous_document(&mut self) {
        self.inflight = None;
        self.active_stream = None;
        self.pending_scroll_restore = None;
        self.pending_fragment_scroll = None;
        self.pending_scroll_delta = 0.0;
        self.page_has_painted = true;
        self.status_is_transient = false;
        self.loading_stopped = false;
        self.video_playback = None;
    }

    fn start_http_navigation(
        &mut self,
        location: PageLocation,
        kind: NavigationKind,
        restore_scroll: Option<(f64, Vec<(u64, f64)>)>,
    ) -> Result<(), String> {
        self.start_pending_navigation(
            PendingHttpNavigation::start(location),
            kind,
            restore_scroll,
        )
    }

    fn start_http_post_navigation(
        &mut self,
        location: PageLocation,
        content_type: String,
        body: Vec<u8>,
        cookie_origin: Option<Url>,
        kind: NavigationKind,
    ) -> Result<(), String> {
        self.start_pending_navigation(
            PendingHttpNavigation::start_post_with_cookie_origin(
                location,
                content_type,
                body,
                cookie_origin,
            ),
            kind,
            None,
        )
    }

    fn start_pending_navigation(
        &mut self,
        pending_result: anyhow::Result<PendingHttpNavigation>,
        kind: NavigationKind,
        restore_scroll: Option<(f64, Vec<(u64, f64)>)>,
    ) -> Result<(), String> {
        self.inflight = None;
        self.active_stream = None;
        self.pending_fragment_scroll = None;
        self.pending_scroll_delta = 0.0;
        self.loading_stopped = false;
        self.video_playback = None;
        match pending_result {
            Ok(pending) => {
                self.inflight = Some(InflightNavigation {
                    pending,
                    kind,
                    restore_scroll,
                });
                Ok(())
            }
            Err(error) => {
                self.loading_stopped = true;
                Err(error.to_string())
            }
        }
    }
}

fn loading_status_label(location: &PageLocation) -> String {
    let target = location
        .url
        .host_str()
        .filter(|host| !host.is_empty())
        .unwrap_or(location.url.as_str());
    format!("Loading {target}...")
}

fn main() -> anyhow::Result<()> {
    diagnostics::install_panic_hook(diagnostics::default_crash_log_path());
    let mut observed_resource_generation = resource_completion_generation();
    let (cols, rows) = terminal::size().context("read terminal size")?;
    let target = parse_target()?;
    let (document, history, runtime, status, streaming) = if let Some(location) = target {
        let content_rows = content_rows_for(rows, true);
        if location.resource_root.is_some() {
            let (opened, effective_location) =
                load_location_with_final_url(&location, cols, content_rows)?;
            let document = Rc::new(RefCell::new(opened));
            let runtime = attach_page_runtime(&document, &effective_location);
            let status = page_label(&document, &effective_location);
            (
                document,
                Some(BrowserHistory::new(effective_location)),
                runtime,
                status,
                StreamingState {
                    inflight: None,
                    active_stream: None,
                    pending_scroll_restore: None,
                    pending_fragment_scroll: None,
                    pending_scroll_delta: 0.0,
                    page_has_painted: true,
                    status_is_transient: false,
                    loading_stopped: false,
                    video_playback: None,
                },
            )
        } else {
            let placeholder = Rc::new(RefCell::new(empty_reader_document(
                &location,
                cols,
                content_rows,
            )?));
            let mut streaming = StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: false,
                status_is_transient: true,
                loading_stopped: false,
                video_playback: None,
            };
            let status = match streaming.start_http_navigation(
                location.clone(),
                NavigationKind::Initial,
                None,
            ) {
                Ok(()) => loading_status_label(&location),
                Err(error) => format!("Could not open page: {error}"),
            };
            (
                placeholder,
                Some(BrowserHistory::new(location)),
                None,
                status,
                streaming,
            )
        }
    } else {
        let document: SharedDocument = Rc::new(RefCell::new(load_document(cols, rows)));
        let page_script = {
            let document = document.borrow();
            let script_id = document
                .query_selector("script")
                .map_err(|error| anyhow::anyhow!("find demo script: {error:?}"))?
                .context("demo page has no script element")?;
            document
                .get_node(script_id)
                .context("read demo script node")?
                .text_content()
        };
        let runtime = PageRuntime::new(document.clone(), page_script)?;
        (
            document,
            None,
            Some(runtime),
            format!("{cols}×{rows}"),
            StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: true,
                status_is_transient: false,
                loading_stopped: false,
                video_playback: None,
            },
        )
    };
    let _terminal = TerminalGuard::enter()?;
    let mut stdout = io::stdout();
    if streaming.page_has_painted {
        document.borrow_mut().resolve(0.0);
    }
    let runtime_document_id = runtime.as_ref().map(|_| document.borrow().id());
    let chrome = history
        .as_ref()
        .map(|h| BrowserChrome::new(h.current().location.url.as_str()));
    let mut state = BrowserLoopState {
        document,
        history,
        runtime,
        runtime_document_id,
        chrome,
        status,
        streaming,
        cols: cols.max(1),
        rows: rows.max(1),
        last_drawn_size: None,
        dirty: true,
        rendered_generation: None,
        last_screen: None,
        page_scroll_y: None,
        scrollbar_drag: None,
        selection: TextSelection::default(),
        pending_clipboard_copy: None,
        pending_selection_refresh: false,
        pending_viewport_relayout: false,
        scroll_range_cache: ScrollRangeCache::default(),
        render_cache: renderer::RenderCache::default(),
        forms: forms::FormInteractionState::default(),
        last_resource_resolve: Instant::now() - Duration::from_secs(1),
    };
    state.page_scroll_y = state.history.as_ref().map(|_| 0.0);

    loop {
        sync_page_runtime(&mut state);
        poll_page_runtime(&mut state);

        if drain_pending_events(&mut state, None)? {
            break;
        }
        flush_pending_clipboard_copy(&mut stdout, &mut state)?;

        pump_navigation_and_resources(&mut state, &mut observed_resource_generation);
        sync_local_video_playback(&mut state);
        pump_video_playback(&mut state);

        if drain_pending_events(&mut state, None)? {
            break;
        }
        flush_pending_clipboard_copy(&mut stdout, &mut state)?;

        if let Ok((live_cols, live_rows)) = terminal::size() {
            let live_cols = live_cols.max(1);
            let live_rows = live_rows.max(1);
            if (live_cols, live_rows) != (state.cols, state.rows) {
                state.cols = live_cols;
                state.rows = live_rows;
                let content_rows = content_rows_for(state.rows, state.chrome.is_some());
                if let Some(stream) = state.streaming.active_stream.as_mut() {
                    stream.set_terminal_size(state.cols, content_rows);
                }
                resize_for_terminal_mode(
                    &mut state.document.borrow_mut(),
                    state.cols,
                    content_rows,
                    &mut state.pending_viewport_relayout,
                    state.history.is_some(),
                );
                state.dirty = true;
            }
        }

        let (generation, ready_to_paint) = reconcile_layout_scroll_and_chrome(&mut state);
        if let Some(screen) = render_frame_if_needed(&mut state, generation, ready_to_paint) {
            present_screen(
                &mut stdout,
                &screen,
                &mut state.last_drawn_size,
                state.cols,
                state.rows,
            )?;
            state.last_screen = Some(screen);
        }

        let mut poll_timeout = if is_navigation_loading(&state)
            || state
                .runtime
                .as_ref()
                .is_some_and(PageRuntime::has_pending_scripts)
        {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(80)
        };
        if let Some(deadline) = state
            .runtime
            .as_ref()
            .and_then(PageRuntime::next_timer_deadline)
        {
            let until_timer = deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(5));
            poll_timeout = poll_timeout.min(until_timer);
        }
        if !event::poll(poll_timeout)? {
            continue;
        }
        let first = event::read()?;
        if drain_pending_events(&mut state, Some(first))? {
            break;
        }
        flush_pending_clipboard_copy(&mut stdout, &mut state)?;
    }
    Ok(())
}

fn present_screen(
    stdout: &mut io::Stdout,
    screen: &renderer::Screen,
    last_drawn_size: &mut Option<(u16, u16)>,
    cols: u16,
    rows: u16,
) -> io::Result<()> {
    if *last_drawn_size != Some((cols, rows)) {
        execute!(stdout, Clear(ClearType::All))?;
        *last_drawn_size = Some((cols, rows));
    }
    renderer::draw(stdout, screen)?;
    stdout.flush()
}

fn flush_pending_clipboard_copy(
    stdout: &mut io::Stdout,
    state: &mut BrowserLoopState,
) -> io::Result<()> {
    if let Some(text) = state.pending_clipboard_copy.take() {
        write_osc52(stdout, &text)?;
        stdout.flush()?;
        copy_to_system_clipboard_best_effort(&text);
    }
    Ok(())
}

fn is_navigation_loading(state: &BrowserLoopState) -> bool {
    if state.streaming.inflight.is_some() || state.streaming.active_stream.is_some() {
        return true;
    }
    if state.streaming.loading_stopped {
        return false;
    }
    let page = state.document.borrow();
    page.has_pending_critical_resources()
        || (state.history.is_some()
            && !state.streaming.page_has_painted
            && !document_has_resolved_layout(&page))
}

fn pump_navigation_and_resources(
    state: &mut BrowserLoopState,
    observed_resource_generation: &mut u64,
) {
    if let Some(inflight) = state.streaming.inflight.take() {
        let content_rows = content_rows_for(state.rows, state.chrome.is_some());
        match inflight.pending.poll(state.cols, content_rows) {
            Ok(NavigationPoll::Ready {
                document: next_document,
                effective_location,
                stream,
            }) => {
                let pending_fragment_scroll = if inflight.restore_scroll.is_none()
                    && matches!(
                        &inflight.kind,
                        NavigationKind::Initial | NavigationKind::FollowLink
                    ) {
                    effective_location
                        .url
                        .fragment()
                        .filter(|fragment| !fragment.is_empty())
                        .map(|fragment| PendingFragmentScroll {
                            fragment: fragment.to_owned(),
                            applied: false,
                        })
                } else {
                    None
                };
                match inflight.kind {
                    NavigationKind::Initial => {
                        state.history = Some(BrowserHistory::new(effective_location.clone()));
                    }
                    NavigationKind::FollowLink => {
                        if let Some(history) = state.history.as_mut() {
                            save_scroll_position(
                                history.current_mut(),
                                &state.document,
                                state.page_scroll_y,
                            );
                            history.navigate(effective_location.clone());
                        }
                    }
                    NavigationKind::Reload | NavigationKind::History { .. } => {
                        if let Some(history) = state.history.as_mut() {
                            history.current_mut().location = effective_location.clone();
                        }
                    }
                }
                state.document = next_document;
                state.runtime = None;
                state.runtime_document_id = None;
                state.forms.reset();
                state.page_scroll_y = Some(0.0);
                state.scroll_range_cache = ScrollRangeCache::default();
                state.render_cache = renderer::RenderCache::default();
                state.rendered_generation = None;
                state.pending_viewport_relayout = false;
                state.streaming.active_stream = Some(stream);
                state.streaming.pending_scroll_restore = inflight.restore_scroll;
                state.streaming.pending_fragment_scroll = pending_fragment_scroll;
                state.streaming.page_has_painted = false;
                state.streaming.loading_stopped = false;
                state.streaming.status_is_transient = true;
                state.status = loading_status_label(&effective_location);
                state.last_resource_resolve = Instant::now() - Duration::from_secs(1);
                state.dirty = true;
            }
            Ok(NavigationPoll::Error(error)) => {
                state.streaming.pending_fragment_scroll = None;
                if let NavigationKind::History { backward } = inflight.kind
                    && let Some(history) = state.history.as_mut()
                {
                    if backward {
                        history.forward();
                    } else {
                        history.back();
                    }
                }
                state.streaming.loading_stopped = true;
                state.streaming.status_is_transient = false;
                state.status = format!("Could not open page: {error}");
                state.dirty = true;
            }
            Err(pending) => {
                state.streaming.inflight = Some(InflightNavigation {
                    pending,
                    kind: inflight.kind,
                    restore_scroll: inflight.restore_scroll,
                });
            }
        }
    }

    if let Some(stream) = state.streaming.active_stream.as_mut() {
        let batch = stream.poll_batch();
        if batch.changed {
            resolve_after_resource_change(
                &mut state.document.borrow_mut(),
                &mut state.pending_viewport_relayout,
            );
            if state.streaming.status_is_transient
                && state.streaming.page_has_painted
                && let Some(history) = state.history.as_ref()
            {
                state.status = page_label(&state.document, &history.current().location);
            }
            state.dirty = true;
        }
        if let Some(error) = batch.error {
            state.streaming.loading_stopped = true;
            state.streaming.status_is_transient = false;
            state.status = format!("Stream error: {error}");
            state.dirty = true;
        }
        if batch.finished {
            state.streaming.active_stream = None;
            state.dirty = true;
        }
    }

    let resource_generation = resource_completion_generation();
    let (has_pending_critical, has_resolved_layout, has_root) = {
        let page = state.document.borrow();
        (
            page.has_pending_critical_resources(),
            document_has_resolved_layout(&page),
            page.try_root_element().is_some(),
        )
    };
    if state.streaming.loading_stopped && has_pending_critical {
        state.document.borrow().clear_pending_critical_resources();
    }
    let needs_initial_layout = !state.streaming.page_has_painted
        && !state.streaming.loading_stopped
        && !has_resolved_layout
        && has_root;
    let resource_advanced = resource_generation != *observed_resource_generation
        && (has_pending_critical
            || !state.streaming.page_has_painted
            || state.last_resource_resolve.elapsed() >= Duration::from_millis(50));
    if resource_advanced || needs_initial_layout {
        resolve_after_resource_change(
            &mut state.document.borrow_mut(),
            &mut state.pending_viewport_relayout,
        );
        *observed_resource_generation = resource_generation;
        state.last_resource_resolve = Instant::now();
        let (now_pending_critical, now_resolved_layout) = {
            let page = state.document.borrow();
            (
                page.has_pending_critical_resources(),
                document_has_resolved_layout(&page),
            )
        };
        if resource_advanced
            || now_pending_critical != has_pending_critical
            || now_resolved_layout != has_resolved_layout
        {
            state.dirty = true;
        }
    }

    sync_page_runtime(state);
    poll_page_runtime(state);
}

fn reconcile_layout_scroll_and_chrome(state: &mut BrowserLoopState) -> ((u64, u64), bool) {
    let (geometry_generation, stylesheet_generation, has_pending_critical, has_resolved_layout) = {
        let page = state.document.borrow();
        (
            page.tree().geometry_generation(),
            page.stylesheet_generation(),
            page.has_pending_critical_resources(),
            document_has_resolved_layout(&page),
        )
    };
    let ready_to_paint = !has_pending_critical
        && (state.streaming.page_has_painted
            || has_resolved_layout
            || state.history.is_none());

    if has_resolved_layout
        && let Some((target_y, scroll_nodes)) = state.streaming.pending_scroll_restore.as_ref()
    {
        let target_y = *target_y;
        let scroll_nodes = scroll_nodes.clone();
        {
            let mut page = state.document.borrow_mut();
            let mut scrolled = false;
            for &(raw_id, y) in &scroll_nodes {
                let id = NodeId::from_u64(raw_id);
                if page.get_node(id).is_some_and(|node| {
                    node.try_layout_data().is_some() && node.is_scroll_container()
                }) {
                    page.scroll_to(id, 0.0, y, ScrollBehavior::Instant);
                    scrolled = true;
                }
            }
            if scrolled {
                page.resolve(0.0);
            }
            state.scroll_range_cache.refresh(&page);
        }
        state.page_scroll_y = Some(target_y.clamp(0.0, state.scroll_range_cache.range()));
        if state.streaming.active_stream.is_none() || state.scroll_range_cache.range() >= target_y {
            state.streaming.pending_scroll_restore = None;
        }
        state.dirty = true;
    }

    if has_resolved_layout {
        let layout_settled = !has_pending_critical
            && state.streaming.inflight.is_none()
            && state.streaming.active_stream.is_none()
            && !state.pending_viewport_relayout;
        apply_pending_fragment_scroll(state, layout_settled);
    }

    if has_resolved_layout {
        apply_pending_early_scroll(state);
    }

    if sync_chrome_state(state) {
        state.dirty = true;
    }

    ((geometry_generation, stylesheet_generation), ready_to_paint)
}

fn render_frame_if_needed(
    state: &mut BrowserLoopState,
    generation: (u64, u64),
    ready_to_paint: bool,
) -> Option<renderer::Screen> {
    if !(state.dirty || (ready_to_paint && state.rendered_generation != Some(generation))) {
        return None;
    }
    sync_chrome_state(state);
    let content_rows = content_rows_for(state.rows, state.chrome.is_some());
    if ready_to_paint {
        if !state.streaming.page_has_painted
            && state.streaming.status_is_transient
            && let Some(history) = state.history.as_ref()
        {
            state.status = page_label(&state.document, &history.current().location);
        }
        let mut screen = render_state_screen(state, content_rows);
        state
            .selection
            .rebind_to_document(&state.document.borrow(), &mut state.render_cache);
        flush_pending_selection_refresh(state, &screen);
        state.selection.apply_to_screen(&mut screen);
        state.rendered_generation = Some(generation);
        state.streaming.page_has_painted = true;
        state.dirty = false;
        Some(screen)
    } else {
        let mut screen = renderer::render_status_screen(state.cols, content_rows, &state.status);
        if let Some(chrome) = state.chrome.as_ref() {
            screen.prepend_chrome_row(chrome.render_cells(state.cols));
        }
        state.selection.apply_to_screen(&mut screen);
        state.dirty = false;
        Some(screen)
    }
}

struct BrowserLoopState {
    document: SharedDocument,
    history: Option<BrowserHistory>,
    runtime: Option<PageRuntime>,
    runtime_document_id: Option<usize>,
    chrome: Option<BrowserChrome>,
    status: String,
    streaming: StreamingState,
    cols: u16,
    rows: u16,
    last_drawn_size: Option<(u16, u16)>,
    dirty: bool,
    rendered_generation: Option<(u64, u64)>,
    last_screen: Option<renderer::Screen>,
    page_scroll_y: Option<f64>,
    scrollbar_drag: Option<u16>,
    selection: TextSelection,
    pending_clipboard_copy: Option<String>,
    pending_selection_refresh: bool,
    pending_viewport_relayout: bool,
    scroll_range_cache: ScrollRangeCache,
    render_cache: renderer::RenderCache,
    forms: forms::FormInteractionState,
    last_resource_resolve: Instant,
}

fn sync_local_video_playback(state: &mut BrowserLoopState) {
    let page_id = state.document.borrow().id();
    let selected = {
        let document = state.document.borrow();
        document
            .query_selector("video")
            .ok()
            .flatten()
            .and_then(|node_id| {
                let src = document
                    .get_node(node_id)?
                    .element_data()?
                    .attr(local_name!("src"))?
                    .trim()
                    .to_owned();
                (!src.is_empty()).then_some((node_id, src))
            })
    };
    let Some((node_id, src)) = selected else {
        if state.streaming.video_playback.take().is_some() {
            state.dirty = true;
        }
        return;
    };
    if state
        .streaming
        .video_playback
        .as_ref()
        .is_some_and(|video| video.matches(page_id, node_id, &src))
    {
        return;
    }

    let location = state
        .history
        .as_ref()
        .map(|history| history.current().location.clone());
    let video = match location
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("video requires a loaded page"))
        .and_then(|location| resolve_video_source(location, &src))
    {
        Ok(VideoSource::LocalFile(path)) => {
            LocalVideoPlayback::local_file(page_id, node_id, src, path)
        }
        Ok(VideoSource::Http(url)) => LocalVideoPlayback::http(page_id, node_id, src, url),
        Err(error) => LocalVideoPlayback::failed(page_id, node_id, src, error.to_string()),
    };
    state.streaming.video_playback = Some(video);
    state.dirty = true;
}

fn pump_video_playback(state: &mut BrowserLoopState) {
    if state
        .streaming
        .video_playback
        .as_mut()
        .is_some_and(LocalVideoPlayback::poll)
    {
        state.dirty = true;
    }
}

fn drain_pending_events(
    state: &mut BrowserLoopState,
    first: Option<Event>,
) -> anyhow::Result<bool> {
    let mut events = Vec::new();
    if let Some(event) = first {
        events.push(event);
    }
    while event::poll(Duration::ZERO)? {
        events.push(event::read()?);
    }
    if events.is_empty() {
        return Ok(false);
    }
    Ok(process_event_batch(state, events))
}

fn coalesce_event_batch(events: Vec<Event>) -> Vec<Event> {
    let mut coalesced = Vec::with_capacity(events.len());
    for (index, event) in events.iter().enumerate() {
        if matches!(event, Event::Resize(_, _)) {
            let mut has_later_resize_before_action = false;
            for later in &events[index + 1..] {
                match later {
                    Event::Resize(_, _) => {
                        has_later_resize_before_action = true;
                        break;
                    }
                    Event::Mouse(mouse)
                        if !matches!(
                            mouse.kind,
                            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp
                        ) =>
                    {
                        break;
                    }
                    Event::Key(key)
                        if !matches!(
                            key.code,
                            KeyCode::PageDown | KeyCode::PageUp | KeyCode::Down | KeyCode::Up
                        ) =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
            if has_later_resize_before_action {
                continue;
            }
        }
        coalesced.push(event.clone());
    }
    coalesced
}

fn render_state_screen(state: &mut BrowserLoopState, content_rows: u16) -> renderer::Screen {
    let page = state.document.borrow();
    state.scroll_range_cache.refresh(&page);
    if let Some(scroll_y) = state.page_scroll_y.as_mut() {
        *scroll_y = (*scroll_y).clamp(0.0, state.scroll_range_cache.range());
    }
    let scroll_y = state
        .page_scroll_y
        .unwrap_or_else(|| page.viewport_scroll().y);
    let overlay = state.forms.render_overlay(&page);
    let mut screen = renderer::render_document_at_scroll_with_forms(
        &page,
        state.cols,
        content_rows,
        &state.status,
        scroll_y,
        &mut state.render_cache,
        overlay,
    );
    if let Some(video) = state.streaming.video_playback.as_ref() {
        let controls = video.controls_label();
        renderer::draw_video_node(
            &page,
            video.node_id,
            &mut screen,
            &mut state.render_cache,
            video.current_frame.as_ref(),
            &controls,
        );
    }
    if state.page_scroll_y.is_some() {
        let scale = page.viewport().scale() as f64;
        screen.configure_scrollbar(
            state.scroll_range_cache.range(),
            f64::from(page.viewport().window_size.1) / scale,
        );
    }
    drop(page);
    if let Some(chrome) = state.chrome.as_ref() {
        screen.prepend_chrome_row(chrome.render_cells(state.cols));
    }
    screen
}

fn flush_pending_selection_refresh(state: &mut BrowserLoopState, screen: &renderer::Screen) {
    if state.pending_selection_refresh {
        state.pending_selection_refresh = false;
        if state.selection.is_dragging() {
            let page = state.document.borrow();
            state
                .selection
                .refresh_focus_after_scroll_with_document(screen, Some((&page, &mut state.render_cache)));
        }
    }
}

fn navigate_state_history(state: &mut BrowserLoopState, backward: bool, content_rows: u16) {
    state.selection.clear();
    let before_doc_id = state.document.borrow().id();
    state.status = navigate_history_progressive(
        &mut state.history,
        &state.document,
        &mut state.page_scroll_y,
        &mut state.scroll_range_cache,
        &mut state.render_cache,
        &mut state.streaming,
        backward,
        state.cols,
        content_rows,
    );
    if state.document.borrow().id() != before_doc_id {
        state.forms.reset();
    }
}

fn reload_state_page(state: &mut BrowserLoopState, content_rows: u16) {
    state.selection.clear();
    let before_doc_id = state.document.borrow().id();
    state.status = reload_current_progressive(
        &state.history,
        &state.document,
        state.page_scroll_y,
        &mut state.streaming,
        state.cols,
        content_rows,
    );
    if state.document.borrow().id() != before_doc_id {
        state.forms.reset();
    }
}

fn scroll_preserving_drag_selection(
    state: &mut BrowserLoopState,
    focus: Option<CellPos>,
    content_delta: f64,
) {
    if state.selection.is_dragging() {
        if let (Some(pos), Some(bounds)) = (focus, bounds_for_state(state)) {
            state.selection.set_drag_focus_screen(pos, bounds);
        }
        state.pending_selection_refresh = true;
    }
    scroll_or_queue(state, content_delta);
}

fn scroll_or_queue(state: &mut BrowserLoopState, content_delta: f64) {
    state.streaming.pending_fragment_scroll = None;
    if state.streaming.page_has_painted {
        scroll_reading_by(
            &state.document,
            content_delta,
            &mut state.page_scroll_y,
            state
                .last_screen
                .as_ref()
                .and_then(|screen| screen.scroll_target()),
            &mut state.scroll_range_cache,
            &mut state.render_cache,
        );
        state.dirty = true;
    } else {
        state.streaming.pending_scroll_delta += content_delta;
    }
}

fn apply_pending_early_scroll(state: &mut BrowserLoopState) {
    if state.streaming.pending_scroll_delta.abs() <= f64::EPSILON {
        return;
    }
    let page_range = {
        let page = state.document.borrow();
        state.scroll_range_cache.refresh(&page);
        state.scroll_range_cache.range()
    };
    if page_range > 0.0 || state.streaming.active_stream.is_none() {
        let delta = std::mem::take(&mut state.streaming.pending_scroll_delta);
        state.streaming.pending_scroll_restore = None;
        scroll_reading_by(
            &state.document,
            delta,
            &mut state.page_scroll_y,
            state
                .last_screen
                .as_ref()
                .and_then(|screen| screen.scroll_target()),
            &mut state.scroll_range_cache,
            &mut state.render_cache,
        );
        state.dirty = true;
    }
}

fn process_event_batch(state: &mut BrowserLoopState, events: Vec<Event>) -> bool {
    for event in coalesce_event_batch(events) {
        if handle_terminal_event(state, event) {
            return true;
        }
    }
    false
}

fn handle_copy_shortcut(state: &mut BrowserLoopState) {
    if let Some(chrome) = state.chrome.as_ref().filter(|c| c.is_editing()) {
        let text = chrome.edit_text().to_owned();
        if text.is_empty() {
            state.status = "URL bar is empty".into();
        } else {
            let chars = text.chars().count();
            state.pending_clipboard_copy = Some(text);
            state.status = format!("Copied URL ({chars} chars)");
        }
        state.dirty = true;
        return;
    }
    if let Some(focused_id) = active_focused_text_id(state) {
        let copy_result = {
            let doc = state.document.borrow();
            match forms::classify_control(&doc, focused_id) {
                Some(forms::ControlKind::TextInput { password: true, .. }) => Err(()),
                Some(forms::ControlKind::TextInput { .. }) => {
                    let selected = doc
                        .get_node(focused_id)
                        .and_then(|n| n.element_data())
                        .and_then(|e| e.text_input_data())
                        .and_then(|ti| {
                            ti.editor
                                .selected_text()
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        });
                    Ok(selected.unwrap_or_else(|| forms::text_control_value(&doc, focused_id)))
                }
                _ => Ok(String::new()),
            }
        };
        match copy_result {
            Err(()) => {
                state.status = "Password field cannot be copied".into();
                state.dirty = true;
                return;
            }
            Ok(text) => {
                if text.is_empty() {
                    state.status = "Input field is empty".into();
                } else {
                    let chars = text.chars().count();
                    state.pending_clipboard_copy = Some(text);
                    state.status = format!("Copied {chars} chars");
                }
                state.dirty = true;
                return;
            }
        }
    }
    if let Some(screen) = state.last_screen.as_ref()
        && let Some(text) = state.selection.extract_text_from_document(
            &state.document.borrow(),
            &mut state.render_cache,
            screen,
        )
        && !text.is_empty()
    {
        let chars = text.chars().count();
        state.pending_clipboard_copy = Some(text);
        state.status = format!("Copied {chars} chars");
        state.dirty = true;
        return;
    }
    state.status = "No text selected (drag to select; q/Esc to quit)".into();
    state.dirty = true;
}

fn active_focused_text_id(state: &BrowserLoopState) -> Option<NodeId> {
    let focused_id = state.forms.focused_text()?;
    let doc = state.document.borrow();
    if doc.get_focussed_node_id() != Some(focused_id) {
        return None;
    }
    matches!(
        forms::classify_control(&doc, focused_id),
        Some(forms::ControlKind::TextInput { .. })
    )
    .then_some(focused_id)
}

fn flush_dirty_text_change(state: &mut BrowserLoopState, id: NodeId) {
    if !state.forms.take_text_dirty(id) {
        return;
    }
    if let Some(runtime) = state.runtime.as_mut() {
        runtime.dispatch_input_and_change_isolated(id, false, true);
        if runtime.take_dom_dirty() {
            resolve_after_resource_change(
                &mut state.document.borrow_mut(),
                &mut state.pending_viewport_relayout,
            );
            state.dirty = true;
        }
    }
}

fn focus_control_or_node(state: &mut BrowserLoopState, target_id: Option<NodeId>) {
    if let Some(prev) = state.forms.focused_text()
        && Some(prev) != target_id
    {
        flush_dirty_text_change(state, prev);
    }
    if let Some(id) = target_id {
        let is_text = {
            let mut doc = state.document.borrow_mut();
            doc.set_focus_to(id);
            let is_text = matches!(
                forms::classify_control(&doc, id),
                Some(forms::ControlKind::TextInput { .. })
            );
            doc.resolve(0.0);
            is_text
        };
        state.forms.set_focused_text(is_text.then_some(id));
        reveal_focused(&state.document, &mut state.page_scroll_y);
    } else {
        state.document.borrow_mut().clear_focus();
        state.document.borrow_mut().resolve(0.0);
        state.forms.set_focused_text(None);
    }
    state.dirty = true;
}

fn step_page_focus(state: &mut BrowserLoopState, forward: bool) {
    if !state.streaming.page_has_painted {
        return;
    }
    state.streaming.pending_fragment_scroll = None;
    if let Some(prev) = state.forms.focused_text() {
        flush_dirty_text_change(state, prev);
    }
    let next = forms::step_focus(&mut state.document.borrow_mut(), forward);
    let is_text = next.is_some_and(|id| {
        matches!(
            forms::classify_control(&state.document.borrow(), id),
            Some(forms::ControlKind::TextInput { .. })
        )
    });
    state
        .forms
        .set_focused_text(if is_text { next } else { None });
    state.document.borrow_mut().resolve(0.0);
    reveal_focused(&state.document, &mut state.page_scroll_y);
    state.dirty = true;
}

fn snapshot_open_overlays(doc: &blitz_dom::BaseDocument) -> Vec<(NodeId, bool)> {
    let mut open = Vec::new();
    for id in blitz_dom::traversal::TreeTraverser::new(doc) {
        let Some(el) = doc.get_node(id).and_then(|n| n.element_data()) else {
            continue;
        };
        if el.name.local == local_name!("dialog") && el.has_attr(local_name!("open")) {
            open.push((id, true));
        } else if el.has_attr(local_name!("popover")) && forms::is_popover_open(doc, id) {
            open.push((id, false));
        }
    }
    open
}

fn record_opened_overlays(
    state: &mut BrowserLoopState,
    before: &[(NodeId, bool)],
    trigger_id: NodeId,
) {
    let after = snapshot_open_overlays(&state.document.borrow());
    for (id, is_dialog) in after {
        if !before.iter().any(|(prev_id, prev_dlg)| *prev_id == id && *prev_dlg == is_dialog) {
            state
                .forms
                .push_overlay_trigger(id, Some(trigger_id), is_dialog);
        }
    }
}

fn close_top_overlay(state: &mut BrowserLoopState) -> bool {
    let Some((overlay_id, trigger_id, is_dialog)) =
        state.forms.top_open_overlay(&state.document.borrow())
    else {
        return false;
    };
    state.forms.remove_overlay(overlay_id);
    {
        let mut doc = state.document.borrow_mut();
        if is_dialog {
            forms::close_dialog(&mut doc, overlay_id);
        } else {
            forms::set_popover_open(&mut doc, overlay_id, false);
        }
        doc.resolve(0.0);
    }
    if let Some(trigger) = trigger_id
        && state.document.borrow().get_node(trigger).is_some()
    {
        focus_control_or_node(state, Some(trigger));
    }
    state.dirty = true;
    true
}

fn text_caret_byte_at_click(
    doc: &blitz_dom::BaseDocument,
    control_id: NodeId,
    screen: &renderer::Screen,
    col: u16,
    row: u16,
    multiline: bool,
) -> usize {
    let raw = forms::text_control_value(doc, control_id);
    if multiline {
        return screen
            .textarea_byte_offset_at(control_id, col, row)
            .unwrap_or(raw.len())
            .min(raw.len());
    }
    let mut inner_left_on_row = None;
    for c in 0..screen.cols() {
        if screen.control_at(c, row) == Some(control_id)
            && screen.cell(c, row).is_some_and(|cell| {
                !matches!(cell.symbol_char(), '┌' | '┐' | '└' | '┘' | '│' | '─')
            })
        {
            inner_left_on_row = Some(c);
            break;
        }
    }
    let Some(left_col) = inner_left_on_row else {
        return raw.len();
    };
    let char_offset = usize::from(col.saturating_sub(left_col));
    raw.char_indices()
        .nth(char_offset)
        .map(|(idx, _)| idx)
        .unwrap_or(raw.len())
}

fn commit_select_popup(state: &mut BrowserLoopState, select_id: NodeId, option_idx: usize) {
    let changed = forms::set_select_index(&mut state.document.borrow_mut(), select_id, option_idx);
    state.forms.close_select();
    state.document.borrow_mut().resolve(0.0);
    if changed && let Some(runtime) = state.runtime.as_mut() {
        runtime.dispatch_input_and_change_isolated(select_id, true, true);
        if runtime.take_dom_dirty() {
            resolve_after_resource_change(
                &mut state.document.borrow_mut(),
                &mut state.pending_viewport_relayout,
            );
        }
    }
    state.dirty = true;
}

fn dispatch_click_tracking_overlays(state: &mut BrowserLoopState, target_id: NodeId) -> bool {
    let Some(runtime) = state.runtime.as_mut() else {
        return false;
    };
    let before = snapshot_open_overlays(&state.document.borrow());
    let canceled = runtime.dispatch_click_isolated(target_id);
    if runtime.take_dom_dirty() {
        resolve_after_resource_change(
            &mut state.document.borrow_mut(),
            &mut state.pending_viewport_relayout,
        );
    }
    record_opened_overlays(state, &before, target_id);
    state.dirty = true;
    canceled
}

fn submit_form_for_state(
    state: &mut BrowserLoopState,
    form_id: NodeId,
    submitter_id: Option<NodeId>,
) {
    let validation = {
        let doc = state.document.borrow();
        forms::validate_form(&doc, form_id, submitter_id)
    };
    if let Err(failure) = validation {
        focus_control_or_node(state, Some(failure.control_id));
        state.streaming.status_is_transient = false;
        state.status = failure.message;
        state.dirty = true;
        return;
    }

    if let Some(runtime) = state.runtime.as_mut() {
        let canceled = runtime
            .dispatch_submit(submitter_id.unwrap_or(form_id))
            .unwrap_or(false);
        if runtime.take_dom_dirty() {
            resolve_after_resource_change(
                &mut state.document.borrow_mut(),
                &mut state.pending_viewport_relayout,
            );
            state.dirty = true;
        }
        if canceled {
            return;
        }
    }

    let submission = {
        let doc = state.document.borrow();
        forms::build_form_submission(&doc, form_id, submitter_id)
    };
    let submission = match submission {
        Ok(sub) => sub,
        Err(err) => {
            state.status = format!("Could not submit form: {err}");
            state.dirty = true;
            return;
        }
    };

    state.selection.clear();
    match submission.method {
        forms::FormMethod::Dialog => {
            let dialog_id = {
                let doc = state.document.borrow();
                let mut curr = Some(form_id);
                let mut found = None;
                while let Some(id) = curr {
                    if doc
                        .get_node(id)
                        .and_then(|n| n.element_data())
                        .is_some_and(|e| e.name.local == local_name!("dialog"))
                    {
                        found = Some(id);
                        break;
                    }
                    curr = doc.get_node(id).and_then(|n| n.parent);
                }
                found
            };
            if let Some(dlg) = dialog_id {
                let trigger = state.forms.remove_overlay(dlg).flatten();
                {
                    let mut doc = state.document.borrow_mut();
                    forms::close_dialog(&mut doc, dlg);
                    doc.resolve(0.0);
                }
                if let Some(t) = trigger
                    && state.document.borrow().get_node(t).is_some()
                {
                    focus_control_or_node(state, Some(t));
                }
                state.dirty = true;
            }
        }
        forms::FormMethod::Get => {
            let resource_root = state
                .history
                .as_ref()
                .filter(|h| {
                    h.current().location.url.scheme() == "file"
                        && submission.action.scheme() == "file"
                })
                .and_then(|h| h.current().location.resource_root.clone());
            let location = PageLocation {
                url: submission.action,
                resource_root,
            };
            navigate_to_location_progressive(state, location);
        }
        forms::FormMethod::Post => {
            if !matches!(submission.action.scheme(), "http" | "https") {
                state.status = "POST submission requires an http/https action URL".into();
                state.dirty = true;
                return;
            }
            let content_type = submission.content_type_header();
            let body = submission.body.unwrap_or_default();
            let cookie_origin = state
                .history
                .as_ref()
                .map(|history| history.current().location.url.clone())
                .filter(|page_url| page_url.origin() == submission.action.origin());
            let location = PageLocation {
                url: submission.action,
                resource_root: None,
            };
            state.streaming.status_is_transient = false;
            state.status = match state.streaming.start_http_post_navigation(
                location.clone(),
                content_type,
                body,
                cookie_origin,
                NavigationKind::FollowLink,
            ) {
                Ok(()) => loading_status_label(&location),
                Err(error) => format!("Could not submit form: {error}"),
            };
            state.dirty = true;
        }
    }
}

fn activate_control(
    state: &mut BrowserLoopState,
    raw_control_id: NodeId,
    click_pos: Option<(u16, u16)>,
) {
    let control_id = {
        let doc = state.document.borrow();
        if forms::classify_control(&doc, raw_control_id) == Some(forms::ControlKind::Label) {
            let Some(target) = forms::label_target_for(&doc, raw_control_id) else {
                return;
            };
            target
        } else {
            raw_control_id
        }
    };

    let (is_disabled, kind, popover_target, popover_action) = {
        let doc = state.document.borrow();
        let is_disabled = forms::is_control_disabled(&doc, control_id);
        let kind = forms::classify_control(&doc, control_id);
        let el = doc.get_node(control_id).and_then(|n| n.element_data());
        let popover_target = el
            .and_then(|e| e.attr(blitz_dom::LocalName::from("popovertarget")))
            .map(str::to_owned);
        let popover_action = el
            .and_then(|e| e.attr(blitz_dom::LocalName::from("popovertargetaction")))
            .map(|v| v.trim().to_ascii_lowercase());
        (is_disabled, kind, popover_target, popover_action)
    };
    let Some(kind) = kind else {
        return;
    };
    if is_disabled {
        return;
    }

    let was_open_select = state.forms.open_select_id() == Some(control_id);
    if !was_open_select {
        state.forms.close_select();
    }
    focus_control_or_node(state, Some(control_id));
    state.selection.clear();

    match kind {
        forms::ControlKind::TextInput { multiline, .. } => {
            let target_byte = if let (Some((col, row)), Some(screen)) =
                (click_pos, state.last_screen.as_ref())
            {
                let doc = state.document.borrow();
                text_caret_byte_at_click(&doc, control_id, screen, col, row, multiline)
            } else {
                let doc = state.document.borrow();
                forms::text_control_value(&doc, control_id).len()
            };
            forms::set_text_cursor_byte_index(
                &mut state.document.borrow_mut(),
                control_id,
                target_byte,
            );
            state.dirty = true;
        }
        forms::ControlKind::Checkbox => {
            if dispatch_click_tracking_overlays(state, control_id) {
                return;
            }
            forms::toggle_checkbox(&mut state.document.borrow_mut(), control_id);
            state.document.borrow_mut().resolve(0.0);
            if let Some(runtime) = state.runtime.as_mut() {
                runtime.dispatch_input_and_change_isolated(control_id, true, true);
                if runtime.take_dom_dirty() {
                    resolve_after_resource_change(
                        &mut state.document.borrow_mut(),
                        &mut state.pending_viewport_relayout,
                    );
                }
            }
            state.dirty = true;
        }
        forms::ControlKind::Radio => {
            if dispatch_click_tracking_overlays(state, control_id) {
                return;
            }
            let was_checked = forms::checkbox_checked(&state.document.borrow(), control_id);
            if !was_checked {
                forms::select_radio(&mut state.document.borrow_mut(), control_id);
                state.document.borrow_mut().resolve(0.0);
                if let Some(runtime) = state.runtime.as_mut() {
                    runtime.dispatch_input_and_change_isolated(control_id, true, true);
                    if runtime.take_dom_dirty() {
                        resolve_after_resource_change(
                            &mut state.document.borrow_mut(),
                            &mut state.pending_viewport_relayout,
                        );
                    }
                }
            }
            state.dirty = true;
        }
        forms::ControlKind::Select => {
            if was_open_select {
                state.forms.close_select();
            } else {
                let doc = state.document.borrow();
                state.forms.open_select(&doc, control_id);
            }
            state.dirty = true;
        }
        forms::ControlKind::Summary => {
            if dispatch_click_tracking_overlays(state, control_id) {
                return;
            }
            let details_id = {
                let doc = state.document.borrow();
                doc.get_node(control_id).and_then(|n| n.parent).filter(|pid| {
                    doc.get_node(*pid)
                        .and_then(|pn| pn.element_data())
                        .is_some_and(|e| e.name.local == local_name!("details"))
                })
            };
            if let Some(did) = details_id {
                let mut doc = state.document.borrow_mut();
                doc.toggle_details_open(did);
                doc.resolve(0.0);
            }
            state.dirty = true;
        }
        forms::ControlKind::Button(btn_kind) => {
            if state.history.is_none() {
                state.status = if let Some(runtime) = state.runtime.as_mut() {
                    run_page_script(runtime, &state.document)
                } else {
                    "Scripts are disabled".into()
                };
                state.dirty = true;
                return;
            }
            if dispatch_click_tracking_overlays(state, control_id) {
                return;
            }
            if let Some(target_id_str) = popover_target {
                let pop_id = state.document.borrow().get_element_by_id(&target_id_str);
                if let Some(pid) = pop_id {
                    let is_open = {
                        let mut doc = state.document.borrow_mut();
                        let next = match popover_action.as_deref() {
                            Some("show") => {
                                forms::set_popover_open(&mut doc, pid, true);
                                true
                            }
                            Some("hide") => {
                                forms::set_popover_open(&mut doc, pid, false);
                                false
                            }
                            _ => forms::toggle_popover(&mut doc, pid),
                        };
                        doc.resolve(0.0);
                        next
                    };
                    if is_open {
                        state
                            .forms
                            .push_overlay_trigger(pid, Some(control_id), false);
                    } else {
                        state.forms.remove_overlay(pid);
                    }
                    state.dirty = true;
                    return;
                }
            }
            match btn_kind {
                forms::ButtonKind::Submit => {
                    let owner = forms::form_owner_for(&state.document.borrow(), control_id);
                    if let Some(form_id) = owner {
                        submit_form_for_state(state, form_id, Some(control_id));
                    }
                }
                forms::ButtonKind::Reset => {
                    let owner = forms::form_owner_for(&state.document.borrow(), control_id);
                    if let Some(form_id) = owner {
                        let canceled = state
                            .runtime
                            .as_mut()
                            .is_some_and(|rt| rt.dispatch_reset_isolated(form_id));
                        if !canceled {
                            forms::reset_form(&mut state.document.borrow_mut(), form_id);
                            state.document.borrow_mut().resolve(0.0);
                        }
                        state.dirty = true;
                    }
                }
                forms::ButtonKind::Button => {}
            }
        }
        forms::ControlKind::Label => {}
    }
}

fn activate_content_click(state: &mut BrowserLoopState, col: u16, row: u16) {
    if state.forms.open_select_id().is_some() {
        if let Some((select_id, opt_idx)) = state
            .last_screen
            .as_ref()
            .and_then(|screen| screen.select_popup_option_at(col, row))
        {
            commit_select_popup(state, select_id, opt_idx);
            return;
        }
        state.forms.close_select();
        state.dirty = true;
        return;
    }

    let (link_id, control_id, control_is_label) = {
        let Some(screen) = state.last_screen.as_ref() else {
            return;
        };
        let link = screen.link_at(col, row);
        let control = screen.control_at(col, row);
        let is_label = control.is_some_and(|cid| {
            forms::classify_control(&state.document.borrow(), cid)
                == Some(forms::ControlKind::Label)
        });
        (link, control, is_label)
    };

    if let Some(link_id) = link_id
        && (control_id.is_none() || control_is_label)
    {
        if state.forms.focused_text().is_some() {
            focus_control_or_node(state, None);
        }
        if let Some(chrome) = state.chrome.as_mut() {
            chrome.cancel_edit();
        }
        activate_link(state, link_id);
        state.dirty = true;
        return;
    }

    if let Some(control_id) = control_id {
        if let Some(chrome) = state.chrome.as_mut() {
            chrome.cancel_edit();
        }
        if is_video_node(&state.document.borrow(), control_id) {
            focus_control_or_node(state, Some(control_id));
            toggle_video_playback(state, false);
            return;
        }
        activate_control(state, control_id, Some((col, row)));
        state.dirty = true;
        return;
    }

    if state
        .last_screen
        .as_ref()
        .is_some_and(|screen| screen.button_contains(col, row))
    {
        let button_id = state
            .document
            .borrow()
            .query_selector("button")
            .ok()
            .flatten();
        if let Some(button_id) = button_id {
            activate_control(state, button_id, Some((col, row)));
        }
        state.dirty = true;
        return;
    }

    if state.forms.focused_text().is_some() {
        focus_control_or_node(state, None);
    }
}

fn is_video_node(document: &blitz_dom::BaseDocument, node_id: NodeId) -> bool {
    document
        .get_node(node_id)
        .and_then(|node| node.element_data())
        .is_some_and(|element| element.name.local == local_name!("video"))
}

fn toggle_video_playback(state: &mut BrowserLoopState, replay: bool) {
    if let Some(video) = state.streaming.video_playback.as_mut() {
        if replay {
            video.replay();
        } else {
            video.toggle();
        }
        state.dirty = true;
    }
}

fn focused_video_node(state: &BrowserLoopState) -> bool {
    let page = state.document.borrow();
    page.get_focussed_node_id()
        .is_some_and(|node_id| is_video_node(&page, node_id))
}

fn video_control_active(state: &BrowserLoopState) -> bool {
    focused_video_node(state)
        || state
            .streaming
            .video_playback
            .as_ref()
            .is_some_and(|video| video.active_control)
}

fn seek_video_by(state: &mut BrowserLoopState, delta_ms: i64) {
    if let Some(video) = state.streaming.video_playback.as_mut() {
        video.seek_by(delta_ms);
        state.dirty = true;
    }
}

fn bounds_for_state(state: &BrowserLoopState) -> Option<SelectionBounds> {
    state.last_screen.as_ref().and_then(|screen| {
        SelectionBounds::for_screen(
            screen.rows(),
            screen.content_cols(),
            state.chrome.is_some(),
        )
    })
}

fn handle_terminal_event(state: &mut BrowserLoopState, event: Event) -> bool {
    match event {
        Event::Resize(new_cols, new_rows) => {
            state.cols = new_cols.max(1);
            state.rows = new_rows.max(1);
            let content_rows = content_rows_for(state.rows, state.chrome.is_some());
            if let Some(stream) = state.streaming.active_stream.as_mut() {
                stream.set_terminal_size(state.cols, content_rows);
            }
            resize_for_terminal_mode(
                &mut state.document.borrow_mut(),
                state.cols,
                content_rows,
                &mut state.pending_viewport_relayout,
                state.history.is_some(),
            );
            if state.history.is_none() {
                state.status = format!("{}×{}", state.cols, state.rows);
            } else if state.streaming.page_has_painted
                && let Some(history) = state.history.as_ref()
            {
                state.status = page_label(&state.document, &history.current().location);
            }
            state.dirty = true;
        }
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('q' | 'Q'))
            {
                return true;
            }
            if key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('c' | 'C'))
            {
                handle_copy_shortcut(state);
                return false;
            }
            if state.chrome.as_ref().is_some_and(BrowserChrome::is_editing) {
                let action = state
                    .chrome
                    .as_mut()
                    .map_or(AddressBarAction::None, |chrome| chrome.handle_key(key));
                match action {
                    AddressBarAction::Submit(raw) => match resolve_address_input(&raw) {
                        Ok(location) => {
                            state.selection.clear();
                            navigate_to_location_progressive(state, location);
                        }
                        Err(err) => {
                            state.streaming.status_is_transient = false;
                            state.status = err;
                        }
                    },
                    AddressBarAction::Changed | AddressBarAction::Cancelled => {}
                    AddressBarAction::None => {}
                }
                state.dirty = true;
                return false;
            }
            if let Some(popup) = state.forms.select_popup() {
                match key.code {
                    KeyCode::Up => {
                        state.forms.step_select(&state.document.borrow(), -1);
                    }
                    KeyCode::Down => {
                        state.forms.step_select(&state.document.borrow(), 1);
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        commit_select_popup(state, popup.select_id, popup.highlighted_index);
                        return false;
                    }
                    KeyCode::Esc => {
                        state.forms.close_select();
                    }
                    _ => {}
                }
                state.dirty = true;
                return false;
            }
            if let Some(focused_text_id) = active_focused_text_id(state) {
                match key.code {
                    KeyCode::Tab => {
                        step_page_focus(state, true);
                        return false;
                    }
                    KeyCode::BackTab => {
                        step_page_focus(state, false);
                        return false;
                    }
                    _ => {}
                }
                let Some(forms::ControlKind::TextInput {
                    multiline,
                    readonly,
                    ..
                }) = forms::classify_control(&state.document.borrow(), focused_text_id)
                else {
                    return false;
                };
                let outcome = forms::apply_text_key(
                    &mut state.document.borrow_mut(),
                    focused_text_id,
                    key,
                    multiline,
                    readonly,
                );
                match outcome {
                    forms::TextEditOutcome::Edited => {
                        state.forms.mark_text_dirty(focused_text_id);
                        if let Some(runtime) = state.runtime.as_mut() {
                            runtime.dispatch_input_and_change_isolated(focused_text_id, true, false);
                            if runtime.take_dom_dirty() {
                                resolve_after_resource_change(
                                    &mut state.document.borrow_mut(),
                                    &mut state.pending_viewport_relayout,
                                );
                            }
                        } else {
                            state.document.borrow_mut().resolve(0.0);
                        }
                    }
                    forms::TextEditOutcome::SubmitRequested => {
                        flush_dirty_text_change(state, focused_text_id);
                        let owner =
                            forms::form_owner_for(&state.document.borrow(), focused_text_id);
                        if let Some(form_id) = owner {
                            submit_form_for_state(state, form_id, None);
                        }
                        return false;
                    }
                    forms::TextEditOutcome::BlurRequested => {
                        focus_control_or_node(state, None);
                        return false;
                    }
                    forms::TextEditOutcome::ReadOnlyBlocked => {
                        state.status = "Field is read-only".into();
                    }
                    forms::TextEditOutcome::Unchanged => {}
                }
                state.dirty = true;
                return false;
            }
            let content_rows = content_rows_for(state.rows, state.chrome.is_some());
            match key.code {
                KeyCode::Char('q') => return true,
                KeyCode::Esc => {
                    if close_top_overlay(state) {
                        return false;
                    }
                    if state.selection.is_active() {
                        state.selection.clear();
                        state.dirty = true;
                        return false;
                    }
                    return true;
                }
                KeyCode::Char('l' | 'L') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    sync_chrome_state(state);
                    if let Some(chrome) = state.chrome.as_mut() {
                        chrome.focus_address_bar();
                    }
                }
                KeyCode::Char('a' | 'A') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let full_range = {
                        let page = state.document.borrow();
                        renderer::document_full_text_range(&page, &mut state.render_cache)
                    }
                    .or_else(|| {
                        state
                            .last_screen
                            .as_ref()
                            .and_then(renderer::Screen::full_text_range)
                    });
                    if let Some((start, end)) = full_range {
                        state.selection.select_all(start, end);
                    }
                }
                KeyCode::Left | KeyCode::Right
                    if key.modifiers.contains(KeyModifiers::SHIFT)
                        && state.selection.has_anchor() =>
                {
                    if let Some(screen) = state.last_screen.as_ref() {
                        let page = state.document.borrow();
                        let forward = key.code == KeyCode::Right;
                        let by_word = key.modifiers.contains(KeyModifiers::CONTROL);
                        state.selection.step_focus_horizontal(
                            screen,
                            Some((&page, &mut state.render_cache)),
                            forward,
                            by_word,
                        );
                    }
                }
                KeyCode::Up | KeyCode::Down
                    if key.modifiers.contains(KeyModifiers::SHIFT)
                        && state.selection.has_anchor() =>
                {
                    state
                        .selection
                        .rebind_to_document(&state.document.borrow(), &mut state.render_cache);
                    let delta_rows = if key.code == KeyCode::Down { 1 } else { -1 };
                    let stepped = state.last_screen.as_ref().is_some_and(|screen| {
                        state.selection.step_focus_vertical(screen, delta_rows)
                    });
                    if !stepped {
                        let scroll_delta = if delta_rows > 0 { -40.0 } else { 40.0 };
                        scroll_preserving_drag_selection(state, None, scroll_delta);
                    }
                }
                KeyCode::Tab => {
                    step_page_focus(state, true);
                }
                KeyCode::Left | KeyCode::Right
                    if key.modifiers.is_empty() && video_control_active(state) =>
                {
                    seek_video_by(state, if key.code == KeyCode::Right { 5_000 } else { -5_000 });
                }
                KeyCode::BackTab => {
                    step_page_focus(state, false);
                }
                KeyCode::Char('v' | 'V') if key.modifiers.is_empty() => {
                    toggle_video_playback(state, false);
                }
                KeyCode::Char('R') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                    toggle_video_playback(state, true);
                }
                KeyCode::PageDown => {
                    let page_delta = -f64::from(content_rows.saturating_sub(2))
                        * f64::from(blitz_tui_browser::LINE_HEIGHT_PX);
                    scroll_preserving_drag_selection(state, None, page_delta);
                }
                KeyCode::PageUp => {
                    let page_delta = f64::from(content_rows.saturating_sub(2))
                        * f64::from(blitz_tui_browser::LINE_HEIGHT_PX);
                    scroll_preserving_drag_selection(state, None, page_delta);
                }
                KeyCode::Down => {
                    scroll_preserving_drag_selection(state, None, -40.0);
                }
                KeyCode::Up => {
                    scroll_preserving_drag_selection(state, None, 40.0);
                }
                KeyCode::Backspace | KeyCode::Char('b')
                    if key.modifiers.is_empty() || key.code == KeyCode::Backspace =>
                {
                    navigate_state_history(state, true, content_rows);
                }
                KeyCode::Char('f') if key.modifiers.is_empty() => {
                    navigate_state_history(state, false, content_rows);
                }
                KeyCode::Char('r') if key.modifiers.is_empty() => {
                    reload_state_page(state, content_rows);
                }
                KeyCode::Enter | KeyCode::Char(' ') => {
                    let focused_video = {
                        let page = state.document.borrow();
                        page.get_focussed_node_id()
                            .is_some_and(|id| is_video_node(&page, id))
                    };
                    if focused_video {
                        toggle_video_playback(state, false);
                        return false;
                    }
                    let focused_ctrl = {
                        let doc = state.document.borrow();
                        doc.get_focussed_node_id()
                            .filter(|id| forms::classify_control(&doc, *id).is_some())
                    };
                    if let Some(ctrl_id) = focused_ctrl {
                        activate_control(state, ctrl_id, None);
                    } else if let Some((id, _)) = focused_link(&state.document) {
                        activate_link(state, id);
                    } else if let Some(button_id) = focused_button_id(&state.document) {
                        activate_control(state, button_id, None);
                    }
                }
                KeyCode::Left if key.modifiers.contains(KeyModifiers::ALT) => {
                    navigate_state_history(state, true, content_rows);
                }
                KeyCode::Right if key.modifiers.contains(KeyModifiers::ALT) => {
                    navigate_state_history(state, false, content_rows);
                }
                KeyCode::Char('r' | 'R') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    reload_state_page(state, content_rows);
                }
                KeyCode::Char('b' | 'B') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    navigate_state_history(state, true, content_rows);
                }
                KeyCode::Char('f' | 'F') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    navigate_state_history(state, false, content_rows);
                }
                _ => {}
            }
            state.dirty = true;
        }
        Event::Mouse(mouse)
            if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && state.chrome.is_some()
                && mouse.row == 0 =>
        {
            state.selection.clear();
            handle_chrome_click(state, mouse.column);
            state.dirty = true;
        }
        Event::Mouse(mouse)
            if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                && state.last_screen.as_ref().is_some_and(|screen| {
                    screen.scrollbar_geometry().is_some_and(|geometry| {
                        mouse.column == geometry.column && geometry.contains_track_row(mouse.row)
                    })
                }) =>
        {
            if let Some(chrome) = state.chrome.as_mut() {
                chrome.cancel_edit();
            }
            if let Some(geometry) = state
                .last_screen
                .as_ref()
                .and_then(renderer::Screen::scrollbar_geometry)
            {
                if geometry.thumb_contains(mouse.row) {
                    state.scrollbar_drag = Some(mouse.row.saturating_sub(geometry.thumb_top));
                } else {
                    state.scrollbar_drag = None;
                    state.streaming.pending_fragment_scroll = None;
                                    set_page_scroll_position(
                        &state.document,
                        geometry.track_click_scroll(mouse.row, state.page_scroll_y.unwrap_or(0.0)),
                        &mut state.page_scroll_y,
                        &mut state.scroll_range_cache,
                        &mut state.render_cache,
                    );
                }
            }
            state.dirty = true;
        }
        Event::Mouse(mouse)
            if mouse.kind == MouseEventKind::Drag(MouseButton::Left)
                && state.scrollbar_drag.is_some() =>
        {
            if let (Some(offset), Some(geometry)) = (
                state.scrollbar_drag,
                state
                    .last_screen
                    .as_ref()
                    .and_then(renderer::Screen::scrollbar_geometry),
            ) {
                state.streaming.pending_fragment_scroll = None;
                            set_page_scroll_position(
                    &state.document,
                    geometry.drag_scroll(mouse.row, offset),
                    &mut state.page_scroll_y,
                    &mut state.scroll_range_cache,
                    &mut state.render_cache,
                );
            }
            state.dirty = true;
        }
        Event::Mouse(mouse)
            if mouse.kind == MouseEventKind::Up(MouseButton::Left)
                && state.scrollbar_drag.is_some() =>
        {
            state.scrollbar_drag = None;
        }
        Event::Mouse(mouse) if mouse.kind == MouseEventKind::Down(MouseButton::Left) => {
            if let Some(chrome) = state.chrome.as_mut() {
                chrome.cancel_edit();
            }
            let pos = CellPos::new(mouse.column, mouse.row);
            if let (Some(bounds), Some(screen)) =
                (bounds_for_state(state), state.last_screen.as_ref())
                && bounds.contains(pos)
            {
                let page = state.document.borrow();
                state.selection.begin_click(
                    pos,
                    bounds,
                    screen,
                    Some((&page, &mut state.render_cache)),
                    mouse.modifiers.contains(KeyModifiers::SHIFT),
                );
                state.dirty = true;
            } else {
                state.selection.clear();
                state.dirty = true;
            }
        }
        Event::Mouse(mouse)
            if mouse.kind == MouseEventKind::Drag(MouseButton::Left)
                && state.selection.is_dragging() =>
        {
            if let Some(bounds) = bounds_for_state(state) {
                if mouse.row > bounds.max_row {
                    scroll_or_queue(state, -40.0);
                    state.pending_selection_refresh = true;
                } else if mouse.row < bounds.min_row {
                    scroll_or_queue(state, 40.0);
                    state.pending_selection_refresh = true;
                }
                if let Some(screen) = state.last_screen.as_ref() {
                    let page = state.document.borrow();
                    state.selection.update_drag_with_document(
                        CellPos::new(mouse.column, mouse.row),
                        bounds,
                        screen,
                        Some((&page, &mut state.render_cache)),
                    );
                }
                state.dirty = true;
            }
        }
        Event::Mouse(mouse)
            if mouse.kind == MouseEventKind::Up(MouseButton::Left)
                && state.selection.is_dragging() =>
        {
            if state.pending_selection_refresh && state.streaming.page_has_painted {
                let content_rows = content_rows_for(state.rows, state.chrome.is_some());
                let mut screen = render_state_screen(state, content_rows);
                state
                    .selection
                    .rebind_to_document(&state.document.borrow(), &mut state.render_cache);
                flush_pending_selection_refresh(state, &screen);
                state.selection.apply_to_screen(&mut screen);
                state.last_screen = Some(screen);
            }
            let was_selection_gesture = state.selection.end_drag();
            state.dirty = true;
            if !was_selection_gesture && !mouse.modifiers.contains(KeyModifiers::SHIFT) {
                activate_content_click(state, mouse.column, mouse.row);
            }
        }
        Event::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollDown => {
            scroll_preserving_drag_selection(
                state,
                Some(CellPos::new(mouse.column, mouse.row)),
                -80.0,
            );
        }
        Event::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollUp => {
            scroll_preserving_drag_selection(
                state,
                Some(CellPos::new(mouse.column, mouse.row)),
                80.0,
            );
        }
        _ => {}
    }
    false
}

#[cfg(test)]
fn resize_for_terminal(
    document: &mut HtmlDocument,
    cols: u16,
    rows: u16,
    pending_viewport_relayout: &mut bool,
) {
    resize_for_terminal_mode(document, cols, rows, pending_viewport_relayout, false);
}

fn resize_for_terminal_mode(
    document: &mut HtmlDocument,
    cols: u16,
    rows: u16,
    pending_viewport_relayout: &mut bool,
    reserve_reader_gutter: bool,
) {
    document.set_viewport(if reserve_reader_gutter {
        blitz_tui_browser::viewport_for_reader_terminal(cols, rows)
    } else {
        blitz_tui_browser::viewport_for_terminal(cols, rows)
    });
    *pending_viewport_relayout = true;
    resolve_viewport_relayout(document, pending_viewport_relayout);
    if let Some(focused) = document.get_focussed_node_id() {
        forms::clamp_text_scroll_for_node(document, focused);
    }
}

fn clear_stale_table_row_children(document: &HtmlDocument) {
    let table_rows = document
        .tree()
        .iter()
        .filter_map(|(row_id, node)| {
            let is_table_row = node
                .element_data()
                .is_some_and(|element| element.name.local == local_name!("tr"));
            if !is_table_row {
                return None;
            }
            let mut parent_id = node.parent;
            while let Some(parent_id_value) = parent_id {
                let parent = document.get_node(parent_id_value)?;
                let is_table = parent
                    .element_data()
                    .is_some_and(|element| element.name.local == local_name!("table"));
                if is_table {
                    let display = document.resolved_style_value(parent_id_value, "display");
                    return is_table_display(&display).then_some(row_id);
                }
                parent_id = parent.parent;
            }
            None
        })
        .collect::<Vec<_>>();
    for id in table_rows {
        if let Some(node) = document.get_node(id) {
            node.layout_children.borrow_mut().take();
        }
    }
}

fn is_table_display(display: &str) -> bool {
    matches!(display, "table" | "inline table" | "inline-table")
}

fn flow_table_rows_need_rebuild(document: &HtmlDocument) -> bool {
    document.tree().iter().any(|(_, node)| {
        let is_unbuilt_row = node
            .element_data()
            .is_some_and(|element| element.name.local == local_name!("tr"))
            && node.layout_children.borrow().is_none();
        if !is_unbuilt_row {
            return false;
        }

        let mut parent_id = node.parent;
        while let Some(parent_id_value) = parent_id {
            let Some(parent) = document.get_node(parent_id_value) else {
                return false;
            };
            if parent
                .element_data()
                .is_some_and(|element| element.name.local == local_name!("table"))
            {
                let display = document.resolved_style_value(parent_id_value, "display");
                return !is_table_display(&display) && display != "none";
            }
            parent_id = parent.parent;
        }
        false
    })
}

fn resolve_after_resource_change(
    document: &mut HtmlDocument,
    pending_viewport_relayout: &mut bool,
) {
    if *pending_viewport_relayout {
        resolve_viewport_relayout(document, pending_viewport_relayout);
    } else {
        document.resolve(0.0);
    }
}

fn resolve_viewport_relayout(document: &mut HtmlDocument, pending_viewport_relayout: &mut bool) {
    document.handle_messages();
    if document.try_root_element().is_none() || document.has_pending_critical_resources() {
        *pending_viewport_relayout = true;
        return;
    }
    {
        let _ = document.stylist_device();
    }
    document.resolve_stylist(0.0);
    clear_stale_table_row_children(document);
    let rebuild_flow_table_rows = flow_table_rows_need_rebuild(document);
    let was_incremental = document.incremental_layout();
    if rebuild_flow_table_rows {
        document.set_incremental_layout(false);
    }
    document.resolve(0.0);
    if rebuild_flow_table_rows {
        document.set_incremental_layout(was_incremental);
    }
    *pending_viewport_relayout = document.has_pending_critical_resources();
}

fn parse_target() -> anyhow::Result<Option<PageLocation>> {
    let args = env::args_os().skip(1).collect::<Vec<_>>();
    if args.len() > 1 {
        anyhow::bail!("usage: blitz-tui-browser [PATH|HTTP_URL]");
    }
    let Some(argument) = args.first() else {
        return Ok(None);
    };
    if let Some(text) = argument.to_str()
        && let Ok(url) = blitz_traits::net::Url::parse(text)
        && matches!(url.scheme(), "http" | "https")
    {
        return PageLocation::from_url(url).map(Some);
    }
    PageLocation::from_path(Path::new(argument)).map(Some)
}

fn resolve_local_video_path(
    location: &PageLocation,
    src: &str,
) -> anyhow::Result<std::path::PathBuf> {
    anyhow::ensure!(
        location.url.scheme() == "file" && location.resource_root.is_some(),
        "video playback is limited to files beside a local page"
    );
    let url = location.url.join(src.trim())?;
    anyhow::ensure!(
        url.scheme() == "file",
        "video source must be a local file URL"
    );
    let requested = url
        .to_file_path()
        .map_err(|_| anyhow::anyhow!("video source is not a local file path"))?;
    let root = location
        .resource_root
        .as_ref()
        .expect("checked above")
        .canonicalize()?;
    let path = requested.canonicalize()?;
    anyhow::ensure!(
        path.starts_with(&root),
        "video source is outside the local page directory"
    );
    anyhow::ensure!(path.is_file(), "video source is not a file");
    Ok(path)
}

fn page_label(document: &SharedDocument, location: &PageLocation) -> String {
    let title = {
        let page = document.borrow();
        page.query_selector("title")
            .ok()
            .flatten()
            .and_then(|id| page.get_node(id))
            .map(|node| node.text_content())
            .unwrap_or_default()
    };
    let label = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if !label.is_empty() {
        label.chars().take(28).collect()
    } else {
        location
            .url
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .filter(|segment| !segment.is_empty())
            .unwrap_or_else(|| location.url.host_str().unwrap_or("saved page"))
            .chars()
            .take(28)
            .collect()
    }
}

fn focused_link(document: &SharedDocument) -> Option<(blitz_dom::NodeId, String)> {
    let document = document.borrow();
    let id = document.get_focussed_node_id()?;
    let node = document.get_node(id)?;
    let element = node.element_data()?;
    (element.is_link()).then(|| {
        (
            id,
            element
                .attr(local_name!("href"))
                .unwrap_or_default()
                .to_owned(),
        )
    })
}

fn follow_link_progressive(
    link_id: blitz_dom::NodeId,
    history: &mut Option<BrowserHistory>,
    document: &SharedDocument,
    page_scroll_y: &mut Option<f64>,
    scroll_range_cache: &mut ScrollRangeCache,
    render_cache: &mut renderer::RenderCache,
    streaming: &mut StreamingState,
    cols: u16,
    rows: u16,
) -> String {
    let Some(current_history) = history.as_ref() else {
        return "Links are disabled on the bundled demo".into();
    };
    let href = {
        let page = document.borrow();
        page.get_node(link_id)
            .and_then(|node| node.attr(local_name!("href")))
            .map(str::to_owned)
    };
    let Some(href) = href else {
        return "Link has no destination".into();
    };
    match current_history.current().location.resolve_link(&href) {
        LinkTarget::Page(location) if location.resource_root.is_none() => {
            streaming.status_is_transient = false;
            match streaming.start_http_navigation(location.clone(), NavigationKind::FollowLink, None)
            {
                Ok(()) => loading_status_label(&location),
                Err(error) => format!("Could not open page: {error}"),
            }
        }
        LinkTarget::Page(_) => {
            streaming.reset_for_synchronous_document();
            follow_link(
                link_id,
                history,
                document,
                page_scroll_y,
                scroll_range_cache,
                render_cache,
                cols,
                rows,
            )
        }
        LinkTarget::Fragment(_) => {
            streaming.pending_fragment_scroll = None;
            follow_link(
                link_id,
                history,
                document,
                page_scroll_y,
                scroll_range_cache,
                render_cache,
                cols,
                rows,
            )
        }
        LinkTarget::Blocked => follow_link(
            link_id,
            history,
            document,
            page_scroll_y,
            scroll_range_cache,
            render_cache,
            cols,
            rows,
        ),
    }
}

fn navigate_history_progressive(
    history: &mut Option<BrowserHistory>,
    document: &SharedDocument,
    page_scroll_y: &mut Option<f64>,
    scroll_range_cache: &mut ScrollRangeCache,
    render_cache: &mut renderer::RenderCache,
    streaming: &mut StreamingState,
    backward: bool,
    cols: u16,
    rows: u16,
) -> String {
    let Some(history_ref) = history.as_mut() else {
        return "History is empty".into();
    };
    save_scroll_position(history_ref.current_mut(), document, *page_scroll_y);
    let from_location = history_ref.current().location.clone();
    let entry = if backward {
        history_ref.back()
    } else {
        history_ref.forward()
    }
    .cloned();
    let Some(entry) = entry else {
        return if backward {
            "No previous page"
        } else {
            "No next page"
        }
        .into();
    };
    if same_document_without_fragment(&from_location, &entry.location) {
        restore_scroll_in_place(
            document,
            entry.scroll_y,
            &entry.scroll_nodes,
            page_scroll_y,
            scroll_range_cache,
            render_cache,
        );
        return page_label(document, &entry.location);
    }
    if entry.location.resource_root.is_none() {
        streaming.status_is_transient = false;
        return match streaming.start_http_navigation(
            entry.location.clone(),
            NavigationKind::History { backward },
            Some((entry.scroll_y, entry.scroll_nodes)),
        ) {
            Ok(()) => loading_status_label(&entry.location),
            Err(error) => {
                if backward {
                    history_ref.forward();
                } else {
                    history_ref.back();
                }
                format!("Could not restore page: {error}")
            }
        };
    }

    // Revert the history cursor temporarily so `navigate_history` handles the
    // synchronous local page transition uniformly.
    if backward {
        history_ref.forward();
    } else {
        history_ref.back();
    }
    streaming.reset_for_synchronous_document();
    navigate_history(
        history,
        document,
        page_scroll_y,
        scroll_range_cache,
        render_cache,
        backward,
        cols,
        rows,
    )
}

fn reload_current_progressive(
    history: &Option<BrowserHistory>,
    document: &SharedDocument,
    page_scroll_y: Option<f64>,
    streaming: &mut StreamingState,
    cols: u16,
    rows: u16,
) -> String {
    let Some(history_ref) = history.as_ref() else {
        return "Reload is for saved pages and URLs".into();
    };
    let location = history_ref.current().location.clone();
    let scroll = current_scroll_position(document, page_scroll_y);
    if location.resource_root.is_none() {
        streaming.status_is_transient = false;
        return match streaming.start_http_navigation(
            location.clone(),
            NavigationKind::Reload,
            Some(scroll),
        ) {
            Ok(()) => loading_status_label(&location),
            Err(error) => format!("Could not reload page: {error}"),
        };
    }
    streaming.reset_for_synchronous_document();
    reload_current(history, document, page_scroll_y, cols, rows)
}

fn follow_link(
    link_id: blitz_dom::NodeId,
    history: &mut Option<BrowserHistory>,
    document: &SharedDocument,
    page_scroll_y: &mut Option<f64>,
    scroll_range_cache: &mut ScrollRangeCache,
    render_cache: &mut renderer::RenderCache,
    cols: u16,
    rows: u16,
) -> String {
    let Some(history) = history.as_mut() else {
        return "Links are disabled on the bundled demo".into();
    };
    let href = {
        let page = document.borrow();
        page.get_node(link_id)
            .and_then(|node| node.attr(local_name!("href")))
            .map(str::to_owned)
    };
    let Some(href) = href else {
        return "Link has no destination".into();
    };
    let target = history.current().location.resolve_link(&href);
    match target {
        LinkTarget::Fragment(fragment) => {
            let previous_scroll = current_scroll_position(document, *page_scroll_y);
            if scroll_to_fragment(document, &fragment) {
                let mut location = history.current().location.clone();
                location.url.set_fragment(Some(&fragment));
                let entry = history.current_mut();
                (entry.scroll_y, entry.scroll_nodes) = previous_scroll;
                history.navigate(location);
                sync_reader_scroll_from_viewport(
                    document,
                    page_scroll_y,
                    scroll_range_cache,
                    render_cache,
                );
                save_scroll_position(history.current_mut(), document, *page_scroll_y);
                format!("#{fragment}")
            } else {
                "Section not found".into()
            }
        }
        LinkTarget::Blocked => "Only saved or HTTP(S) links can be opened".into(),
        LinkTarget::Page(location) => match load_location_with_final_url(&location, cols, rows) {
            Ok((opened, effective_location)) => {
                save_scroll_position(history.current_mut(), document, *page_scroll_y);
                history.navigate(effective_location.clone());
                *document.borrow_mut() = opened;
                *page_scroll_y = Some(0.0);
                if let Some(fragment) = effective_location
                    .url
                    .fragment()
                    .filter(|fragment| !fragment.is_empty())
                    && scroll_to_fragment(document, fragment)
                {
                    sync_reader_scroll_from_viewport(
                        document,
                        page_scroll_y,
                        scroll_range_cache,
                        render_cache,
                    );
                    save_scroll_position(history.current_mut(), document, *page_scroll_y);
                }
                page_label(document, &effective_location)
            }
            Err(error) => format!("Could not open saved page: {}", error.root_cause()),
        },
    }
}

fn navigate_history(
    history: &mut Option<BrowserHistory>,
    document: &SharedDocument,
    page_scroll_y: &mut Option<f64>,
    scroll_range_cache: &mut ScrollRangeCache,
    render_cache: &mut renderer::RenderCache,
    backward: bool,
    cols: u16,
    rows: u16,
) -> String {
    let Some(history) = history.as_mut() else {
        return "History is empty".into();
    };
    save_scroll_position(history.current_mut(), document, *page_scroll_y);
    let from_location = history.current().location.clone();
    let entry = if backward {
        history.back()
    } else {
        history.forward()
    }
    .cloned();
    let Some(entry) = entry else {
        return if backward {
            "No previous page"
        } else {
            "No next page"
        }
        .into();
    };
    if same_document_without_fragment(&from_location, &entry.location) {
        restore_scroll_in_place(
            document,
            entry.scroll_y,
            &entry.scroll_nodes,
            page_scroll_y,
            scroll_range_cache,
            render_cache,
        );
        return page_label(document, &entry.location);
    }
    match load_location_with_final_url(&entry.location, cols, rows) {
        Ok((opened, effective_location)) => {
            let restored = restore_scroll(opened, entry.scroll_y, &entry.scroll_nodes);
            *document.borrow_mut() = restored;
            history.current_mut().location = effective_location.clone();
            *page_scroll_y = Some(entry.scroll_y);
            scroll_range_cache.refresh(&document.borrow());
            render_cache.invalidate_positions();
            page_label(document, &effective_location)
        }
        Err(error) => {
            if backward {
                history.forward();
            } else {
                history.back();
            }
            format!("Could not restore page: {}", error.root_cause())
        }
    }
}

fn reload_current(
    history: &Option<BrowserHistory>,
    document: &SharedDocument,
    page_scroll_y: Option<f64>,
    cols: u16,
    rows: u16,
) -> String {
    let Some(history) = history.as_ref() else {
        return "Reload is for saved pages and URLs".into();
    };
    let location = history.current().location.clone();
    let (scroll_y, scroll_nodes) = current_scroll_position(document, page_scroll_y);
    match load_location(&location, cols, rows) {
        Ok(opened) => {
            *document.borrow_mut() = restore_scroll(opened, scroll_y, &scroll_nodes);
            page_label(document, &location)
        }
        Err(error) => format!("Could not reload page: {}", error.root_cause()),
    }
}

fn restore_scroll(
    mut document: blitz_html::HtmlDocument,
    _scroll_y: f64,
    scroll_nodes: &[(u64, f64)],
) -> blitz_html::HtmlDocument {
    for &(raw_id, y) in scroll_nodes {
        let id = NodeId::from_u64(raw_id);
        if document
            .get_node(id)
            .is_some_and(|node| node.try_layout_data().is_some() && node.is_scroll_container())
        {
            document.scroll_to(id, 0.0, y, ScrollBehavior::Instant);
        }
    }
    document.resolve(0.0);
    document
}

fn same_document_without_fragment(left: &PageLocation, right: &PageLocation) -> bool {
    if left.resource_root != right.resource_root {
        return false;
    }
    let mut left_url = left.url.clone();
    let mut right_url = right.url.clone();
    left_url.set_fragment(None);
    right_url.set_fragment(None);
    left_url == right_url
}

fn sync_reader_scroll_from_viewport(
    document: &SharedDocument,
    page_scroll_y: &mut Option<f64>,
    scroll_range_cache: &mut ScrollRangeCache,
    render_cache: &mut renderer::RenderCache,
) {
    let target_y = {
        let page = document.borrow();
        scroll_range_cache.refresh(&page);
        page.viewport_scroll()
            .y
            .clamp(0.0, scroll_range_cache.range())
    };
    {
        // The reader paints document scrolling with its own offset. Return
        // Blitz's root viewport to zero so layout_position does not apply the
        // same fragment scroll a second time.
        let mut page = document.borrow_mut();
        let viewport_y = page.viewport_scroll().y;
        page.scroll_viewport_by(0.0, viewport_y);
        page.resolve(0.0);
    }
    *page_scroll_y = Some(target_y);
    let page = document.borrow();
    scroll_range_cache.refresh(&page);
    render_cache.invalidate_positions();
    render_cache.note_scroll(&page);
    scroll_range_cache.note_scroll(&page);
}

fn restore_scroll_in_place(
    document: &SharedDocument,
    scroll_y: f64,
    scroll_nodes: &[(u64, f64)],
    page_scroll_y: &mut Option<f64>,
    scroll_range_cache: &mut ScrollRangeCache,
    render_cache: &mut renderer::RenderCache,
) {
    let nested_scrollers = {
        let page = document.borrow();
        let root_id = page.root_element().id;
        let body_id = page.query_selector("body").ok().flatten();
        page.tree()
            .iter()
            .filter_map(|(id, node)| {
                (id != root_id
                    && Some(id) != body_id
                    && node.try_layout_data().is_some()
                    && node.is_scroll_container())
                .then_some(id)
            })
            .collect::<Vec<_>>()
    };
    {
        let mut page = document.borrow_mut();
        for id in nested_scrollers {
            page.scroll_to(id, 0.0, 0.0, ScrollBehavior::Instant);
        }
        for &(raw_id, y) in scroll_nodes {
            let id = NodeId::from_u64(raw_id);
            if page
                .get_node(id)
                .is_some_and(|node| node.try_layout_data().is_some() && node.is_scroll_container())
            {
                page.scroll_to(id, 0.0, y, ScrollBehavior::Instant);
            }
        }
        page.resolve(0.0);
        scroll_range_cache.refresh(&page);
        let viewport_y = page.viewport_scroll().y;
        page.scroll_viewport_by(0.0, viewport_y);
        page.resolve(0.0);
    }
    let page = document.borrow();
    scroll_range_cache.refresh(&page);
    *page_scroll_y = Some(scroll_y.clamp(0.0, scroll_range_cache.range()));
    render_cache.invalidate_positions();
    render_cache.note_scroll(&page);
    scroll_range_cache.note_scroll(&page);
}

fn current_scroll_position(
    document: &SharedDocument,
    page_scroll_y: Option<f64>,
) -> (f64, Vec<(u64, f64)>) {
    let page = document.borrow();
    let nested = page
        .tree()
        .iter()
        .filter_map(|(id, node)| {
            if node.try_layout_data().is_none() || !node.is_scroll_container() {
                return None;
            }
            let offset = node.scroll_offset().y;
            (offset.abs() > 0.5).then_some((id.as_u64(), offset))
        })
        .collect();
    (
        page_scroll_y.unwrap_or_else(|| page.viewport_scroll().y),
        nested,
    )
}

fn save_scroll_position(
    entry: &mut blitz_tui_browser::reader::HistoryEntry,
    document: &SharedDocument,
    page_scroll_y: Option<f64>,
) {
    (entry.scroll_y, entry.scroll_nodes) = current_scroll_position(document, page_scroll_y);
}

fn scroll_reading_by(
    document: &SharedDocument,
    content_delta: f64,
    page_scroll_y: &mut Option<f64>,
    scroll_target: Option<NodeId>,
    scroll_range_cache: &mut ScrollRangeCache,
    render_cache: &mut renderer::RenderCache,
) {
    if let Some(target) = scroll_target {
        document
            .borrow_mut()
            .scroll_node_by(target, 0.0, content_delta);
        render_cache.invalidate_positions();
    } else if let Some(scroll_y) = page_scroll_y.as_mut() {
        let page = document.borrow();
        scroll_range_cache.refresh(&page);
        *scroll_y = (*scroll_y - content_delta).clamp(0.0, scroll_range_cache.range());
    } else {
        document.borrow_mut().scroll_viewport_by(0.0, content_delta);
    }
    let page = document.borrow();
    render_cache.note_scroll(&page);
    scroll_range_cache.note_scroll(&page);
}

fn set_page_scroll_position(
    document: &SharedDocument,
    target: f64,
    page_scroll_y: &mut Option<f64>,
    scroll_range_cache: &mut ScrollRangeCache,
    render_cache: &mut renderer::RenderCache,
) {
    if let Some(scroll_y) = page_scroll_y.as_mut() {
        let page = document.borrow();
        scroll_range_cache.refresh(&page);
        *scroll_y = target.clamp(0.0, scroll_range_cache.range());
        render_cache.note_scroll(&page);
        scroll_range_cache.note_scroll(&page);
    }
}

#[cfg(test)]
fn page_scroll_range(document: &SharedDocument) -> f64 {
    page_scroll_range_for(&document.borrow())
}

fn page_scroll_range_for(document: &HtmlDocument) -> f64 {
    let page = document;
    let Some(root_element) = page.try_root_element() else {
        return 0.0;
    };
    let scale = page.viewport().scale() as f64;
    let viewport_height = page.viewport().window_size.1 as f64 / scale;
    let root_id = root_element.id;
    let root_height = page
        .get_node(root_id)
        .map(|root| f64::from(root.scroll_height()))
        .unwrap_or(0.0);
    let body_id = page.query_selector("body").ok().flatten();
    let body_height = body_id
        .and_then(|body_id| page.get_node(body_id))
        .map(|body| f64::from(body.scroll_height()))
        .unwrap_or(0.0);
    let native_height = root_height.max(body_height);
    let mut document_height = native_height;

    // Taffy retains the full overflow extent for an absolutely positioned
    // box, but does not always propagate that extent to the document root
    // (for example, a fixed-height absolute wrapper with a taller article).
    // Inspect only out-of-flow boxes attached directly to the document's
    // scrolling roots; their cached subtree extent covers all in-flow content
    // beneath them. Fixed boxes and nested scroll containers stay out of the
    // document range.
    for (id, node) in page.tree().iter() {
        if node.element_data().is_none() || node.try_layout_data().is_none() {
            continue;
        }
        let containing_block = node.containing_block();
        if containing_block == node.layout_parent.get()
            || !containing_block.is_some_and(|id| id == root_id || Some(id) == body_id)
        {
            continue;
        }
        if page.resolved_style_value(id, "position") == "fixed" {
            continue;
        }

        let overflow_y = page.resolved_style_value(id, "overflow-y");
        let node_height = if matches!(overflow_y.as_str(), "hidden" | "clip" | "auto" | "scroll") {
            f64::from(node.final_layout().size.height)
        } else {
            f64::from(node.scroll_height())
        };
        let Some((_, top)) = layout_position(page, id) else {
            continue;
        };
        document_height = document_height.max(f64::from(top) + node_height);
    }

    // CSSOM View assigns document scrolling to the root element in standards
    // mode and to body in quirks mode. Taking the larger available scrolling
    // area handles both modes and pages that expose only one box. These native
    // extents account for ordinary flow, while the small out-of-flow pass
    // above covers document-level positioned overflow omitted by Taffy.
    (document_height - viewport_height).max(0.0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScrollRangeKey {
    geometry_generation: u64,
    stylesheet_generation: u64,
    root_address: usize,
    viewport_width: u32,
    viewport_height: u32,
    scale_bits: u64,
}

impl ScrollRangeKey {
    fn for_document(document: &HtmlDocument) -> Self {
        Self {
            geometry_generation: document.tree().geometry_generation(),
            stylesheet_generation: document.stylesheet_generation(),
            root_address: std::ptr::from_ref(document.root_node()) as usize,
            viewport_width: document.viewport().window_size.0,
            viewport_height: document.viewport().window_size.1,
            scale_bits: (document.viewport().scale() as f64).to_bits(),
        }
    }
}

#[derive(Default)]
struct ScrollRangeCache {
    key: Option<ScrollRangeKey>,
    range: f64,
    #[cfg(test)]
    rebuild_count: usize,
}

impl ScrollRangeCache {
    fn refresh(&mut self, document: &HtmlDocument) {
        let key = ScrollRangeKey::for_document(document);
        if self.key == Some(key) {
            return;
        }
        self.range = page_scroll_range_for(document);
        self.key = Some(key);
        #[cfg(test)]
        {
            self.rebuild_count += 1;
        }
    }

    fn range(&self) -> f64 {
        self.range
    }

    fn note_scroll(&mut self, document: &HtmlDocument) {
        if let Some(key) = self.key.as_mut() {
            key.geometry_generation = document.tree().geometry_generation();
        }
    }
}

fn scroll_to_fragment(document: &SharedDocument, fragment: &str) -> bool {
    let decoded = decode_fragment_identifier(fragment);
    let (target_id, nested_scrollers) = {
        let page = document.borrow();
        let target_id = page.get_fragment_target(&decoded);
        let root_id = page.root_element().id;
        let body_id = page.query_selector("body").ok().flatten();
        let mut nested_scrollers = Vec::new();
        let mut current = target_id
            .and_then(|id| page.get_node(id))
            .and_then(|node| node.parent);
        while let Some(id) = current {
            let Some(node) = page.get_node(id) else {
                break;
            };
            if id != root_id && Some(id) != body_id && node.is_scroll_container() {
                nested_scrollers.push(id);
            }
            current = node.parent;
        }
        (target_id, nested_scrollers)
    };

    let mut page = document.borrow_mut();
    if target_id.is_some() {
        for scroller_id in nested_scrollers {
            let Some(target_id) = target_id else {
                break;
            };
            let Some(target) = page.get_node(target_id) else {
                break;
            };
            let Some(scroller) = page.get_node(scroller_id) else {
                continue;
            };
            let target_y = f64::from(target.absolute_position(0.0, 0.0).y);
            let target_height = f64::from(target.final_layout().size.height);
            let scroller_y = f64::from(scroller.absolute_position(0.0, 0.0).y);
            let scroll_offset = scroller.scroll_offset().y;
            let target_in_content = target_y - scroller_y + scroll_offset;
            let viewport_height = f64::from(scroller.client_height());
            let current_offset = scroll_offset;
            let target_end = target_in_content + target_height;
            let desired_offset = if target_in_content < current_offset {
                target_in_content
            } else if target_end > current_offset + viewport_height {
                target_end - viewport_height
            } else {
                current_offset
            };
            let maximum = (f64::from(scroller.scroll_height()) - viewport_height).max(0.0);
            page.scroll_to(
                scroller_id,
                0.0,
                desired_offset.clamp(0.0, maximum),
                ScrollBehavior::Instant,
            );
            page.resolve(0.0);
        }
    }
    let found = page.scroll_to_fragment(fragment);
    page.resolve(0.0);
    found
}

fn apply_pending_fragment_scroll(state: &mut BrowserLoopState, layout_settled: bool) {
    if state.streaming.pending_scroll_restore.is_some() {
        state.streaming.pending_fragment_scroll = None;
        return;
    }
    let Some(pending) = state.streaming.pending_fragment_scroll.as_ref() else {
        return;
    };
    if pending.applied && !layout_settled {
        return;
    }
    let fragment = pending.fragment.clone();
    let decoded = decode_fragment_identifier(&fragment);
    let target_exists = {
        let page = state.document.borrow();
        page.get_fragment_target(&decoded).is_some()
    };
    if !target_exists {
        if layout_settled {
            state.streaming.pending_fragment_scroll = None;
        }
        return;
    }
    if !scroll_to_fragment(&state.document, &fragment) {
        if layout_settled {
            state.streaming.pending_fragment_scroll = None;
        }
        return;
    }
    sync_reader_scroll_from_viewport(
        &state.document,
        &mut state.page_scroll_y,
        &mut state.scroll_range_cache,
        &mut state.render_cache,
    );
    if let Some(history) = state.history.as_mut() {
        save_scroll_position(
            history.current_mut(),
            &state.document,
            state.page_scroll_y,
        );
    }
    if layout_settled {
        state.streaming.pending_fragment_scroll = None;
    } else if let Some(pending) = state.streaming.pending_fragment_scroll.as_mut() {
        pending.applied = true;
    }
    state.dirty = true;
}

fn decode_fragment_identifier(fragment: &str) -> String {
    fn hex_value(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let bytes = fragment.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
            {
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

fn reveal_focused(document: &SharedDocument, page_scroll_y: &mut Option<f64>) {
    let target = {
        let page = document.borrow();
        page.get_focussed_node_id().and_then(|id| {
            let node = page.get_node(id)?;
            let mut scroll_target = id;
            let mut height = node.final_layout().size.height;
            if height <= 0.0
                && let Some(containing_block_id) = node.containing_block()
                && let Some(containing_block) = page.get_node(containing_block_id)
                && containing_block.final_layout().size.height > 0.0
            {
                scroll_target = containing_block_id;
                height = containing_block.final_layout().size.height;
            }
            let (_, y) = layout_position(&page, id)?;
            Some((scroll_target, f64::from(y), f64::from(height)))
        })
    };
    if let Some((id, y, height)) = target {
        if let Some(scroll_y) = page_scroll_y.as_mut() {
            let page = document.borrow();
            let scale = page.viewport().scale() as f64;
            let viewport_height = page.viewport().window_size.1 as f64 / scale;
            if y < *scroll_y {
                *scroll_y = y.max(0.0);
            } else if y + height > *scroll_y + viewport_height {
                *scroll_y = (y + height - viewport_height).max(0.0);
            }
        } else {
            document.borrow_mut().scroll_into_view(
                id,
                ScrollBehavior::Instant,
                ScrollLogicalPosition::Nearest,
                ScrollLogicalPosition::Nearest,
            );
            document.borrow_mut().resolve(0.0);
        }
    }
}

fn attach_page_runtime(document: &SharedDocument, location: &PageLocation) -> Option<PageRuntime> {
    let mut runtime =
        PageRuntime::new_for_page(document.clone(), &location.url, location.resource_root.as_deref())
            .ok()?;
    if runtime.take_dom_dirty() {
        document.borrow_mut().resolve(0.0);
    }
    Some(runtime)
}

fn sync_page_runtime(state: &mut BrowserLoopState) {
    let Some(location) = state
        .history
        .as_ref()
        .map(|history| history.current().location.clone())
    else {
        return;
    };
    if state.streaming.inflight.is_some() || state.streaming.active_stream.is_some() {
        return;
    }
    let (current_doc_id, has_root, has_pending_critical) = {
        let doc = state.document.borrow();
        (
            doc.id(),
            doc.try_root_element().is_some(),
            doc.has_pending_critical_resources(),
        )
    };
    if !has_root || has_pending_critical || state.runtime_document_id == Some(current_doc_id) {
        return;
    }
    // Always tear down the departing page's V8 isolate before constructing the next one
    // on the same thread so V8's isolate stack unwinds in strict LIFO order.
    state.runtime = None;
    state.runtime_document_id = None;
    state.runtime = attach_page_runtime(&state.document, &location);
    state.runtime_document_id = Some(current_doc_id);
    state.scroll_range_cache.refresh(&state.document.borrow());
    if state.streaming.status_is_transient && state.streaming.page_has_painted {
        state.status = page_label(&state.document, &location);
    }
    state.dirty = true;
}

fn poll_page_runtime(state: &mut BrowserLoopState) {
    let Some(runtime) = state.runtime.as_mut() else {
        return;
    };
    if runtime.poll() {
        resolve_after_resource_change(
            &mut state.document.borrow_mut(),
            &mut state.pending_viewport_relayout,
        );
        if state.streaming.inflight.is_none()
            && state.streaming.page_has_painted
            && let Some(history) = state.history.as_ref()
        {
            state.status = page_label(&state.document, &history.current().location);
        }
        state.dirty = true;
    }
}

fn activate_link(state: &mut BrowserLoopState, link_id: blitz_dom::NodeId) {
    if state.history.is_some()
        && let Some(runtime) = state.runtime.as_mut()
    {
        let canceled = runtime.dispatch_click_isolated(link_id);
        if runtime.take_dom_dirty() {
            resolve_after_resource_change(
                &mut state.document.borrow_mut(),
                &mut state.pending_viewport_relayout,
            );
            state.dirty = true;
        }
        if canceled {
            if let Some(history) = state.history.as_ref() {
                state.status = page_label(&state.document, &history.current().location);
            }
            return;
        }
    }
    state.selection.clear();
    let before_doc_id = state.document.borrow().id();
    let content_rows = content_rows_for(state.rows, state.chrome.is_some());
    state.status = follow_link_progressive(
        link_id,
        &mut state.history,
        &state.document,
        &mut state.page_scroll_y,
        &mut state.scroll_range_cache,
        &mut state.render_cache,
        &mut state.streaming,
        state.cols,
        content_rows,
    );
    if state.document.borrow().id() != before_doc_id {
        state.forms.reset();
    }
}

fn content_rows_for(rows: u16, has_chrome: bool) -> u16 {
    if has_chrome {
        rows.saturating_sub(CHROME_BAR_ROWS).max(2)
    } else {
        rows
    }
}

fn sync_chrome_state(state: &mut BrowserLoopState) -> bool {
    let is_loading = is_navigation_loading(state);
    if let Some(history) = state.history.as_ref() {
        let url = history.current().location.url.as_str();
        diagnostics::set_crash_context_url(url);
        if let Some(chrome) = state.chrome.as_mut() {
            return chrome.sync(url, history.can_go_back(), history.can_go_forward(), is_loading);
        }
    }
    false
}

fn stop_active_navigation(state: &mut BrowserLoopState) {
    state.streaming.inflight = None;
    state.streaming.active_stream = None;
    state.streaming.loading_stopped = true;
    state.streaming.status_is_transient = false;
    state.streaming.pending_fragment_scroll = None;
    state.document.borrow().clear_pending_critical_resources();
    if state.document.borrow().try_root_element().is_some() {
        resolve_after_resource_change(
            &mut state.document.borrow_mut(),
            &mut state.pending_viewport_relayout,
        );
    }
    state.status = "Stopped".into();
    state.dirty = true;
}

fn navigate_to_location_progressive(state: &mut BrowserLoopState, location: PageLocation) {
    state.selection.clear();
    let content_rows = content_rows_for(state.rows, state.chrome.is_some());
    if location.resource_root.is_none() {
        state.streaming.status_is_transient = false;
        state.status = match state.streaming.start_http_navigation(
            location.clone(),
            NavigationKind::FollowLink,
            None,
        ) {
            Ok(()) => loading_status_label(&location),
            Err(error) => format!("Could not open page: {error}"),
        };
        return;
    }
    state.streaming.reset_for_synchronous_document();
    match load_location_with_final_url(&location, state.cols, content_rows) {
        Ok((opened, effective_location)) => {
            if let Some(history) = state.history.as_mut() {
                save_scroll_position(history.current_mut(), &state.document, state.page_scroll_y);
                history.navigate(effective_location.clone());
            } else {
                state.history = Some(BrowserHistory::new(effective_location.clone()));
            }
            *state.document.borrow_mut() = opened;
            state.forms.reset();
            state.page_scroll_y = Some(0.0);
            state.scroll_range_cache = ScrollRangeCache::default();
            state.render_cache = renderer::RenderCache::default();
            if let Some(fragment) = effective_location
                .url
                .fragment()
                .filter(|fragment| !fragment.is_empty())
                && scroll_to_fragment(&state.document, fragment)
            {
                sync_reader_scroll_from_viewport(
                    &state.document,
                    &mut state.page_scroll_y,
                    &mut state.scroll_range_cache,
                    &mut state.render_cache,
                );
                if let Some(history) = state.history.as_mut() {
                    save_scroll_position(
                        history.current_mut(),
                        &state.document,
                        state.page_scroll_y,
                    );
                }
            }
            state.status = page_label(&state.document, &effective_location);
        }
        Err(error) => {
            state.status = format!("Could not open page: {}", error.root_cause());
        }
    }
}

fn handle_chrome_click(state: &mut BrowserLoopState, col: u16) {
    sync_chrome_state(state);
    let content_rows = content_rows_for(state.rows, state.chrome.is_some());
    match ChromeLayout::compute(state.cols).hit_test(col, 0) {
        Some(ChromeTarget::Back) => {
            if let Some(chrome) = state.chrome.as_mut() {
                chrome.cancel_edit();
            }
            navigate_state_history(state, true, content_rows);
        }
        Some(ChromeTarget::Forward) => {
            if let Some(chrome) = state.chrome.as_mut() {
                chrome.cancel_edit();
            }
            navigate_state_history(state, false, content_rows);
        }
        Some(ChromeTarget::ReloadOrStop) => {
            if let Some(chrome) = state.chrome.as_mut() {
                chrome.cancel_edit();
            }
            if is_navigation_loading(state) {
                stop_active_navigation(state);
            } else {
                reload_state_page(state, content_rows);
            }
        }
        Some(ChromeTarget::AddressBar) => {
            if let Some(chrome) = state.chrome.as_mut() {
                chrome.focus_address_bar();
            }
        }
        None => {
            if let Some(chrome) = state.chrome.as_mut() {
                chrome.cancel_edit();
            }
        }
    }
}



fn focused_button_id(document: &SharedDocument) -> Option<blitz_dom::NodeId> {
    let document = document.borrow();
    let focused = document.get_focussed_node_id()?;
    let node = document.get_node(focused)?;
    let is_button = node
        .element_data()
        .is_some_and(|el| el.name.local == local_name!("button"));
    is_button.then_some(focused)
}

fn run_page_script(runtime: &mut PageRuntime, document: &SharedDocument) -> String {
    let handler_source = {
        let page = document.borrow();
        blitz_tui_browser::first_button_id(&page)
            .and_then(|id| page.get_node(id))
            .and_then(|node| node.attr(local_name!("onclick")))
            .map(str::to_owned)
    };
    let Some(handler_source) = handler_source else {
        return "No button onclick handler".to_string();
    };
    match runtime.run_handler(&handler_source) {
        Ok(()) => {
            document.borrow_mut().resolve(0.0);
            "JS updated".to_string()
        }
        Err(error) => format!("JavaScript error · {error:#}"),
    }
}

#[cfg(test)]
mod reader_scroll_tests {
    use super::*;
    use blitz_dom::DocumentConfig;
    use blitz_html::HtmlDocument;
    use blitz_traits::net::{Bytes, NetHandler, NetProvider, Request};
    use std::sync::{Arc, Mutex};

    #[test]
    fn history_scroll_capture_skips_nonlayout_nodes() {
        let mut document = HtmlDocument::from_html(
            "<!doctype html><!-- saved page comment --><html><body><p>Before <a href=\"next.html\">next</a></p></body></html>",
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        assert!(
            document
                .tree()
                .iter()
                .any(|(_, node)| node.try_layout_data().is_none())
        );
        let document = Rc::new(RefCell::new(document));

        let (page_y, nested) = current_scroll_position(&document, Some(23.0));
        assert_eq!(page_y, 23.0);
        assert!(nested.is_empty());
    }

    #[test]
    fn document_root_scrollers_use_reader_page_offset() {
        let content = (0..24)
            .map(|index| format!("<p>Article paragraph {index}</p>"))
            .collect::<String>();
        let html = format!(
            "<!doctype html><html><head><style>html,body{{height:100%;overflow-y:auto;margin:0}} p{{height:32px;margin:0}}</style></head><body><main>{content}</main></body></html>"
        );
        let mut document = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let document = Rc::new(RefCell::new(document));

        assert!(page_scroll_range(&document) > 300.0);
        let mut render_cache = renderer::RenderCache::default();
        let screen = renderer::render_document_at_scroll_with_cache(
            &document.borrow(),
            74,
            12,
            "reader",
            0.0,
            &mut render_cache,
        );
        assert_eq!(screen.scroll_target(), None);
        let mut page_scroll_y = Some(0.0);
        let mut scroll_range_cache = ScrollRangeCache::default();
        scroll_range_cache.refresh(&document.borrow());
        scroll_reading_by(
            &document,
            -100.0,
            &mut page_scroll_y,
            screen.scroll_target(),
            &mut scroll_range_cache,
            &mut render_cache,
        );
        assert_eq!(page_scroll_y, Some(100.0));
        let after_scroll = renderer::render_document_at_scroll_with_cache(
            &document.borrow(),
            74,
            12,
            "reader",
            page_scroll_y.unwrap(),
            &mut render_cache,
        );
        assert_ne!(screen.row_text(0), after_scroll.row_text(0));
        assert_eq!(document.borrow().viewport_scroll().y, 0.0);
    }

    #[test]
    fn fragment_link_synchronizes_reader_page_scroll() {
        let mut page = HtmlDocument::from_html(
            "<!doctype html><html><head><style>html,body{margin:0}p{height:40px;margin:0}</style></head><body><p><a id='jump' href='#return'>Jump</a></p><main style='margin-top:1500px'><h2 id='return'>Return station</h2></main></body></html>",
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);
        let link = page.query_selector("#jump").unwrap().unwrap();
        let document = Rc::new(RefCell::new(page));
        let location = PageLocation {
            url: blitz_traits::net::Url::parse("https://example.test/index.html").unwrap(),
            resource_root: None,
        };
        let mut history = Some(BrowserHistory::new(location));
        let mut page_scroll_y = Some(0.0);
        let mut scroll_range_cache = ScrollRangeCache::default();
        scroll_range_cache.refresh(&document.borrow());
        let mut render_cache = renderer::RenderCache::default();

        assert_eq!(
            follow_link(
                link,
                &mut history,
                &document,
                &mut page_scroll_y,
                &mut scroll_range_cache,
                &mut render_cache,
                74,
                12,
            ),
            "#return"
        );

        assert!(page_scroll_y.unwrap() > 1_000.0);
        assert_eq!(document.borrow().viewport_scroll().y, 0.0);
        let screen = renderer::render_document_at_scroll(
            &document.borrow(),
            74,
            12,
            "reader",
            page_scroll_y.unwrap(),
        );
        let visible_rows = (0..11).map(|row| screen.row_text(row)).collect::<Vec<_>>();
        assert!(
            visible_rows
                .iter()
                .any(|row| row.contains("Return station"))
        );
    }

    #[test]
    fn fresh_local_page_navigation_scrolls_to_its_fragment() {
        let dir = std::env::temp_dir().join(format!(
            "blitz-tui-fragment-navigation-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index_path = dir.join("index.html");
        let target_path = dir.join("target.html");
        std::fs::write(
            &index_path,
            "<!doctype html><html><body><a id='jump' href='target.html#landing'>Open target</a></body></html>",
        )
        .unwrap();
        std::fs::write(
            &target_path,
            "<!doctype html><html><body style='margin:0'><div style='height:1800px'></div><h2 id='landing'>Landing section</h2></body></html>",
        )
        .unwrap();
        let location = PageLocation::from_path(&index_path).unwrap();
        let (page, location) = load_location_with_final_url(&location, 74, 12).unwrap();
        let link = page.query_selector("#jump").unwrap().unwrap();
        let document = Rc::new(RefCell::new(page));
        let mut history = Some(BrowserHistory::new(location));
        let mut page_scroll_y = Some(0.0);
        let mut scroll_range_cache = ScrollRangeCache::default();
        scroll_range_cache.refresh(&document.borrow());
        let mut render_cache = renderer::RenderCache::default();

        follow_link(
            link,
            &mut history,
            &document,
            &mut page_scroll_y,
            &mut scroll_range_cache,
            &mut render_cache,
            74,
            12,
        );

        assert!(
            page_scroll_y.unwrap() > 1_000.0,
            "fresh page navigation should apply its #landing fragment"
        );
        assert_eq!(
            history.as_ref().unwrap().current().location.url.fragment(),
            Some("landing")
        );
        let screen = renderer::render_document_at_scroll(
            &document.borrow(),
            74,
            11,
            "reader",
            page_scroll_y.unwrap(),
        );
        assert!(
            (0..11).any(|row| screen.row_text(row).contains("Landing section")),
            "fragment target should be visible after navigation"
        );

        let saved_scroll = 48.0;
        set_page_scroll_position(
            &document,
            saved_scroll,
            &mut page_scroll_y,
            &mut scroll_range_cache,
            &mut render_cache,
        );
        navigate_history(
            &mut history,
            &document,
            &mut page_scroll_y,
            &mut scroll_range_cache,
            &mut render_cache,
            true,
            74,
            12,
        );
        navigate_history(
            &mut history,
            &document,
            &mut page_scroll_y,
            &mut scroll_range_cache,
            &mut render_cache,
            false,
            74,
            12,
        );
        assert_eq!(
            page_scroll_y,
            Some(saved_scroll),
            "forward history restores the saved scroll instead of reapplying #landing"
        );
        reload_current(&history, &document, page_scroll_y, 74, 12);
        assert_eq!(
            page_scroll_y,
            Some(saved_scroll),
            "reload preserves its saved scroll instead of reapplying #landing"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn progressive_fragment_scroll_accepts_boxless_inline_targets() {
        let html = r#"<!doctype html><html><head><style>
            html, body { margin: 0; }
            .spacer { height: 1800px; }
            #landing { display: contents; }
        </style></head><body>
            <div class="spacer"></div>
        </body></html>"#;
        let (dir, mut state) = make_form_test_state("boxless-fragment", html, 74, 12);
        state.streaming.pending_fragment_scroll = Some(PendingFragmentScroll {
            fragment: "landing".into(),
            applied: false,
        });
        apply_pending_fragment_scroll(&mut state, false);
        assert!(state.streaming.pending_fragment_scroll.is_some());
        assert_eq!(state.page_scroll_y, Some(0.0));

        let body_id = state.document.borrow().query_selector("body").unwrap().unwrap();
        let spacer_id = state.document.borrow().query_selector(".spacer").unwrap().unwrap();
        {
            let mut page = state.document.borrow_mut();
            let mut mutator = page.mutate();
            let heading = mutator.create_element(
                blitz_dom::QualName::new(
                    None,
                    blitz_dom::ns!(html),
                    blitz_dom::local_name!("h2"),
                ),
                Vec::new(),
            );
            let target = mutator.create_element(
                blitz_dom::QualName::new(
                    None,
                    blitz_dom::ns!(html),
                    blitz_dom::local_name!("span"),
                ),
                Vec::new(),
            );
            mutator.set_attribute(
                target,
                blitz_dom::QualName::new(
                    None,
                    blitz_dom::ns!(),
                    blitz_dom::local_name!("id"),
                ),
                "landing",
            );
            let text = mutator.create_text_node("Landing section");
            mutator.append_children(target, &[text]);
            mutator.append_children(heading, &[target]);
            mutator.append_children(body_id, &[heading]);
        }
        state.document.borrow_mut().resolve(0.0);

        let target_id = state.document.borrow().get_fragment_target("landing").unwrap();
        let (target_y, has_layout_box) = {
            let page = state.document.borrow();
            let target = page.get_node(target_id).unwrap();
            (
                layout_position(&page, target_id).unwrap().1,
                target.try_layout_data().is_some(),
            )
        };
        assert!(!has_layout_box, "display:contents anchor should have no standalone box");
        assert!(target_y > 1_000.0, "boxless anchor still has a meaningful document position: {target_y}");

        apply_pending_fragment_scroll(&mut state, false);
        let first_scroll = state.page_scroll_y.unwrap();
        assert!(first_scroll > 1_000.0);
        assert!(state.streaming.pending_fragment_scroll.is_some());

        state.document.borrow_mut().mutate().set_attribute(
            spacer_id,
            blitz_dom::QualName::new(
                None,
                blitz_dom::ns!(),
                blitz_dom::local_name!("style"),
            ),
            "height: 2400px",
        );
        state.document.borrow_mut().resolve(0.0);
        let shifted_target_y = {
            let page = state.document.borrow();
            layout_position(&page, target_id).unwrap().1
        };
        assert!(shifted_target_y > target_y + 500.0);
        apply_pending_fragment_scroll(&mut state, true);

        assert!(
            state.page_scroll_y.unwrap() > first_scroll + 500.0,
            "settled layout should correct the earlier progressive fragment position"
        );
        let screen = renderer::render_document_at_scroll(
            &state.document.borrow(),
            state.cols,
            content_rows_for(state.rows, state.chrome.is_some()),
            "reader",
            state.page_scroll_y.unwrap(),
        );
        assert!(
            (0..screen.rows()).any(|row| screen.row_text(row).contains("Landing section")),
            "fragment text should be visible after landing"
        );
        assert!(state.streaming.pending_fragment_scroll.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn explicit_scroll_cancels_a_pending_fragment_jump() {
        let html = r#"<!doctype html><html><head><style>
            html, body { margin: 0; }
            .spacer { height: 1800px; }
        </style></head><body>
            <div class="spacer"></div>
            <h2 id="landing">Landing section</h2>
        </body></html>"#;
        let (dir, mut state) = make_form_test_state("fragment-cancel", html, 74, 12);
        state.streaming.pending_fragment_scroll = Some(PendingFragmentScroll {
            fragment: "landing".into(),
            applied: false,
        });

        handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Down,
                KeyModifiers::NONE,
            )),
        );
        let user_scroll = state.page_scroll_y.unwrap();
        assert!(user_scroll > 0.0 && user_scroll < 1_000.0);
        assert!(state.streaming.pending_fragment_scroll.is_none());

        apply_pending_fragment_scroll(&mut state, true);
        assert_eq!(state.page_scroll_y, Some(user_scroll));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn encoded_fragment_top_missing_and_same_document_history_work_without_reload() {
        let mut page = HtmlDocument::from_html(
            "<!doctype html><html><head><style>html,body{margin:0}p{height:30px;margin:0}.gap{height:1500px}h2{margin:0;height:40px}</style></head><body><p><a id='encoded' href='#two%20words'>Encoded jump</a> <a id='top-link' href='#top'>Top</a> <a id='missing' href='#not-present'>Missing</a></p><div class='gap'></div><h2 id='two words'>Encoded heading</h2><div class='gap'></div></body></html>",
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);
        let document = Rc::new(RefCell::new(page));
        let initial_target = document.borrow().query_selector("h2").unwrap().unwrap();
        let location = PageLocation {
            url: blitz_traits::net::Url::parse("file:///virtual/fragment-test.html").unwrap(),
            resource_root: None,
        };
        let mut history = Some(BrowserHistory::new(location));
        let mut page_scroll_y = Some(0.0);
        let mut scroll_range_cache = ScrollRangeCache::default();
        scroll_range_cache.refresh(&document.borrow());
        let mut render_cache = renderer::RenderCache::default();
        let (encoded_link, top_link, missing_link) = {
            let page = document.borrow();
            (
                page.query_selector("#encoded").unwrap().unwrap(),
                page.query_selector("#top-link").unwrap().unwrap(),
                page.query_selector("#missing").unwrap().unwrap(),
            )
        };

        assert_eq!(
            follow_link(
                encoded_link,
                &mut history,
                &document,
                &mut page_scroll_y,
                &mut scroll_range_cache,
                &mut render_cache,
                74,
                12,
            ),
            "#two%20words"
        );
        let encoded_scroll = page_scroll_y.unwrap();
        assert!(encoded_scroll > 1_000.0);
        assert_eq!(
            history.as_ref().unwrap().current().location.url.fragment(),
            Some("two%20words")
        );
        let visible_rows = {
            let mut cache = renderer::RenderCache::default();
            let screen = renderer::render_document_at_scroll_with_cache(
                &document.borrow(),
                74,
                12,
                "reader",
                encoded_scroll,
                &mut cache,
            );
            (0..11).map(|row| screen.row_text(row)).collect::<Vec<_>>()
        };
        assert!(
            visible_rows
                .iter()
                .any(|row| row.contains("Encoded heading"))
        );

        assert_eq!(
            navigate_history(
                &mut history,
                &document,
                &mut page_scroll_y,
                &mut scroll_range_cache,
                &mut render_cache,
                true,
                74,
                12,
            ),
            "fragment-test.html"
        );
        assert_eq!(page_scroll_y, Some(0.0));
        assert_eq!(
            document.borrow().query_selector("h2").unwrap(),
            Some(initial_target)
        );
        assert_eq!(
            navigate_history(
                &mut history,
                &document,
                &mut page_scroll_y,
                &mut scroll_range_cache,
                &mut render_cache,
                false,
                74,
                12,
            ),
            "fragment-test.html"
        );
        assert!((page_scroll_y.unwrap() - encoded_scroll).abs() < 1.0);
        assert_eq!(
            document.borrow().query_selector("h2").unwrap(),
            Some(initial_target)
        );

        assert_eq!(
            follow_link(
                top_link,
                &mut history,
                &document,
                &mut page_scroll_y,
                &mut scroll_range_cache,
                &mut render_cache,
                74,
                12,
            ),
            "#top"
        );
        assert_eq!(page_scroll_y, Some(0.0));
        assert_eq!(
            history.as_ref().unwrap().current().location.url.fragment(),
            Some("top")
        );
        assert_eq!(
            follow_link(
                missing_link,
                &mut history,
                &document,
                &mut page_scroll_y,
                &mut scroll_range_cache,
                &mut render_cache,
                74,
                12,
            ),
            "Section not found"
        );
        assert_eq!(page_scroll_y, Some(0.0));
        assert_eq!(
            history.as_ref().unwrap().current().location.url.fragment(),
            Some("top")
        );
    }

    #[test]
    fn fragment_target_inside_nested_scroller_moves_and_restores_that_scroller() {
        let mut page = HtmlDocument::from_html(
            "<!doctype html><html><head><style>html,body{margin:0}#pane{height:80px;overflow:auto}#spacer{height:200px}h2{height:24px;margin:0}</style></head><body><p><a id='jump' href='#inside%20pane'>Jump inside pane</a></p><div id='pane'><div id='spacer'></div><h2 id='inside pane'>Nested target</h2></div></body></html>",
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);
        let document = Rc::new(RefCell::new(page));
        let pane = document.borrow().query_selector("#pane").unwrap().unwrap();
        let target = document.borrow().query_selector("h2").unwrap().unwrap();
        let link = document.borrow().query_selector("#jump").unwrap().unwrap();
        let location = PageLocation {
            url: blitz_traits::net::Url::parse("file:///virtual/nested.html").unwrap(),
            resource_root: None,
        };
        let mut history = Some(BrowserHistory::new(location));
        let mut page_scroll_y = Some(0.0);
        let mut scroll_range_cache = ScrollRangeCache::default();
        scroll_range_cache.refresh(&document.borrow());
        let mut render_cache = renderer::RenderCache::default();

        assert_eq!(
            follow_link(
                link,
                &mut history,
                &document,
                &mut page_scroll_y,
                &mut scroll_range_cache,
                &mut render_cache,
                74,
                12,
            ),
            "#inside%20pane"
        );
        let nested_offset = document.borrow().get_node(pane).unwrap().scroll_offset().y;
        assert!(nested_offset > 0.0);
        assert_eq!(page_scroll_y, Some(0.0));
        assert_eq!(document.borrow().viewport_scroll().y, 0.0);
        assert_eq!(
            document.borrow().query_selector("h2").unwrap(),
            Some(target)
        );

        navigate_history(
            &mut history,
            &document,
            &mut page_scroll_y,
            &mut scroll_range_cache,
            &mut render_cache,
            true,
            74,
            12,
        );
        assert_eq!(
            document.borrow().get_node(pane).unwrap().scroll_offset().y,
            0.0
        );
        navigate_history(
            &mut history,
            &document,
            &mut page_scroll_y,
            &mut scroll_range_cache,
            &mut render_cache,
            false,
            74,
            12,
        );
        assert!(
            (document.borrow().get_node(pane).unwrap().scroll_offset().y - nested_offset).abs()
                < 1.0
        );
        assert_eq!(
            document.borrow().query_selector("h2").unwrap(),
            Some(target)
        );
    }

    #[test]
    fn settled_scroll_event_finishes_without_relaying_out_a_long_page() {
        let content = (0..5_000)
            .map(|index| format!("<p>Paragraph {index}</p>"))
            .collect::<String>();
        let html = format!("<!doctype html><html><body><main>{content}</main></body></html>");
        let mut page = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);
        let document = Rc::new(RefCell::new(page));
        let mut render_cache = renderer::RenderCache::default();
        let before_screen = renderer::render_document_at_scroll_with_cache(
            &document.borrow(),
            74,
            12,
            "reader",
            0.0,
            &mut render_cache,
        );
        let before_frame = (0..11)
            .map(|row| before_screen.row_text(row))
            .collect::<Vec<_>>()
            .join(" ");
        let mut scroll_range_cache = ScrollRangeCache::default();
        scroll_range_cache.refresh(&document.borrow());
        let mut page_scroll_y = Some(0.0);

        let started = Instant::now();
        scroll_reading_by(
            &document,
            -200.0,
            &mut page_scroll_y,
            before_screen.scroll_target(),
            &mut scroll_range_cache,
            &mut render_cache,
        );
        let elapsed = started.elapsed();

        assert_eq!(page_scroll_y, Some(200.0));
        assert!(
            elapsed < Duration::from_millis(100),
            "scrolling an already settled document took {elapsed:?}"
        );
        eprintln!("cached settled scroll handler: {elapsed:?}");
        let after_screen = renderer::render_document_at_scroll_with_cache(
            &document.borrow(),
            74,
            12,
            "reader",
            page_scroll_y.unwrap(),
            &mut render_cache,
        );
        let after_frame = (0..11)
            .map(|row| after_screen.row_text(row))
            .collect::<Vec<_>>()
            .join(" ");
        assert_ne!(before_frame, after_frame, "scroll should change the frame");
    }

    #[test]
    fn document_range_uses_cssom_bounds_and_keeps_absolute_content_and_footer_reachable() {
        let html = r##"<!doctype html><html><head><style>
            html,body{margin:0;padding:0}
            #container{position:relative;margin-top:600px}
            #article{height:1000px;position:relative}
            #positioned{position:absolute;top:1500px;left:0;height:40px}
            footer{height:40px;margin:0}
        </style></head><body>
            <div id="container"><main id="article"><p>ARTICLE</p></main>
              <noscript><img id="tracker" src="missing.png" alt="" width="1" height="1" style="border:none;position:absolute"></noscript>
            </div>
            <div id="positioned">POSITIONED_END</div><footer>FOOTER_MARKER</footer>
        </body></html>"##;
        let mut page = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_reader_terminal(80, 25)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);

        let viewport_height =
            f64::from(page.viewport().window_size.1) / page.viewport().scale() as f64;
        let root_height = f64::from(
            page.get_node(page.root_element().id)
                .unwrap()
                .scroll_height(),
        );
        let body_id = page.query_selector("body").unwrap().unwrap();
        let body_height = f64::from(page.get_node(body_id).unwrap().scroll_height());
        let expected_range = (root_height.max(body_height) - viewport_height).max(0.0);
        let range = page_scroll_range_for(&page);
        assert_eq!(range, expected_range);
        assert!(range > 0.0);

        let tracker_id = page.query_selector("#tracker").unwrap().unwrap();
        let tracker = page.get_node(tracker_id).unwrap();
        let raw_y = tracker.final_layout().location.y;
        let (_, world_y) = layout_position(&page, tracker_id).unwrap();
        let containing_block_id = tracker.containing_block().unwrap();
        let (_, containing_block_y) = layout_position(&page, containing_block_id).unwrap();
        let containing_block = page.get_node(containing_block_id).unwrap();
        assert_eq!(
            world_y,
            raw_y + containing_block_y - containing_block.scroll_offset().y as f32,
            "the absolute tracker is positioned against its containing block, without adding static ancestors"
        );

        let screen = renderer::render_document_at_scroll(&page, 80, 25, "page", range);
        let end_frame = (0..24)
            .map(|row| screen.row_text(row))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(end_frame.contains("POSITIONED_END"), "{end_frame}");
        assert!(end_frame.contains("FOOTER_MARKER"), "{end_frame}");
    }

    #[test]
    fn document_range_excludes_nested_scroller_overflow() {
        let html = r##"<!doctype html><html><head><style>
            html,body{height:100%;margin:0}
            #pane{height:180px;overflow:auto}
            #inner{height:4000px}
            #absolute-pane{position:absolute;top:240px;left:0;height:180px;overflow:auto}
            #absolute-inner{height:4000px}
            footer{height:40px}
        </style></head><body><div id="pane"><div id="inner">INNER</div></div>
          <div id="absolute-pane"><div id="absolute-inner">ABSOLUTE_INNER</div></div>
          <footer>FOOTER</footer></body></html>"##;
        let mut page = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_reader_terminal(80, 25)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);
        let pane_id = page.query_selector("#pane").unwrap().unwrap();
        let pane = page.get_node(pane_id).unwrap();
        assert!(pane.scroll_height() > pane.client_height() + 1.0);
        let absolute_pane_id = page.query_selector("#absolute-pane").unwrap().unwrap();
        let absolute_pane = page.get_node(absolute_pane_id).unwrap();
        assert!(absolute_pane.scroll_height() > absolute_pane.client_height() + 1.0);

        let range = page_scroll_range_for(&page);
        assert_eq!(range, 0.0);
        let root_height = page
            .get_node(page.root_element().id)
            .unwrap()
            .scroll_height();
        assert_eq!(root_height, page.viewport().window_size.1 as f32);
    }

    #[test]
    fn range_cache_recomputes_after_resize_and_scale_once() {
        let content = (0..300)
            .map(|index| format!("<p>Paragraph {index}</p>"))
            .collect::<String>();
        let html = format!(
            "<!doctype html><html><head><style>html,body{{margin:0}} p{{height:40px;margin:0}}</style></head><body>{content}</body></html>"
        );
        let mut page = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_reader_terminal(80, 25)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);
        let mut range_cache = ScrollRangeCache::default();
        range_cache.refresh(&page);
        let before_resize = range_cache.range();
        assert_eq!(range_cache.rebuild_count, 1);

        let mut pending = false;
        resize_for_terminal_mode(&mut page, 80, 20, &mut pending, true);
        let resize_started = Instant::now();
        range_cache.refresh(&page);
        let resize_range_elapsed = resize_started.elapsed();
        assert!(
            resize_range_elapsed < Duration::from_millis(100),
            "range refresh after resize took {resize_range_elapsed:?}"
        );
        let after_resize = range_cache.range();
        assert!(after_resize > before_resize);
        assert_eq!(range_cache.rebuild_count, 2);

        page.set_viewport(blitz_traits::shell::Viewport::new(
            632,
            480,
            2.0,
            blitz_traits::shell::ColorScheme::Dark,
        ));
        page.resolve(0.0);
        range_cache.refresh(&page);
        let scaled_viewport_height =
            f64::from(page.viewport().window_size.1) / page.viewport().scale() as f64;
        let html_height = f64::from(
            page.get_node(page.root_element().id)
                .unwrap()
                .scroll_height(),
        );
        assert_eq!(
            range_cache.range(),
            (html_height - scaled_viewport_height).max(0.0)
        );
        assert_eq!(range_cache.rebuild_count, 3);
        eprintln!("CSSOM range refresh after resize: {resize_range_elapsed:?}");
    }

    #[test]
    fn scrollbar_position_updates_do_not_rebuild_document_range() {
        let content = (0..500)
            .map(|index| format!("<p>Paragraph {index}</p>"))
            .collect::<String>();
        let html = format!("<!doctype html><html><body><main>{content}</main></body></html>");
        let mut page = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_reader_terminal(80, 25)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);
        let document = Rc::new(RefCell::new(page));
        let mut range_cache = ScrollRangeCache::default();
        range_cache.refresh(&document.borrow());
        let initial_rebuilds = range_cache.rebuild_count;
        let range = range_cache.range();
        assert!(range > 0.0);
        let mut scroll_y = Some(0.0);
        let mut render_cache = renderer::RenderCache::default();

        set_page_scroll_position(
            &document,
            range,
            &mut scroll_y,
            &mut range_cache,
            &mut render_cache,
        );
        range_cache.refresh(&document.borrow());

        assert_eq!(scroll_y, Some(range));
        assert_eq!(range_cache.range(), range);
        assert_eq!(range_cache.rebuild_count, initial_rebuilds);
    }

    #[test]
    fn reader_resize_reserves_gutter_while_demo_keeps_full_width() {
        let mut reader =
            HtmlDocument::from_html("<html><body>page</body></html>", DocumentConfig::default());
        reader.resolve(0.0);
        let mut pending = false;
        resize_for_terminal_mode(&mut reader, 80, 25, &mut pending, true);
        assert_eq!(
            reader.viewport().window_size.0,
            79 * blitz_tui_browser::CHAR_WIDTH_PX
        );

        let mut demo =
            HtmlDocument::from_html("<html><body>demo</body></html>", DocumentConfig::default());
        demo.resolve(0.0);
        resize_for_terminal(&mut demo, 80, 25, &mut pending);
        assert_eq!(
            demo.viewport().window_size.0,
            80 * blitz_tui_browser::CHAR_WIDTH_PX
        );
    }

    #[test]
    fn focused_nested_reader_scroller_keeps_its_scroll_target_and_link_hits() {
        let items = (0..12)
            .map(|index| {
                if index == 4 {
                    format!("<p>Article paragraph {index} with <a id=target href='#tail'>anchor target</a></p>")
                } else {
                    format!("<p>Article paragraph {index}</p>")
                }
            })
            .collect::<String>();
        let html = format!(
            "<!doctype html><html><head><style>html,body{{margin:0}}#pane{{width:100%;height:180px;overflow:auto}}p{{height:40px;margin:0}}</style></head><body><main id=pane>{items}</main></body></html>"
        );
        let mut page = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);
        let pane = page.query_selector("#pane").unwrap().unwrap();
        let link = page.query_selector("#target").unwrap().unwrap();
        page.set_focus_to(link);
        page.resolve(0.0);
        let document = Rc::new(RefCell::new(page));
        let mut render_cache = renderer::RenderCache::default();
        let screen = renderer::render_document_at_scroll_with_cache(
            &document.borrow(),
            74,
            12,
            "reader",
            0.0,
            &mut render_cache,
        );
        assert_eq!(screen.scroll_target(), Some(pane));
        let mut page_scroll_y = Some(0.0);
        let mut scroll_range_cache = ScrollRangeCache::default();
        scroll_range_cache.refresh(&document.borrow());

        scroll_reading_by(
            &document,
            -80.0,
            &mut page_scroll_y,
            screen.scroll_target(),
            &mut scroll_range_cache,
            &mut render_cache,
        );

        assert_eq!(page_scroll_y, Some(0.0));
        assert!(document.borrow().get_node(pane).unwrap().scroll_offset().y > 0.0);
        let screen = renderer::render_document_at_scroll_with_cache(
            &document.borrow(),
            74,
            12,
            "reader",
            0.0,
            &mut render_cache,
        );
        let (column, row) = (0..11)
            .find_map(|row| {
                screen
                    .row_text(row)
                    .find("anchor target")
                    .map(|column| (column as u16, row))
            })
            .expect("scrolled anchor should be visible");
        assert_eq!(screen.link_at(column, row), Some(link));
    }

    #[test]
    fn focused_bare_footer_anchor_reveals_its_anonymous_line_and_hit_cells() {
        let html = r##"<!doctype html><html><head><style>
            body{margin:0;background:white;color:black}
            img{display:block;width:80px;height:40px}
        </style></head><body><p>Field register</p><img src="sample.png" alt="Awaiting sample"><p>Survey notes</p><div style="height:650px"></div><a id="footer" href="detail.html">Open record</a></body></html>"##;
        let mut page = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_reader_terminal(90, 27)),
                ..DocumentConfig::default()
            },
        );
        page.resolve(0.0);
        let link = page.query_selector("#footer").unwrap().unwrap();
        assert!(page.set_focus_to(link));
        let document = Rc::new(RefCell::new(page));
        let mut page_scroll_y = Some(0.0);
        reveal_focused(&document, &mut page_scroll_y);

        let screen = renderer::render_document_at_scroll(
            &document.borrow(),
            90,
            27,
            "footer",
            page_scroll_y.unwrap(),
        );
        assert_eq!(screen.row_text(25), "Open record");
        assert_eq!(screen.link_at(0, 25), Some(link));
        assert_eq!(screen.link_at(10, 25), Some(link));
    }

    #[test]
    fn hidden_popovers_are_not_selected_as_reader_scrollers() {
        let article = (0..24)
            .map(|index| format!("<p>Article paragraph {index}</p>"))
            .collect::<String>();
        let items = (0..20)
            .map(|_| "<p>Hidden menu item</p>")
            .collect::<String>();
        let html = format!(
            "<!doctype html><html><head><style>body{{margin:0}}p{{margin:0;height:32px}}#menu{{position:absolute;left:0;top:0;width:100px;height:40px;overflow-y:auto;visibility:hidden}}</style></head><body><main>{article}</main><div id=menu>{items}</div></body></html>"
        );
        let mut document = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let document = Rc::new(RefCell::new(document));

        assert!(page_scroll_range(&document) > 300.0);
        let screen = renderer::render_document(&document.borrow(), 74, 12, "reader");
        assert_eq!(screen.scroll_target(), None);
    }

    #[test]
    fn absolute_page_content_scrolls_and_fixed_header_stays_pinned() {
        let content = (0..24)
            .map(|index| format!("<p>Article paragraph {index}</p>"))
            .collect::<String>();
        let side = (0..24).map(|_| "<p>Side entry</p>").collect::<String>();
        let html = format!(
            r#"<!doctype html><html><head><style>
              html,body{{height:100%;margin:0;overflow-x:hidden}}
              #shell{{position:absolute;inset:0;width:100%;height:100%}}
              #side{{position:fixed;left:0;top:0;width:100px;height:100%;overflow:auto}}
              #article{{margin-left:110px}} p{{height:32px;margin:0}}
              #pinned{{position:fixed;top:0;left:0;height:20px}}
            </style></head><body><aside id="side">{side}</aside>
              <div id="shell"><header id="pinned">Pinned toolbar</header>
                <main id="article">{content}</main></div></body></html>"#
        );
        let mut document = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let document = Rc::new(RefCell::new(document));

        let document_range = page_scroll_range(&document);
        assert_eq!(document_range, 548.0);
        let mut render_cache = renderer::RenderCache::default();
        let screen = renderer::render_document_at_scroll_with_cache(
            &document.borrow(),
            74,
            12,
            "reader",
            0.0,
            &mut render_cache,
        );
        assert_eq!(screen.scroll_target(), None);
        let mut page_scroll_y = Some(0.0);
        let mut scroll_range_cache = ScrollRangeCache::default();
        scroll_range_cache.refresh(&document.borrow());
        scroll_reading_by(
            &document,
            -100.0,
            &mut page_scroll_y,
            screen.scroll_target(),
            &mut scroll_range_cache,
            &mut render_cache,
        );
        assert_eq!(page_scroll_y, Some(100.0));

        let screen = renderer::render_document_at_scroll_with_cache(
            &document.borrow(),
            74,
            12,
            "reader",
            page_scroll_y.unwrap(),
            &mut render_cache,
        );
        assert!(screen.row_text(0).contains("Pinned toolbar"));
        assert!((1..10).any(|row| screen.row_text(row).contains("Article paragraph 4")));

        scroll_reading_by(
            &document,
            -10_000.0,
            &mut page_scroll_y,
            screen.scroll_target(),
            &mut scroll_range_cache,
            &mut render_cache,
        );
        assert_eq!(page_scroll_y, Some(document_range));
        let end_screen = renderer::render_document_at_scroll_with_cache(
            &document.borrow(),
            74,
            12,
            "reader",
            document_range,
            &mut render_cache,
        );
        assert!(end_screen.row_text(0).contains("Pinned toolbar"));
        assert!((1..11).any(|row| end_screen.row_text(row).contains("Article paragraph 23")));
    }

    #[test]
    fn resize_rebuilds_table_rows_when_media_query_changes_display_model() {
        let html = r##"<!doctype html><html><head><style>
          html,body{margin:0}
          #tabs{display:flex;align-items:stretch}
          #tabs a{display:inline-flex;align-items:center;height:32px;line-height:20px;margin-right:16px;font:16px/20px monospace}
          #active-tab{width:42px}
          #talk-tab{width:25px}
          #article{width:100%;padding:8px}
          #infobox{display:block;width:100%;margin:8px 0}
          th,td{padding:4px;border:1px solid #888}
          @media (min-width:760px){#infobox{display:table;width:320px;float:right}}
        </style></head><body>
          <nav id="tabs"><a id="active-tab" href="#article">Article</a><a id="talk-tab" href="#article">Talk</a></nav>
          <main id="article">The <a id="country" href="/wiki/Philippines">Philippines</a> article prose remains readable.
            <table id="infobox"><tbody><tr><th>Capital</th><td>Manila</td></tr></tbody></table>
          </main>
        </body></html>"##;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 33)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let table_id = document.query_selector("#infobox").unwrap().unwrap();
        let row_id = document.query_selector("#infobox tr").unwrap().unwrap();
        let link_id = document.query_selector("#country").unwrap().unwrap();
        assert_eq!(document.resolved_style_value(table_id, "display"), "block");
        assert!(
            document
                .get_node(row_id)
                .unwrap()
                .layout_children
                .borrow()
                .is_some()
        );
        document.set_focus_to(link_id);

        let narrow_article = element_rect(&document, "#article").unwrap();
        let mut render_cache = renderer::RenderCache::default();
        let narrow_screen = renderer::render_document_at_scroll_with_cache(
            &document,
            74,
            33,
            "Resize fixture",
            0.0,
            &mut render_cache,
        );
        assert!(
            narrow_screen.row_text(32).contains("74×33"),
            "the cache should render the initial narrow viewport"
        );
        let mut pending_viewport_relayout = false;
        resize_for_terminal(&mut document, 147, 33, &mut pending_viewport_relayout);
        assert!(!pending_viewport_relayout);
        assert_eq!(document.resolved_style_value(table_id, "display"), "table");
        assert!(
            document
                .get_node(row_id)
                .unwrap()
                .layout_children
                .borrow()
                .is_none(),
            "table rows should discard their stale child list when the table owns cells"
        );
        assert_eq!(document.get_focussed_node_id(), Some(link_id));

        let wide_article = element_rect(&document, "#article").unwrap();
        let wide_table = element_rect(&document, "#infobox").unwrap();
        let article_tab = document.query_selector("#active-tab").unwrap().unwrap();
        let talk_tab = document.query_selector("#talk-tab").unwrap().unwrap();
        assert!(wide_article.width > narrow_article.width);
        assert_eq!(wide_table.width, 320.0);
        let wide_screen = renderer::render_document_at_scroll_with_cache(
            &document,
            147,
            33,
            "Resize fixture",
            0.0,
            &mut render_cache,
        );
        assert!(
            wide_screen.row_text(32).contains("147×33"),
            "current terminal dimensions should be shown in the status row"
        );
        let link_row = (0..32)
            .find(|row| wide_screen.row_text(*row).contains("Philippines"))
            .expect("article prose remains visible after resizing");
        let link_col = wide_screen.row_text(link_row).find("Philippines").unwrap() as u16;
        assert_eq!(wide_screen.link_at(link_col, link_row), Some(link_id));
        assert_link_label_is_single_row(&wide_screen, article_tab, "Article", 147, 33);
        assert_link_label_is_single_row(&wide_screen, talk_tab, "Talk", 147, 33);
        assert_link_gap(&wide_screen, article_tab, talk_tab, 147, 33);

        let mut fresh_wide = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(147, 33)),
                ..DocumentConfig::default()
            },
        );
        fresh_wide.resolve(0.0);
        assert_rects_match(
            wide_article,
            element_rect(&fresh_wide, "#article").unwrap(),
            "article",
        );
        assert_rects_match(
            wide_table,
            element_rect(&fresh_wide, "#infobox").unwrap(),
            "infobox",
        );

        resize_for_terminal(&mut document, 130, 33, &mut pending_viewport_relayout);
        let moderate_article = element_rect(&document, "#article").unwrap();
        assert_eq!(document.resolved_style_value(table_id, "display"), "table");
        assert_ne!(moderate_article.width, wide_article.width);
        let moderate_screen = renderer::render_document_at_scroll_with_cache(
            &document,
            130,
            33,
            "Resize fixture",
            0.0,
            &mut render_cache,
        );
        assert!(moderate_screen.row_text(32).contains("130×33"));

        resize_for_terminal(&mut document, 74, 33, &mut pending_viewport_relayout);
        assert_eq!(document.resolved_style_value(table_id, "display"), "block");
        assert!(
            document
                .get_node(row_id)
                .unwrap()
                .layout_children
                .borrow()
                .is_some(),
            "row children should be reconstructed when the table returns to block layout"
        );
        let narrow_screen = renderer::render_document_at_scroll_with_cache(
            &document,
            74,
            33,
            "Resize fixture",
            0.0,
            &mut render_cache,
        );
        assert!(narrow_screen.row_text(32).contains("74×33"));
    }

    #[derive(Default)]
    struct DeferredStylesheetProvider {
        request: Mutex<Option<(String, Box<dyn NetHandler>)>>,
    }

    impl NetProvider for DeferredStylesheetProvider {
        fn fetch(&self, _doc_id: usize, request: Request, handler: Box<dyn NetHandler>) {
            *self.request.lock().unwrap() = Some((request.url.to_string(), handler));
        }
    }

    #[test]
    fn resize_waits_for_and_pumps_pending_critical_stylesheet() {
        let provider = Arc::new(DeferredStylesheetProvider::default());
        let mut document = HtmlDocument::from_html(
            r#"<!doctype html><html><head><link rel="stylesheet" href="/responsive.css"></head><body>
              <main id="article">The <a id="country" href="/wiki/Philippines">Philippines</a> article prose remains readable.</main>
              <table id="infobox"><tbody><tr><th>Capital</th><td>Manila</td></tr></tbody></table>
            </body></html>"#,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_terminal(74, 33)),
                base_url: Some("https://resize.test/index.html".into()),
                net_provider: Some(provider.clone()),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        assert!(document.has_pending_critical_resources());
        let mut pending_viewport_relayout = false;
        resize_for_terminal(&mut document, 147, 33, &mut pending_viewport_relayout);
        assert!(pending_viewport_relayout);
        assert_eq!(document.viewport().window_size.0, 147 * 8);

        let (url, handler) = provider.request.lock().unwrap().take().unwrap();
        handler.bytes(
            url,
            Bytes::from(
                "#article{width:100%} #infobox{display:block;width:100%} @media (min-width:760px){#infobox{display:table;width:320px;float:right}}",
            ),
        );
        resolve_after_resource_change(&mut document, &mut pending_viewport_relayout);
        assert!(!document.has_pending_critical_resources());
        assert!(!pending_viewport_relayout);
        let table_id = document.query_selector("#infobox").unwrap().unwrap();
        assert_eq!(document.resolved_style_value(table_id, "display"), "table");
        assert_eq!(element_rect(&document, "#infobox").unwrap().width, 320.0);
        let screen = renderer::render_document(&document, 147, 33, "Resize fixture");
        assert!(screen.row_text(32).contains("147×33"));
    }

    #[test]
    #[ignore = "Requires live network access to Wikipedia's Philippines article."]
    fn settled_wikipedia_reflows_on_widening_and_moderate_resizes() {
        let url =
            blitz_traits::net::Url::parse("https://en.wikipedia.org/wiki/Philippines").unwrap();
        let location = PageLocation::from_url(url).unwrap();
        let (mut document, _final_location) =
            load_location_with_final_url(&location, 74, 33).unwrap();
        let page_status = document
            .query_selector("title")
            .unwrap()
            .and_then(|id| document.get_node(id))
            .map(|node| node.text_content())
            .unwrap_or_else(|| "Philippines - Wikipedia".into());
        settle_live_document(&mut document);

        let narrow_article = element_rect(&document, "#mw-content-text").unwrap();
        let narrow_infobox = element_rect(&document, ".infobox").unwrap();
        let mut pending_viewport_relayout = false;
        let resize_started = Instant::now();
        resize_for_terminal(&mut document, 147, 33, &mut pending_viewport_relayout);
        let resized_at_wide = element_rect(&document, "#mw-content-text").unwrap();
        let resized_infobox = element_rect(&document, ".infobox").unwrap();
        eprintln!(
            "narrow article={narrow_article:?}, infobox={narrow_infobox:?}; wide article={resized_at_wide:?}, infobox={resized_infobox:?}; resize={:?}",
            resize_started.elapsed()
        );
        assert!(
            !pending_viewport_relayout,
            "settled resize should complete immediately"
        );
        assert!(
            resized_at_wide.width > narrow_article.width,
            "article should widen: {narrow_article:?} -> {resized_at_wide:?}"
        );
        let wide_screen = renderer::render_document(&document, 147, 33, &page_status);
        let article_tab = document
            .query_selector("#ca-nstab-main a")
            .unwrap()
            .expect("Wikipedia should have an active Article tab");
        let talk_tab = document
            .query_selector("#ca-talk a")
            .unwrap()
            .expect("Wikipedia should have a Talk tab");
        assert_link_label_is_single_row(&wide_screen, article_tab, "Article", 147, 33);
        assert_link_label_is_single_row(&wide_screen, talk_tab, "Talk", 147, 33);
        assert_link_gap(&wide_screen, article_tab, talk_tab, 147, 33);
        assert_wikipedia_lead_paragraph_flow(&document, &wide_screen, 147, 33);
        let wide_frame = (0..32)
            .map(|row| wide_screen.row_text(row))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            wide_frame.contains("Philippines"),
            "article prose disappeared: {wide_frame}"
        );
        let wide_status = wide_screen.row_text(32);
        assert!(
            wide_status.contains("147×33") && wide_status.contains("Philippines"),
            "resize status should show current dimensions and page: {wide_status}"
        );
        assert!(
            (0..32).any(|row| {
                (0..147).any(|col| {
                    wide_screen
                        .link_at(col, row)
                        .and_then(|id| document.get_node(id))
                        .and_then(|node| node.element_data())
                        .is_some_and(|element| element.is_link())
                })
            }),
            "visible prose links should retain their hit targets after resizing"
        );

        let (mut fresh_wide, _) = load_location_with_final_url(&location, 147, 33).unwrap();
        settle_live_document(&mut fresh_wide);
        let fresh_article = element_rect(&fresh_wide, "#mw-content-text").unwrap();
        let fresh_infobox = element_rect(&fresh_wide, ".infobox").unwrap();
        assert_rects_match(resized_at_wide, fresh_article, "article");
        assert!(
            fresh_infobox.x >= fresh_article.x
                && fresh_infobox.x + fresh_infobox.width <= fresh_article.x + fresh_article.width,
            "fresh wide layout keeps the infobox inside the article: {fresh_article:?} {fresh_infobox:?}"
        );

        resize_for_terminal(&mut document, 130, 33, &mut pending_viewport_relayout);
        assert!(
            !pending_viewport_relayout,
            "moderate resize should complete immediately"
        );
        let moderate_article = element_rect(&document, "#mw-content-text").unwrap();
        let moderate_screen = renderer::render_document(&document, 130, 33, &page_status);
        assert_ne!(
            moderate_article.width, resized_at_wide.width,
            "same-breakpoint width changes should update article geometry"
        );
        assert!(moderate_screen.row_text(32).contains("130×33"));

        for (cols, rows) in [(95, 24), (176, 40), (200, 40), (212, 51), (240, 48)] {
            resize_for_terminal(&mut document, cols, rows, &mut pending_viewport_relayout);
            assert!(
                !pending_viewport_relayout,
                "settled resize to {cols}×{rows} should complete immediately"
            );
            let article = element_rect(&document, "#mw-content-text").unwrap();
            let infobox = element_rect(&document, ".infobox").unwrap();
            let screen = renderer::render_document(&document, cols, rows, &page_status);
            let viewport_width = f32::from(cols) * blitz_tui_browser::CHAR_WIDTH_PX as f32;
            assert!(
                article.x >= 0.0 && article.x + article.width <= viewport_width,
                "article stays inside the {cols} column viewport: {article:?}"
            );
            assert!(
                infobox.x >= 0.0 && infobox.x + infobox.width <= viewport_width,
                "infobox stays inside the {cols} column viewport: {infobox:?}"
            );
            assert!(
                article.width < viewport_width,
                "site content keeps its CSS width limit at {cols} columns: {article:?}"
            );
            assert!(
                screen.row_text(rows - 2).trim().len() > 0,
                "the last content row remains usable at {cols}×{rows}"
            );
            let status = screen.row_text(rows - 1);
            assert!(
                status.contains(&format!("{cols}×{rows}")),
                "resized status shows the current dimensions: {status}"
            );
            if cols >= 130 {
                assert_wikipedia_lead_paragraph_flow(&document, &screen, cols, rows);
            }
            if cols >= 147 {
                assert_link_label_is_single_row(&screen, article_tab, "Article", cols, rows);
                assert_link_label_is_single_row(&screen, talk_tab, "Talk", cols, rows);
                assert_link_gap_when_cell_fits(
                    &document,
                    &screen,
                    article_tab,
                    talk_tab,
                    cols,
                    rows,
                );
            }
        }
    }

    fn assert_link_gap(
        screen: &renderer::Screen,
        first: NodeId,
        second: NodeId,
        cols: u16,
        rows: u16,
    ) {
        let first_row = (0..rows.saturating_sub(1))
            .find(|row| (0..cols).any(|col| screen.link_at(col, *row) == Some(first)))
            .expect("first tab link should be visible");
        let second_row = (0..rows.saturating_sub(1))
            .find(|row| (0..cols).any(|col| screen.link_at(col, *row) == Some(second)))
            .expect("second tab link should be visible");
        assert_eq!(first_row, second_row, "tabs share a terminal row");
        let first_last = (0..cols)
            .filter(|col| screen.link_at(*col, first_row) == Some(first))
            .max()
            .unwrap();
        let second_first = (0..cols)
            .filter(|col| screen.link_at(*col, second_row) == Some(second))
            .min()
            .unwrap();
        assert_eq!(
            second_first.saturating_sub(first_last),
            2,
            "the Article and Talk labels keep one blank clickable-cell gap at {cols}×{rows}: {}",
            screen.row_text(first_row)
        );
    }

    fn assert_link_gap_when_cell_fits(
        document: &HtmlDocument,
        screen: &renderer::Screen,
        first: NodeId,
        second: NodeId,
        cols: u16,
        rows: u16,
    ) {
        let first_rect = element_rect(document, "#ca-nstab-main a").unwrap();
        let second_rect = element_rect(document, "#ca-talk a").unwrap();
        let painted_gap = second_rect.x
            - first_rect.x
            - "Article".chars().count() as f32 * blitz_tui_browser::CHAR_WIDTH_PX as f32;
        if painted_gap >= blitz_tui_browser::CHAR_WIDTH_PX as f32 {
            assert_link_gap(screen, first, second, cols, rows);
        }
    }

    fn assert_link_label_is_single_row(
        screen: &renderer::Screen,
        link: NodeId,
        label: &str,
        cols: u16,
        rows: u16,
    ) {
        let rows_with_link = (0..rows.saturating_sub(1))
            .filter(|row| (0..cols).any(|col| screen.link_at(col, *row) == Some(link)))
            .collect::<Vec<_>>();
        assert_eq!(
            rows_with_link.len(),
            1,
            "{label} should occupy one row at {cols}×{rows}: {rows_with_link:?}"
        );
        let row = rows_with_link[0];
        assert!(
            screen.row_text(row).contains(label),
            "complete {label} label stays together at {cols}×{rows}: {}",
            screen.row_text(row)
        );
        let columns = (0..cols)
            .filter(|col| screen.link_at(*col, row) == Some(link))
            .collect::<Vec<_>>();
        assert_eq!(
            columns.len(),
            label.chars().count(),
            "every {label} cell remains clickable at {cols}×{rows}"
        );
    }

    fn assert_wikipedia_lead_paragraph_flow(
        document: &HtmlDocument,
        screen: &renderer::Screen,
        cols: u16,
        rows: u16,
    ) {
        let (paragraph_id, paragraph_text) = document
            .tree()
            .iter()
            .filter(|(_, node)| {
                node.element_data()
                    .is_some_and(|element| element.name.local.to_string() == "p")
            })
            .find_map(|(id, node)| {
                let text = node.text_content();
                text.trim_start()
                    .starts_with("The Philippines")
                    .then_some((id, text))
            })
            .expect("article should have a visible lead paragraph");
        let paragraph_words = paragraph_text
            .split_whitespace()
            .map(|word| {
                word.trim_matches(|character: char| !character.is_alphanumeric())
                    .to_ascii_lowercase()
            })
            .filter(|word| word.chars().count() >= 3)
            .collect::<Vec<_>>();
        let (x, y) = layout_position(document, paragraph_id).unwrap();
        let paragraph = document.get_node(paragraph_id).unwrap();
        let top = y - document.viewport_scroll().y as f32;
        let bottom = top + paragraph.final_layout().size.height;
        let paragraph_start_col = (x / blitz_tui_browser::CHAR_WIDTH_PX as f32)
            .ceil()
            .max(0.0) as usize;
        let infobox = element_rect(document, ".infobox");
        let layout_lines = paragraph
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
            .map(|inline| inline.layout.lines().count());
        let inline_text_tail = paragraph
            .element_data()
            .and_then(|element| element.inline_layout_data.as_ref())
            .map(|inline| {
                let tail: String = inline.text.chars().rev().take(80).collect();
                tail.chars().rev().collect::<String>()
            });
        let start_row = (top / blitz_tui_browser::LINE_HEIGHT_PX as f32).floor() as u16;
        let end_row = (bottom / blitz_tui_browser::LINE_HEIGHT_PX as f32).ceil() as u16;
        let visible_end = end_row.min(rows.saturating_sub(1));
        let paragraph_line = |row| {
            let line_top = f32::from(row) * blitz_tui_browser::LINE_HEIGHT_PX as f32;
            let right_col = infobox
                .filter(|rect| line_top >= rect.y && line_top < rect.y + rect.height)
                .map(|rect| {
                    (rect.x / blitz_tui_browser::CHAR_WIDTH_PX as f32)
                        .ceil()
                        .max(paragraph_start_col as f32) as usize
                })
                .unwrap_or(usize::from(cols));
            screen
                .row_text(row)
                .chars()
                .skip(paragraph_start_col)
                .take(right_col.saturating_sub(paragraph_start_col))
                .collect::<String>()
                .to_ascii_lowercase()
        };
        let paragraph_rows = (start_row..visible_end)
            .filter(|row| {
                let line = paragraph_line(*row);
                paragraph_words.iter().any(|word| {
                    line.split_whitespace()
                        .any(|candidate| candidate.contains(word))
                })
            })
            .collect::<Vec<_>>();
        let frame = (0..rows)
            .map(|row| format!("{row:02} {}", screen.row_text(row)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            paragraph_rows.len() >= 3,
            "lead text should be visible at {cols}×{rows}: {paragraph_rows:?}\n{frame}"
        );
        assert!(
            paragraph_rows.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "lead paragraph wrapping has no interior blank rows at {cols}×{rows}: {paragraph_rows:?}\n{frame}"
        );
        let final_word = paragraph_words.last().unwrap();
        let tail_row = (start_row..visible_end).rfind(|row| {
            let line = paragraph_line(*row);
            line.split_whitespace()
                .any(|candidate| candidate.contains(final_word.as_str()))
        });
        assert!(
            tail_row.is_some(),
            "lead paragraph tail remains visible before the next block at {cols}×{rows}; rect=({top}, {bottom}) lines={layout_lines:?} inline_text_tail={inline_text_tail:?} text_tail={:?}: {frame}",
            paragraph_words.iter().rev().take(6).collect::<Vec<_>>(),
        );
        assert_eq!(
            paragraph_rows.last().copied(),
            tail_row,
            "paragraph tail is the final lead paragraph row at {cols}×{rows}: {frame}"
        );
        if paragraph_words.len() >= 2 {
            let previous_word = &paragraph_words[paragraph_words.len() - 2];
            let previous_row = (start_row..visible_end).rfind(|row| {
                let line = paragraph_line(*row);
                line.split_whitespace()
                    .any(|candidate| candidate.contains(previous_word.as_str()))
            });
            assert!(
                previous_row.is_some_and(|row| tail_row.unwrap().saturating_sub(row) <= 1),
                "the final two lead words remain adjacent at {cols}×{rows}: {frame}"
            );
        }
    }

    fn settle_live_document(document: &mut HtmlDocument) {
        let started = Instant::now();
        let mut last_generation = resource_completion_generation();
        let mut last_stylesheet_generation = document.stylesheet_generation();
        let mut quiet_since = Instant::now();
        while started.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(100));
            document.resolve(0.0);
            let generation = resource_completion_generation();
            let stylesheet_generation = document.stylesheet_generation();
            if generation != last_generation || stylesheet_generation != last_stylesheet_generation
            {
                last_generation = generation;
                last_stylesheet_generation = stylesheet_generation;
                quiet_since = Instant::now();
            }
            if !document.has_pending_critical_resources()
                && started.elapsed() >= Duration::from_secs(3)
                && stylesheet_generation > 0
                && quiet_since.elapsed() >= Duration::from_secs(1)
            {
                break;
            }
        }
        assert!(
            !document.has_pending_critical_resources(),
            "page stylesheets did not settle within 20 seconds"
        );
        assert!(
            document.stylesheet_generation() > 0,
            "no Wikipedia stylesheets were loaded"
        );
    }

    fn assert_rects_match(
        resized: blitz_tui_browser::BoxRect,
        fresh: blitz_tui_browser::BoxRect,
        name: &str,
    ) {
        for (field, left, right) in [
            ("x", resized.x, fresh.x),
            ("width", resized.width, fresh.width),
        ] {
            assert!(
                (left - right).abs() < 1.0,
                "resized {name} {field} should match fresh wide: {left} vs {right}"
            );
        }
        let resized_row = (resized.y / blitz_tui_browser::LINE_HEIGHT_PX as f32).ceil() as i32;
        let fresh_row = (fresh.y / blitz_tui_browser::LINE_HEIGHT_PX as f32).ceil() as i32;
        assert_eq!(
            resized_row, fresh_row,
            "resized {name} keeps the same terminal row as a fresh wide layout"
        );
    }

    #[test]
    fn resize_during_empty_loading_placeholder_does_not_panic_and_keeps_pending_relayout() {
        let url =
            blitz_traits::net::Url::parse("https://en.wikipedia.org/wiki/Philippines").unwrap();
        let location = PageLocation::from_url(url).unwrap();
        let mut document = empty_reader_document(&location, 163, 35).unwrap();
        assert!(document.try_root_element().is_none());

        // Must not panic when BaseDocument::resolve_stylist is called before HTML arrives.
        document.resolve_stylist(0.0);
        assert_eq!(page_scroll_range_for(&document), 0.0);

        let mut pending_viewport_relayout = false;
        resize_for_terminal_mode(&mut document, 70, 35, &mut pending_viewport_relayout, true);
        assert!(
            pending_viewport_relayout,
            "resizing an empty loading document must preserve pending_viewport_relayout"
        );
        assert_eq!(document.viewport().window_size.0, 69 * 8);
        assert_eq!(document.viewport().window_size.1, 34 * 20);
    }

    #[test]
    fn scroll_reading_by_and_set_page_scroll_position_refresh_stale_scroll_range_cache() {
        let short_html = "<!doctype html><html><body style='margin:0'><p>Short</p></body></html>";
        let config = blitz_tui_browser::viewport_for_reader_terminal(80, 12);
        let mut doc = HtmlDocument::from_html(
            short_html,
            DocumentConfig {
                viewport: Some(config),
                ..DocumentConfig::default()
            },
        );
        blitz_tui_browser::configure_terminal_text_layout(&mut doc);
        doc.resolve(0.0);

        let mut scroll_range_cache = ScrollRangeCache::default();
        scroll_range_cache.refresh(&doc);
        assert_eq!(scroll_range_cache.range(), 0.0);

        // Simulate streaming growth: append tall content and resolve WITHOUT refreshing cache.
        let body_id = doc.query_selector("body").unwrap().unwrap();
        let p_ids = (0..40)
            .map(|i| {
                let mut m = doc.mutate();
                let p = m.create_element(
                    blitz_dom::QualName::new(
                        None,
                        blitz_dom::ns!(html),
                        blitz_dom::local_name!("p"),
                    ),
                    Vec::new(),
                );
                let txt = m.create_text_node(&format!("Line {i}"));
                m.append_children(p, &[txt]);
                p
            })
            .collect::<Vec<_>>();
        doc.mutate().append_children(body_id, &p_ids);
        doc.resolve(0.0);

        let shared = Rc::new(RefCell::new(doc));
        let mut page_scroll_y = Some(0.0);
        let mut render_cache = renderer::RenderCache::default();

        scroll_reading_by(
            &shared,
            -200.0,
            &mut page_scroll_y,
            None,
            &mut scroll_range_cache,
            &mut render_cache,
        );
        assert_eq!(
            page_scroll_y,
            Some(200.0),
            "scroll_reading_by must refresh stale scroll_range_cache before clamping"
        );

        // Grow further and verify set_page_scroll_position refreshes cache too.
        let more_ids = (40..80)
            .map(|i| {
                let mut doc_ref = shared.borrow_mut();
                let mut m = doc_ref.mutate();
                let p = m.create_element(
                    blitz_dom::QualName::new(
                        None,
                        blitz_dom::ns!(html),
                        blitz_dom::local_name!("p"),
                    ),
                    Vec::new(),
                );
                let txt = m.create_text_node(&format!("Line {i}"));
                m.append_children(p, &[txt]);
                p
            })
            .collect::<Vec<_>>();
        shared.borrow_mut().mutate().append_children(body_id, &more_ids);
        shared.borrow_mut().resolve(0.0);

        let target = page_scroll_range(&shared);
        assert!(target > scroll_range_cache.range());
        set_page_scroll_position(
            &shared,
            target,
            &mut page_scroll_y,
            &mut scroll_range_cache,
            &mut render_cache,
        );
        assert_eq!(
            page_scroll_y,
            Some(target),
            "set_page_scroll_position must refresh stale scroll_range_cache before clamping"
        );
    }

    #[test]
    fn early_scroll_queues_before_paint_and_coalesces_resize_bursts() {
        let mut html = String::from("<!doctype html><html><body style='margin:0'>");
        for i in 0..80 {
            html.push_str(&format!("<p style='margin:0'>Line {i}</p>"));
        }
        html.push_str("</body></html>");
        let url = blitz_traits::net::Url::parse("https://example.test/page").unwrap();
        let location = PageLocation::from_url(url).unwrap();
        let mut doc = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(blitz_tui_browser::viewport_for_reader_terminal(120, 20)),
                ..DocumentConfig::default()
            },
        );
        blitz_tui_browser::configure_terminal_text_layout(&mut doc);
        doc.resolve(0.0);

        let mut state = BrowserLoopState {
            document: Rc::new(RefCell::new(doc)),
            history: Some(BrowserHistory::new(location)),
            runtime: None,
            runtime_document_id: None,
            chrome: None,
            status: "Loading...".into(),
            streaming: StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: false,
                status_is_transient: true,
                loading_stopped: false,
                video_playback: None,
            },
            cols: 120,
            rows: 20,
            last_drawn_size: None,
            dirty: false,
            rendered_generation: None,
            last_screen: None,
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };

        let batch = vec![
            Event::Resize(100, 20),
            Event::Resize(90, 20),
            Event::Resize(80, 20),
            Event::Key(crossterm::event::KeyEvent::from(KeyCode::PageDown)),
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }),
        ];
        assert_eq!(coalesce_event_batch(batch.clone()).len(), 3);
        assert!(!process_event_batch(&mut state, batch));
        assert_eq!(state.cols, 80);
        assert_eq!(state.rows, 20);
        assert!(
            state.streaming.pending_scroll_delta < 0.0,
            "pre-paint scroll inputs must queue instead of being dropped"
        );
        assert_eq!(state.page_scroll_y, Some(0.0));

        apply_pending_early_scroll(&mut state);
        assert_eq!(state.streaming.pending_scroll_delta, 0.0);
        assert!(
            state.page_scroll_y.unwrap() > 300.0,
            "queued early scroll inputs must apply once layout is resolved: {:?}",
            state.page_scroll_y
        );
    }

    #[test]
    fn reader_page_runtime_executes_scripts_handles_prevent_default_and_resets_on_navigation() {
        let dir = std::env::temp_dir().join(format!(
            "blitz-main-js-nav-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let page1 = dir.join("page1.html");
        let page2 = dir.join("page2.html");
        std::fs::write(
            &page1,
            r#"<!doctype html><html><head><title>Page 1</title><script>
                document.addEventListener("DOMContentLoaded", () => {
                    document.getElementById("msg").textContent = "Booted 1";
                    document.getElementById("stay").addEventListener("click", (e) => {
                        e.preventDefault();
                        document.getElementById("msg").textContent = "Stayed on 1";
                    });
                });
            </script></head><body>
                <p id="msg">Initial</p>
                <a id="stay" href="page2.html">Stay</a>
                <a id="go" href="page2.html">Go</a>
            </body></html>"#,
        )
        .unwrap();
        std::fs::write(
            &page2,
            r#"<!doctype html><html><head><title>Page 2</title><script>
                document.getElementById("msg2").textContent = "Booted 2";
            </script></head><body><p id="msg2">Initial 2</p></body></html>"#,
        )
        .unwrap();

        let location = PageLocation::from_path(&page1).unwrap();
        let (opened, effective) = load_location_with_final_url(&location, 80, 20).unwrap();
        let mut state = BrowserLoopState {
            document: Rc::new(RefCell::new(opened)),
            history: Some(BrowserHistory::new(effective)),
            runtime: None,
            runtime_document_id: None,
            chrome: None,
            status: "Page 1".into(),
            streaming: StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: true,
                status_is_transient: false,
                loading_stopped: false,
                video_playback: None,
            },
            cols: 80,
            rows: 20,
            last_drawn_size: None,
            dirty: false,
            rendered_generation: None,
            last_screen: None,
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };

        sync_page_runtime(&mut state);
        let msg_text = |state: &BrowserLoopState| {
            let doc = state.document.borrow();
            doc.get_element_by_id("msg")
                .and_then(|id| doc.get_node(id))
                .map(|n| n.text_content())
                .unwrap_or_default()
        };
        assert_eq!(msg_text(&state), "Booted 1");

        // Clicking #stay calls preventDefault(), updates DOM, and remains on page 1.
        let stay_id = state.document.borrow().get_element_by_id("stay").unwrap();
        activate_link(&mut state, stay_id);
        assert_eq!(msg_text(&state), "Stayed on 1");
        assert!(state.history.as_ref().unwrap().current().location.url.as_str().ends_with("page1.html"));

        // Clicking #go navigates to page 2 and replaces the runtime cleanly.
        let go_id = state.document.borrow().get_element_by_id("go").unwrap();
        activate_link(&mut state, go_id);
        sync_page_runtime(&mut state);
        let msg2 = {
            let doc = state.document.borrow();
            doc.get_node(doc.get_element_by_id("msg2").unwrap())
                .unwrap()
                .text_content()
        };
        assert_eq!(msg2, "Booted 2");
        // Verify empty placeholder documents (before HTTP headers arrive) do not panic.
        let placeholder_loc = PageLocation::from_url(
            blitz_traits::net::Url::parse("https://example.test/").unwrap(),
        )
        .unwrap();
        let placeholder_doc = empty_reader_document(&placeholder_loc, 80, 20).unwrap();
        let mut placeholder_state = BrowserLoopState {
            document: Rc::new(RefCell::new(placeholder_doc)),
            history: Some(BrowserHistory::new(placeholder_loc)),
            runtime: None,
            runtime_document_id: None,
            chrome: None,
            status: "Loading...".into(),
            streaming: StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: false,
                status_is_transient: true,
                loading_stopped: false,
                video_playback: None,
            },
            cols: 80,
            rows: 20,
            last_drawn_size: None,
            dirty: false,
            rendered_generation: None,
            last_screen: None,
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };
        sync_page_runtime(&mut placeholder_state);
        assert!(placeholder_state.runtime.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_chrome_bar_navigates_reloads_and_supports_ctrl_shortcuts() {
        let dir = std::env::temp_dir().join(format!(
            "blitz-chrome-nav-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let page1 = dir.join("one.html");
        let page2 = dir.join("two.html");
        std::fs::write(
            &page1,
            "<!doctype html><html><head><title>Page One</title></head><body><p>First body</p></body></html>",
        )
        .unwrap();
        std::fs::write(
            &page2,
            "<!doctype html><html><head><title>Page Two</title></head><body><p>Second body</p></body></html>",
        )
        .unwrap();

        let location = PageLocation::from_path(&page1).unwrap();
        let (opened, effective) = load_location_with_final_url(&location, 80, 19).unwrap();
        let mut state = BrowserLoopState {
            document: Rc::new(RefCell::new(opened)),
            history: Some(BrowserHistory::new(effective.clone())),
            runtime: None,
            runtime_document_id: None,
            chrome: Some(BrowserChrome::new(effective.url.as_str())),
            status: "Page One".into(),
            streaming: StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: true,
                status_is_transient: false,
                loading_stopped: false,
                video_playback: None,
            },
            cols: 80,
            rows: 20,
            last_drawn_size: None,
            dirty: false,
            rendered_generation: None,
            last_screen: None,
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };

        // Ctrl-L focuses address bar, Ctrl-U clears, typing page2 path + Enter navigates.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('l'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert!(state.chrome.as_ref().unwrap().is_editing());
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('u'),
                KeyModifiers::CONTROL,
            ))
        ));
        for ch in page2.to_str().unwrap().chars() {
            assert!(
                !handle_terminal_event(
                    &mut state,
                    Event::Key(crossterm::event::KeyEvent::from(KeyCode::Char(ch)))
                ),
                "typing {ch:?} in URL bar must not quit browser"
            );
        }
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::from(KeyCode::Enter))
        ));
        assert!(!state.chrome.as_ref().unwrap().is_editing());
        assert_eq!(state.status, "Page Two");

        // Clicking Back (col 1, row 0) returns to Page One.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 1,
                row: 0,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert_eq!(state.status, "Page One");

        // Lowercase Ctrl-F moves forward to Page Two, Ctrl-B back to Page One, Ctrl-R reloads.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('f'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert_eq!(state.status, "Page Two");
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('b'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert_eq!(state.status, "Page One");
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('r'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert_eq!(state.status, "Page One");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn text_selection_drag_and_ctrl_c_copies_without_exiting_and_preserves_link_click() {
        let dir = std::env::temp_dir().join(format!(
            "blitz-tui-selection-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let page1 = dir.join("one.html");
        let page2 = dir.join("two.html");
        std::fs::write(
            &page1,
            "<!doctype html><html><head><title>Page One</title></head><body style='margin:0'><p style='margin:0;line-height:20px'>Copyable text and <a href='two.html'>NextPage</a></p></body></html>",
        )
        .unwrap();
        std::fs::write(
            &page2,
            "<!doctype html><html><head><title>Page Two</title></head><body style='margin:0'><p>Second page</p></body></html>",
        )
        .unwrap();

        let location = PageLocation::from_path(&page1).unwrap();
        let (opened, effective) = load_location_with_final_url(&location, 80, 19).unwrap();
        let mut screen = renderer::render_document(&opened, 80, 19, "Page One");
        let chrome = BrowserChrome::new(effective.url.as_str());
        screen.prepend_chrome_row(chrome.render_cells(80));

        let mut state = BrowserLoopState {
            document: Rc::new(RefCell::new(opened)),
            history: Some(BrowserHistory::new(effective)),
            runtime: None,
            runtime_document_id: None,
            chrome: Some(chrome),
            status: "Page One".into(),
            streaming: StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: true,
                status_is_transient: false,
                loading_stopped: false,
                video_playback: None,
            },
            cols: 80,
            rows: 20,
            last_drawn_size: None,
            dirty: false,
            rendered_generation: None,
            last_screen: Some(screen),
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };

        // Ctrl-C with no selection does NOT exit.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert!(state.pending_clipboard_copy.is_none());

        // Drag across "Copyable" on row 1 (below row 0 chrome), cols 0..=7.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 7,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 7,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(state.selection.is_active());

        // Ctrl-C copies "Copyable" without exiting.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert_eq!(state.pending_clipboard_copy.as_deref(), Some("Copyable"));
        assert_eq!(state.status, "Copied 8 chars");

        // First Esc clears selection without exiting; second Esc exits.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::from(KeyCode::Esc))
        ));
        assert!(!state.selection.is_active());
        assert!(handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::from(KeyCode::Esc))
        ));

        // Plain click (Down + Up without drag) on "NextPage" link (col 20, row 1) navigates.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 20,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 20,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert_eq!(state.status, "Page Two");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn text_selection_persists_and_extends_while_scrolling_and_copies_offscreen_text() {
        let dir = std::env::temp_dir().join(format!(
            "blitz-tui-selection-scroll-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let page = dir.join("tall.html");
        let mut paragraphs = String::new();
        for i in 0..30 {
            paragraphs.push_str(&format!(
                "<p style='margin:0;line-height:20px'>Para {i:02} body text</p>"
            ));
        }
        std::fs::write(
            &page,
            format!(
                "<!doctype html><html><head><title>Tall</title></head><body style='margin:0'>{paragraphs}</body></html>"
            ),
        )
        .unwrap();

        let location = PageLocation::from_path(&page).unwrap();
        let (opened, effective) = load_location_with_final_url(&location, 80, 11).unwrap();
        let mut render_cache = renderer::RenderCache::default();
        let mut screen = renderer::render_document_at_scroll_with_cache(
            &opened,
            80,
            11,
            "Tall",
            0.0,
            &mut render_cache,
        );
        let chrome = BrowserChrome::new(effective.url.as_str());
        screen.prepend_chrome_row(chrome.render_cells(80));

        let mut state = BrowserLoopState {
            document: Rc::new(RefCell::new(opened)),
            history: Some(BrowserHistory::new(effective)),
            runtime: None,
            runtime_document_id: None,
            chrome: Some(chrome),
            status: "Tall".into(),
            streaming: StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: true,
                status_is_transient: false,
                loading_stopped: false,
                video_playback: None,
            },
            cols: 80,
            rows: 12,
            last_drawn_size: None,
            dirty: false,
            rendered_generation: None,
            last_screen: Some(screen),
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache,
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };

        // Start dragging on Para 00 (row 1, col 0).
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(state.selection.is_dragging());

        // Wheel scroll down 3 times while mouse button is held down at (10, 5).
        for _ in 0..3 {
            assert!(!handle_terminal_event(
                &mut state,
                Event::Mouse(crossterm::event::MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 10,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                })
            ));
        }
        assert!(
            state.selection.is_dragging(),
            "scrolling during drag must preserve and extend selection"
        );

        // Re-render at scrolled offset and refresh focus like run_browser does.
        let scrolled_y = state.page_scroll_y.unwrap();
        assert!(scrolled_y >= 200.0, "expected scroll_y >= 200, got {scrolled_y}");
        let mut scrolled = renderer::render_document_at_scroll_with_cache(
            &state.document.borrow(),
            80,
            11,
            "Tall",
            scrolled_y,
            &mut state.render_cache,
        );
        scrolled.prepend_chrome_row(state.chrome.as_ref().unwrap().render_cells(80));
        state.selection.refresh_focus_after_scroll(&scrolled);
        state.selection.apply_to_screen(&mut scrolled);
        state.last_screen = Some(scrolled);

        // Release mouse at (10, 5) and copy with Ctrl-C.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(state.selection.is_active());
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))
        ));
        let copied = state.pending_clipboard_copy.clone().unwrap_or_default();
        assert!(copied.starts_with("Para 00 body text"), "copied={copied:?}");
        assert!(copied.contains("Para 05 body text"), "copied={copied:?}");

        // Scrolling after release preserves completed selection highlight/copy.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(
            state.selection.is_active(),
            "scrolling after mouse release must preserve selection"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selection_conventions_click_cancel_shift_extend_multiclick_ctrl_a_and_lifecycle() {
        let dir = std::env::temp_dir().join(format!(
            "blitz-tui-selection-conv-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let page1 = dir.join("one.html");
        let page2 = dir.join("two.html");
        let mut body = String::from("<p style='margin:0;line-height:20px'>Alpha Beta Gamma <a href='two.html'>NextPage</a></p>");
        for i in 0..20 {
            body.push_str(&format!(
                "<p style='margin:0;line-height:20px'>Para {i:02} body text endmark</p>"
            ));
        }
        std::fs::write(
            &page1,
            format!("<!doctype html><html><head><title>Page One</title></head><body style='margin:0'>{body}</body></html>"),
        )
        .unwrap();
        std::fs::write(
            &page2,
            "<!doctype html><html><head><title>Page Two</title></head><body style='margin:0'><p>Second page</p></body></html>",
        )
        .unwrap();

        let location = PageLocation::from_path(&page1).unwrap();
        let (opened, effective) = load_location_with_final_url(&location, 80, 11).unwrap();
        let mut screen = renderer::render_document(&opened, 80, 11, "Page One");
        let chrome = BrowserChrome::new(effective.url.as_str());
        screen.prepend_chrome_row(chrome.render_cells(80));

        let mut state = BrowserLoopState {
            document: Rc::new(RefCell::new(opened)),
            history: Some(BrowserHistory::new(effective)),
            runtime: None,
            runtime_document_id: None,
            chrome: Some(chrome),
            status: "Page One".into(),
            streaming: StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: true,
                status_is_transient: false,
                loading_stopped: false,
                video_playback: None,
            },
            cols: 80,
            rows: 12,
            last_drawn_size: None,
            dirty: false,
            rendered_generation: None,
            last_screen: Some(screen),
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };

        let click = |state: &mut BrowserLoopState, col: u16, row: u16, mods: KeyModifiers| {
            assert!(!handle_terminal_event(
                state,
                Event::Mouse(crossterm::event::MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: col,
                    row,
                    modifiers: mods,
                })
            ));
            assert!(!handle_terminal_event(
                state,
                Event::Mouse(crossterm::event::MouseEvent {
                    kind: MouseEventKind::Up(MouseButton::Left),
                    column: col,
                    row,
                    modifiers: mods,
                })
            ));
        };

        // 1. Drag to select "Alpha", then click outside (col 12) cancels highlight & marks dirty.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 0,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 4,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(!handle_terminal_event(
            &mut state,
            Event::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 4,
                row: 1,
                modifiers: KeyModifiers::NONE,
            })
        ));
        assert!(state.selection.is_active());
        state.dirty = false;
        click(&mut state, 12, 1, KeyModifiers::NONE);
        assert!(!state.selection.is_active());
        assert!(state.dirty);

        // 2. Click on row 1 col 0 ("Alpha"), scroll down, Shift+Click on a scrolled paragraph -> extends across scroll.
        click(&mut state, 0, 1, KeyModifiers::NONE);
        for _ in 0..5 {
            assert!(!handle_terminal_event(
                &mut state,
                Event::Mouse(crossterm::event::MouseEvent {
                    kind: MouseEventKind::ScrollDown,
                    column: 5,
                    row: 5,
                    modifiers: KeyModifiers::NONE,
                })
            ));
        }
        let scrolled_screen = render_state_screen(&mut state, 11);
        state.last_screen = Some(scrolled_screen);
        click(&mut state, 12, 5, KeyModifiers::SHIFT);
        assert!(state.selection.is_active());
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))
        ));
        let copied = state.pending_clipboard_copy.clone().unwrap_or_default();
        assert!(copied.starts_with("Alpha Beta"), "copied={copied:?}");
        assert!(copied.contains("Para "), "copied={copied:?}");

        // Scroll back to top and confirm Shift+Click on link extends selection without navigating.
        state.page_scroll_y = Some(0.0);
        state.last_screen = Some(render_state_screen(&mut state, 11));
        click(&mut state, 0, 1, KeyModifiers::NONE);
        click(&mut state, 20, 1, KeyModifiers::SHIFT);
        assert_ne!(state.status, "Page Two");
        assert!(
            state
                .history
                .as_ref()
                .unwrap()
                .current()
                .location
                .url
                .as_str()
                .ends_with("one.html")
        );
        assert!(state.selection.is_active());

        // 3. Double-click selects word ("Beta"), triple-click selects full paragraph.
        click(&mut state, 7, 1, KeyModifiers::NONE);
        click(&mut state, 7, 1, KeyModifiers::NONE);
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert_eq!(state.pending_clipboard_copy.as_deref(), Some("Beta"));
        click(&mut state, 7, 1, KeyModifiers::NONE);
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))
        ));
        let triple = state.pending_clipboard_copy.clone().unwrap_or_default();
        assert!(triple.contains("Alpha Beta Gamma NextPage"), "triple={triple:?}");

        // 4. Ctrl-A selects full document (even off-screen Para 19), while Ctrl-A in URL bar keeps readline start.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('a'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
            ))
        ));
        let all = state.pending_clipboard_copy.clone().unwrap_or_default();
        assert!(all.contains("Alpha Beta") && all.contains("Para 19 body text endmark"));

        // Ctrl-L opens address bar; Ctrl-A there should NOT break URL edit behavior.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('l'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert!(state.chrome.as_ref().unwrap().is_editing());
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Char('a'),
                KeyModifiers::CONTROL,
            ))
        ));
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::from(KeyCode::Esc))
        ));

        // 5. Shift+Arrow keys extend from collapsed anchor, plain Down still scrolls, Resize preserves, Reload clears.
        click(&mut state, 0, 1, KeyModifiers::NONE);
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Right,
                KeyModifiers::SHIFT | KeyModifiers::CONTROL,
            ))
        ));
        assert!(state.selection.is_active());
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Left,
                KeyModifiers::SHIFT,
            ))
        ));
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::new(
                KeyCode::Down,
                KeyModifiers::SHIFT,
            ))
        ));
        assert!(state.selection.is_active());

        assert!(!handle_terminal_event(&mut state, Event::Resize(90, 14)));
        assert!(
            state.selection.is_active(),
            "resize must preserve DOM-anchored selection"
        );

        let before_scroll = state.page_scroll_y.unwrap_or(0.0);
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::from(KeyCode::Down))
        ));
        assert!(state.page_scroll_y.unwrap_or(0.0) > before_scroll);

        // Reload clears selection.
        assert!(!handle_terminal_event(
            &mut state,
            Event::Key(crossterm::event::KeyEvent::from(KeyCode::Char('r')))
        ));
        assert!(!state.selection.is_active());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chrome_stays_loading_and_stop_works_while_critical_css_is_pending() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };

        let css_gate = Arc::new(AtomicBool::new(false));
        let css_gate_srv = Arc::clone(&css_gate);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let stopping = Arc::new(AtomicBool::new(false));
        let stopping_srv = Arc::clone(&stopping);
        let (css_requested_tx, css_requested_rx) = mpsc::channel();

        let server_thread = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stopping_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let css_gate = Arc::clone(&css_gate_srv);
                        let stopping = Arc::clone(&stopping_srv);
                        let css_tx = css_requested_tx.clone();
                        std::thread::spawn(move || {
                            let reader_stream = stream.try_clone().unwrap();
                            let mut reader = BufReader::new(reader_stream);
                            let mut req = String::new();
                            let _ = reader.read_line(&mut req);
                            let path = req.split_whitespace().nth(1).unwrap_or("/");
                            loop {
                                let mut line = String::new();
                                match reader.read_line(&mut line) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) if line == "\r\n" => break,
                                    Ok(_) => {}
                                }
                            }
                            if path == "/style.css" {
                                let _ = css_tx.send(());
                                while !css_gate.load(Ordering::Acquire)
                                    && !stopping.load(Ordering::Acquire)
                                {
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                                let body = b"body{color:rgb(10,20,30)}";
                                let _ = write!(
                                    stream,
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(body);
                            } else {
                                let body = b"<!doctype html><html><head><title>Blocked Page</title><link rel=\"stylesheet\" href=\"/style.css\"></head><body><p>Visible Body</p></body></html>";
                                let _ = write!(
                                    stream,
                                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = stream.write_all(body);
                            }
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let url = blitz_traits::net::Url::parse(&format!("http://{addr}/page")).unwrap();
        let location = PageLocation::from_url(url).unwrap();
        let mut pending = PendingHttpNavigation::start(location.clone()).unwrap();
        let started = Instant::now();
        let (document, mut stream) = loop {
            match pending.poll(100, 20) {
                Ok(NavigationPoll::Ready {
                    document, stream, ..
                }) => break (document, stream),
                Ok(NavigationPoll::Error(err)) => panic!("unexpected error: {err}"),
                Err(next) => {
                    assert!(started.elapsed() < Duration::from_secs(2));
                    pending = next;
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };

        // Drain the HTML body stream completely while /style.css stays held open.
        let started = Instant::now();
        loop {
            let batch = stream.poll_batch();
            if batch.changed {
                document.borrow_mut().resolve(0.0);
            }
            if batch.finished {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            css_requested_rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "/style.css request should be in flight"
        );
        assert!(
            document.borrow().has_pending_critical_resources(),
            "stylesheet should still be pending after HTML finishes"
        );

        let chrome = BrowserChrome::new(location.url.as_str());
        let mut state = BrowserLoopState {
            document,
            history: Some(BrowserHistory::new(location.clone())),
            runtime: None,
            runtime_document_id: None,
            chrome: Some(chrome),
            status: loading_status_label(&location),
            streaming: StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: false,
                status_is_transient: true,
                loading_stopped: false,
                video_playback: None,
            },
            cols: 100,
            rows: 20,
            last_drawn_size: None,
            dirty: false,
            rendered_generation: None,
            last_screen: None,
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };

        sync_chrome_state(&mut state);
        let mut status_screen = renderer::render_status_screen(100, 19, &state.status);
        status_screen.prepend_chrome_row(state.chrome.as_ref().unwrap().render_cells(100));
        let chrome_row = status_screen.row_text(0);
        assert!(
            chrome_row.contains('×'),
            "chrome must stay in Stop ('×') state while critical CSS still blocks paint, got: {chrome_row:?}"
        );

        // Clicking '×' while critical CSS is pending must stop loading,
        // clear pending critical resources, and mark dirty so UI stops spinner immediately.
        let reload_col = ChromeLayout::compute(100).reload.start;
        handle_chrome_click(&mut state, reload_col);
        assert_eq!(state.status, "Stopped");
        assert!(
            !state.document.borrow().has_pending_critical_resources(),
            "stopping navigation must clear pending critical resources so body is not stuck blank"
        );
        assert!(
            document_has_resolved_layout(&state.document.borrow()),
            "stopping during critical CSS should allow parsed DOM to lay out"
        );

        css_gate.store(true, Ordering::Release);
        stopping.store(true, Ordering::Release);
        let _ = server_thread.join();
    }

    #[test]
    fn progressive_loop_holds_loading_chrome_and_repaints_across_css_finish_and_ctrl_f() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
            mpsc,
        };

        let css_a_gate = Arc::new(AtomicBool::new(false));
        let css_a_gate_srv = Arc::clone(&css_a_gate);
        let css_b_gate = Arc::new(AtomicBool::new(false));
        let css_b_gate_srv = Arc::clone(&css_b_gate);
        let tail_b_gate = Arc::new(AtomicBool::new(false));
        let tail_b_gate_srv = Arc::clone(&tail_b_gate);
        let stopping = Arc::new(AtomicBool::new(false));
        let stopping_srv = Arc::clone(&stopping);
        let (css_a_tx, css_a_rx) = mpsc::channel();
        let (css_b_tx, css_b_rx) = mpsc::channel();

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server_thread = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            while !stopping_srv.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let css_a_gate = Arc::clone(&css_a_gate_srv);
                        let css_b_gate = Arc::clone(&css_b_gate_srv);
                        let tail_b_gate = Arc::clone(&tail_b_gate_srv);
                        let stopping = Arc::clone(&stopping_srv);
                        let css_a_tx = css_a_tx.clone();
                        let css_b_tx = css_b_tx.clone();
                        std::thread::spawn(move || {
                            let reader_stream = stream.try_clone().unwrap();
                            let mut reader = BufReader::new(reader_stream);
                            let mut req = String::new();
                            let _ = reader.read_line(&mut req);
                            let path = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
                            loop {
                                let mut line = String::new();
                                match reader.read_line(&mut line) {
                                    Ok(0) | Err(_) => break,
                                    Ok(_) if line == "\r\n" => break,
                                    Ok(_) => {}
                                }
                            }
                            let wait_gate = |gate: &AtomicBool| {
                                while !gate.load(Ordering::Acquire) && !stopping.load(Ordering::Acquire)
                                {
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                            };
                            match path.as_str() {
                                "/a.html" => {
                                    let body = b"<!doctype html><html><head><title>Alpha Title</title><link rel=\"stylesheet\" href=\"/a.css\"></head><body><p>Alpha Body Text</p></body></html>";
                                    let _ = write!(
                                        stream,
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = stream.write_all(body);
                                }
                                "/a.css" => {
                                    let _ = css_a_tx.send(());
                                    wait_gate(&css_a_gate);
                                    let body = b"body{color:rgb(15,25,35)}";
                                    let _ = write!(
                                        stream,
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = stream.write_all(body);
                                }
                                "/b.html" => {
                                    // The target arrives in a later HTML chunk after critical CSS settles.
                                    let chunk1 = b"<!doctype html><html><head><title>Beta Title</title><link rel=\"stylesheet\" href=\"/b.css\"></head><body><p>Beta Body Text</p>";
                                    let chunk2 = b"<div style=\"height:1200px\"></div><h2 id=\"beta-target\">Beta Target</h2><div style=\"height:1200px\"></div></body></html>";
                                    let _ = write!(
                                        stream,
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:X}\r\n",
                                        chunk1.len()
                                    );
                                    let _ = stream.write_all(chunk1);
                                    let _ = write!(stream, "\r\n");
                                    let _ = stream.flush();
                                    wait_gate(&tail_b_gate);
                                    let _ = write!(stream, "{:X}\r\n", chunk2.len());
                                    let _ = stream.write_all(chunk2);
                                    let _ = write!(stream, "\r\n0\r\n\r\n");
                                }
                                "/b.css" => {
                                    let _ = css_b_tx.send(());
                                    wait_gate(&css_b_gate);
                                    let body = b"body{color:rgb(40,50,60)}";
                                    let _ = write!(
                                        stream,
                                        "HTTP/1.1 200 OK\r\nContent-Type: text/css\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        body.len()
                                    );
                                    let _ = stream.write_all(body);
                                }
                                _ => {
                                    let _ = write!(
                                        stream,
                                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    );
                                }
                            }
                            let _ = stream.flush();
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let loc_a = PageLocation::from_url(
            blitz_traits::net::Url::parse(&format!("http://{addr}/a.html")).unwrap(),
        )
        .unwrap();
        let mut loc_b_url = blitz_traits::net::Url::parse(&format!("http://{addr}/b.html")).unwrap();
        loc_b_url.set_fragment(Some("beta-target"));
        let loc_b = PageLocation::from_url(loc_b_url).unwrap();

        let placeholder = Rc::new(RefCell::new(empty_reader_document(&loc_a, 140, 19).unwrap()));
        let mut streaming = StreamingState {
            loading_stopped: false,
            video_playback: None,
            page_has_painted: false,
            status_is_transient: true,
            ..StreamingState::default()
        };
        let status = match streaming.start_http_navigation(loc_a.clone(), NavigationKind::Initial, None) {
            Ok(()) => loading_status_label(&loc_a),
            Err(err) => panic!("failed to start navigation: {err}"),
        };
        let mut observed_gen = resource_completion_generation();
        let mut state = BrowserLoopState {
            document: placeholder,
            history: Some(BrowserHistory::new(loc_a.clone())),
            runtime: None,
            runtime_document_id: None,
            chrome: Some(BrowserChrome::new(loc_a.url.as_str())),
            status,
            streaming,
            cols: 140,
            rows: 20,
            last_drawn_size: None,
            dirty: true,
            rendered_generation: None,
            last_screen: None,
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };

        let step_once = |state: &mut BrowserLoopState, obs: &mut u64| {
            pump_navigation_and_resources(state, obs);
            let (generation, ready) = reconcile_layout_scroll_and_chrome(state);
            if let Some(screen) = render_frame_if_needed(state, generation, ready) {
                state.last_screen = Some(screen);
            }
            ready
        };

        // 1. Wait until HTML A finishes streaming while /a.css is requested and still held open.
        let started = Instant::now();
        let mut saw_css_a = false;
        while state.streaming.inflight.is_some()
            || state.streaming.active_stream.is_some()
            || !saw_css_a
        {
            assert!(started.elapsed() < Duration::from_secs(2), "page A stream/CSS did not start in time");
            step_once(&mut state, &mut observed_gen);
            if css_a_rx.try_recv().is_ok() {
                saw_css_a = true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let blocked_ready = step_once(&mut state, &mut observed_gen);
        assert!(
            !blocked_ready,
            "page A must not mark ready_to_paint before /a.css completes"
        );
        let screen = state.last_screen.as_ref().unwrap();
        let blocked_chrome = screen.row_text(0);
        let blocked_status = screen.row_text(19);
        assert!(
            blocked_chrome.contains('×'),
            "chrome must keep '×' while critical stylesheet blocks paint: {blocked_chrome:?}"
        );
        assert!(
            !blocked_chrome.contains('↻'),
            "chrome must not prematurely flip to '↻' over blank body: {blocked_chrome:?}"
        );
        assert!(
            !blocked_status.contains("Alpha Title"),
            "status bar must not show page title while body is blank: {blocked_status:?}"
        );

        // Release /a.css and confirm body, title, and chrome flip to '↻' automatically.
        css_a_gate.store(true, Ordering::Release);
        let started = Instant::now();
        loop {
            let ready = step_once(&mut state, &mut observed_gen);
            if ready && !is_navigation_loading(&state) {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(2), "page A timed out waiting for CSS");
            std::thread::sleep(Duration::from_millis(5));
        }
        let screen_a = state.last_screen.as_ref().unwrap();
        assert!(screen_a.row_text(0).contains('↻'), "chrome should now show '↻': {:?}", screen_a.row_text(0));
        assert!(screen_a.row_text(19).contains("Alpha Title"), "status should now show title: {:?}", screen_a.row_text(19));
        let body_a: String = (1..19).map(|r| screen_a.row_text(r)).collect::<Vec<_>>().join("\n");
        assert!(body_a.contains("Alpha Body Text"), "body A missing:\n{body_a}");

        // 2. Navigate to B: release /b.css BEFORE EOF chunk finishes, then release EOF chunk
        //    so batch.finished arrives when DOM already painted -> chrome must still flip '×' -> '↻'.
        navigate_to_location_progressive(&mut state, loc_b);
        let started = Instant::now();
        while css_b_rx.try_recv().is_err() {
            assert!(started.elapsed() < Duration::from_secs(2), "page B did not request /b.css");
            step_once(&mut state, &mut observed_gen);
            std::thread::sleep(Duration::from_millis(5));
        }
        css_b_gate.store(true, Ordering::Release);
        let started = Instant::now();
        loop {
            let ready = step_once(&mut state, &mut observed_gen);
            if ready && state.streaming.page_has_painted {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(2), "page B did not paint before EOF");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            state.last_screen.as_ref().unwrap().row_text(0).contains('×'),
            "chrome must keep '×' while HTML EOF chunk is still open"
        );
        assert!(
            state.streaming.pending_fragment_scroll.is_some(),
            "the fragment remains pending while its target is in a later chunk"
        );
        assert!(
            state.document.borrow().get_fragment_target("beta-target").is_none(),
            "the target has not arrived in the current streamed DOM"
        );
        tail_b_gate.store(true, Ordering::Release);
        let started = Instant::now();
        loop {
            step_once(&mut state, &mut observed_gen);
            if !is_navigation_loading(&state)
                && state.last_screen.as_ref().unwrap().row_text(0).contains('↻')
            {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(2), "chrome stayed stuck on '×' after stream EOF");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            state.history.as_ref().unwrap().current().location.url.fragment(),
            Some("beta-target")
        );
        assert!(
            state.page_scroll_y.unwrap() > 1_000.0,
            "the target arriving in the later HTML chunk becomes the reading position; scroll={:?}, pending={}, stream={}, range={}",
            state.page_scroll_y,
            state.streaming.pending_fragment_scroll.is_some(),
            state.streaming.active_stream.is_some(),
            state.scroll_range_cache.range()
        );
        assert!(
            state.last_screen.as_ref().unwrap().row_text(1).contains("Beta Target"),
            "the late fragment target should be visible"
        );
        assert!(state.streaming.pending_fragment_scroll.is_none());

        // 3. History Back (Ctrl-B) -> A, then Forward (Ctrl-F) -> B cleanly without stuck blank/×.
        let pump_settled = |state: &mut BrowserLoopState, obs: &mut u64, expected_title: &str, expected_body: &str| {
            let started = Instant::now();
            loop {
                step_once(state, obs);
                if !is_navigation_loading(state)
                    && state.streaming.page_has_painted
                    && let Some(screen) = state.last_screen.as_ref()
                    && screen.row_text(0).contains('↻')
                    && screen.row_text(19).contains(expected_title)
                    && (1..19).any(|r| screen.row_text(r).contains(expected_body))
                {
                    return;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(3),
                    "history navigation to {expected_title} did not settle (loading={}, painted={}, status={:?}, chrome={:?}, body={:?})",
                    is_navigation_loading(state),
                    state.streaming.page_has_painted,
                    state.status,
                    state.last_screen.as_ref().map(|s| s.row_text(0)),
                    state.last_screen.as_ref().map(|s| (1..19).map(|r| s.row_text(r)).collect::<Vec<_>>().join("|")),
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };

        navigate_state_history(&mut state, true, 19);
        pump_settled(&mut state, &mut observed_gen, "Alpha Title", "Alpha Body Text");

        navigate_state_history(&mut state, false, 19);
        pump_settled(&mut state, &mut observed_gen, "Beta Title", "Beta Target");

        // 4. Error response (404 / transport failure) must stop loading indicator and show '↻' retry.
        let loc_err = PageLocation::from_url(
            blitz_traits::net::Url::parse(&format!("http://{addr}/missing.html")).unwrap(),
        )
        .unwrap();
        let placeholder_err = Rc::new(RefCell::new(empty_reader_document(&loc_err, 140, 19).unwrap()));
        let mut err_streaming = StreamingState {
            loading_stopped: false,
            video_playback: None,
            page_has_painted: false,
            status_is_transient: false,
            ..StreamingState::default()
        };
        let err_status = match err_streaming.start_http_navigation(loc_err.clone(), NavigationKind::Initial, None) {
            Ok(()) => loading_status_label(&loc_err),
            Err(err) => panic!("failed to start err nav: {err}"),
        };
        let mut err_state = BrowserLoopState {
            document: placeholder_err,
            history: Some(BrowserHistory::new(loc_err.clone())),
            runtime: None,
            runtime_document_id: None,
            chrome: Some(BrowserChrome::new(loc_err.url.as_str())),
            status: err_status,
            streaming: err_streaming,
            cols: 140,
            rows: 20,
            last_drawn_size: None,
            dirty: true,
            rendered_generation: None,
            last_screen: None,
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };
        let started = Instant::now();
        while !err_state.status.starts_with("Could not open page:") {
            assert!(started.elapsed() < Duration::from_secs(2), "404 navigation did not fail cleanly");
            step_once(&mut err_state, &mut observed_gen);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !is_navigation_loading(&err_state),
            "failed navigation must not keep loading state active"
        );
        assert!(
            err_state.last_screen.as_ref().unwrap().row_text(0).contains('↻'),
            "failed navigation must flip chrome button to '↻' retry: {:?}",
            err_state.last_screen.as_ref().unwrap().row_text(0)
        );

        stopping.store(true, Ordering::Release);
        let _ = server_thread.join();
    }

    fn make_form_test_state(name: &str, html: &str, cols: u16, rows: u16) -> (std::path::PathBuf, BrowserLoopState) {
        let dir = std::env::temp_dir().join(format!(
            "blitz-tui-forms-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let page = dir.join("index.html");
        std::fs::write(&page, html).unwrap();
        let location = PageLocation::from_path(&page).unwrap();
        let content_rows = content_rows_for(rows, true);
        let (opened, effective) = load_location_with_final_url(&location, cols, content_rows).unwrap();
        let document = Rc::new(RefCell::new(opened));
        let chrome = BrowserChrome::new(effective.url.as_str());
        let status = page_label(&document, &effective);
        let mut state = BrowserLoopState {
            document,
            history: Some(BrowserHistory::new(effective)),
            runtime: None,
            runtime_document_id: None,
            chrome: Some(chrome),
            status,
            streaming: StreamingState {
                inflight: None,
                active_stream: None,
                pending_scroll_restore: None,
                pending_fragment_scroll: None,
                pending_scroll_delta: 0.0,
                page_has_painted: true,
                status_is_transient: false,
                loading_stopped: false,
                video_playback: None,
            },
            cols,
            rows,
            last_drawn_size: None,
            dirty: true,
            rendered_generation: None,
            last_screen: None,
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };
        sync_page_runtime(&mut state);
        refresh_form_test_screen(&mut state);
        (dir, state)
    }

    fn refresh_form_test_screen(state: &mut BrowserLoopState) {
        let content_rows = content_rows_for(state.rows, state.chrome.is_some());
        let screen = render_state_screen(state, content_rows);
        state.last_screen = Some(screen);
    }

    fn press_key(state: &mut BrowserLoopState, code: KeyCode, modifiers: KeyModifiers) -> bool {
        let quit = handle_terminal_event(
            state,
            Event::Key(crossterm::event::KeyEvent::new(code, modifiers)),
        );
        refresh_form_test_screen(state);
        quit
    }

    fn click_text(state: &mut BrowserLoopState, needle: &str) {
        refresh_form_test_screen(state);
        let (col, row) = {
            let screen = state.last_screen.as_ref().unwrap();
            (1..screen.rows().saturating_sub(1))
                .find_map(|r| {
                    let text = screen.row_text(r);
                    text.find(needle).map(|byte_idx| {
                        (unicode_width::UnicodeWidthStr::width(&text[..byte_idx]) as u16 + 1, r)
                    })
                })
                .unwrap_or_else(|| {
                    let dump = (0..screen.rows())
                        .map(|r| format!("{r:02} {}", screen.row_text(r)))
                        .collect::<Vec<_>>()
                        .join("\n");
                    panic!("could not find {needle:?} in screen:\n{dump}");
                })
        };
        let down = Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        });
        let up = Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        });
        assert!(!handle_terminal_event(state, down));
        assert!(!handle_terminal_event(state, up));
        refresh_form_test_screen(state);
    }

    #[test]
    fn textarea_clicks_and_vertical_caret_navigation_follow_wrapped_rows_after_scroll() {
        let (dir, mut state) = make_form_test_state(
            "textarea-wrapped-click",
            r#"<!doctype html><html><head><style>
                html,body{margin:0;font:16px/20px monospace}
                textarea{box-sizing:border-box;width:20vw;height:80px;padding:0;border:1px solid #888;font:inherit}
            </style></head><body>
                <textarea id="ta">initial</textarea>
            </body></html>"#,
            100,
            16,
        );
        let ta = state.document.borrow().query_selector("#ta").unwrap().unwrap();
        let raw = "Alpha beta gamma delta epsilon zeta 你好 eta theta iota kappa lambda";
        focus_control_or_node(&mut state, Some(ta));
        {
            let mut doc = state.document.borrow_mut();
            forms::set_text_control_value(&mut doc, ta, raw);
            doc.resolve(0.0);
        }
        state.dirty = true;
        refresh_form_test_screen(&mut state);
        let scroll_offset = state
            .document
            .borrow()
            .get_node(ta)
            .unwrap()
            .element_data()
            .unwrap()
            .text_input_data()
            .unwrap()
            .scroll_offset;
        assert!(scroll_offset > 0.0, "editing to the end should scroll the textarea internally");
        let (click_col, click_row, expected_byte) = {
            let screen = state.last_screen.as_ref().unwrap();
            let (row, byte_idx) = (1..screen.rows().saturating_sub(1))
                .find_map(|row| {
                    let text = screen.row_text(row);
                    text.find("iota").map(|index| (row, index))
                })
                .unwrap_or_else(|| {
                    panic!(
                        "iota should be visible after internal scrolling:\n{}",
                        (0..screen.rows().saturating_sub(1))
                            .map(|r| screen.row_text(r))
                            .collect::<Vec<_>>()
                            .join("\n")
                    )
                });
            let row_text = screen.row_text(row);
            let col = unicode_width::UnicodeWidthStr::width(&row_text[..byte_idx]) as u16 + 1;
            let expected = raw.find("iota").unwrap() + 1;
            let mapped = screen
                .textarea_byte_offset_at(ta, col, row)
                .expect("visible textarea cell should carry the painted byte offset");
            assert_eq!(mapped, expected, "continuation click should map to raw `iota` byte plus one terminal cell");
            (col, row, expected)
        };
        assert!(expected_byte > 0 && expected_byte <= raw.len());

        let down = Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: click_col,
            row: click_row,
            modifiers: KeyModifiers::NONE,
        });
        let up = Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: click_col,
            row: click_row,
            modifiers: KeyModifiers::NONE,
        });
        assert!(!handle_terminal_event(&mut state, down));
        assert!(!handle_terminal_event(&mut state, up));
        refresh_form_test_screen(&mut state);
        assert_eq!(forms::text_cursor_byte_index(&state.document.borrow(), ta), expected_byte);

        let visual_line_index = |state: &BrowserLoopState, byte: usize| {
            let doc = state.document.borrow();
            let layout = doc
                .get_node(ta)
                .unwrap()
                .element_data()
                .unwrap()
                .text_input_data()
                .unwrap()
                .editor
                .try_layout()
                .unwrap();
            let line_range = layout.primary_caret(byte).unwrap().0.text_range();
            layout
                .lines()
                .position(|line| line.text_range() == line_range)
                .unwrap()
        };
        let before_up = forms::text_cursor_byte_index(&state.document.borrow(), ta);
        let before_line = visual_line_index(&state, before_up);
        assert!(!press_key(&mut state, KeyCode::Up, KeyModifiers::NONE));
        let after_up = forms::text_cursor_byte_index(&state.document.borrow(), ta);
        assert_eq!(visual_line_index(&state, after_up) + 1, before_line);
        assert!(!press_key(&mut state, KeyCode::Down, KeyModifiers::NONE));
        let after_down = forms::text_cursor_byte_index(&state.document.borrow(), ta);
        assert_eq!(visual_line_index(&state, after_down), before_line);

        {
            let mut doc = state.document.borrow_mut();
            forms::set_text_cursor_byte_index(&mut doc, ta, raw.len());
            doc.resolve(0.0);
        }
        refresh_form_test_screen(&mut state);

        let lines_before_resize = state
            .document
            .borrow()
            .get_node(ta)
            .unwrap()
            .element_data()
            .unwrap()
            .text_input_data()
            .unwrap()
            .editor
            .try_layout()
            .unwrap()
            .lines()
            .count();
        assert!(!handle_terminal_event(&mut state, Event::Resize(60, 16)));
        refresh_form_test_screen(&mut state);
        let lines_after_resize = {
            let doc = state.document.borrow();
            doc.get_node(ta)
                .unwrap()
                .element_data()
                .unwrap()
                .text_input_data()
                .unwrap()
                .editor
                .try_layout()
                .unwrap()
                .lines()
                .count()
        };
        assert!(lines_after_resize > lines_before_resize);
        let resized_caret = forms::text_cursor_byte_index(&state.document.borrow(), ta);
        let resized_frame = state.last_screen.as_ref().unwrap();
        assert!(
            (0..resized_frame.rows().saturating_sub(1))
                .any(|row| resized_frame.row_text(row).contains("lambda")),
            "the caret's wrapped row should remain visible after narrowing the viewport:\n{}",
            (0..resized_frame.rows().saturating_sub(1))
                .map(|row| resized_frame.row_text(row))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_eq!(resized_caret, raw.len(), "resize should keep the caret at the end of the textarea");

        assert!(!press_key(&mut state, KeyCode::Left, KeyModifiers::SHIFT));
        let selection_before_resize = {
            let doc = state.document.borrow();
            let editor = doc
                .get_node(ta)
                .unwrap()
                .element_data()
                .unwrap()
                .text_input_data()
                .unwrap();
            (
                editor.editor.raw_selection().text_range(),
                editor.editor.selected_text().map(str::to_owned),
            )
        };
        assert_eq!(selection_before_resize.1.as_deref(), Some("a"));
        assert!(!handle_terminal_event(&mut state, Event::Resize(70, 16)));
        refresh_form_test_screen(&mut state);
        let selection_after_resize = {
            let doc = state.document.borrow();
            let editor = doc
                .get_node(ta)
                .unwrap()
                .element_data()
                .unwrap()
                .text_input_data()
                .unwrap();
            (
                editor.editor.raw_selection().text_range(),
                editor.editor.selected_text().map(str::to_owned),
            )
        };
        assert_eq!(selection_after_resize, selection_before_resize);
        assert_eq!(forms::text_control_value(&state.document.borrow(), ta), raw);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn focused_text_input_captures_shortcut_keys_and_readonly_allows_copy_only() {
        let (dir, mut state) = make_form_test_state(
            "text-shortcuts",
            r#"<!doctype html><html><body style="margin:0">
                <input id="q" type="text" placeholder="Search here">
                <input id="ro" type="text" readonly value="secret-ro">
            </body></html>"#,
            100,
            20,
        );
        let q_id = state.document.borrow().query_selector("#q").unwrap().unwrap();
        let ro_id = state.document.borrow().query_selector("#ro").unwrap().unwrap();

        click_text(&mut state, "Search here");
        for ch in ['q', ' ', 'b', 'f', 'r'] {
            assert!(!press_key(&mut state, KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(forms::text_control_value(&state.document.borrow(), q_id), "q bfr");

        click_text(&mut state, "secret-ro");
        assert!(!press_key(&mut state, KeyCode::Left, KeyModifiers::NONE));
        assert!(!press_key(&mut state, KeyCode::Char('X'), KeyModifiers::NONE));
        assert_eq!(forms::text_control_value(&state.document.borrow(), ro_id), "secret-ro");
        assert!(!press_key(&mut state, KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(state.pending_clipboard_copy.as_deref(), Some("secret-ro"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn textarea_inserts_newline_label_activates_target_and_nested_link_follows_href() {
        let (dir, mut state) = make_form_test_state(
            "textarea-label",
            r#"<!doctype html><html><body style="margin:0">
                <textarea id="ta" rows="3" cols="15">one</textarea>
                <div><label id="lbl" for="cb">AgreeBox</label><input id="cb" type="checkbox"></div>
                <div><label><input id="wrap" type="checkbox"> TermsWrap <a id="terms" href="terms.html">ReadTerms</a></label></div>
            </body></html>"#,
            100,
            24,
        );
        std::fs::write(
            dir.join("terms.html"),
            "<!doctype html><html><title>Terms</title><body><p>TermsBody</p></body></html>",
        )
        .unwrap();
        let ta_id = state.document.borrow().query_selector("#ta").unwrap().unwrap();
        let cb_id = state.document.borrow().query_selector("#cb").unwrap().unwrap();
        let wrap_id = state.document.borrow().query_selector("#wrap").unwrap().unwrap();

        click_text(&mut state, "one");
        assert!(!press_key(&mut state, KeyCode::End, KeyModifiers::NONE));
        assert!(!press_key(&mut state, KeyCode::Enter, KeyModifiers::NONE));
        assert!(!press_key(&mut state, KeyCode::Char('2'), KeyModifiers::NONE));
        assert_eq!(forms::text_control_value(&state.document.borrow(), ta_id), "one\n2");

        click_text(&mut state, "AgreeBox");
        assert!(forms::checkbox_checked(&state.document.borrow(), cb_id));

        click_text(&mut state, "ReadTerms");
        assert!(
            !forms::checkbox_checked(&state.document.borrow(), wrap_id),
            "clicking link inside <label> must follow link rather than toggle checkbox"
        );
        let url = state.history.as_ref().unwrap().current().location.url.as_str();
        assert!(url.ends_with("terms.html"), "expected navigation to terms.html, got {url}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn select_popup_keyboard_and_mouse_commit_and_esc_cancels() {
        let (dir, mut state) = make_form_test_state(
            "select-popup",
            r#"<!doctype html><html><body style="margin:0">
                <select id="sel">
                    <option value="ph" selected>Philippines</option>
                    <option value="sg" disabled>Singapore</option>
                    <option value="jp">Japan</option>
                </select>
                <div id="ev"></div>
                <script>
                    const sel = document.getElementById("sel");
                    sel.addEventListener("change", () => {
                        document.getElementById("ev").textContent = "changed:" + sel.value;
                    });
                </script>
            </body></html>"#,
            100,
            24,
        );
        let sel_id = state.document.borrow().query_selector("#sel").unwrap().unwrap();
        let ev_id = state.document.borrow().query_selector("#ev").unwrap().unwrap();

        click_text(&mut state, "Philippines");
        assert_eq!(state.forms.open_select_id(), Some(sel_id));
        assert!(!press_key(&mut state, KeyCode::Down, KeyModifiers::NONE));
        // Esc cancels without changing value
        assert!(!press_key(&mut state, KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(state.forms.open_select_id(), None);
        assert_eq!(forms::select_value(&state.document.borrow(), sel_id), "ph");

        // Reopen and press Down + Enter -> skips disabled Singapore and commits Japan
        click_text(&mut state, "Philippines");
        assert!(!press_key(&mut state, KeyCode::Down, KeyModifiers::NONE));
        assert!(!press_key(&mut state, KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(state.forms.open_select_id(), None);
        assert_eq!(forms::select_value(&state.document.borrow(), sel_id), "jp");
        assert_eq!(
            state.document.borrow().get_node(ev_id).unwrap().text_content(),
            "changed:jp"
        );

        // Reopen and click "Philippines" in the popup (popup appears below select, so rev search picks popup row!)
        click_text(&mut state, "Japan");
        let (pcol, prow) = {
            let screen = state.last_screen.as_ref().unwrap();
            (1..screen.rows().saturating_sub(1))
                .rev()
                .find_map(|r| {
                    let t = screen.row_text(r);
                    t.find("Philippines").map(|b| (unicode_width::UnicodeWidthStr::width(&t[..b]) as u16 + 1, r))
                })
                .unwrap()
        };
        assert!(!handle_terminal_event(&mut state, Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left), column: pcol, row: prow, modifiers: KeyModifiers::NONE
        })));
        assert!(!handle_terminal_event(&mut state, Event::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left), column: pcol, row: prow, modifiers: KeyModifiers::NONE
        })));
        refresh_form_test_screen(&mut state);
        assert_eq!(forms::select_value(&state.document.borrow(), sel_id), "ph");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn esc_closes_dialog_and_popover_and_restores_trigger_focus() {
        let (dir, mut state) = make_form_test_state(
            "overlays",
            r#"<!doctype html><html><body style="margin:0">
                <button id="pop-btn" popovertarget="pop">OpenPop</button>
                <div id="pop" popover>PopoverBody</div>
                <button id="dlg-btn" onclick="document.getElementById('dlg').showModal()">OpenDlg</button>
                <dialog id="dlg">DialogBody</dialog>
            </body></html>"#,
            100,
            24,
        );
        let pop_btn = state.document.borrow().query_selector("#pop-btn").unwrap().unwrap();
        let pop_id = state.document.borrow().query_selector("#pop").unwrap().unwrap();
        let dlg_btn = state.document.borrow().query_selector("#dlg-btn").unwrap().unwrap();
        let dlg_id = state.document.borrow().query_selector("#dlg").unwrap().unwrap();

        click_text(&mut state, "OpenPop");
        assert!(forms::is_popover_open(&state.document.borrow(), pop_id));
        assert!(!press_key(&mut state, KeyCode::Esc, KeyModifiers::NONE));
        assert!(!forms::is_popover_open(&state.document.borrow(), pop_id));
        assert_eq!(state.document.borrow().get_focussed_node_id(), Some(pop_btn));

        click_text(&mut state, "OpenDlg");
        assert!(state.document.borrow().get_node(dlg_id).unwrap().data.has_attr(local_name!("open")));
        assert!(!press_key(&mut state, KeyCode::Esc, KeyModifiers::NONE));
        assert!(!state.document.borrow().get_node(dlg_id).unwrap().data.has_attr(local_name!("open")));
        assert_eq!(state.document.borrow().get_focussed_node_id(), Some(dlg_btn));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn form_validation_cancelable_submit_reset_and_local_http_get_post_submission() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (req_tx, req_rx) = std::sync::mpsc::channel::<String>();

        let server = std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut expected_total = None;
                loop {
                    let n = stream.read(&mut buf).unwrap_or(0);
                    if n == 0 { break; }
                    raw.extend_from_slice(&buf[..n]);
                    if expected_total.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let hdr = String::from_utf8_lossy(&raw[..pos]);
                        let len = hdr.lines().find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse::<usize>().ok()).flatten()
                        }).unwrap_or(0);
                        expected_total = Some(pos + 4 + len);
                    }
                    if let Some(total) = expected_total && raw.len() >= total { break; }
                }
                let text = String::from_utf8_lossy(&raw).into_owned();
                let _ = req_tx.send(text.clone());
                let first_line = text.lines().next().unwrap_or("");
                let set_cookie = if first_line == "GET / HTTP/1.1" {
                    "Set-Cookie: form_origin=active; Path=/; HttpOnly\r\n"
                } else {
                    ""
                };
                let resp_html = if first_line.starts_with("POST ") {
                    "<!doctype html><html><title>PostDone</title><body><p>PostReceived</p></body></html>".to_string()
                } else if first_line.starts_with("GET /find") {
                    "<!doctype html><html><title>GetDone</title><body><p>GetReceived</p></body></html>".to_string()
                } else {
                    format!(
                        r#"<!doctype html><html><title>FormHost</title><body style="margin:0">
                            <form id="gf" action="/find" method="get">
                                <input id="q" type="text" name="q" required>
                                <input id="opt" type="checkbox" name="opt" value="yes">
                                <button id="go" type="submit">GoGet</button>
                                <button id="rst" type="reset">ResetAll</button>
                            </form>
                            <form id="pf" action="http://{addr}/save" method="post">
                                <input id="item" type="text" name="item" value="coffee">
                                <button id="send" type="submit">SendPost</button>
                            </form>
                            <script>
                                window.__blockSubmit = false;
                                document.getElementById("gf").addEventListener("submit", (e) => {{
                                    if (window.__blockSubmit) e.preventDefault();
                                }});
                            </script>
                        </body></html>"#
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n{}",
                    resp_html.len(),
                    set_cookie,
                    resp_html
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let start_loc = PageLocation::from_url(blitz_traits::net::Url::parse(&format!("http://{addr}/")).unwrap()).unwrap();
        let placeholder = Rc::new(RefCell::new(empty_reader_document(&start_loc, 140, 23).unwrap()));
        let mut streaming = StreamingState {
            loading_stopped: false,
            video_playback: None,
            page_has_painted: false,
            status_is_transient: true,
            ..StreamingState::default()
        };
        let status = match streaming.start_http_navigation(start_loc.clone(), NavigationKind::Initial, None) {
            Ok(()) => loading_status_label(&start_loc),
            Err(e) => panic!("{e}"),
        };
        let mut observed_gen = resource_completion_generation();
        let mut state = BrowserLoopState {
            document: placeholder,
            history: Some(BrowserHistory::new(start_loc.clone())),
            runtime: None,
            runtime_document_id: None,
            chrome: Some(BrowserChrome::new(start_loc.url.as_str())),
            status,
            streaming,
            cols: 140,
            rows: 24,
            last_drawn_size: None,
            dirty: true,
            rendered_generation: None,
            last_screen: None,
            page_scroll_y: Some(0.0),
            scrollbar_drag: None,
            selection: TextSelection::default(),
            pending_clipboard_copy: None,
            pending_selection_refresh: false,
            pending_viewport_relayout: false,
            scroll_range_cache: ScrollRangeCache::default(),
            render_cache: renderer::RenderCache::default(),
            forms: forms::FormInteractionState::default(),
            last_resource_resolve: Instant::now(),
        };
        let pump_until = |state: &mut BrowserLoopState, obs: &mut u64, title: &str| {
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(3) {
                sync_page_runtime(state);
                pump_navigation_and_resources(state, obs);
                let (gen_id, ready) = reconcile_layout_scroll_and_chrome(state);
                if let Some(screen) = render_frame_if_needed(state, gen_id, ready) {
                    state.last_screen = Some(screen);
                }
                if !is_navigation_loading(state)
                    && state.streaming.page_has_painted
                    && state.last_screen.as_ref().is_some_and(|s| s.row_text(23).contains(title))
                {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!("timed out waiting for title {title:?}, status={:?}", state.status);
        };

        pump_until(&mut state, &mut observed_gen, "FormHost");
        let _initial_req = req_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // 1. Validation failure blocks submit when required field is empty
        click_text(&mut state, "GoGet");
        assert!(!is_navigation_loading(&state));
        assert!(state.status.contains("fill out"), "expected validation msg, got {:?}", state.status);

        // 2. Fill text, toggle checkbox, cancel submit via JS listener -> stays on FormHost; Reset restores empty/unchecked
        let q_id = state.document.borrow().query_selector("#q").unwrap().unwrap();
        let opt_id = state.document.borrow().query_selector("#opt").unwrap().unwrap();
        forms::set_text_control_value(&mut state.document.borrow_mut(), q_id, "manila");
        forms::toggle_checkbox(&mut state.document.borrow_mut(), opt_id);
        state.runtime.as_mut().unwrap().execute_script_isolated("block", "window.__blockSubmit = true;".into()).unwrap();
        click_text(&mut state, "GoGet");
        assert!(!is_navigation_loading(&state));

        click_text(&mut state, "ResetAll");
        assert_eq!(forms::text_control_value(&state.document.borrow(), q_id), "");
        assert!(!forms::checkbox_checked(&state.document.borrow(), opt_id));

        // 3. Unblock JS, fill & toggle, press Enter in input -> real GET submission
        state.runtime.as_mut().unwrap().execute_script_isolated("unblock", "window.__blockSubmit = false;".into()).unwrap();
        forms::set_text_control_value(&mut state.document.borrow_mut(), q_id, "cebu");
        forms::toggle_checkbox(&mut state.document.borrow_mut(), opt_id);
        state.document.borrow_mut().set_focus_to(q_id);
        state.forms.set_focused_text(Some(q_id));
        assert!(!press_key(&mut state, KeyCode::Enter, KeyModifiers::NONE));
        pump_until(&mut state, &mut observed_gen, "GetDone");
        let get_req = req_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(get_req.starts_with("GET /find?q=cebu&opt=yes "), "get_req={get_req}");

        // 4. Go Back to FormHost, submit POST form -> real POST body received
        navigate_state_history(&mut state, true, 23);
        pump_until(&mut state, &mut observed_gen, "FormHost");
        let _back_req = req_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        click_text(&mut state, "SendPost");
        pump_until(&mut state, &mut observed_gen, "PostDone");
        let post_req = req_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(post_req.starts_with("POST /save HTTP/1.1"), "post_req={post_req}");
        assert!(post_req.ends_with("item=coffee"), "post_req={post_req}");
        assert!(
            post_req.to_ascii_lowercase().contains("cookie: form_origin=active"),
            "same-origin form POST should include the initiating page cookie: {post_req}"
        );

        let _ = server.join();
    }
}

#[cfg(test)]
mod inline_video_tests {
    use super::*;
    use std::fs;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::{path::PathBuf, thread};

    struct MediaTestServer(Child);

    impl Drop for MediaTestServer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn start_media_server(
        first_bytes: usize,
        stall_ms: u64,
        seek_stall_ms: u64,
    ) -> (MediaTestServer, Url) {
        let server_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/forms-kitchen-sink/server.mjs");
        let mut child = Command::new("node")
            .arg(server_path)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("PORT", "0")
            .env("MEDIA_FIRST_BYTES", first_bytes.to_string())
            .env("MEDIA_STALL_MS", stall_ms.to_string())
            .env("MEDIA_RANGE_STALL_MS", stall_ms.to_string())
            .env("MEDIA_RANGE_SEEK_STALL_MS", seek_stall_ms.to_string())
            .env("MEDIA_TIMING", "0")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("Node is available through mise for the local video server test");
        let stdout = child.stdout.take().expect("server stdout is piped");
        let mut lines = BufReader::new(stdout);
        let mut line = String::new();
        lines.read_line(&mut line).expect("read server startup line");
        let address = line
            .split_whitespace()
            .find(|part| part.starts_with("http://127.0.0.1:"))
            .expect("server prints its loopback address");
        (
            MediaTestServer(child),
            Url::parse(address).expect("server address is a URL"),
        )
    }

    #[test]
    fn kitchen_sink_exposes_controlled_video_and_accessible_jump_link() {
        let html = fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/forms-kitchen-sink.html"
        ))
        .unwrap();
        assert!(html.contains("href=\"#kitchen-video\""));
        assert!(html.contains("<video id=\"kitchen-video\" controls"));
        assert!(html.contains("aria-label=\"Moving VP9 test pattern\""));
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/forms-kitchen-sink/video-vp9-testsrc2.webm");
        assert!(fixture.is_file());
    }

    #[test]
    fn local_video_resolution_allows_only_files_inside_a_local_page_root() {
        let page_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/forms-kitchen-sink.html");
        let local = PageLocation::from_path(&page_path).unwrap();
        let video =
            resolve_local_video_path(&local, "forms-kitchen-sink/video-vp9-testsrc2.webm").unwrap();
        assert_eq!(
            video.file_name().and_then(|name| name.to_str()),
            Some("video-vp9-testsrc2.webm")
        );
        assert!(resolve_local_video_path(&local, "file:///etc/passwd").is_err());
        let remote =
            PageLocation::from_url(Url::parse("https://example.test/page.html").unwrap()).unwrap();
        assert!(resolve_local_video_path(&remote, "file:///etc/passwd").is_err());
        assert!(resolve_local_video_path(&local, "https://example.test/video.webm").is_err());
    }

    #[test]
    fn http_video_sources_are_same_origin_loopback_only() {
        let page = PageLocation::from_url(Url::parse("http://127.0.0.1:4173/page.html").unwrap())
            .unwrap();
        assert_eq!(
            resolve_video_source(&page, "/media/range.webm").unwrap(),
            VideoSource::Http(Url::parse("http://127.0.0.1:4173/media/range.webm").unwrap())
        );
        assert!(resolve_video_source(&page, "http://127.0.0.1:4174/video.webm").is_err());
        assert!(resolve_video_source(&page, "http://example.test/video.webm").is_err());
        let remote = PageLocation::from_url(Url::parse("https://example.test/page.html").unwrap())
            .unwrap();
        assert!(resolve_video_source(&remote, "https://example.test/video.webm").is_err());
    }

    #[test]
    fn http_active_body_read_keeps_a_per_read_timeout() {
        let (_server, origin) = start_media_server(16 * 1024, 500, 0);
        let url = origin.join("/media/progressive.webm").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut response = runtime
            .block_on(open_http_media_response(&url, None))
            .unwrap();
        let mut received = 0usize;
        while received < 16 * 1024 {
            received += runtime
                .block_on(response.next_chunk())
                .unwrap()
                .expect("first burst remains open")
                .len();
        }
        let next = runtime.block_on(
            response.next_chunk_with_timeout(Duration::from_millis(50)),
        );
        assert!(matches!(
            next,
            Err(blitz_tui_browser::reader::HttpRequestError::Transport(
                blitz_tui_browser::reader::HttpTransportCategory::Timeout
            ))
        ), "active body read should time out, got {next:?}");
    }

    #[test]
    fn http_playback_freezes_at_buffering_and_resumes_from_the_held_timestamp() {
        let (_server, origin) = start_media_server(16 * 1024, 2500, 0);
        let url = origin.join("/media/progressive.webm").unwrap();
        let mut video = LocalVideoPlayback::http(
            1,
            NodeId::from_u64(20),
            url.path().to_owned(),
            url,
        );
        video.toggle();
        let buffering_deadline = Instant::now() + Duration::from_secs(3);
        while !video.buffering && Instant::now() < buffering_deadline {
            video.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(video.buffering, "the deliberate HTTP stall becomes visible");
        assert!(video.controls_label().contains("Buffering"));
        let held_pts = video.current_frame.as_ref().unwrap().pts_ms;

        let held_deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < held_deadline {
            video.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            video.current_frame.as_ref().unwrap().pts_ms,
            held_pts,
            "the playback clock remains frozen for the duration of the stall"
        );

        video.toggle();
        assert!(!video.buffering, "pausing during a stall clears buffering state");
        let paused_pts = video.current_frame.as_ref().unwrap().pts_ms;
        thread::sleep(Duration::from_millis(200));
        video.poll();
        assert_eq!(video.current_frame.as_ref().unwrap().pts_ms, paused_pts);
        video.toggle();

        let recovery_deadline = Instant::now() + Duration::from_secs(3);
        while (video.buffering
            || video
                .current_frame
                .as_ref()
                .is_none_or(|frame| frame.pts_ms <= held_pts))
            && Instant::now() < recovery_deadline
        {
            video.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!video.buffering, "buffer state clears when body data returns");
        assert!(
            video.current_frame.as_ref().unwrap().pts_ms > held_pts,
            "playback resumes after the held timestamp"
        );
    }

    #[test]
    fn http_media_does_not_expire_while_bounded_frame_delivery_is_paused() {
        let (_server, origin) = start_media_server(16 * 1024, 0, 0);
        let url = origin.join("/media/progressive.webm").unwrap();
        let mut video = LocalVideoPlayback::http(
            1,
            NodeId::from_u64(21),
            url.path().to_owned(),
            url,
        );
        let frame_deadline = Instant::now() + Duration::from_secs(3);
        while video.current_frame.is_none() && Instant::now() < frame_deadline {
            video.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(video.current_frame.is_some(), "initial response chunk decodes");
        video.toggle();
        thread::sleep(Duration::from_millis(100));
        video.toggle();
        let paused_pts = video.current_frame.as_ref().unwrap().pts_ms;

        thread::sleep(Duration::from_secs(16));
        video.toggle();
        let resume_deadline = Instant::now() + Duration::from_secs(4);
        while video.error.is_none()
            && video
                .current_frame
                .as_ref()
                .is_some_and(|frame| frame.pts_ms <= paused_pts)
            && Instant::now() < resume_deadline
        {
            video.poll();
            thread::sleep(Duration::from_millis(5));
        }
        video.poll();
        assert!(
            video.error.is_none(),
            "bounded frame backpressure may pause body consumption beyond the request's total deadline: {:?}",
            video.error
        );
        assert!(
            video.current_frame.as_ref().is_some_and(|frame| frame.pts_ms > paused_pts),
            "playback should continue after the user resumes"
        );
    }

    #[test]
    fn http_range_seek_decodes_from_partial_data_and_sequential_route_reports_unavailable() {
        let (_server, origin) = start_media_server(48 * 1024, 1200, 1200);
        let redirect_url = origin.join("/media/redirect.webm").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let redirect = runtime
            .block_on(open_http_media_response(&redirect_url, None))
            .unwrap();
        assert_eq!(redirect.head.status, 302, "cross-origin redirect is stopped");
        assert_eq!(redirect.head.final_url.origin(), origin.origin());

        let range_url = origin.join("/media/range.webm").unwrap();
        let mut video = LocalVideoPlayback::http(
            1,
            NodeId::from_u64(18),
            range_url.path().to_owned(),
            range_url,
        );
        video.toggle();
        let metadata_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < metadata_deadline {
            video.poll();
            let indexed = video.seek_index.lock().is_ok_and(|index| {
                index.range_supported
                    && index.initialization_prefix.is_some()
                    && !index.cues.is_empty()
            });
            if indexed && video.current_frame.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(video.current_frame.is_some(), "video should decode before EOF");
        assert!(video.seek_index.lock().unwrap().initialization_prefix.is_some());
        let advance_deadline = Instant::now() + Duration::from_millis(500);
        while Instant::now() < advance_deadline {
            video.poll();
            thread::sleep(Duration::from_millis(5));
        }
        let before_stall_recovery = video.current_frame.as_ref().unwrap().pts_ms;
        assert!(
            before_stall_recovery >= 250,
            "TUI playback should advance from the initial burst before recovery, got {before_stall_recovery} ms"
        );
        assert!(video.seek_to(8_250), "front Cues should enable a byte-range seek");

        let frame_deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < frame_deadline {
            video.poll();
            if video
                .current_frame
                .as_ref()
                .is_some_and(|frame| frame.pts_ms >= 8_250)
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let actual = video.current_frame.as_ref().expect("seek emits a frame");
        assert!(actual.pts_ms >= 8_250, "seek landed at {} ms", actual.pts_ms);
        assert!(
            !video.end_received,
            "seek should deliver a decoded frame before the range response reaches EOF"
        );
        let fixture = fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/forms-kitchen-sink/video-vp9-testsrc2.webm"
        ))
        .unwrap();
        let mut decoder = WebmVp9Decoder::new(160, 90);
        let mut baseline = Vec::new();
        for chunk in fixture.chunks(1024) {
            decoder
                .push(chunk, |frame| baseline.push(frame))
                .unwrap();
        }
        decoder.finish(|frame| baseline.push(frame)).unwrap();
        assert_eq!(
            actual.rgb,
            baseline
                .iter()
                .find(|frame| frame.pts_ms == actual.pts_ms)
                .expect("uninterrupted decode contains seek timestamp")
                .rgb,
            "range seek must resume with the same pixels as uninterrupted playback"
        );

        let sequential_url = origin.join("/media/sequential.webm").unwrap();
        let mut sequential = LocalVideoPlayback::http(
            1,
            NodeId::from_u64(19),
            sequential_url.path().to_owned(),
            sequential_url,
        );
        sequential.toggle();
        let deadline = Instant::now() + Duration::from_secs(3);
        while sequential.current_frame.is_none() && Instant::now() < deadline {
            sequential.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(sequential.current_frame.is_some());
        assert!(!sequential.seek_to(8_250));
        assert!(sequential.controls_label().contains("sequential · no seek"));
    }

    #[test]
    fn local_worker_advances_frames_holds_pause_resumes_and_replays() {
        let page_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/forms-kitchen-sink.html");
        let location = PageLocation::from_path(&page_path).unwrap();
        let video_path =
            resolve_local_video_path(&location, "forms-kitchen-sink/video-vp9-testsrc2.webm")
                .unwrap();
        let mut video = LocalVideoPlayback::local_file(
            1,
            NodeId::from_u64(17),
            "forms-kitchen-sink/video-vp9-testsrc2.webm".into(),
            video_path,
        );
        let wait_for_frame = |video: &mut LocalVideoPlayback| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while video.current_frame.is_none() && Instant::now() < deadline {
                video.poll();
                thread::sleep(Duration::from_millis(5));
            }
        };
        wait_for_frame(&mut video);
        assert_eq!(
            video.current_frame.as_ref().map(|frame| frame.pts_ms),
            Some(0)
        );

        video.toggle();
        thread::sleep(Duration::from_millis(400));
        video.poll();
        let playing_pts = video.current_frame.as_ref().unwrap().pts_ms;
        assert!(
            playing_pts >= 250,
            "frame clock should advance, got {playing_pts} ms"
        );

        video.toggle();
        let paused_pts = video.current_frame.as_ref().unwrap().pts_ms;
        thread::sleep(Duration::from_millis(250));
        video.poll();
        assert_eq!(video.current_frame.as_ref().unwrap().pts_ms, paused_pts);

        video.toggle();
        thread::sleep(Duration::from_millis(250));
        video.poll();
        assert!(video.current_frame.as_ref().unwrap().pts_ms > paused_pts);

        video.replay();
        wait_for_frame(&mut video);
        assert_eq!(
            video.current_frame.as_ref().map(|frame| frame.pts_ms),
            Some(0)
        );
    }
}
