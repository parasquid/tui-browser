use anyhow::Context;
use blitz_dom::{NodeId, ScrollBehavior, ScrollLogicalPosition, local_name};
use blitz_html::HtmlDocument;
#[cfg(test)]
use blitz_tui_browser::element_rect;
use blitz_tui_browser::{
    SharedDocument, layout_position, load_document,
    reader::{
        ActiveHtmlStream, BrowserHistory, LinkTarget, NavigationPoll, PageLocation,
        PendingHttpNavigation, document_has_resolved_layout, empty_reader_document, load_location,
        load_location_with_final_url, resource_completion_generation,
    },
    renderer,
    runtime::PageRuntime,
};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{
    self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    self, EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use crossterm::{event::DisableMouseCapture, event::EnableMouseCapture};
use std::io::{self, Write};
use std::{
    cell::RefCell,
    env,
    path::Path,
    rc::Rc,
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

struct StreamingState {
    inflight: Option<InflightNavigation>,
    active_stream: Option<ActiveHtmlStream>,
    pending_scroll_restore: Option<(f64, Vec<(u64, f64)>)>,
    page_has_painted: bool,
    status_is_transient: bool,
}

impl StreamingState {
    fn reset_for_synchronous_document(&mut self) {
        self.inflight = None;
        self.active_stream = None;
        self.pending_scroll_restore = None;
        self.page_has_painted = true;
        self.status_is_transient = false;
    }

    fn start_http_navigation(
        &mut self,
        location: PageLocation,
        kind: NavigationKind,
        restore_scroll: Option<(f64, Vec<(u64, f64)>)>,
    ) -> Result<(), String> {
        self.inflight = None;
        self.active_stream = None;
        match PendingHttpNavigation::start(location) {
            Ok(pending) => {
                self.inflight = Some(InflightNavigation {
                    pending,
                    kind,
                    restore_scroll,
                });
                Ok(())
            }
            Err(error) => Err(error.to_string()),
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
    let mut observed_resource_generation = resource_completion_generation();
    let (cols, rows) = terminal::size().context("read terminal size")?;
    let target = parse_target()?;
    let (mut document, mut history, mut runtime, mut status, mut streaming) =
        if let Some(location) = target {
            if location.resource_root.is_some() {
                let (opened, effective_location) =
                    load_location_with_final_url(&location, cols, rows)?;
                let document = Rc::new(RefCell::new(opened));
                let status = page_label(&document, &effective_location);
                (
                    document,
                    Some(BrowserHistory::new(effective_location)),
                    None,
                    status,
                    StreamingState {
                        inflight: None,
                        active_stream: None,
                        pending_scroll_restore: None,
                        page_has_painted: true,
                        status_is_transient: false,
                    },
                )
            } else {
                let placeholder = Rc::new(RefCell::new(empty_reader_document(&location, cols, rows)?));
                let mut streaming = StreamingState {
                    inflight: None,
                    active_stream: None,
                    pending_scroll_restore: None,
                    page_has_painted: false,
                    status_is_transient: true,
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
                    page_has_painted: true,
                    status_is_transient: false,
                },
            )
        };
    let _terminal = TerminalGuard::enter()?;
    let mut stdout = io::stdout();
    let mut cols = cols.max(1);
    let mut rows = rows.max(1);
    let mut dirty = true;
    let mut rendered_generation = None;
    let mut last_screen = None;
    let mut page_scroll_y: Option<f64> = history.as_ref().map(|_| 0.0);
    let mut scrollbar_drag: Option<u16> = None;
    let mut pending_viewport_relayout = false;
    let mut scroll_range_cache = ScrollRangeCache::default();
    let mut render_cache = renderer::RenderCache::default();
    if streaming.page_has_painted {
        document.borrow_mut().resolve(0.0);
    }
    let mut last_resource_resolve = Instant::now() - Duration::from_secs(1);

    loop {
        if let Some(inflight) = streaming.inflight.take() {
            match inflight.pending.poll(cols, rows) {
                Ok(NavigationPoll::Ready {
                    document: next_document,
                    effective_location,
                    stream,
                }) => {
                    match inflight.kind {
                        NavigationKind::Initial => {
                            history = Some(BrowserHistory::new(effective_location.clone()));
                        }
                        NavigationKind::FollowLink => {
                            if let Some(history) = history.as_mut() {
                                save_scroll_position(
                                    history.current_mut(),
                                    &document,
                                    page_scroll_y,
                                );
                                history.navigate(effective_location.clone());
                            }
                        }
                        NavigationKind::Reload | NavigationKind::History { .. } => {
                            if let Some(history) = history.as_mut() {
                                history.current_mut().location = effective_location.clone();
                            }
                        }
                    }
                    document = next_document;
                    page_scroll_y = Some(0.0);
                    scroll_range_cache = ScrollRangeCache::default();
                    render_cache = renderer::RenderCache::default();
                    rendered_generation = None;
                    pending_viewport_relayout = false;
                    streaming.active_stream = Some(stream);
                    streaming.pending_scroll_restore = inflight.restore_scroll;
                    streaming.page_has_painted = false;
                    streaming.status_is_transient = true;
                    status = page_label(&document, &effective_location);
                    last_resource_resolve = Instant::now() - Duration::from_secs(1);
                    dirty = true;
                }
                Ok(NavigationPoll::Error(error)) => {
                    if let NavigationKind::History { backward } = inflight.kind
                        && let Some(history) = history.as_mut()
                    {
                        if backward {
                            history.forward();
                        } else {
                            history.back();
                        }
                    }
                    streaming.status_is_transient = false;
                    status = format!("Could not open page: {error}");
                    dirty = true;
                }
                Err(pending) => {
                    streaming.inflight = Some(InflightNavigation {
                        pending,
                        kind: inflight.kind,
                        restore_scroll: inflight.restore_scroll,
                    });
                }
            }
        }

        if let Some(stream) = streaming.active_stream.as_mut() {
            let batch = stream.poll_batch();
            if batch.changed {
                resolve_after_resource_change(
                    &mut document.borrow_mut(),
                    &mut pending_viewport_relayout,
                );
                if streaming.status_is_transient
                    && let Some(history) = history.as_ref()
                {
                    status = page_label(&document, &history.current().location);
                }
                dirty = true;
            }
            if let Some(error) = batch.error {
                streaming.status_is_transient = false;
                status = format!("Stream error: {error}");
                dirty = true;
            }
            if batch.finished {
                streaming.active_stream = None;
            }
        }

        let resource_generation = resource_completion_generation();
        let has_pending_critical = document.borrow().has_pending_critical_resources();
        if resource_generation != observed_resource_generation
            && (has_pending_critical
                || !streaming.page_has_painted
                || last_resource_resolve.elapsed() >= Duration::from_millis(50))
        {
            resolve_after_resource_change(
                &mut document.borrow_mut(),
                &mut pending_viewport_relayout,
            );
            observed_resource_generation = resource_generation;
            last_resource_resolve = Instant::now();
            dirty = true;
        }

        let (geometry_generation, stylesheet_generation, has_pending_critical, has_resolved_layout) = {
            let page = document.borrow();
            (
                page.tree().geometry_generation(),
                page.stylesheet_generation(),
                page.has_pending_critical_resources(),
                document_has_resolved_layout(&page),
            )
        };
        let ready_to_paint =
            !has_pending_critical && (streaming.page_has_painted || has_resolved_layout || history.is_none());

        if has_resolved_layout && let Some((target_y, scroll_nodes)) = streaming.pending_scroll_restore.as_ref() {
            let target_y = *target_y;
            let scroll_nodes = scroll_nodes.clone();
            {
                let mut page = document.borrow_mut();
                let mut scrolled = false;
                for &(raw_id, y) in &scroll_nodes {
                    let id = NodeId::from_u64(raw_id);
                    if page
                        .get_node(id)
                        .is_some_and(|node| node.try_layout_data().is_some() && node.is_scroll_container())
                    {
                        page.scroll_to(id, 0.0, y, ScrollBehavior::Instant);
                        scrolled = true;
                    }
                }
                if scrolled {
                    page.resolve(0.0);
                }
                scroll_range_cache.refresh(&page);
            }
            page_scroll_y = Some(target_y.clamp(0.0, scroll_range_cache.range()));
            if streaming.active_stream.is_none() || scroll_range_cache.range() >= target_y {
                streaming.pending_scroll_restore = None;
            }
            dirty = true;
        }

        let generation = (geometry_generation, stylesheet_generation);
        if dirty || (ready_to_paint && rendered_generation != Some(generation)) {
            if ready_to_paint {
                let page = document.borrow();
                scroll_range_cache.refresh(&page);
                if let Some(scroll_y) = page_scroll_y.as_mut() {
                    *scroll_y = (*scroll_y).clamp(0.0, scroll_range_cache.range());
                }
                let scroll_y = page_scroll_y.unwrap_or_else(|| page.viewport_scroll().y);
                let mut screen = renderer::render_document_at_scroll_with_cache(
                    &page,
                    cols,
                    rows,
                    &status,
                    scroll_y,
                    &mut render_cache,
                );
                if page_scroll_y.is_some() {
                    let scale = page.viewport().scale() as f64;
                    screen.configure_scrollbar(
                        scroll_range_cache.range(),
                        f64::from(page.viewport().window_size.1) / scale,
                    );
                }
                drop(page);
                renderer::draw(&mut stdout, &screen)?;
                stdout.flush()?;
                last_screen = Some(screen);
                rendered_generation = Some(generation);
                streaming.page_has_painted = true;
                dirty = false;
            } else {
                let screen = renderer::render_status_screen(cols, rows, &status);
                renderer::draw(&mut stdout, &screen)?;
                stdout.flush()?;
                last_screen = Some(screen);
                dirty = false;
            }
        }

        let poll_timeout = if streaming.inflight.is_some()
            || streaming.active_stream.is_some()
            || has_pending_critical
        {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(80)
        };
        if !event::poll(poll_timeout)? {
            continue;
        }
        match event::read()? {
            Event::Resize(new_cols, new_rows) => {
                cols = new_cols.max(1);
                rows = new_rows.max(1);
                if let Some(stream) = streaming.active_stream.as_mut() {
                    stream.set_terminal_size(cols, rows);
                }
                resize_for_terminal_mode(
                    &mut document.borrow_mut(),
                    cols,
                    rows,
                    &mut pending_viewport_relayout,
                    history.is_some(),
                );
                if history.is_none() {
                    status = format!("{cols}×{rows}");
                } else if streaming.page_has_painted
                    && let Some(history) = history.as_ref()
                {
                    status = page_label(&document, &history.current().location);
                }
                dirty = true;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => break,
                    KeyCode::Tab => {
                        if streaming.page_has_painted {
                            document.borrow_mut().focus_next_node();
                            document.borrow_mut().resolve(0.0);
                            reveal_focused(&document, &mut page_scroll_y);
                        }
                    }
                    KeyCode::PageDown => {
                        if streaming.page_has_painted {
                            scroll_reading_by(
                                &document,
                                -f64::from(rows.saturating_sub(2))
                                    * f64::from(blitz_tui_browser::LINE_HEIGHT_PX),
                                &mut page_scroll_y,
                                last_screen
                                    .as_ref()
                                    .and_then(|screen| screen.scroll_target()),
                                &mut scroll_range_cache,
                                &mut render_cache,
                            );
                        }
                    }
                    KeyCode::PageUp => {
                        if streaming.page_has_painted {
                            scroll_reading_by(
                                &document,
                                f64::from(rows.saturating_sub(2))
                                    * f64::from(blitz_tui_browser::LINE_HEIGHT_PX),
                                &mut page_scroll_y,
                                last_screen
                                    .as_ref()
                                    .and_then(|screen| screen.scroll_target()),
                                &mut scroll_range_cache,
                                &mut render_cache,
                            );
                        }
                    }
                    KeyCode::Down => {
                        if streaming.page_has_painted {
                            scroll_reading_by(
                                &document,
                                -40.0,
                                &mut page_scroll_y,
                                last_screen
                                    .as_ref()
                                    .and_then(|screen| screen.scroll_target()),
                                &mut scroll_range_cache,
                                &mut render_cache,
                            );
                        }
                    }
                    KeyCode::Up => {
                        if streaming.page_has_painted {
                            scroll_reading_by(
                                &document,
                                40.0,
                                &mut page_scroll_y,
                                last_screen
                                    .as_ref()
                                    .and_then(|screen| screen.scroll_target()),
                                &mut scroll_range_cache,
                                &mut render_cache,
                            );
                        }
                    }
                    KeyCode::Backspace | KeyCode::Char('b')
                        if key.modifiers.is_empty() || key.code == KeyCode::Backspace =>
                    {
                        status = navigate_history_progressive(
                            &mut history,
                            &document,
                            &mut page_scroll_y,
                            &mut scroll_range_cache,
                            &mut render_cache,
                            &mut streaming,
                            true,
                            cols,
                            rows,
                        );
                    }
                    KeyCode::Char('f') if key.modifiers.is_empty() => {
                        status = navigate_history_progressive(
                            &mut history,
                            &document,
                            &mut page_scroll_y,
                            &mut scroll_range_cache,
                            &mut render_cache,
                            &mut streaming,
                            false,
                            cols,
                            rows,
                        );
                    }
                    KeyCode::Char('r') if key.modifiers.is_empty() => {
                        status = reload_current_progressive(
                            &history,
                            &document,
                            page_scroll_y,
                            &mut streaming,
                            cols,
                            rows,
                        );
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => {
                        let focused_link = focused_link(&document);
                        if let Some((id, _)) = focused_link {
                            status = follow_link_progressive(
                                id,
                                &mut history,
                                &document,
                                &mut page_scroll_y,
                                &mut scroll_range_cache,
                                &mut render_cache,
                                &mut streaming,
                                cols,
                                rows,
                            );
                        } else if focused_button(&document) {
                            status = if let Some(runtime) = runtime.as_mut() {
                                run_page_script(runtime, &document)
                            } else {
                                "Scripts are disabled for saved pages".into()
                            };
                        }
                    }
                    KeyCode::Left if key.modifiers.contains(KeyModifiers::ALT) => {
                        status = navigate_history_progressive(
                            &mut history,
                            &document,
                            &mut page_scroll_y,
                            &mut scroll_range_cache,
                            &mut render_cache,
                            &mut streaming,
                            true,
                            cols,
                            rows,
                        );
                    }
                    KeyCode::Right if key.modifiers.contains(KeyModifiers::ALT) => {
                        status = navigate_history_progressive(
                            &mut history,
                            &document,
                            &mut page_scroll_y,
                            &mut scroll_range_cache,
                            &mut render_cache,
                            &mut streaming,
                            false,
                            cols,
                            rows,
                        );
                    }
                    KeyCode::Char('R') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        status = reload_current_progressive(
                            &history,
                            &document,
                            page_scroll_y,
                            &mut streaming,
                            cols,
                            rows,
                        );
                    }
                    KeyCode::Char('B') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        status = navigate_history_progressive(
                            &mut history,
                            &document,
                            &mut page_scroll_y,
                            &mut scroll_range_cache,
                            &mut render_cache,
                            &mut streaming,
                            true,
                            cols,
                            rows,
                        );
                    }
                    KeyCode::Char('F') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        status = navigate_history_progressive(
                            &mut history,
                            &document,
                            &mut page_scroll_y,
                            &mut scroll_range_cache,
                            &mut render_cache,
                            &mut streaming,
                            false,
                            cols,
                            rows,
                        );
                    }
                    _ => {}
                }
                dirty = true;
            }
            Event::Mouse(mouse)
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && last_screen.as_ref().is_some_and(|screen| {
                        screen.scrollbar_geometry().is_some_and(|geometry| {
                            mouse.column == geometry.column && mouse.row < geometry.track_height
                        })
                    }) =>
            {
                if let Some(geometry) = last_screen
                    .as_ref()
                    .and_then(renderer::Screen::scrollbar_geometry)
                {
                    if geometry.thumb_contains(mouse.row) {
                        scrollbar_drag = Some(mouse.row.saturating_sub(geometry.thumb_top));
                    } else {
                        scrollbar_drag = None;
                        set_page_scroll_position(
                            &document,
                            geometry.track_click_scroll(mouse.row, page_scroll_y.unwrap_or(0.0)),
                            &mut page_scroll_y,
                            &mut scroll_range_cache,
                            &mut render_cache,
                        );
                    }
                }
                dirty = true;
            }
            Event::Mouse(mouse)
                if mouse.kind == MouseEventKind::Drag(MouseButton::Left)
                    && scrollbar_drag.is_some() =>
            {
                if let (Some(offset), Some(geometry)) = (
                    scrollbar_drag,
                    last_screen
                        .as_ref()
                        .and_then(renderer::Screen::scrollbar_geometry),
                ) {
                    set_page_scroll_position(
                        &document,
                        geometry.drag_scroll(mouse.row, offset),
                        &mut page_scroll_y,
                        &mut scroll_range_cache,
                        &mut render_cache,
                    );
                }
                dirty = true;
            }
            Event::Mouse(mouse)
                if mouse.kind == MouseEventKind::Up(MouseButton::Left)
                    && scrollbar_drag.is_some() =>
            {
                scrollbar_drag = None;
            }
            Event::Mouse(mouse)
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && last_screen
                        .as_ref()
                        .and_then(|screen| screen.link_at(mouse.column, mouse.row))
                        .is_some() =>
            {
                if let Some(link_id) = last_screen
                    .as_ref()
                    .and_then(|screen| screen.link_at(mouse.column, mouse.row))
                {
                    status = follow_link_progressive(
                        link_id,
                        &mut history,
                        &document,
                        &mut page_scroll_y,
                        &mut scroll_range_cache,
                        &mut render_cache,
                        &mut streaming,
                        cols,
                        rows,
                    );
                }
                dirty = true;
            }
            Event::Mouse(mouse)
                if mouse.kind == MouseEventKind::Down(MouseButton::Left)
                    && last_screen
                        .as_ref()
                        .is_some_and(|screen| screen.button_contains(mouse.column, mouse.row)) =>
            {
                let button_id = { document.borrow().query_selector("button").ok().flatten() };
                if let Some(button_id) = button_id {
                    document.borrow_mut().set_focus_to(button_id);
                    document.borrow_mut().resolve(0.0);
                    if let Some(runtime) = runtime.as_mut() {
                        status = run_page_script(runtime, &document);
                    } else {
                        status = "Scripts are disabled for saved pages".into();
                    }
                }
                dirty = true;
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollDown => {
                if streaming.page_has_painted {
                    scroll_reading_by(
                        &document,
                        -80.0,
                        &mut page_scroll_y,
                        last_screen
                            .as_ref()
                            .and_then(|screen| screen.scroll_target()),
                        &mut scroll_range_cache,
                        &mut render_cache,
                    );
                    dirty = true;
                }
            }
            Event::Mouse(mouse) if mouse.kind == MouseEventKind::ScrollUp => {
                if streaming.page_has_painted {
                    scroll_reading_by(
                        &document,
                        80.0,
                        &mut page_scroll_y,
                        last_screen
                            .as_ref()
                            .and_then(|screen| screen.scroll_target()),
                        &mut scroll_range_cache,
                        &mut render_cache,
                    );
                    dirty = true;
                }
            }
            _ => {}
        }
    }
    Ok(())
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
    if document.has_pending_critical_resources() {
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
        LinkTarget::Fragment(_) | LinkTarget::Blocked => follow_link(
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
        *scroll_y = target.clamp(0.0, scroll_range_cache.range());
        let page = document.borrow();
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
    let scale = page.viewport().scale() as f64;
    let viewport_height = page.viewport().window_size.1 as f64 / scale;
    let root_id = page.root_element().id;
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

fn focused_button(document: &SharedDocument) -> bool {
    let document = document.borrow();
    let button = blitz_tui_browser::first_button_id(&document);
    button.is_some() && button == document.get_focussed_node_id()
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
}
