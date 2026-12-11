use crate::reader::PageLocation;
use crate::renderer::Cell;
use blitz_traits::net::Url;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use crossterm::style::Color;
use std::ops::Range;
use std::path::Path;
use unicode_width::UnicodeWidthChar;

pub const CHROME_BAR_ROWS: u16 = 1;

const BAR_BG: Color = Color::Rgb { r: 24, g: 30, b: 44 };
const BUTTON_ENABLED_FG: Color = Color::Rgb {
    r: 226,
    g: 234,
    b: 246,
};
const BUTTON_DISABLED_FG: Color = Color::Rgb {
    r: 92,
    g: 104,
    b: 126,
};
const STOP_FG: Color = Color::Rgb {
    r: 245,
    g: 132,
    b: 120,
};
const URL_IDLE_BG: Color = Color::Rgb { r: 14, g: 19, b: 30 };
const URL_IDLE_FG: Color = Color::Rgb {
    r: 198,
    g: 212,
    b: 232,
};
const URL_EDIT_BG: Color = Color::Rgb { r: 28, g: 44, b: 72 };
const URL_EDIT_FG: Color = Color::Rgb {
    r: 248,
    g: 251,
    b: 255,
};
const CURSOR_BG: Color = Color::Rgb {
    r: 119,
    g: 215,
    b: 200,
};
const CURSOR_FG: Color = Color::Rgb { r: 14, g: 19, b: 30 };

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChromeTarget {
    Back,
    Forward,
    ReloadOrStop,
    AddressBar,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChromeLayout {
    pub cols: u16,
    pub back: Range<u16>,
    pub forward: Range<u16>,
    pub reload: Range<u16>,
    pub url: Range<u16>,
}

impl ChromeLayout {
    pub fn compute(cols: u16) -> Self {
        let back_end = 3.min(cols);
        let forward_end = 6.min(cols);
        let reload_end = 9.min(cols);
        let url_start = 10.min(cols);
        let url_end = cols.saturating_sub(1).max(url_start);
        Self {
            cols,
            back: 0..back_end,
            forward: back_end..forward_end,
            reload: forward_end..reload_end,
            url: url_start..url_end,
        }
    }

    pub fn hit_test(&self, col: u16, row: u16) -> Option<ChromeTarget> {
        if row != 0 || col >= self.cols {
            return None;
        }
        if self.back.contains(&col) {
            Some(ChromeTarget::Back)
        } else if self.forward.contains(&col) {
            Some(ChromeTarget::Forward)
        } else if self.reload.contains(&col) {
            Some(ChromeTarget::ReloadOrStop)
        } else if self.url.contains(&col) {
            Some(ChromeTarget::AddressBar)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddressBarAction {
    None,
    Changed,
    Cancelled,
    Submit(String),
}

#[derive(Clone, Debug)]
pub struct BrowserChrome {
    url: String,
    can_go_back: bool,
    can_go_forward: bool,
    is_loading: bool,
    editing: bool,
    input: String,
    cursor: usize,
}

impl BrowserChrome {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            can_go_back: false,
            can_go_forward: false,
            is_loading: false,
            editing: false,
            input: String::new(),
            cursor: 0,
        }
    }

    pub fn sync(
        &mut self,
        url: &str,
        can_go_back: bool,
        can_go_forward: bool,
        is_loading: bool,
    ) -> bool {
        let changed = self.url != url
            || self.can_go_back != can_go_back
            || self.can_go_forward != can_go_forward
            || self.is_loading != is_loading;
        if self.url != url {
            self.url.clear();
            self.url.push_str(url);
        }
        self.can_go_back = can_go_back;
        self.can_go_forward = can_go_forward;
        self.is_loading = is_loading;
        changed
    }

    pub fn is_loading(&self) -> bool {
        self.is_loading
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    pub fn edit_text(&self) -> &str {
        &self.input
    }

    pub fn current_url(&self) -> &str {
        &self.url
    }

    pub fn focus_address_bar(&mut self) {
        self.editing = true;
        self.input = self.url.clone();
        self.cursor = self.input.chars().count();
    }

    pub fn cancel_edit(&mut self) {
        self.editing = false;
        self.input.clear();
        self.cursor = 0;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> AddressBarAction {
        if !self.editing {
            return AddressBarAction::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.cancel_edit();
                AddressBarAction::Cancelled
            }
            KeyCode::Enter => {
                let submitted = self.input.trim().to_owned();
                self.cancel_edit();
                if submitted.is_empty() {
                    AddressBarAction::Cancelled
                } else {
                    AddressBarAction::Submit(submitted)
                }
            }
            KeyCode::Left => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    AddressBarAction::Changed
                } else {
                    AddressBarAction::None
                }
            }
            KeyCode::Right => {
                let len = self.input.chars().count();
                if self.cursor < len {
                    self.cursor += 1;
                    AddressBarAction::Changed
                } else {
                    AddressBarAction::None
                }
            }
            KeyCode::Home => {
                self.cursor = 0;
                AddressBarAction::Changed
            }
            KeyCode::End => {
                self.cursor = self.input.chars().count();
                AddressBarAction::Changed
            }
            KeyCode::Char('a' | 'A') if ctrl => {
                self.cursor = 0;
                AddressBarAction::Changed
            }
            KeyCode::Char('e' | 'E') if ctrl => {
                self.cursor = self.input.chars().count();
                AddressBarAction::Changed
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                let byte_idx = char_to_byte_index(&self.input, self.cursor);
                self.input.drain(..byte_idx);
                self.cursor = 0;
                AddressBarAction::Changed
            }
            KeyCode::Char('w' | 'W') if ctrl => {
                if self.cursor == 0 {
                    return AddressBarAction::None;
                }
                let chars: Vec<char> = self.input.chars().collect();
                let mut new_cursor = self.cursor;
                while new_cursor > 0 && chars[new_cursor - 1].is_whitespace() {
                    new_cursor -= 1;
                }
                while new_cursor > 0 && !chars[new_cursor - 1].is_whitespace() {
                    new_cursor -= 1;
                }
                let start = char_to_byte_index(&self.input, new_cursor);
                let end = char_to_byte_index(&self.input, self.cursor);
                self.input.drain(start..end);
                self.cursor = new_cursor;
                AddressBarAction::Changed
            }
            KeyCode::Backspace => {
                if self.cursor == 0 {
                    return AddressBarAction::None;
                }
                let start = char_to_byte_index(&self.input, self.cursor - 1);
                let end = char_to_byte_index(&self.input, self.cursor);
                self.input.drain(start..end);
                self.cursor -= 1;
                AddressBarAction::Changed
            }
            KeyCode::Delete => {
                let len = self.input.chars().count();
                if self.cursor >= len {
                    return AddressBarAction::None;
                }
                let start = char_to_byte_index(&self.input, self.cursor);
                let end = char_to_byte_index(&self.input, self.cursor + 1);
                self.input.drain(start..end);
                AddressBarAction::Changed
            }
            KeyCode::Char(ch) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                let byte_idx = char_to_byte_index(&self.input, self.cursor);
                self.input.insert(byte_idx, ch);
                self.cursor += 1;
                AddressBarAction::Changed
            }
            _ => AddressBarAction::None,
        }
    }

    pub fn render_cells(&self, cols: u16) -> Vec<Cell> {
        let total = usize::from(cols);
        let mut cells = vec![Cell::chrome(' ', BUTTON_ENABLED_FG, BAR_BG, false); total];
        if total == 0 {
            return cells;
        }
        let layout = ChromeLayout::compute(cols);

        paint_button(
            &mut cells,
            &layout.back,
            '←',
            if self.can_go_back {
                BUTTON_ENABLED_FG
            } else {
                BUTTON_DISABLED_FG
            },
            self.can_go_back,
        );
        paint_button(
            &mut cells,
            &layout.forward,
            '→',
            if self.can_go_forward {
                BUTTON_ENABLED_FG
            } else {
                BUTTON_DISABLED_FG
            },
            self.can_go_forward,
        );
        if self.is_loading {
            paint_button(&mut cells, &layout.reload, '×', STOP_FG, true);
        } else {
            paint_button(&mut cells, &layout.reload, '↻', BUTTON_ENABLED_FG, true);
        }

        let url_start = usize::from(layout.url.start);
        let url_end = usize::from(layout.url.end);
        if url_end > url_start {
            let field_bg = if self.editing {
                URL_EDIT_BG
            } else {
                URL_IDLE_BG
            };
            let field_fg = if self.editing {
                URL_EDIT_FG
            } else {
                URL_IDLE_FG
            };
            for cell in &mut cells[url_start..url_end] {
                *cell = Cell::chrome(' ', field_fg, field_bg, false);
            }

            let inner_start = (url_start + 1).min(url_end);
            let inner_width = url_end.saturating_sub(inner_start);
            if inner_width > 0 {
                let text = if self.editing { &self.input } else { &self.url };
                let chars: Vec<char> = text.chars().collect();
                let scroll_offset = if self.editing {
                    let visible_cap = inner_width.saturating_sub(1).max(1);
                    if self.cursor >= visible_cap {
                        self.cursor + 1 - visible_cap
                    } else {
                        0
                    }
                } else {
                    0
                };

                let mut col = inner_start;
                for (offset, &ch) in chars.iter().skip(scroll_offset).enumerate() {
                    let char_idx = scroll_offset + offset;
                    let width = ch.width().unwrap_or(1).max(1);
                    if col + width > url_end {
                        break;
                    }
                    let is_cursor = self.editing && char_idx == self.cursor;
                    let (fg, bg) = if is_cursor {
                        (CURSOR_FG, CURSOR_BG)
                    } else {
                        (field_fg, field_bg)
                    };
                    cells[col] = Cell::chrome(ch, fg, bg, is_cursor);
                    col += width;
                }
                if self.editing && self.cursor >= chars.len() && col < url_end {
                    cells[col] = Cell::chrome(' ', CURSOR_FG, CURSOR_BG, true);
                }
            }
        }

        cells
    }
}

/// Resolves user-entered text from the browser address bar into a navigable [`PageLocation`].
pub fn resolve_address_input(raw: &str) -> Result<PageLocation, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a URL or local HTML path".into());
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("file://")
    {
        let url = Url::parse(trimmed).map_err(|err| format!("Invalid URL: {err}"))?;
        return PageLocation::from_url(url).map_err(|err| err.to_string());
    }
    let candidate_path = Path::new(trimmed);
    if candidate_path.exists() {
        return PageLocation::from_path(candidate_path).map_err(|err| err.to_string());
    }
    if trimmed.contains(char::is_whitespace) {
        return Err("URLs cannot contain spaces".into());
    }
    let host_part = trimmed.split('/').next().unwrap_or("");
    let scheme = if host_part == "localhost"
        || host_part.starts_with("localhost:")
        || host_part.starts_with("127.")
        || host_part.starts_with("[::1]")
    {
        "http://"
    } else {
        "https://"
    };
    let with_scheme = format!("{scheme}{trimmed}");
    let url = Url::parse(&with_scheme).map_err(|err| format!("Invalid URL: {err}"))?;
    PageLocation::from_url(url).map_err(|err| err.to_string())
}

fn paint_button(cells: &mut [Cell], range: &Range<u16>, glyph: char, fg: Color, bold: bool) {
    let start = usize::from(range.start);
    let end = usize::from(range.end).min(cells.len());
    if end <= start {
        return;
    }
    let mid = start + (end - start) / 2;
    cells[mid] = Cell::chrome(glyph, fg, BAR_BG, bold);
}

fn char_to_byte_index(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte_idx, _)| byte_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    fn ctrl(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
    }

    #[test]
    fn chrome_layout_hit_tests_buttons_and_address_bar() {
        let layout = ChromeLayout::compute(80);
        assert_eq!(layout.hit_test(1, 0), Some(ChromeTarget::Back));
        assert_eq!(layout.hit_test(4, 0), Some(ChromeTarget::Forward));
        assert_eq!(layout.hit_test(7, 0), Some(ChromeTarget::ReloadOrStop));
        assert_eq!(layout.hit_test(12, 0), Some(ChromeTarget::AddressBar));
        assert_eq!(layout.hit_test(12, 1), None);
        assert_eq!(layout.hit_test(80, 0), None);
    }

    #[test]
    fn address_bar_editing_supports_cursor_movement_deletion_cancel_and_submit() {
        let mut chrome = BrowserChrome::new("https://example.com/a");
        chrome.focus_address_bar();
        assert!(chrome.is_editing());

        assert_eq!(chrome.handle_key(key(KeyCode::Backspace)), AddressBarAction::Changed);
        assert_eq!(chrome.handle_key(key(KeyCode::Char('b'))), AddressBarAction::Changed);
        assert_eq!(chrome.handle_key(key(KeyCode::Left)), AddressBarAction::Changed);
        assert_eq!(chrome.handle_key(key(KeyCode::Char('x'))), AddressBarAction::Changed);
        assert_eq!(
            chrome.handle_key(key(KeyCode::Enter)),
            AddressBarAction::Submit("https://example.com/xb".into())
        );
        assert!(!chrome.is_editing());

        chrome.focus_address_bar();
        assert_eq!(chrome.handle_key(ctrl('u')), AddressBarAction::Changed);
        assert_eq!(chrome.handle_key(key(KeyCode::Esc)), AddressBarAction::Cancelled);
        assert!(!chrome.is_editing());
        assert_eq!(chrome.current_url(), "https://example.com/a");
    }

    #[test]
    fn resolve_address_input_handles_urls_bare_hosts_localhost_and_local_files() {
        let https = resolve_address_input("en.wikipedia.org/wiki/Wildfire").unwrap();
        assert_eq!(https.url.as_str(), "https://en.wikipedia.org/wiki/Wildfire");

        let local = resolve_address_input("localhost:8080/test").unwrap();
        assert_eq!(local.url.as_str(), "http://localhost:8080/test");

        let explicit = resolve_address_input("https://example.org/docs").unwrap();
        assert_eq!(explicit.url.as_str(), "https://example.org/docs");

        let fixture = Path::new("src/page.html");
        let file_loc = resolve_address_input(fixture.to_str().unwrap()).unwrap();
        assert!(file_loc.resource_root.is_some());

        assert!(resolve_address_input("   ").is_err());
        assert!(resolve_address_input("not a valid url").is_err());
    }

    #[test]
    fn chrome_renders_controls_loading_indicator_and_editing_cursor() {
        let mut chrome = BrowserChrome::new("https://en.wikipedia.org/wiki/Philippines");
        chrome.sync("https://en.wikipedia.org/wiki/Philippines", true, false, false);
        let idle = chrome.render_cells(80);
        let idle_text: String = idle.iter().map(|c| c.symbol_char()).collect();
        assert!(idle_text.contains('←'));
        assert!(idle_text.contains('→'));
        assert!(idle_text.contains('↻'));
        assert!(idle_text.contains("https://en.wikipedia.org/wiki/Philippines"));

        chrome.sync("https://en.wikipedia.org/wiki/Philippines", true, false, true);
        let loading = chrome.render_cells(80);
        let loading_text: String = loading.iter().map(|c| c.symbol_char()).collect();
        assert!(loading_text.contains('×'));

        chrome.focus_address_bar();
        let editing = chrome.render_cells(80);
        assert!(
            editing.iter().any(|c| c.background_color() == CURSOR_BG),
            "editing mode must paint a visible cursor highlight cell"
        );
    }
}
