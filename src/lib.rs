use blitz_dom::NodeId;
use blitz_dom::{BaseDocument, DocumentConfig, GraphemeAdvanceProvider, UserAgentStylesheet};
use blitz_html::HtmlDocument;
use blitz_traits::shell::{ColorScheme, Viewport};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use unicode_width::UnicodeWidthStr;

pub mod chrome;
pub mod diagnostics;
pub mod forms;
pub mod media;
pub mod reader;
pub mod renderer;
pub mod runtime;
pub mod selection;

pub const CHAR_WIDTH_PX: u32 = 8;
pub const LINE_HEIGHT_PX: u32 = 20;
pub const PAGE_HTML: &str = include_str!("page.html");
pub type SharedDocument = Rc<RefCell<HtmlDocument>>;

static TUI_USER_AGENT_STYLESHEET: LazyLock<UserAgentStylesheet> =
    LazyLock::new(|| UserAgentStylesheet::parse(include_str!("tui-user-agent.css")));

pub(crate) fn configure_page_document(mut config: DocumentConfig) -> DocumentConfig {
    config
        .ua_stylesheets
        .push(TUI_USER_AGENT_STYLESHEET.clone());
    config
}

pub fn terminal_grapheme_advance_provider() -> GraphemeAdvanceProvider {
    Arc::new(|grapheme| UnicodeWidthStr::width(grapheme) as f32 * CHAR_WIDTH_PX as f32)
}

/// Configure terminal cell advances before the document's first layout pass.
///
/// Call after parsing and before `resolve`; streamed resource updates then reuse the same policy.
pub fn configure_terminal_text_layout(document: &mut impl blitz_dom::Document) {
    let mut inner = document.inner_mut();
    inner.set_grapheme_advance_provider(terminal_grapheme_advance_provider());
    inner.set_terminal_layout_policy(blitz_dom::TerminalLayoutPolicy::new(
        CHAR_WIDTH_PX as f32,
        LINE_HEIGHT_PX as f32,
    ));
}

pub fn viewport_for_terminal(cols: u16, rows: u16) -> Viewport {
    Viewport::new(
        u32::from(cols) * CHAR_WIDTH_PX,
        u32::from(rows.saturating_sub(1)) * LINE_HEIGHT_PX,
        1.0,
        ColorScheme::Dark,
    )
}

/// Reader pages reserve the last terminal column for their document scrollbar.
/// Keeping this width fixed avoids reflow when the scrollbar moves and keeps
/// right-edge content outside the scrollbar's hit area.
pub fn viewport_for_reader_terminal(cols: u16, rows: u16) -> Viewport {
    viewport_for_terminal(cols.saturating_sub(1).max(1), rows)
}

pub fn load_document(cols: u16, rows: u16) -> HtmlDocument {
    let config = configure_page_document(DocumentConfig {
        viewport: Some(viewport_for_terminal(cols, rows)),
        ..DocumentConfig::default()
    });
    let mut document = HtmlDocument::from_html(PAGE_HTML, config);
    configure_terminal_text_layout(&mut document);
    document.resolve(0.0);
    document
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BoxRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

pub fn element_rect(document: &BaseDocument, selector: &str) -> Option<BoxRect> {
    let id = document.query_selector(selector).ok().flatten()?;
    let node = document.get_node(id)?;
    let (x, y) = layout_position(document, id)?;
    let scroll = document.viewport_scroll();
    let size = node.final_layout().size;
    Some(BoxRect {
        x: x - scroll.x as f32,
        y: y - scroll.y as f32,
        width: size.width,
        height: size.height,
    })
}

pub fn layout_position(document: &BaseDocument, node_id: NodeId) -> Option<(f32, f32)> {
    let mut x = 0.0;
    let mut y = 0.0;
    let mut current = Some(node_id);
    while let Some(id) = current {
        let node = document.get_node(id)?;
        x += node.final_layout().location.x;
        y += node.final_layout().location.y;
        current = node.containing_block();
        if let Some(parent_id) = current {
            let parent = document.get_node(parent_id)?;
            if parent.try_layout_data().is_some() {
                x -= parent.scroll_offset().x as f32;
                y -= parent.scroll_offset().y as f32;
            }
        }
    }
    Some((x, y))
}

pub fn first_button_id(document: &BaseDocument) -> Option<NodeId> {
    document.query_selector("button").ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blitz_layout_uses_css_media_query_on_resize() {
        let mut document = load_document(147, 33);
        let article = element_rect(&document, "#article").unwrap();
        let sidebar = element_rect(&document, "#sidebar").unwrap();
        assert!(
            article.x < sidebar.x,
            "wide layout should place sidebar to the right: {article:?} / {sidebar:?}"
        );
        assert!(
            (article.y - sidebar.y).abs() < 2.0,
            "wide columns should share a row: {article:?} / {sidebar:?}"
        );

        document.set_viewport(viewport_for_terminal(74, 33));
        document.resolve(0.0);
        let article = element_rect(&document, "#article").unwrap();
        let sidebar = element_rect(&document, "#sidebar").unwrap();
        assert!(
            sidebar.y > article.y,
            "narrow layout should stack sidebar below article: {article:?} / {sidebar:?}"
        );
    }

    #[test]
    fn page_javascript_mutates_and_relayouts_the_live_blitz_document() {
        let document = Rc::new(RefCell::new(load_document(74, 33)));
        let script = {
            let document = document.borrow();
            let script_id = document.query_selector("script").unwrap().unwrap();
            document.get_node(script_id).unwrap().text_content()
        };
        let message_id = document
            .borrow()
            .query_selector("#message")
            .unwrap()
            .unwrap();
        let before_text = document
            .borrow()
            .get_node(message_id)
            .unwrap()
            .text_content();
        let before_screen = renderer::render_document(&document.borrow(), 74, 33, "74×33");
        let before_frame = (0..33)
            .map(|row| before_screen.row_text(row))
            .collect::<Vec<_>>()
            .join(" ");
        let before_visible = visible_text(&before_screen, 33);
        let before_sentence = before_text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            before_visible.contains(&before_sentence),
            "the complete initial sentence must survive terminal wrapping:\n{before_frame}"
        );
        let before_height = document
            .borrow()
            .get_node(message_id)
            .unwrap()
            .final_layout()
            .size
            .height;
        let mut runtime = runtime::PageRuntime::new(document.clone(), script).unwrap();

        let click_handler = document
            .borrow()
            .get_node(document.borrow().query_selector("button").unwrap().unwrap())
            .unwrap()
            .attr(blitz_dom::local_name!("onclick"))
            .unwrap()
            .to_owned();
        runtime.run_handler(&click_handler).unwrap();
        document.borrow_mut().resolve(0.0);

        let updated_id = document
            .borrow()
            .query_selector("#message")
            .unwrap()
            .unwrap();
        let updated_text = document
            .borrow()
            .get_node(updated_id)
            .unwrap()
            .text_content();
        let after_height = document
            .borrow()
            .get_node(updated_id)
            .unwrap()
            .final_layout()
            .size
            .height;
        assert_eq!(
            updated_id, message_id,
            "the JS wrapper must mutate the existing element"
        );
        assert_ne!(
            updated_text, before_text,
            "page JavaScript should update textContent"
        );
        assert!(
            after_height > before_height,
            "longer content should reflow in Blitz: {before_height} -> {after_height}"
        );
        let screen = renderer::render_document(&document.borrow(), 74, 33, "74×33");
        let rows = (0..33).map(|row| screen.row_text(row)).collect::<Vec<_>>();
        let frame = rows
            .iter()
            .enumerate()
            .map(|(row, text)| format!("{row:02} {text}"))
            .collect::<Vec<_>>()
            .join("\n");
        let visible_after = visible_text(&screen, 33);
        let updated_sentence = updated_text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            visible_after.contains(&updated_sentence),
            "the complete page sentence must survive terminal wrapping; message box: {:?}\n{frame}",
            element_rect(&document.borrow(), "#message")
        );
        let footer_row = rows
            .iter()
            .find(|row| row.contains("Resize to stack the sidebar"))
            .expect("footer text remains visible");
        assert!(
            !footer_row.contains('─'),
            "article border must not cross footer text: {footer_row}"
        );
        document
            .borrow_mut()
            .set_viewport(viewport_for_terminal(147, 33));
        document.borrow_mut().resolve(0.0);
        let wide_screen = renderer::render_document(&document.borrow(), 147, 33, "147×33");
        let wide_text = visible_text(&wide_screen, 33);
        assert!(
            wide_text.contains("JavaScript changed this paragraph")
                && wide_text.contains("positions the sidebar for this viewport width."),
            "the wide frame should retain the start and end of the full updated sentence:\n{wide_text}"
        );
    }

    #[test]
    fn terminal_frame_places_text_inside_boxes_and_keeps_button_label() {
        let document = load_document(147, 33);
        let screen = renderer::render_document(&document, 147, 33, "147×33");
        let rows = (0..33).map(|row| screen.row_text(row)).collect::<Vec<_>>();
        assert!(
            rows.iter()
                .any(|row| row.contains("One document, two widths")),
            "frame:\n{}",
            rows.iter()
                .enumerate()
                .map(|(index, row)| format!("{index:02} {row}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let title_row = rows
            .iter()
            .find(|row| row.contains("One document, two widths"))
            .unwrap();
        assert!(
            !title_row.contains('─'),
            "title row should not cross a border: {title_row}"
        );
        assert!(
            rows.iter().any(|row| row.contains("Run JS")),
            "frame:\n{}",
            rows.iter()
                .enumerate()
                .map(|(index, row)| format!("{index:02} {row}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let button_row = rows.iter().find(|row| row.contains("Run JS")).unwrap();
        let article_rect = element_rect(&document, "#article").unwrap();
        let article_left = (article_rect.x / CHAR_WIDTH_PX as f32).floor() as usize + 1;
        let article_right = ((article_rect.x + article_rect.width) / CHAR_WIDTH_PX as f32).ceil() as usize - 1;
        let button_span: String = button_row
            .chars()
            .skip(article_left)
            .take(article_right.saturating_sub(article_left))
            .collect();
        assert!(
            !button_span.contains('─'),
            "button label inside article should not cross a border: {button_span}"
        );
        let callout_row = rows
            .iter()
            .find(|row| row.contains("Click the button to run"))
            .unwrap();
        assert!(
            !callout_row.contains('─'),
            "callout text should not cross a border: {callout_row}"
        );
        assert!(
            screen.button().is_some(),
            "button should have an aligned click target"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("147×33") && row.contains("q/Esc"))
        );
    }

    #[test]
    fn narrow_terminal_keeps_stacked_sidebar_visible() {
        let document = load_document(74, 33);
        let article = element_rect(&document, "#article").unwrap();
        let sidebar = element_rect(&document, "#sidebar").unwrap();
        assert!(
            sidebar.y > article.y,
            "narrow layout should stack the columns: {article:?} / {sidebar:?}"
        );
        assert!(
            sidebar.y + sidebar.height <= 32.0 * LINE_HEIGHT_PX as f32,
            "sidebar should remain visible above the status row: {sidebar:?}"
        );
        let screen = renderer::render_document(&document, 74, 33, "74×33");
        assert!((0..33).any(|row| screen.row_text(row).contains("Layout inspector")));
        let status = screen.row_text(32);
        assert!(
            status.contains("74×33") && status.contains("Tab/Enter") && status.contains("q/Esc"),
            "narrow status row should keep dimensions and controls visible: {status}"
        );
    }

    #[test]
    fn nested_scroll_container_moves_and_clips_its_content() {
        let html = r#"<!doctype html><html><head><style>html,body{margin:0} #pane{width:240px;height:40px;overflow:auto} p{margin:0;line-height:20px}</style></head><body><div id="pane"><p>First visible line</p><p>Second hidden line</p><p id="tail">Tail marker arrives after scrolling</p></div></body></html>"#;
        let config = DocumentConfig {
            viewport: Some(viewport_for_terminal(74, 12)),
            ..DocumentConfig::default()
        };
        let mut document = HtmlDocument::from_html(html, config);
        document.resolve(0.0);
        let pane = document.query_selector("#pane").unwrap().unwrap();
        let before = element_rect(&document, "#tail").unwrap().y;
        document.scroll_node_by(pane, 0.0, -60.0);
        document.resolve(0.0);
        let after = element_rect(&document, "#tail").unwrap().y;
        assert!(
            after < before,
            "inner scrolling should move descendants: {before} -> {after}"
        );
        let screen = renderer::render_document(&document, 74, 12, "74×12");
        let visible = visible_text(&screen, 11);
        assert!(
            visible.contains("Tail marker arrives"),
            "scroll should reveal pane tail: {visible}"
        );
    }

    fn visible_text(screen: &renderer::Screen, rows: u16) -> String {
        (0..rows)
            .map(|row| {
                screen
                    .row_text(row)
                    .chars()
                    .filter(|ch| !matches!(ch, '─' | '│' | '┌' | '┐' | '└' | '┘'))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }
}
