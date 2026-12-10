use crate::renderer::{DomTextPoint, Screen};
use std::io::{self, Write};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellPos {
    pub col: u16,
    pub row: u16,
}

impl CellPos {
    pub const fn new(col: u16, row: u16) -> Self {
        Self { col, row }
    }
}

impl Ord for CellPos {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.row, self.col).cmp(&(other.row, other.col))
    }
}

impl PartialOrd for CellPos {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectionBounds {
    pub min_row: u16,
    pub max_row: u16,
    pub max_col: u16,
}

impl SelectionBounds {
    pub fn for_screen(rows: u16, content_cols: u16, has_chrome: bool) -> Option<Self> {
        let min_row = u16::from(has_chrome);
        let max_row = rows.checked_sub(2)?;
        let max_col = content_cols.checked_sub(1)?;
        if min_row > max_row {
            return None;
        }
        Some(Self {
            min_row,
            max_row,
            max_col,
        })
    }

    pub fn contains(self, pos: CellPos) -> bool {
        pos.row >= self.min_row && pos.row <= self.max_row && pos.col <= self.max_col
    }

    pub fn clamp(self, pos: CellPos) -> CellPos {
        CellPos {
            col: pos.col.min(self.max_col),
            row: pos.row.clamp(self.min_row, self.max_row),
        }
    }
}

const MULTI_CLICK_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

type DocContext<'a> = (
    &'a blitz_dom::BaseDocument,
    &'a mut crate::renderer::RenderCache,
);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SelectionUnit {
    #[default]
    Char,
    Word,
    Paragraph,
}

fn resolve_unit_range(
    unit: SelectionUnit,
    point: DomTextPoint,
    screen: &Screen,
    doc: Option<DocContext<'_>>,
) -> Option<(DomTextPoint, DomTextPoint)> {
    match unit {
        SelectionUnit::Char => Some((point, point)),
        SelectionUnit::Word => match doc {
            Some((document, cache)) => crate::renderer::document_word_range(document, cache, point)
                .or_else(|| screen.word_range_at(point)),
            None => screen.word_range_at(point),
        },
        SelectionUnit::Paragraph => match doc {
            Some((document, cache)) => {
                crate::renderer::document_block_range(document, cache, point.dom_order)
                    .or_else(|| screen.block_range_at(point.dom_order))
            }
            None => screen.block_range_at(point.dom_order),
        },
    }
}

fn step_text_point(
    screen: &Screen,
    doc: Option<DocContext<'_>>,
    point: DomTextPoint,
    forward: bool,
    by_word: bool,
) -> Option<DomTextPoint> {
    match doc {
        Some((document, cache)) => {
            crate::renderer::step_document_text_point(document, cache, point, forward, by_word)
                .or_else(|| screen.step_point_in_order(point, forward, by_word))
        }
        None => screen.step_point_in_order(point, forward, by_word),
    }
}

fn is_same_click_spot(a: CellPos, b: CellPos) -> bool {
    a.row == b.row && a.col.abs_diff(b.col) <= 1
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextSelection {
    anchor_screen: Option<CellPos>,
    focus_screen: Option<CellPos>,
    anchor_point: Option<DomTextPoint>,
    focus_point: Option<DomTextPoint>,
    anchor_unit_range: Option<(DomTextPoint, DomTextPoint)>,
    anchor_was_on_text: bool,
    focus_was_on_text: bool,
    rect_has_text: bool,
    dragging: bool,
    did_drag: bool,
    allow_single_point: bool,
    scrolled_during_drag: bool,
    unit: SelectionUnit,
    preferred_col: Option<u16>,
    last_click_time: Option<std::time::Instant>,
    last_click_pos: Option<CellPos>,
    click_count: u8,
}

impl TextSelection {
    pub fn begin_drag(&mut self, pos: CellPos, bounds: SelectionBounds, screen: &Screen) {
        let clamped = bounds.clamp(pos);
        self.last_click_time = None;
        self.last_click_pos = None;
        self.click_count = 0;
        self.reset_char_anchor(clamped, screen);
    }

    fn reset_char_anchor(&mut self, clamped: CellPos, screen: &Screen) {
        let direct_point = screen.direct_text_point_at(clamped.col, clamped.row);
        let resolved =
            direct_point.or_else(|| screen.resolve_text_point_at(clamped.col, clamped.row, None));
        self.anchor_screen = Some(clamped);
        self.focus_screen = Some(clamped);
        self.anchor_point = resolved;
        self.focus_point = resolved;
        self.anchor_unit_range = None;
        self.anchor_was_on_text = direct_point.is_some();
        self.focus_was_on_text = direct_point.is_some();
        self.rect_has_text = false;
        self.dragging = true;
        self.did_drag = false;
        self.allow_single_point = false;
        self.scrolled_during_drag = false;
        self.unit = SelectionUnit::Char;
        self.preferred_col = None;
    }

    pub fn update_drag(&mut self, pos: CellPos, bounds: SelectionBounds, screen: &Screen) {
        self.update_drag_with_document(pos, bounds, screen, None);
    }

    pub fn update_drag_with_document(
        &mut self,
        pos: CellPos,
        bounds: SelectionBounds,
        screen: &Screen,
        mut document: Option<DocContext<'_>>,
    ) {
        if !self.dragging {
            return;
        }
        if let Some((doc, cache)) = document.as_mut() {
            self.rebind_to_document(doc, cache);
        }
        let clamped = bounds.clamp(pos);
        if self.anchor_screen.is_some_and(|anchor| anchor != clamped) {
            self.did_drag = true;
            if !self
                .last_click_pos
                .is_some_and(|prev| is_same_click_spot(prev, clamped))
            {
                self.last_click_time = None;
                self.click_count = 0;
            }
        }
        self.focus_screen = Some(clamped);
        self.resolve_focus_from_screen(clamped, screen, document);
    }

    pub fn set_drag_focus_screen(&mut self, pos: CellPos, bounds: SelectionBounds) {
        if !self.dragging {
            return;
        }
        self.focus_screen = Some(bounds.clamp(pos));
        self.scrolled_during_drag = true;
        self.did_drag = true;
        self.last_click_time = None;
        self.click_count = 0;
    }

    pub fn refresh_focus_after_scroll(&mut self, screen: &Screen) {
        self.refresh_focus_after_scroll_with_document(screen, None);
    }

    pub fn refresh_focus_after_scroll_with_document(
        &mut self,
        screen: &Screen,
        mut document: Option<DocContext<'_>>,
    ) {
        if !self.dragging {
            return;
        }
        if let Some((doc, cache)) = document.as_mut() {
            self.rebind_to_document(doc, cache);
        }
        self.scrolled_during_drag = true;
        let Some(focus) = self.focus_screen else {
            return;
        };
        self.resolve_focus_from_screen(focus, screen, document);
        if self
            .anchor_point
            .zip(self.focus_point)
            .is_some_and(|(a, b)| a != b || self.allow_single_point)
        {
            self.did_drag = true;
        }
    }

    fn prefer_line_end_when_below(&self, screen: &Screen) -> Option<u16> {
        let anchor_on_screen = self
            .anchor_point
            .is_some_and(|anchor| screen.contains_dom_point(anchor));
        if !self.scrolled_during_drag && anchor_on_screen {
            return self.anchor_screen.map(|anchor| anchor.row);
        }
        if let (Some(anchor), Some((first, last))) = (self.anchor_point, screen.full_text_range()) {
            if anchor < first {
                return Some(0);
            }
            if anchor > last {
                return Some(u16::MAX);
            }
        }
        if self
            .anchor_point
            .zip(self.focus_point)
            .is_some_and(|(anchor, focus)| focus > anchor)
        {
            return Some(0);
        }
        None
    }

    fn resolve_focus_from_screen(
        &mut self,
        clamped: CellPos,
        screen: &Screen,
        document: Option<DocContext<'_>>,
    ) {
        let direct_point = screen.direct_text_point_at(clamped.col, clamped.row);
        self.focus_was_on_text = direct_point.is_some();
        let prefer_below = self.prefer_line_end_when_below(screen);
        let resolved = direct_point
            .or_else(|| screen.resolve_text_point_at(clamped.col, clamped.row, prefer_below));

        if self.unit != SelectionUnit::Char {
            if let (Some((a_start, a_end)), Some(point)) = (self.anchor_unit_range, resolved)
                && let Some((f_start, f_end)) =
                    resolve_unit_range(self.unit, point, screen, document)
            {
                let (new_anchor, new_focus) = if f_start < a_start {
                    (a_end, f_start)
                } else if f_end > a_end {
                    (a_start, f_end)
                } else {
                    (a_start, a_end)
                };
                self.anchor_point = Some(new_anchor);
                self.focus_point = Some(new_focus);
                self.allow_single_point = true;
                self.did_drag = true;
                if !screen.contains_dom_point(new_anchor) || !screen.contains_dom_point(new_focus) {
                    self.scrolled_during_drag = true;
                }
            }
            self.rect_has_text = true;
            return;
        }

        if resolved.is_some() {
            self.focus_point = resolved;
        }
        self.rect_has_text = if self.scrolled_during_drag {
            self.anchor_was_on_text || self.focus_was_on_text
        } else {
            self.anchor_screen.is_some_and(|anchor| {
                screen.has_text_in_rect(anchor.col, anchor.row, clamped.col, clamped.row)
            })
        };
    }

    pub fn end_drag(&mut self) -> bool {
        self.dragging = false;
        if !self.did_drag {
            // Preserve collapsed click anchor and multi-click chain; only collapse active range.
            self.focus_screen = self.anchor_screen;
            self.focus_point = self.anchor_point;
            self.focus_was_on_text = self.anchor_was_on_text;
            self.rect_has_text = false;
            self.allow_single_point = false;
            self.scrolled_during_drag = false;
            self.unit = SelectionUnit::Char;
            self.anchor_unit_range = None;
            self.preferred_col = None;
            return false;
        }
        if !self.is_active() {
            self.did_drag = false;
            self.allow_single_point = false;
            self.focus_point = self.anchor_point;
            self.anchor_unit_range = None;
        } else if self.unit == SelectionUnit::Char
            || self.anchor_screen != self.focus_screen
        {
            self.last_click_time = None;
            self.click_count = 0;
        }
        true
    }

    pub fn clear(&mut self) {
        self.anchor_screen = None;
        self.focus_screen = None;
        self.anchor_point = None;
        self.focus_point = None;
        self.anchor_unit_range = None;
        self.anchor_was_on_text = false;
        self.focus_was_on_text = false;
        self.rect_has_text = false;
        self.dragging = false;
        self.did_drag = false;
        self.allow_single_point = false;
        self.scrolled_during_drag = false;
        self.unit = SelectionUnit::Char;
        self.preferred_col = None;
        self.last_click_time = None;
        self.last_click_pos = None;
        self.click_count = 0;
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn has_anchor(&self) -> bool {
        self.anchor_point.is_some()
    }

    pub fn is_active(&self) -> bool {
        self.did_drag
            && self
                .anchor_point
                .zip(self.focus_point)
                .is_some_and(|(a, b)| {
                    (a != b || self.allow_single_point)
                        && (self.scrolled_during_drag
                            || self.anchor_was_on_text
                            || self.focus_was_on_text
                            || self.rect_has_text)
                })
    }

    pub fn ordered_dom_range(
        &self,
        screen: Option<&Screen>,
    ) -> Option<(DomTextPoint, DomTextPoint)> {
        if !self.did_drag {
            return None;
        }
        let (a, b) = (self.anchor_point?, self.focus_point?);
        if a == b && !self.allow_single_point {
            return None;
        }
        if !self.scrolled_during_drag && !self.anchor_was_on_text && !self.focus_was_on_text {
            let has_text = match (screen, self.anchor_screen, self.focus_screen) {
                (Some(screen), Some(pos_a), Some(pos_b)) => {
                    screen.has_text_in_rect(pos_a.col, pos_a.row, pos_b.col, pos_b.row)
                }
                _ => self.rect_has_text,
            };
            if !has_text {
                return None;
            }
        }
        if a <= b {
            Some((a, b))
        } else {
            Some((b, a))
        }
    }

    pub fn extract_text(&self, screen: &Screen) -> Option<String> {
        let (start, end) = self.ordered_dom_range(Some(screen))?;
        screen.extract_dom_text_range(start, end)
    }

    pub fn extract_text_from_document(
        &self,
        document: &blitz_dom::BaseDocument,
        cache: &mut crate::renderer::RenderCache,
        screen: &Screen,
    ) -> Option<String> {
        let (a, b) = self.ordered_dom_range(Some(screen))?;
        let a = cache.rebind_dom_point(document, a);
        let b = cache.rebind_dom_point(document, b);
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        if screen.contains_dom_point(start) && screen.contains_dom_point(end) {
            return screen.extract_dom_text_range(start, end);
        }
        crate::renderer::extract_document_text_range(document, cache, start, end)
    }

    pub fn apply_to_screen(&self, screen: &mut Screen) {
        let Some((start, end)) = self.ordered_dom_range(Some(screen)) else {
            return;
        };
        screen.highlight_dom_text_range(start, end);
    }

    pub fn begin_click(
        &mut self,
        pos: CellPos,
        bounds: SelectionBounds,
        screen: &Screen,
        document: Option<DocContext<'_>>,
        shift: bool,
    ) {
        self.begin_click_at(pos, bounds, screen, document, shift, std::time::Instant::now());
    }

    pub fn begin_click_at(
        &mut self,
        pos: CellPos,
        bounds: SelectionBounds,
        screen: &Screen,
        mut document: Option<DocContext<'_>>,
        shift: bool,
        now: std::time::Instant,
    ) {
        let clamped = bounds.clamp(pos);
        if shift && self.anchor_point.is_some() {
            if let Some((doc, cache)) = document.as_mut() {
                self.rebind_to_document(doc, cache);
            }
            self.last_click_time = None;
            self.click_count = 0;
            self.extend_to(clamped, bounds, screen);
            return;
        }

        let within_time = self
            .last_click_time
            .is_some_and(|prev| now.saturating_duration_since(prev) <= MULTI_CLICK_TIMEOUT);
        let same_spot = self
            .last_click_pos
            .is_some_and(|prev| is_same_click_spot(prev, clamped));
        let click_count = if within_time && same_spot {
            (self.click_count % 3) + 1
        } else {
            1
        };
        self.last_click_time = Some(now);
        self.last_click_pos = Some(clamped);
        self.click_count = click_count;

        if click_count == 1 {
            self.reset_char_anchor(clamped, screen);
            return;
        }

        let unit = if click_count == 2 {
            SelectionUnit::Word
        } else {
            SelectionUnit::Paragraph
        };
        let hit_point = match unit {
            SelectionUnit::Word => screen.direct_text_point_at(clamped.col, clamped.row),
            SelectionUnit::Paragraph => screen.resolve_same_row_text_point_at(clamped.col, clamped.row),
            SelectionUnit::Char => None,
        };
        self.unit = unit;
        self.dragging = true;
        self.anchor_screen = Some(clamped);
        self.focus_screen = Some(clamped);
        self.preferred_col = None;
        if let Some(point) = hit_point
            && let Some((u_start, u_end)) = resolve_unit_range(unit, point, screen, document)
        {
            self.anchor_unit_range = Some((u_start, u_end));
            self.anchor_point = Some(u_start);
            self.focus_point = Some(u_end);
            self.anchor_was_on_text = true;
            self.focus_was_on_text = true;
            self.rect_has_text = true;
            self.did_drag = true;
            self.allow_single_point = true;
            self.scrolled_during_drag =
                !screen.contains_dom_point(u_start) || !screen.contains_dom_point(u_end);
        } else {
            self.anchor_unit_range = None;
            self.anchor_point = None;
            self.focus_point = None;
            self.anchor_was_on_text = false;
            self.focus_was_on_text = false;
            self.rect_has_text = false;
            self.did_drag = false;
            self.allow_single_point = false;
            self.scrolled_during_drag = false;
        }
    }

    pub fn extend_to(&mut self, pos: CellPos, bounds: SelectionBounds, screen: &Screen) {
        let clamped = bounds.clamp(pos);
        let anchor_on_screen = self
            .anchor_point
            .is_some_and(|anchor| screen.contains_dom_point(anchor));
        self.scrolled_during_drag = !anchor_on_screen;
        let prefer_below = self.prefer_line_end_when_below(screen);
        let direct_point = screen.direct_text_point_at(clamped.col, clamped.row);
        let resolved = direct_point
            .or_else(|| screen.resolve_text_point_at(clamped.col, clamped.row, prefer_below));
        if let (Some((a_start, a_end)), Some(target)) = (self.anchor_unit_range, resolved) {
            self.anchor_point = Some(if target < a_start { a_end } else { a_start });
        }
        self.unit = SelectionUnit::Char;
        self.anchor_unit_range = None;
        self.preferred_col = None;
        self.focus_screen = Some(clamped);
        if resolved.is_some() {
            self.focus_point = resolved;
        }
        self.focus_was_on_text = direct_point.is_some();
        self.dragging = true;
        if let (Some(a), Some(f)) = (self.anchor_point, self.focus_point) {
            self.did_drag = a != f || self.allow_single_point;
        }
        self.allow_single_point = self.did_drag;
        self.rect_has_text = if self.scrolled_during_drag {
            self.anchor_was_on_text || self.focus_was_on_text
        } else {
            self.anchor_screen.is_some_and(|anchor| {
                screen.has_text_in_rect(anchor.col, anchor.row, clamped.col, clamped.row)
            })
        };
    }

    pub fn select_all(&mut self, start: DomTextPoint, end: DomTextPoint) {
        self.anchor_screen = None;
        self.focus_screen = None;
        self.anchor_point = Some(start);
        self.focus_point = Some(end);
        self.anchor_unit_range = None;
        self.anchor_was_on_text = true;
        self.focus_was_on_text = true;
        self.rect_has_text = true;
        self.dragging = false;
        self.did_drag = true;
        self.allow_single_point = true;
        self.scrolled_during_drag = true;
        self.unit = SelectionUnit::Char;
        self.preferred_col = None;
        self.last_click_time = None;
        self.last_click_pos = None;
        self.click_count = 0;
    }

    pub fn step_focus_horizontal(
        &mut self,
        screen: &Screen,
        mut document: Option<DocContext<'_>>,
        forward: bool,
        by_word: bool,
    ) -> bool {
        if let Some((doc, cache)) = document.as_mut() {
            self.rebind_to_document(doc, cache);
        }
        let Some(anchor) = self.anchor_point else {
            return false;
        };
        self.unit = SelectionUnit::Char;
        self.anchor_unit_range = None;
        self.dragging = false;
        self.preferred_col = None;
        self.last_click_time = None;
        self.click_count = 0;

        if !self.did_drag {
            let next_focus = if forward {
                if by_word {
                    if let Some((_, w_end)) =
                        resolve_unit_range(SelectionUnit::Word, anchor, screen, document)
                    {
                        w_end
                    } else {
                        let Some(next) = step_text_point(screen, None, anchor, true, true) else {
                            return false;
                        };
                        next
                    }
                } else {
                    anchor
                }
            } else {
                let Some(prev) = step_text_point(screen, document, anchor, false, by_word) else {
                    return false;
                };
                prev
            };
            self.focus_point = Some(next_focus);
            self.anchor_was_on_text = true;
            self.focus_was_on_text = true;
            self.rect_has_text = true;
            self.did_drag = true;
            self.allow_single_point = true;
            self.scrolled_during_drag =
                !screen.contains_dom_point(anchor) || !screen.contains_dom_point(next_focus);
            return true;
        }

        let focus = self.focus_point.unwrap_or(anchor);
        if focus == anchor && self.allow_single_point && !forward {
            self.did_drag = false;
            self.allow_single_point = false;
            self.focus_point = Some(anchor);
            return true;
        }
        let Some(next_focus) = step_text_point(screen, document, focus, forward, by_word) else {
            return false;
        };
        self.focus_point = Some(next_focus);
        self.anchor_was_on_text = true;
        self.focus_was_on_text = true;
        self.rect_has_text = true;
        self.allow_single_point = true;
        self.scrolled_during_drag =
            !screen.contains_dom_point(anchor) || !screen.contains_dom_point(next_focus);
        true
    }

    pub fn step_focus_vertical(&mut self, screen: &Screen, delta_rows: i32) -> bool {
        let Some(anchor) = self.anchor_point else {
            return false;
        };
        let current_focus = if self.did_drag {
            self.focus_point.unwrap_or(anchor)
        } else {
            anchor
        };
        let Some((next_focus, used_col)) =
            screen.step_point_vertically(current_focus, self.preferred_col, delta_rows)
        else {
            return false;
        };
        self.preferred_col = Some(used_col);
        self.unit = SelectionUnit::Char;
        self.anchor_unit_range = None;
        self.dragging = false;
        self.last_click_time = None;
        self.click_count = 0;
        self.focus_point = Some(next_focus);
        self.anchor_was_on_text = true;
        self.focus_was_on_text = true;
        self.rect_has_text = true;
        self.did_drag = true;
        self.allow_single_point = true;
        self.scrolled_during_drag =
            !screen.contains_dom_point(anchor) || !screen.contains_dom_point(next_focus);
        true
    }

    pub fn rebind_to_document(
        &mut self,
        document: &blitz_dom::BaseDocument,
        cache: &mut crate::renderer::RenderCache,
    ) {
        if let Some(point) = self.anchor_point.as_mut() {
            *point = cache.rebind_dom_point(document, *point);
        }
        if let Some(point) = self.focus_point.as_mut() {
            *point = cache.rebind_dom_point(document, *point);
        }
        if let Some((start, end)) = self.anchor_unit_range.as_mut() {
            *start = cache.rebind_dom_point(document, *start);
            *end = cache.rebind_dom_point(document, *end);
        }
    }
}

pub fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Writes an OSC 52 clipboard sequence (`\x1b]52;c;<base64>\x07`) to the terminal writer,
/// which works both locally and across SSH/tmux sessions when clipboard integration is enabled.
pub fn write_osc52<W: Write>(writer: &mut W, text: &str) -> io::Result<()> {
    let encoded = encode_base64(text.as_bytes());
    write!(writer, "\x1b]52;c;{encoded}\x07")
}

/// Best-effort local system clipboard write when a platform clipboard helper is installed.
pub fn copy_to_system_clipboard_best_effort(text: &str) {
    const CANDIDATES: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
        ("pbcopy", &[]),
    ];
    for (program, args) in CANDIDATES {
        let Ok(mut child) = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        if let Some(mut stdin) = child.stdin.take()
            && stdin.write_all(text.as_bytes()).is_ok()
        {
            drop(stdin);
            let _ = child.wait();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        configure_terminal_text_layout, renderer::render_document, viewport_for_reader_terminal,
    };
    use blitz_html::HtmlDocument;
    use crossterm::style::Color;

    fn render_sample_screen(html: &str, cols: u16, rows: u16) -> Screen {
        let mut document = HtmlDocument::from_html(
            html,
            crate::configure_page_document(blitz_dom::DocumentConfig {
                viewport: Some(viewport_for_reader_terminal(cols, rows)),
                ..Default::default()
            }),
        );
        configure_terminal_text_layout(&mut document);
        document.resolve(0.0);
        render_document(&document, cols, rows, "Selection Test")
    }

    #[test]
    fn single_and_multiline_forward_and_backward_selection_extracts_clean_text() {
        let screen = render_sample_screen(
            "<!doctype html><html><body style='margin:0'><p style='margin:0;line-height:20px'>Hello world from TUI</p><p style='margin:0;line-height:20px'>Second line here</p></body></html>",
            40,
            6,
        );
        let bounds = SelectionBounds::for_screen(6, 39, false).unwrap();
        let mut selection = TextSelection::default();

        // Single-line forward drag: "world" (cols 6..=10 on row 0)
        selection.begin_drag(CellPos::new(6, 0), bounds, &screen);
        assert!(!selection.is_active());
        selection.update_drag(CellPos::new(10, 0), bounds, &screen);
        assert!(selection.end_drag());
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("world"));

        // Multi-line backward drag from row 1 col 5 up to row 0 col 12 ("from TUI\nSecond")
        selection.begin_drag(CellPos::new(5, 1), bounds, &screen);
        selection.update_drag(CellPos::new(12, 0), bounds, &screen);
        assert!(selection.end_drag());
        assert_eq!(
            selection.extract_text(&screen).as_deref(),
            Some("from TUI\nSecond")
        );

        // Plain click without dragging does not activate selection
        selection.begin_drag(CellPos::new(2, 0), bounds, &screen);
        assert!(!selection.end_drag());
        assert!(!selection.is_active());
        assert_eq!(selection.extract_text(&screen), None);
    }

    #[test]
    fn osc52_encodes_utf8_payload_with_rfc4648_base64() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64("café".as_bytes()), "Y2Fmw6k=");

        let mut out = Vec::new();
        write_osc52(&mut out, "Hello TUI").unwrap();
        assert_eq!(out, b"\x1b]52;c;SGVsbG8gVFVJ\x07");
    }

    #[test]
    fn apply_to_screen_highlights_only_selected_content_cells_and_preserves_text() {
        let mut screen = render_sample_screen(
            "<!doctype html><html><body style='margin:0'><p style='margin:0;line-height:20px'>Alpha Beta Gamma</p></body></html>",
            30,
            4,
        );
        let bounds = SelectionBounds::for_screen(4, 29, false).unwrap();
        let mut selection = TextSelection::default();
        selection.begin_drag(CellPos::new(6, 0), bounds, &screen);
        selection.update_drag(CellPos::new(9, 0), bounds, &screen);
        assert!(selection.end_drag());

        let unselected_bg = screen.cell(0, 0).unwrap().background_color();
        selection.apply_to_screen(&mut screen);
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("Beta"));
        assert_eq!(screen.row_text(0), "Alpha Beta Gamma");
        assert_eq!(screen.cell(0, 0).unwrap().background_color(), unselected_bg);
        assert_eq!(
            screen.cell(6, 0).unwrap().background_color(),
            Color::Rgb {
                r: 51,
                g: 120,
                b: 214,
            }
        );
        assert_eq!(screen.cell(10, 0).unwrap().background_color(), unselected_bg);
    }

    const SELECTION_BG: Color = Color::Rgb {
        r: 51,
        g: 120,
        b: 214,
    };

    fn find_substring_pos(screen: &Screen, needle: &str) -> Option<(u16, u16)> {
        for row in 0..screen.rows().saturating_sub(1) {
            let line = screen.row_text(row);
            if let Some(byte_idx) = line.find(needle) {
                let col = unicode_width::UnicodeWidthStr::width(&line[..byte_idx]) as u16;
                return Some((col, row));
            }
        }
        None
    }

    #[test]
    fn selection_highlights_only_text_cells_and_skips_empty_margins_and_borders() {
        let mut screen = render_sample_screen(
            "<!doctype html><html><body style='margin:0'><div style='margin-left:80px;border:1px solid #444;font:16px/20px monospace'>Hello</div></body></html>",
            40,
            6,
        );
        let bounds = SelectionBounds::for_screen(6, 39, false).unwrap();
        let (hello_col, hello_row) = find_substring_pos(&screen, "Hello").unwrap();
        let mut selection = TextSelection::default();
        selection.begin_drag(CellPos::new(0, 0), bounds, &screen);
        selection.update_drag(CellPos::new(30, hello_row + 1), bounds, &screen);
        assert!(selection.end_drag());

        let original_margin_bg = screen.cell(0, 0).unwrap().background_color();
        selection.apply_to_screen(&mut screen);

        for offset in 0..5u16 {
            assert_eq!(
                screen.cell(hello_col + offset, hello_row).unwrap().background_color(),
                SELECTION_BG,
                "expected 'Hello' cell at col {} to be highlighted",
                hello_col + offset
            );
        }
        assert_eq!(
            screen.cell(0, 0).unwrap().background_color(),
            original_margin_bg,
            "empty margin cell must not be highlighted"
        );
        for row in 0..screen.rows().saturating_sub(1) {
            for col in 0..screen.content_cols() {
                let cell = screen.cell(col, row).unwrap();
                if matches!(cell.symbol_char(), '┌' | '─' | '│' | '└' | '┘' | '┐') {
                    assert_ne!(
                        cell.background_color(),
                        SELECTION_BG,
                        "border cell {:?} at ({col},{row}) must not be highlighted",
                        cell.symbol_char()
                    );
                }
            }
        }
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("Hello"));
    }

    #[test]
    fn selection_skips_raster_and_fallback_images_when_dragging_across_or_inside() {
        let dir = std::env::temp_dir().join(format!(
            "blitz-tui-selection-img-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(8, 8, image::Rgba([220, 30, 30, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(dir.join("pic.png"), png.into_inner()).unwrap();

        let raster_page = dir.join("raster.html");
        std::fs::write(
            &raster_page,
            "<!doctype html><html><body style='margin:0'><p style='margin:0;line-height:20px'>Above</p><img src='pic.png' style='display:block;width:40px;height:40px'><p style='margin:0;line-height:20px'>Below</p></body></html>",
        )
        .unwrap();
        let doc = crate::reader::load_page(&raster_page, 40, 10).unwrap();
        let mut screen = render_document(&doc, 40, 10, "Img Test");

        let (above_col, above_row) = find_substring_pos(&screen, "Above").unwrap();
        let (below_col, below_row) = find_substring_pos(&screen, "Below").unwrap();
        assert!(below_row > above_row + 1, "expected image rows between Above and Below");
        let img_row = above_row + 1;

        let bounds = SelectionBounds::for_screen(10, 39, false).unwrap();
        let mut selection = TextSelection::default();

        // Drag across raster image from Above to Below
        selection.begin_drag(CellPos::new(above_col, above_row), bounds, &screen);
        selection.update_drag(CellPos::new(below_col + 4, below_row), bounds, &screen);
        assert!(selection.end_drag());
        selection.apply_to_screen(&mut screen);

        assert_eq!(screen.cell(above_col, above_row).unwrap().background_color(), SELECTION_BG);
        assert_eq!(screen.cell(below_col, below_row).unwrap().background_color(), SELECTION_BG);
        for r in (above_row + 1)..below_row {
            for c in 0..screen.content_cols() {
                assert_ne!(
                    screen.cell(c, r).unwrap().background_color(),
                    SELECTION_BG,
                    "raster image row {r} col {c} must not be highlighted"
                );
            }
        }
        assert_eq!(
            selection.extract_text(&screen).as_deref(),
            Some("Above\nBelow")
        );

        // Drag purely inside the raster image bounds -> no highlight, no extracted text
        let mut fresh_screen = render_document(&doc, 40, 10, "Img Test");
        selection.begin_drag(CellPos::new(0, img_row), bounds, &fresh_screen);
        selection.update_drag(CellPos::new(3, img_row), bounds, &fresh_screen);
        assert!(selection.end_drag());
        selection.apply_to_screen(&mut fresh_screen);
        for r in 0..fresh_screen.rows().saturating_sub(1) {
            for c in 0..fresh_screen.content_cols() {
                assert_ne!(fresh_screen.cell(c, r).unwrap().background_color(), SELECTION_BG);
            }
        }
        assert_eq!(selection.extract_text(&fresh_screen), None);

        // Fallback missing image <img alt="Flag"> must also be excluded
        let mut fallback_screen = render_sample_screen(
            "<!doctype html><html><body style='margin:0'><p style='margin:0;line-height:20px'>Above</p><img src='missing.png' alt='Flag' style='display:block;width:120px;height:20px'><p style='margin:0;line-height:20px'>Below</p></body></html>",
            40,
            8,
        );
        let (fa_col, fa_row) = find_substring_pos(&fallback_screen, "Above").unwrap();
        let (fb_col, fb_row) = find_substring_pos(&fallback_screen, "Below").unwrap();
        let (flag_col, flag_row) = find_substring_pos(&fallback_screen, "[image: Flag]").unwrap();
        let fb_bounds = SelectionBounds::for_screen(8, 39, false).unwrap();

        selection.begin_drag(CellPos::new(fa_col, fa_row), fb_bounds, &fallback_screen);
        selection.update_drag(CellPos::new(fb_col + 4, fb_row), fb_bounds, &fallback_screen);
        assert!(selection.end_drag());
        selection.apply_to_screen(&mut fallback_screen);
        assert_ne!(
            fallback_screen.cell(flag_col, flag_row).unwrap().background_color(),
            SELECTION_BG,
            "fallback image alt text must not be highlighted"
        );
        assert_eq!(
            selection.extract_text(&fallback_screen).as_deref(),
            Some("Above\nBelow")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selection_isolates_center_column_in_multicolumn_layout() {
        let mut screen = render_sample_screen(
            "<!doctype html><html><head><style>html,body{margin:0}.wrap{display:flex}.left{width:96px}.center{width:160px}.right{width:96px}p{margin:0;line-height:20px}</style></head><body><div class='wrap'><div class='left'><p>Sidebar A</p><p>Sidebar B</p></div><div class='center'><p>Article line one</p><p>Article line two</p></div><div class='right'><p>Infobox X</p><p>Infobox Y</p></div></div></body></html>",
            50,
            6,
        );
        let (art1_col, art1_row) = find_substring_pos(&screen, "Article line one").unwrap();
        let (art2_col, art2_row) = find_substring_pos(&screen, "Article line two").unwrap();
        let (side_col, side_row) = find_substring_pos(&screen, "Sidebar B").unwrap();
        let (info_col, info_row) = find_substring_pos(&screen, "Infobox X").unwrap();

        let bounds = SelectionBounds::for_screen(6, 49, false).unwrap();
        let mut selection = TextSelection::default();
        selection.begin_drag(CellPos::new(art1_col, art1_row), bounds, &screen);
        selection.update_drag(CellPos::new(art2_col + 15, art2_row), bounds, &screen);
        assert!(selection.end_drag());

        selection.apply_to_screen(&mut screen);
        assert_eq!(screen.cell(art1_col, art1_row).unwrap().background_color(), SELECTION_BG);
        assert_eq!(screen.cell(art2_col + 15, art2_row).unwrap().background_color(), SELECTION_BG);
        assert_ne!(
            screen.cell(side_col, side_row).unwrap().background_color(),
            SELECTION_BG,
            "left sidebar must not be highlighted when selecting center column"
        );
        assert_ne!(
            screen.cell(info_col, info_row).unwrap().background_color(),
            SELECTION_BG,
            "right infobox must not be highlighted when selecting center column"
        );
        let copied = selection.extract_text(&screen).unwrap();
        assert!(copied.contains("Article line one"), "copied={copied:?}");
        assert!(copied.contains("Article line two"), "copied={copied:?}");
        assert!(!copied.contains("Sidebar"), "copied={copied:?}");
        assert!(!copied.contains("Infobox"), "copied={copied:?}");
    }

    #[test]
    fn selection_across_paragraph_blank_gap_stays_in_column() {
        let mut screen = render_sample_screen(
            "<!doctype html><html><head><style>html,body{margin:0}.wrap{display:flex}.col1{width:160px}.col2{width:160px}.col1 p{margin:0 0 20px 0;line-height:20px}.col2 p{margin:0;line-height:20px}</style></head><body><div class='wrap'><div class='col1'><p>First para</p><p>Second para</p></div><div class='col2'><p>Right one</p><p>Right middle</p><p>Right three</p></div></div></body></html>",
            50,
            6,
        );
        let (p1_col, p1_row) = find_substring_pos(&screen, "First para").unwrap();
        let (rm_col, rm_row) = find_substring_pos(&screen, "Right middle").unwrap();
        let (r1_col, r1_row) = find_substring_pos(&screen, "Right one").unwrap();

        let bounds = SelectionBounds::for_screen(6, 49, false).unwrap();
        let mut selection = TextSelection::default();
        // Drag from 'F' in First para down onto the blank paragraph gap row in column 1.
        selection.begin_drag(CellPos::new(p1_col, p1_row), bounds, &screen);
        selection.update_drag(CellPos::new(p1_col + 9, rm_row), bounds, &screen);
        assert!(selection.end_drag());

        selection.apply_to_screen(&mut screen);
        assert_ne!(screen.cell(r1_col, r1_row).unwrap().background_color(), SELECTION_BG);
        assert_ne!(screen.cell(rm_col, rm_row).unwrap().background_color(), SELECTION_BG);
        let copied = selection.extract_text(&screen).unwrap();
        assert!(copied.contains("First para"), "copied={copied:?}");
        assert!(!copied.contains("Right"), "copied={copied:?}");
    }

    #[test]
    fn dragging_past_end_of_short_wrapped_line_highlights_to_line_end_not_longest_line() {
        let html = "<!doctype html><html><body style='margin:0'><p style='margin:0;width:240px;line-height:20px'>Alpha bravo charlie delta echo<br>short row<br>Foxtrot golf hotel india juliet</p></body></html>";
        let bounds = SelectionBounds::for_screen(8, 49, false).unwrap();

        // Both inside <p>'s 30-col box (col 25) and in the open right margin (col 45):
        for drag_end_col in [25u16, 45u16] {
            let mut screen = render_sample_screen(html, 50, 8);
            let mut selection = TextSelection::default();
            selection.begin_drag(CellPos::new(0, 0), bounds, &screen);
            selection.update_drag(CellPos::new(drag_end_col, 1), bounds, &screen);
            assert!(selection.end_drag());
            selection.apply_to_screen(&mut screen);

            let row1 = screen.row_text(1);
            assert_eq!(row1, "short row", "unexpected row 1 text: {row1:?}");
            for col in 0..row1.len() as u16 {
                assert_eq!(
                    screen.cell(col, 1).unwrap().background_color(),
                    SELECTION_BG,
                    "short row 1 col {col} should be highlighted when dragging to col {drag_end_col}"
                );
            }
            assert_ne!(
                screen.cell(0, 2).unwrap().background_color(),
                SELECTION_BG,
                "row 2 below must not be highlighted when dragging to row 1 col {drag_end_col}"
            );
            let copied = selection.extract_text(&screen).unwrap();
            assert!(
                copied.ends_with("short row"),
                "drag_end_col={drag_end_col} copied={copied:?}"
            );
        }
    }

    #[test]
    fn dragging_past_short_line_in_multicolumn_highlights_line_end_without_entering_neighbor_column() {
        let html = "<!doctype html><html><head><style>html,body{margin:0}.wrap{display:flex}.left{width:80px}.center{width:240px}.right{width:120px}p{margin:0;line-height:20px}</style></head><body><div class='wrap'><div class='left'><p>Left A</p><p>Left B</p><p>Left C</p></div><div class='center'><p>First long center line<br>short two<br>Third long center line</p></div><div class='right'><p>Right X</p><p>Right Y</p><p>Right Z</p></div></div></body></html>";
        let mut screen = render_sample_screen(html, 60, 8);
        let (c0_col, c0_row) = find_substring_pos(&screen, "First long center line").unwrap();
        let (c1_col, c1_row) = find_substring_pos(&screen, "short two").unwrap();
        let (l_col, l_row) = find_substring_pos(&screen, "Left B").unwrap();
        let (r_col, r_row) = find_substring_pos(&screen, "Right Y").unwrap();

        let bounds = SelectionBounds::for_screen(8, 59, false).unwrap();
        let mut selection = TextSelection::default();
        // Drag inside center column past "short two", stopping just left of the Right column.
        selection.begin_drag(CellPos::new(c0_col, c0_row), bounds, &screen);
        selection.update_drag(CellPos::new(r_col.saturating_sub(2), c1_row), bounds, &screen);
        assert!(selection.end_drag());
        selection.apply_to_screen(&mut screen);

        for offset in 0.."short two".len() as u16 {
            assert_eq!(
                screen.cell(c1_col + offset, c1_row).unwrap().background_color(),
                SELECTION_BG,
                "expected 'short two' char {offset} to be highlighted"
            );
        }
        assert_ne!(screen.cell(l_col, l_row).unwrap().background_color(), SELECTION_BG);
        assert_ne!(screen.cell(r_col, r_row).unwrap().background_color(), SELECTION_BG);
        let copied = selection.extract_text(&screen).unwrap();
        assert!(copied.contains("First long center line"), "copied={copied:?}");
        assert!(copied.contains("short two"), "copied={copied:?}");
        assert!(!copied.contains("Left"), "copied={copied:?}");
        assert!(!copied.contains("Right"), "copied={copied:?}");
        assert!(!copied.contains("Third"), "copied={copied:?}");
    }

    #[test]
    fn dragging_into_blank_gap_below_paragraph_selects_to_end_of_paragraph_matching_chromium() {
        let mut screen = render_sample_screen(
            "<!doctype html><html><head><style>html,body{margin:0}.wrap{display:flex}.col1{width:160px}.col2{width:160px}.col1 p{margin:0 0 20px 0;line-height:20px}.col2 p{margin:0;line-height:20px}</style></head><body><div class='wrap'><div class='col1'><p>First para</p><p>Second para</p></div><div class='col2'><p>Right one</p><p>Right middle</p><p>Right three</p></div></div></body></html>",
            50,
            6,
        );
        let (p1_col, p1_row) = find_substring_pos(&screen, "First para").unwrap();
        let (rm_col, rm_row) = find_substring_pos(&screen, "Right middle").unwrap();

        let bounds = SelectionBounds::for_screen(6, 49, false).unwrap();
        let mut selection = TextSelection::default();
        // Drag to mid-column on the blank row directly below "First para".
        selection.begin_drag(CellPos::new(p1_col, p1_row), bounds, &screen);
        selection.update_drag(CellPos::new(p1_col + 3, rm_row), bounds, &screen);
        assert!(selection.end_drag());

        selection.apply_to_screen(&mut screen);
        for offset in 0.."First para".len() as u16 {
            assert_eq!(
                screen.cell(p1_col + offset, p1_row).unwrap().background_color(),
                SELECTION_BG
            );
        }
        assert_ne!(screen.cell(rm_col, rm_row).unwrap().background_color(), SELECTION_BG);
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("First para"));
    }

    #[test]
    fn selection_stays_anchored_to_dom_across_scroll_and_extracts_offscreen_paragraphs() {
        let mut paragraphs = String::new();
        for i in 0..25 {
            paragraphs.push_str(&format!("<p style='margin:0;line-height:20px'>Para {i:02} body text</p>"));
        }
        let html = format!("<!doctype html><html><body style='margin:0'>{paragraphs}</body></html>");
        let mut doc = HtmlDocument::from_html(
            &html,
            crate::configure_page_document(blitz_dom::DocumentConfig {
                viewport: Some(viewport_for_reader_terminal(40, 8)),
                ..Default::default()
            }),
        );
        configure_terminal_text_layout(&mut doc);
        doc.resolve(0.0);

        let mut cache = crate::renderer::RenderCache::default();
        let top_screen = crate::renderer::render_document_at_scroll_with_cache(
            &doc,
            40,
            8,
            "Scroll Sel",
            0.0,
            &mut cache,
        );
        let bounds = SelectionBounds::for_screen(8, 39, false).unwrap();
        let mut selection = TextSelection::default();
        selection.begin_drag(CellPos::new(0, 0), bounds, &top_screen);
        selection.update_drag(CellPos::new(6, 2), bounds, &top_screen);

        // Scroll down 9 rows (180 px): Para 00..Para 08 are now completely off-screen above.
        let mut scrolled_screen = crate::renderer::render_document_at_scroll_with_cache(
            &doc,
            40,
            8,
            "Scroll Sel",
            180.0,
            &mut cache,
        );
        cache.note_scroll(&doc);
        selection.set_drag_focus_screen(CellPos::new(10, 3), bounds);
        selection.refresh_focus_after_scroll(&scrolled_screen);
        assert!(selection.end_drag());
        selection.apply_to_screen(&mut scrolled_screen);

        for row in 0..=3u16 {
            assert_eq!(
                scrolled_screen.cell(0, row).unwrap().background_color(),
                SELECTION_BG,
                "scrolled visible row {row} should stay highlighted"
            );
        }
        assert_ne!(
            scrolled_screen.cell(0, 4).unwrap().background_color(),
            SELECTION_BG,
            "row 4 below scroll focus should not be highlighted"
        );
        let copied = selection
            .extract_text_from_document(&doc, &mut cache, &scrolled_screen)
            .unwrap();
        assert!(copied.starts_with("Para 00 body text"), "copied={copied:?}");
        assert!(copied.contains("Para 05 body text"), "copied={copied:?}");
        assert!(copied.contains("Para 12"), "copied={copied:?}");
        assert!(!copied.contains("Para 13"), "copied={copied:?}");
    }

    #[test]
    fn click_cancels_active_highlight_and_plants_collapsed_anchor_for_shift_click() {
        let screen = render_sample_screen(
            "<!doctype html><html><body style='margin:0'><p style='margin:0;line-height:20px'>Alpha Beta Gamma Delta</p></body></html>",
            40,
            6,
        );
        let bounds = SelectionBounds::for_screen(6, 39, false).unwrap();
        let mut selection = TextSelection::default();
        let t0 = std::time::Instant::now();

        // Drag to select "Alpha".
        selection.begin_click_at(CellPos::new(0, 0), bounds, &screen, None, false, t0);
        selection.update_drag_with_document(CellPos::new(4, 0), bounds, &screen, None);
        assert!(selection.end_drag());
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("Alpha"));

        // Plain single click outside active highlight (at "Beta", col 6) cancels it and plants anchor.
        let t1 = t0 + std::time::Duration::from_millis(600);
        selection.begin_click_at(CellPos::new(6, 0), bounds, &screen, None, false, t1);
        assert!(!selection.is_active());
        assert!(!selection.end_drag());
        assert!(!selection.is_active());
        assert_eq!(selection.extract_text(&screen), None);
        assert!(selection.has_anchor());

        // Shift+Click at col 15 ("Gamma" end) extends from collapsed anchor col 6.
        let t2 = t1 + std::time::Duration::from_millis(600);
        selection.begin_click_at(CellPos::new(15, 0), bounds, &screen, None, true, t2);
        assert!(selection.end_drag());
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("Beta Gamma"));

        // Repeated Shift+Click shrinks/reverses back before anchor (col 0).
        let t3 = t2 + std::time::Duration::from_millis(600);
        selection.begin_click_at(CellPos::new(0, 0), bounds, &screen, None, true, t3);
        assert!(selection.end_drag());
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("Alpha B"));
    }

    #[test]
    fn double_click_selects_word_and_drag_extends_by_whole_words() {
        let mut screen = render_sample_screen(
            "<!doctype html><html><body style='margin:0'><p style='margin:0;line-height:20px'>The world's a stage here</p><img src='missing.png' alt='IMG' style='display:block;width:60px;height:40px'></body></html>",
            40,
            6,
        );
        let bounds = SelectionBounds::for_screen(6, 39, false).unwrap();
        let mut selection = TextSelection::default();
        let t0 = std::time::Instant::now();

        // Double-click inside "world's" (col 6).
        let c_word = find_substring_pos(&screen, "world's").unwrap();
        selection.begin_click_at(CellPos::new(c_word.0 + 2, c_word.1), bounds, &screen, None, false, t0);
        assert!(!selection.end_drag());
        selection.begin_click_at(
            CellPos::new(c_word.0 + 2, c_word.1),
            bounds,
            &screen,
            None,
            false,
            t0 + std::time::Duration::from_millis(120),
        );
        assert!(selection.is_active());
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("world's"));

        // Double-click + drag right onto "st" in "stage" extends to whole word "stage".
        let c_stage = find_substring_pos(&screen, "stage").unwrap();
        selection.update_drag_with_document(
            CellPos::new(c_stage.0 + 1, c_stage.1),
            bounds,
            &screen,
            None,
        );
        assert_eq!(
            selection.extract_text(&screen).as_deref(),
            Some("world's a stage")
        );

        // Double-click + drag left into "he" in "The" anchors end of "world's" and starts at "The".
        selection.update_drag_with_document(CellPos::new(1, 0), bounds, &screen, None);
        assert!(selection.end_drag());
        assert_eq!(
            selection.extract_text(&screen).as_deref(),
            Some("The world's")
        );

        // Double-clicking 1-char word "a" selects "a".
        let c_a = find_substring_pos(&screen, " a ").unwrap();
        let t_a = t0 + std::time::Duration::from_secs(2);
        selection.begin_click_at(CellPos::new(c_a.0 + 1, c_a.1), bounds, &screen, None, false, t_a);
        assert!(!selection.end_drag());
        selection.begin_click_at(
            CellPos::new(c_a.0 + 1, c_a.1),
            bounds,
            &screen,
            None,
            false,
            t_a + std::time::Duration::from_millis(100),
        );
        assert!(selection.end_drag());
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("a"));

        // Double-clicking on an image row does not highlight text/caption.
        let t_img = t_a + std::time::Duration::from_secs(2);
        selection.begin_click_at(CellPos::new(0, 1), bounds, &screen, None, false, t_img);
        selection.end_drag();
        selection.begin_click_at(
            CellPos::new(0, 1),
            bounds,
            &screen,
            None,
            false,
            t_img + std::time::Duration::from_millis(100),
        );
        selection.end_drag();
        selection.apply_to_screen(&mut screen);
        assert!(!selection.is_active());
    }

    #[test]
    fn triple_click_selects_paragraph_and_fourth_click_resets() {
        let mut screen = render_sample_screen(
            "<!doctype html><html><body style='margin:0'><div style='width:140px'><p style='margin:0;line-height:20px'>First paragraph wraps nicely here</p><p style='margin:0;line-height:20px'>Second paragraph text</p></div></body></html>",
            40,
            8,
        );
        let bounds = SelectionBounds::for_screen(8, 39, false).unwrap();
        let mut selection = TextSelection::default();
        let t0 = std::time::Instant::now();

        selection.begin_click_at(CellPos::new(2, 0), bounds, &screen, None, false, t0);
        assert!(!selection.end_drag());
        selection.begin_click_at(
            CellPos::new(2, 0),
            bounds,
            &screen,
            None,
            false,
            t0 + std::time::Duration::from_millis(100),
        );
        assert!(selection.end_drag());
        selection.begin_click_at(
            CellPos::new(2, 0),
            bounds,
            &screen,
            None,
            false,
            t0 + std::time::Duration::from_millis(200),
        );
        assert!(selection.is_active());
        assert_eq!(
            selection.extract_text(&screen).as_deref(),
            Some("First paragraph wraps nicely here")
        );

        // Triple-click + drag down into Second paragraph extends through whole Second paragraph.
        let p2 = find_substring_pos(&screen, "Second").unwrap();
        selection.update_drag_with_document(CellPos::new(p2.0 + 1, p2.1), bounds, &screen, None);
        assert!(selection.end_drag());
        assert_eq!(
            selection.extract_text(&screen).as_deref(),
            Some("First paragraph wraps nicely here\nSecond paragraph text")
        );

        // Fourth click within timeout wraps back to single click and cancels highlight.
        selection.begin_click_at(
            CellPos::new(2, 0),
            bounds,
            &screen,
            None,
            false,
            t0 + std::time::Duration::from_millis(300),
        );
        assert!(!selection.end_drag());
        selection.apply_to_screen(&mut screen);
        assert!(!selection.is_active());
    }

    #[test]
    fn select_all_and_keyboard_shift_step_adjust_selection() {
        let mut screen = render_sample_screen(
            "<!doctype html><html><body style='margin:0'><p style='margin:0;line-height:20px'>One Two Three</p><p style='margin:0;line-height:20px'>Four Five</p></body></html>",
            40,
            6,
        );
        let bounds = SelectionBounds::for_screen(6, 39, false).unwrap();
        let mut selection = TextSelection::default();
        let t0 = std::time::Instant::now();

        // Single click at "Two" (col 4, row 0).
        selection.begin_click_at(CellPos::new(4, 0), bounds, &screen, None, false, t0);
        assert!(!selection.end_drag());

        // Step right by char 3 times -> "Two", then step word forward -> "Two Three".
        assert!(selection.step_focus_horizontal(&screen, None, true, false));
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("T"));
        assert!(selection.step_focus_horizontal(&screen, None, true, false));
        assert!(selection.step_focus_horizontal(&screen, None, true, false));
        assert_eq!(selection.extract_text(&screen).as_deref(), Some("Two"));
        assert!(selection.step_focus_horizontal(&screen, None, true, true));
        assert_eq!(
            selection.extract_text(&screen).as_deref(),
            Some("Two Three")
        );

        // Step down into second line selects across paragraphs.
        assert!(selection.step_focus_vertical(&screen, 1));
        assert!(
            selection
                .extract_text(&screen)
                .is_some_and(|t| t.contains("Four"))
        );

        // Step back up and left until collapsed.
        assert!(selection.step_focus_vertical(&screen, -1));
        while selection.is_active() {
            if !selection.step_focus_horizontal(&screen, None, false, false) {
                break;
            }
        }
        assert!(!selection.is_active());

        // Select all via screen full_text_range.
        let (all_start, all_end) = screen.full_text_range().unwrap();
        selection.select_all(all_start, all_end);
        selection.apply_to_screen(&mut screen);
        assert_eq!(
            selection.extract_text(&screen).as_deref(),
            Some("One Two Three\nFour Five")
        );
    }

    #[test]
    fn selection_rebinds_across_dom_order_shift_after_earlier_visibility_change() {
        let html = r#"<!doctype html>
<html>
<head>
<style>
  body { margin: 0; font-family: monospace; font-size: 16px; line-height: 20px; }
  #banner, p { margin: 0; }
  @media (max-width: 500px) { #banner { display: none; } }
</style>
</head>
<body>
  <div id="banner">Banner line</div>
  <p>First paragraph</p>
  <p>Second paragraph</p>
</body>
</html>"#;
        let mut doc = HtmlDocument::from_html(
            html,
            crate::configure_page_document(blitz_dom::DocumentConfig {
                viewport: Some(viewport_for_reader_terminal(80, 8)),
                ..Default::default()
            }),
        );
        configure_terminal_text_layout(&mut doc);
        doc.resolve(0.0);

        let mut cache = crate::renderer::RenderCache::default();
        let screen80 = crate::renderer::render_document_at_scroll_with_cache(
            &doc,
            80,
            8,
            "Rebind Test",
            0.0,
            &mut cache,
        );
        let first_pos = find_substring_pos(&screen80, "First paragraph").unwrap();
        let bounds80 = SelectionBounds::for_screen(8, 79, false).unwrap();
        let mut selection = TextSelection::default();
        let t0 = std::time::Instant::now();

        selection.begin_click_at(
            CellPos::new(first_pos.0, first_pos.1),
            bounds80,
            &screen80,
            Some((&doc, &mut cache)),
            false,
            t0,
        );
        assert!(!selection.end_drag());
        assert!(selection.step_focus_horizontal(&screen80, Some((&doc, &mut cache)), true, false));
        assert_eq!(selection.extract_text(&screen80).as_deref(), Some("F"));

        // Narrow viewport so #banner becomes display:none, shifting dom_order of later paragraphs.
        doc.set_viewport(viewport_for_reader_terminal(40, 8));
        doc.resolve(0.0);
        let mut screen40 = crate::renderer::render_document_at_scroll_with_cache(
            &doc,
            40,
            8,
            "Rebind Test",
            0.0,
            &mut cache,
        );
        selection.rebind_to_document(&doc, &mut cache);
        assert!(selection.step_focus_horizontal(&screen40, Some((&doc, &mut cache)), true, false));
        selection.apply_to_screen(&mut screen40);

        assert_eq!(selection.extract_text(&screen40).as_deref(), Some("Fi"));
        let first_after = find_substring_pos(&screen40, "First paragraph").unwrap();
        let second_after = find_substring_pos(&screen40, "Second paragraph").unwrap();
        assert_eq!(
            screen40.cell(first_after.0, first_after.1).unwrap().background_color(),
            SELECTION_BG
        );
        assert_eq!(
            screen40
                .cell(first_after.0 + 1, first_after.1)
                .unwrap()
                .background_color(),
            SELECTION_BG
        );
        assert_ne!(
            screen40.cell(second_after.0, second_after.1).unwrap().background_color(),
            SELECTION_BG,
            "shifted dom_order must not highlight Second paragraph"
        );
    }
}
