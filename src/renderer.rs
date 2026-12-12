use crate::{BoxRect, CHAR_WIDTH_PX, LINE_HEIGHT_PX, element_rect, layout_position};
use blitz_dom::node::{ImageData, RasterImageData, SvgImageData};
use blitz_dom::{BaseDocument, Node, NodeId};
use blitz_traits::shell::ColorScheme;
use crossterm::style::Color;
use crossterm::{
    cursor::MoveTo,
    queue,
    style::{Attribute, Print, ResetColor, SetAttribute, SetBackgroundColor, SetForegroundColor},
};
use parley::layout::{BreakReason, PositionedLayoutItem};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Write},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy, Debug)]
pub struct DomTextPoint {
    pub dom_order: u32,
    pub char_offset: u32,
    pub node_id: Option<NodeId>,
}

impl PartialEq for DomTextPoint {
    fn eq(&self, other: &Self) -> bool {
        (self.dom_order, self.char_offset) == (other.dom_order, other.char_offset)
    }
}

impl Eq for DomTextPoint {}

impl Ord for DomTextPoint {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.dom_order, self.char_offset).cmp(&(other.dom_order, other.char_offset))
    }
}

impl PartialOrd for DomTextPoint {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TextCellMeta {
    point: DomTextPoint,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TextLineBox {
    row: u16,
    dom_order: u32,
    min_col: u16,
    max_col: u16,
}

#[derive(Clone, Debug)]
pub struct Cell {
    symbol: char,
    grapheme_tail: Option<String>,
    foreground: Color,
    background: Color,
    bold: bool,
    italic: bool,
    border_directions: u8,
    continuation: bool,
    link: Option<NodeId>,
    control: Option<NodeId>,
    image: bool,
    text_meta: Option<TextCellMeta>,
    textarea_byte_offset: Option<usize>,
}

impl Cell {
    pub fn chrome(symbol: char, foreground: Color, background: Color, bold: bool) -> Self {
        Self {
            symbol,
            grapheme_tail: None,
            foreground,
            background,
            bold,
            italic: false,
            border_directions: 0,
            continuation: false,
            link: None,
            control: None,
            image: false,
            text_meta: None,
            textarea_byte_offset: None,
        }
    }

    pub fn symbol_char(&self) -> char {
        self.symbol
    }

    pub fn background_color(&self) -> Color {
        self.background
    }

    pub fn textarea_byte_offset(&self) -> Option<usize> {
        self.textarea_byte_offset
    }
}

impl Default for Cell {
    fn default() -> Self {
        Self {
            symbol: ' ',
            grapheme_tail: None,
            foreground: Color::Rgb {
                r: 220,
                g: 230,
                b: 243,
            },
            background: Color::Rgb {
                r: 10,
                g: 16,
                b: 32,
            },
            bold: false,
            italic: false,
            border_directions: 0,
            continuation: false,
            link: None,
            control: None,
            image: false,
            text_meta: None,
            textarea_byte_offset: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

#[derive(Clone, Copy)]
struct CollapsedTableBorderClip {
    visible: CellRect,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    gutter_x: f32,
    gutter_y: f32,
}

impl CellRect {
    pub fn contains(self, col: u16, row: u16) -> bool {
        col >= self.x
            && row >= self.y
            && col < self.x.saturating_add(self.width)
            && row < self.y.saturating_add(self.height)
    }

    fn intersect(self, other: Self) -> Self {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self
            .x
            .saturating_add(self.width)
            .min(other.x.saturating_add(other.width));
        let bottom = self
            .y
            .saturating_add(self.height)
            .min(other.y.saturating_add(other.height));
        Self {
            x: left,
            y: top,
            width: right.saturating_sub(left),
            height: bottom.saturating_sub(top),
        }
    }
}

pub struct Screen {
    cols: u16,
    rows: u16,
    content_cols: u16,
    cells: Vec<Cell>,
    text_lines: Vec<TextLineBox>,
    button: Option<CellRect>,
    select_popup_rects: Vec<(CellRect, NodeId, usize)>,
    form_overlay: crate::forms::FormRenderOverlay,
    scroll_target: Option<NodeId>,
    status: String,
    clip: CellRect,
    overflow_clip: CellRect,
    table_cell_row_shift: isize,
    page_scroll_y: f64,
    scrollbar: Option<ScrollbarGeometry>,
    fallback_dom_order_counter: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarGeometry {
    pub column: u16,
    pub track_top: u16,
    pub track_height: u16,
    pub thumb_top: u16,
    pub thumb_height: u16,
    pub range: f64,
    pub viewport_height: f64,
}

impl ScrollbarGeometry {
    pub fn new(
        column: u16,
        track_height: u16,
        viewport_height: f64,
        range: f64,
        scroll_y: f64,
    ) -> Option<Self> {
        if track_height == 0 || viewport_height <= 0.0 || range <= 0.0 {
            return None;
        }
        let thumb_height = ((f64::from(track_height) * viewport_height / (viewport_height + range))
            .round() as u16)
            .clamp(1, track_height);
        let thumb_travel = track_height.saturating_sub(thumb_height);
        let thumb_top =
            (f64::from(thumb_travel) * (scroll_y / range).clamp(0.0, 1.0)).round() as u16;
        Some(Self {
            column,
            track_top: 0,
            track_height,
            thumb_top,
            thumb_height,
            range,
            viewport_height,
        })
    }

    pub fn contains_track_row(self, row: u16) -> bool {
        row >= self.track_top && row < self.track_top.saturating_add(self.track_height)
    }

    pub fn thumb_contains(self, row: u16) -> bool {
        row >= self.thumb_top && row < self.thumb_top.saturating_add(self.thumb_height)
    }

    pub fn track_click_scroll(self, row: u16, scroll_y: f64) -> f64 {
        if row < self.thumb_top {
            (scroll_y - self.viewport_height).clamp(0.0, self.range)
        } else if row >= self.thumb_top.saturating_add(self.thumb_height) {
            (scroll_y + self.viewport_height).clamp(0.0, self.range)
        } else {
            scroll_y.clamp(0.0, self.range)
        }
    }

    pub fn drag_scroll(self, row: u16, pointer_offset: u16) -> f64 {
        let thumb_travel = self.track_height.saturating_sub(self.thumb_height);
        if thumb_travel == 0 {
            return 0.0;
        }
        let local_row = row.saturating_sub(self.track_top);
        let thumb_top = local_row.saturating_sub(pointer_offset).min(thumb_travel);
        self.range * f64::from(thumb_top) / f64::from(thumb_travel)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RenderCacheKey {
    geometry_generation: u64,
    stylesheet_generation: u64,
    document_address: usize,
    root_address: usize,
    viewport_width: u32,
    viewport_height: u32,
    scale_bits: u64,
}

#[derive(Clone, Copy)]
struct RenderStyleFlags {
    display: DisplayMode,
    hidden: bool,
    clips_overflow: bool,
}

#[derive(Clone, Copy, Default)]
struct SubtreePaintBounds {
    rect: Option<BoxRect>,
    uncertain: bool,
}

impl SubtreePaintBounds {
    fn from_rect(rect: BoxRect) -> Self {
        if ![rect.x, rect.y, rect.width, rect.height]
            .into_iter()
            .all(f32::is_finite)
        {
            return Self {
                rect: None,
                uncertain: true,
            };
        }
        let right = rect.x + rect.width;
        let bottom = rect.y + rect.height;
        if !right.is_finite() || !bottom.is_finite() {
            return Self {
                rect: None,
                uncertain: true,
            };
        }
        Self {
            rect: Some(BoxRect {
                x: rect.x.min(right),
                y: rect.y.min(bottom),
                width: (right - rect.x).abs(),
                height: (bottom - rect.y).abs(),
            }),
            uncertain: false,
        }
    }

    fn include(&mut self, other: Self) {
        self.uncertain |= other.uncertain;
        let Some(other) = other.rect else {
            return;
        };
        let Some(current) = self.rect else {
            self.rect = Some(other);
            return;
        };
        let left = current.x.min(other.x);
        let top = current.y.min(other.y);
        let right = (current.x + current.width).max(other.x + other.width);
        let bottom = (current.y + current.height).max(other.y + other.height);
        if ![left, top, right, bottom].into_iter().all(f32::is_finite) {
            self.rect = None;
            self.uncertain = true;
            return;
        }
        self.rect = Some(BoxRect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        });
    }

    fn is_outside_viewport(self, document: &BaseDocument, screen: &Screen) -> bool {
        if self.uncertain {
            return false;
        }
        let Some(rect) = self.rect else {
            return true;
        };
        let scroll = document.viewport_scroll();
        let x = rect.x - scroll.x as f32;
        let y = rect.y - screen.page_scroll_y as f32;
        x + rect.width <= 0.0
            || y + rect.height <= 0.0
            || x >= f32::from(screen.cols) * CHAR_WIDTH_PX as f32
            || y >= f32::from(screen.rows.saturating_sub(1)) * LINE_HEIGHT_PX as f32
    }
}

#[derive(Clone, Copy)]
struct InlineFlowCursor {
    row: isize,
    col: isize,
    line_min: isize,
    line_max: isize,
    break_reason: BreakReason,
    left_aligned: bool,
}

#[derive(Clone, Copy)]
enum DisplayMode {
    Inline,
    InlineFlow,
    Other,
}

pub struct RenderCache {
    key: Option<RenderCacheKey>,
    fixed_roots: Vec<NodeId>,
    fixed_root_set: HashSet<NodeId>,
    positions: HashMap<NodeId, (f32, f32)>,
    style_flags: HashMap<NodeId, RenderStyleFlags>,
    dom_order: HashMap<NodeId, u32>,
    dom_nodes_in_order: Vec<(u32, NodeId)>,
    svg_images: HashMap<NodeId, CachedSvgRaster>,
    svg_image_lru: VecDeque<NodeId>,
    svg_image_pixels: usize,
    subtree_paint_bounds: HashMap<NodeId, SubtreePaintBounds>,
    #[cfg(test)]
    test_traversal_visits: usize,
    #[cfg(test)]
    test_force_unculled_traversal: bool,
}

const MAX_SVG_SURFACE_DIMENSION: u32 = 4096;
const MAX_SVG_SURFACE_PIXELS: usize = 4_194_304;
const MAX_CACHED_SVG_IMAGES: usize = 16;
const MAX_CACHED_SVG_PIXELS: usize = 16_777_216;

#[derive(PartialEq, Eq)]
struct SvgRasterKey {
    source: String,
    tree_address: usize,
    width_bits: u32,
    height_bits: u32,
}

struct CachedSvgRaster {
    key: SvgRasterKey,
    image: RasterImageData,
    pixels: usize,
}

fn next_inline_flow_position(
    previous: Option<InlineFlowCursor>,
    css_base_row: isize,
    natural_col: isize,
    line_min: isize,
    line_max: isize,
    left_aligned: bool,
) -> (isize, isize) {
    let Some(previous) = previous else {
        return (css_base_row, natural_col);
    };
    if left_aligned
        && previous.left_aligned
        && previous.line_min == line_min
        && previous.line_max == line_max
        && matches!(
            previous.break_reason,
            BreakReason::Regular | BreakReason::Emergency
        )
    {
        (previous.row, previous.col)
    } else {
        let next_row = previous.row + 1;
        let interval_expanded = line_min < previous.line_min || line_max > previous.line_max;
        (
            if interval_expanded {
                next_row.max(css_base_row)
            } else {
                next_row
            },
            natural_col,
        )
    }
}

impl Default for RenderCache {
    fn default() -> Self {
        Self {
            key: None,
            fixed_roots: Vec::new(),
            fixed_root_set: HashSet::new(),
            positions: HashMap::new(),
            style_flags: HashMap::new(),
            dom_order: HashMap::new(),
            dom_nodes_in_order: Vec::new(),
            svg_images: HashMap::new(),
            svg_image_lru: VecDeque::new(),
            svg_image_pixels: 0,
            subtree_paint_bounds: HashMap::new(),
            #[cfg(test)]
            test_traversal_visits: 0,
            #[cfg(test)]
            test_force_unculled_traversal: false,
        }
    }
}

impl RenderCache {
    fn prepare(&mut self, document: &BaseDocument) {
        let key = RenderCacheKey {
            geometry_generation: document.tree().geometry_generation(),
            stylesheet_generation: document.stylesheet_generation(),
            document_address: std::ptr::from_ref(document) as usize,
            root_address: std::ptr::from_ref(document.root_node()) as usize,
            viewport_width: document.viewport().window_size.0,
            viewport_height: document.viewport().window_size.1,
            scale_bits: (document.viewport().scale() as f64).to_bits(),
        };
        if self.key == Some(key) {
            return;
        }
        self.fixed_roots = fixed_position_roots(document);
        self.fixed_root_set = self.fixed_roots.iter().copied().collect();
        self.positions.clear();
        self.style_flags.clear();
        self.dom_order.clear();
        self.dom_nodes_in_order.clear();
        self.svg_images.clear();
        self.svg_image_lru.clear();
        self.svg_image_pixels = 0;
        self.subtree_paint_bounds.clear();
        self.key = Some(key);
        self.assign_dom_order(document, document.root_node().id);
    }

    fn assign_dom_order(&mut self, document: &BaseDocument, node_id: NodeId) {
        if self.dom_order.contains_key(&node_id) {
            return;
        }
        let Some(node) = document.get_node(node_id) else {
            return;
        };
        if let Some(element) = node.element_data() {
            let tag = element.name.local.as_ref();
            if matches!(tag, "head" | "script" | "style" | "meta" | "title") {
                return;
            }
            if node.try_layout_data().is_some() && self.style_flags(document, node_id).hidden {
                return;
            }
        }
        let order = self.dom_nodes_in_order.len() as u32;
        self.dom_order.insert(node_id, order);
        self.dom_nodes_in_order.push((order, node_id));

        let children = node.children.clone();
        let owners = anonymous_inline_owners(document, node_id);
        let mut visited_owners = vec![false; owners.len()];
        for child_id in children {
            for (index, owner) in owners.iter().enumerate() {
                if owner.first_dom_child == Some(child_id) {
                    self.assign_dom_order(document, owner.id);
                    visited_owners[index] = true;
                }
            }
            if owners.iter().any(|owner| owner.dom_children.contains(&child_id)) {
                continue;
            }
            self.assign_dom_order(document, child_id);
        }
        for (index, owner) in owners.iter().enumerate() {
            if !visited_owners[index] {
                self.assign_dom_order(document, owner.id);
            }
        }
    }

    fn dom_order_for(&self, node_id: NodeId) -> Option<u32> {
        self.dom_order.get(&node_id).copied()
    }

    pub fn rebind_dom_point(
        &mut self,
        document: &BaseDocument,
        mut point: DomTextPoint,
    ) -> DomTextPoint {
        self.prepare(document);
        if let Some(node_id) = point.node_id
            && let Some(new_order) = self.dom_order_for(node_id)
        {
            point.dom_order = new_order;
        }
        point
    }

    pub fn invalidate_positions(&mut self) {
        self.positions.clear();
        self.subtree_paint_bounds.clear();
    }

    pub fn note_scroll(&mut self, document: &BaseDocument) {
        if let Some(key) = self.key.as_mut() {
            key.geometry_generation = document.tree().geometry_generation();
        }
    }

    fn svg_raster(
        &mut self,
        node_id: NodeId,
        source: &str,
        svg: &SvgImageData,
        rect: BoxRect,
    ) -> Option<RasterImageData> {
        let key = SvgRasterKey {
            source: source.to_owned(),
            tree_address: std::sync::Arc::as_ptr(&svg.tree) as usize,
            width_bits: rect.width.to_bits(),
            height_bits: rect.height.to_bits(),
        };
        if let Some(image) = self
            .svg_images
            .get(&node_id)
            .and_then(|cached| (cached.key == key).then(|| cached.image.clone()))
        {
            self.svg_image_lru.retain(|cached_id| *cached_id != node_id);
            self.svg_image_lru.push_back(node_id);
            return Some(image);
        }

        self.remove_svg_raster(node_id);
        let image = rasterize_svg(svg, rect.width, rect.height)?;
        let pixels = (image.width as usize).checked_mul(image.height as usize)?;
        if pixels <= MAX_CACHED_SVG_PIXELS {
            while self.svg_images.len() >= MAX_CACHED_SVG_IMAGES
                || self.svg_image_pixels.saturating_add(pixels) > MAX_CACHED_SVG_PIXELS
            {
                let Some(oldest) = self.svg_image_lru.pop_front() else {
                    break;
                };
                self.remove_svg_raster(oldest);
            }
            self.svg_image_pixels = self.svg_image_pixels.saturating_add(pixels);
            self.svg_images.insert(
                node_id,
                CachedSvgRaster {
                    key,
                    image: image.clone(),
                    pixels,
                },
            );
            self.svg_image_lru.push_back(node_id);
        }
        Some(image)
    }

    fn remove_svg_raster(&mut self, node_id: NodeId) {
        if let Some(cached) = self.svg_images.remove(&node_id) {
            self.svg_image_pixels = self.svg_image_pixels.saturating_sub(cached.pixels);
        }
        self.svg_image_lru.retain(|cached_id| *cached_id != node_id);
    }

    fn style_flags(&mut self, document: &BaseDocument, node_id: NodeId) -> RenderStyleFlags {
        if let Some(flags) = self.style_flags.get(&node_id) {
            return *flags;
        }
        let display = document.resolved_style_value(node_id, "display");
        let visibility = document.resolved_style_value(node_id, "visibility");
        let opacity = document
            .resolved_style_value(node_id, "opacity")
            .parse::<f32>()
            .unwrap_or(1.0);
        let clips_overflow = matches!(
            document.resolved_style_value(node_id, "overflow").as_str(),
            "hidden" | "clip" | "auto" | "scroll"
        ) || has_explicit_pixel_limit(document, node_id, "max-height")
            || has_explicit_pixel_limit(document, node_id, "max-width");
        let flags = RenderStyleFlags {
            display: if display == "inline" {
                DisplayMode::Inline
            } else if display == "inline flow" {
                DisplayMode::InlineFlow
            } else {
                DisplayMode::Other
            },
            hidden: display == "none"
                || matches!(visibility.as_str(), "hidden" | "collapse")
                || opacity <= 0.0,
            clips_overflow,
        };
        self.style_flags.insert(node_id, flags);
        flags
    }

    fn is_fixed_root(&self, node_id: NodeId) -> bool {
        self.fixed_root_set.contains(&node_id)
    }

    fn layout_position(&mut self, document: &BaseDocument, node_id: NodeId) -> Option<(f32, f32)> {
        if let Some(position) = self.positions.get(&node_id) {
            return Some(*position);
        }
        let node = document.get_node(node_id)?;
        let location = node.final_layout().location;
        let mut x = location.x;
        let mut y = location.y;
        // Out-of-flow boxes are laid out relative to their containing block,
        // which can differ from their DOM/layout parent. Following
        // `layout_parent` here double-adds static ancestors for absolute boxes.
        if let Some(parent_id) = node.containing_block() {
            let parent_position = self.layout_position(document, parent_id)?;
            let parent = document.get_node(parent_id)?;
            if parent.try_layout_data().is_some() {
                x -= parent.scroll_offset().x as f32;
                y -= parent.scroll_offset().y as f32;
            }
            x += parent_position.0;
            y += parent_position.1;
        }
        let position = (x, y);
        self.positions.insert(node_id, position);
        Some(position)
    }
}

impl Screen {
    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn content_cols(&self) -> u16 {
        self.content_cols
    }

    pub fn cell(&self, col: u16, row: u16) -> Option<&Cell> {
        if col >= self.cols || row >= self.rows {
            return None;
        }
        self.cells
            .get(usize::from(row) * usize::from(self.cols) + usize::from(col))
    }

    pub fn draw_video_frame(
        &mut self,
        rect: BoxRect,
        control_id: NodeId,
        frame: Option<&crate::media::VideoFrame>,
        controls: &str,
    ) {
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return;
        }
        let projected = ProjectedCellBox::from_css_rect(rect);
        let full_width = projected.right.saturating_sub(projected.left).max(0) as u16;
        let full_height = projected.bottom.saturating_sub(projected.top).max(0) as u16;
        if full_width == 0 || full_height == 0 {
            return;
        }
        let picture_rows = full_height.saturating_sub(1);
        let (source_width, source_height) = frame.map(|f| (f.width, f.height)).unwrap_or((16, 9));
        let fitted = fit_video_cell_region(full_width, picture_rows, source_width, source_height);
        let left = projected.left + i32::from(fitted.x);
        let top = projected.top + i32::from(fitted.y);
        let right = left + i32::from(fitted.width);
        let bottom = top + i32::from(fitted.height);
        let visible_left = projected.left.max(i32::from(self.clip.x)).max(0);
        let visible_top = projected.top.max(i32::from(self.clip.y)).max(0);
        let visible_right = projected
            .right
            .min(i32::from(self.clip.x.saturating_add(self.clip.width)))
            .min(i32::from(self.content_cols));
        let visible_bottom = projected
            .bottom
            .min(i32::from(self.clip.y.saturating_add(self.clip.height)))
            .min(i32::from(self.rows.saturating_sub(1)));
        if visible_right <= visible_left || visible_bottom <= visible_top {
            return;
        }

        let pixels = frame.and_then(|f| {
            let expected = (f.width as usize)
                .checked_mul(f.height as usize)?
                .checked_mul(3)?;
            (f.rgb.len() >= expected).then_some(f)
        });
        for row in visible_top..visible_bottom {
            for col in visible_left..visible_right {
                clear_text_cluster_at(self, col as u16, row as u16);
                let Some(cell) = get_cell_mut(self, col as u16, row as u16) else {
                    continue;
                };
                cell.symbol = ' ';
                cell.grapheme_tail = None;
                cell.foreground = Color::White;
                cell.background = Color::Black;
                cell.bold = false;
                cell.italic = false;
                cell.border_directions = 0;
                cell.continuation = false;
                cell.link = None;
                cell.control = Some(control_id);
                cell.image = true;
                cell.text_meta = None;
                cell.textarea_byte_offset = None;
                if col < left || col >= right || row < top || row >= bottom {
                    continue;
                }
                let Some(frame) = pixels else {
                    continue;
                };
                let local_x = (col - left) as usize;
                let local_y = (row - top) as usize;
                let sample = |half: usize| {
                    let sx = local_x * frame.width as usize / fitted.width.max(1) as usize;
                    let sy = (local_y * 2 + half) * frame.height as usize
                        / (fitted.height.max(1) as usize * 2);
                    let offset = (sy.min(frame.height as usize - 1) * frame.width as usize
                        + sx.min(frame.width as usize - 1))
                        * 3;
                    [
                        f64::from(frame.rgb[offset]),
                        f64::from(frame.rgb[offset + 1]),
                        f64::from(frame.rgb[offset + 2]),
                    ]
                };
                let (symbol, foreground, background) = fit_half_block_cell(&[sample(0), sample(1)]);
                cell.symbol = symbol;
                cell.foreground = foreground;
                cell.background = background;
            }
        }

        let controls_row = projected.bottom.saturating_sub(1);
        if controls_row >= visible_top && controls_row < visible_bottom {
            let mut col = visible_left;
            for ch in controls.chars() {
                if col >= visible_right {
                    break;
                }
                if let Some(cell) = get_cell_mut(self, col as u16, controls_row as u16) {
                    cell.symbol = ch;
                    cell.grapheme_tail = None;
                    cell.foreground = Color::White;
                    cell.background = Color::DarkGrey;
                    cell.bold = true;
                    cell.italic = false;
                    cell.border_directions = 0;
                    cell.continuation = false;
                    cell.link = None;
                    cell.control = Some(control_id);
                    cell.image = true;
                    cell.text_meta = None;
                    cell.textarea_byte_offset = None;
                }
                col += UnicodeWidthChar::width(ch).unwrap_or(1).min(2) as i32;
            }
        }
    }

    fn allocate_fallback_dom_order(&mut self) -> u32 {
        let order = self.fallback_dom_order_counter;
        self.fallback_dom_order_counter = self.fallback_dom_order_counter.saturating_add(1);
        order
    }

    fn record_text_line_box(
        &mut self,
        row: isize,
        dom_order: u32,
        text_min_col: isize,
        text_max_col: isize,
        box_min_col: isize,
        box_max_col: isize,
    ) {
        let max_row = self.rows.saturating_sub(1) as isize;
        if row < 0 || row >= max_row || self.content_cols == 0 {
            return;
        }
        let max_content = self.content_cols as isize;
        let clamped_text_min = text_min_col.clamp(0, max_content);
        let clamped_text_max = text_max_col.clamp(clamped_text_min, max_content);
        let limit_min = box_min_col.clamp(0, clamped_text_min);
        let limit_max = box_max_col.clamp(clamped_text_max, max_content);
        let row_offset = row as usize * usize::from(self.cols);

        let mut min_col = clamped_text_min;
        while min_col > limit_min {
            let check_col = (min_col - 1) as usize;
            let cell = &self.cells[row_offset + check_col];
            if cell.border_directions != 0 || cell.image {
                break;
            }
            min_col -= 1;
        }

        let mut max_col = clamped_text_max;
        while max_col < limit_max {
            let check_col = max_col as usize;
            let cell = &self.cells[row_offset + check_col];
            if cell.border_directions != 0 || cell.image {
                break;
            }
            max_col += 1;
        }

        if min_col >= max_col {
            return;
        }
        let row = row as u16;
        let min_col = min_col as u16;
        let max_col = max_col as u16;
        if let Some(existing) = self
            .text_lines
            .iter_mut()
            .find(|line| line.row == row && line.dom_order == dom_order)
        {
            existing.min_col = existing.min_col.min(min_col);
            existing.max_col = existing.max_col.max(max_col);
        } else {
            self.text_lines.push(TextLineBox {
                row,
                dom_order,
                min_col,
                max_col,
            });
        }
    }

    pub fn direct_text_point_at(&self, col: u16, row: u16) -> Option<DomTextPoint> {
        let max_row = self.rows.saturating_sub(1);
        if col >= self.content_cols || row >= max_row {
            return None;
        }
        self.cell(col, row)
            .and_then(|c| c.text_meta)
            .map(|meta| meta.point)
    }

    pub fn contains_dom_point(&self, point: DomTextPoint) -> bool {
        let max_row = self.rows.saturating_sub(1);
        for r in 0..max_row {
            let row_offset = usize::from(r) * usize::from(self.cols);
            for c in 0..self.content_cols {
                if let Some(meta) = self
                    .cells
                    .get(row_offset + usize::from(c))
                    .and_then(|cell| cell.text_meta)
                    && meta.point == point
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn has_text_in_rect(&self, a_col: u16, a_row: u16, b_col: u16, b_row: u16) -> bool {
        let max_row = self.rows.saturating_sub(1);
        if self.content_cols == 0 || max_row == 0 {
            return false;
        }
        let min_row = a_row.min(b_row).min(max_row.saturating_sub(1));
        let max_sel_row = a_row.max(b_row).min(max_row.saturating_sub(1));
        let min_col = a_col.min(b_col).min(self.content_cols.saturating_sub(1));
        let max_sel_col = a_col.max(b_col).min(self.content_cols.saturating_sub(1));
        (min_row..=max_sel_row).any(|r| {
            let row_offset = usize::from(r) * usize::from(self.cols);
            (min_col..=max_sel_col).any(|c| {
                self.cells
                    .get(row_offset + usize::from(c))
                    .is_some_and(|cell| cell.text_meta.is_some())
            })
        })
    }

    fn row_text_extremes(
        &self,
        row: u16,
        dom_order: Option<u32>,
    ) -> Option<(u16, DomTextPoint, u16, DomTextPoint)> {
        if row >= self.rows.saturating_sub(1) {
            return None;
        }
        let row_offset = usize::from(row) * usize::from(self.cols);
        let mut first: Option<(u16, DomTextPoint)> = None;
        let mut last: Option<(u16, DomTextPoint)> = None;
        for c in 0..self.content_cols {
            let Some(meta) = self
                .cells
                .get(row_offset + usize::from(c))
                .and_then(|cell| cell.text_meta)
            else {
                continue;
            };
            if dom_order.is_some_and(|wanted| meta.point.dom_order != wanted) {
                continue;
            }
            if first.is_none() {
                first = Some((c, meta.point));
            }
            last = Some((c, meta.point));
        }
        let (min_c, left_pt) = first?;
        let (max_c, right_pt) = last?;
        Some((min_c, left_pt, max_c, right_pt))
    }

    fn row_point_before_or_after(
        &self,
        row: u16,
        col: u16,
        dom_order: u32,
    ) -> Option<(u16, DomTextPoint)> {
        if row >= self.rows.saturating_sub(1) {
            return None;
        }
        let row_offset = usize::from(row) * usize::from(self.cols);
        let mut best_left: Option<(u16, DomTextPoint)> = None;
        let mut best_right: Option<(u16, DomTextPoint)> = None;
        for c in 0..self.content_cols {
            let Some(meta) = self
                .cells
                .get(row_offset + usize::from(c))
                .and_then(|cell| cell.text_meta)
            else {
                continue;
            };
            if meta.point.dom_order != dom_order {
                continue;
            }
            if c <= col {
                best_left = Some((c, meta.point));
            } else if best_right.is_none() {
                best_right = Some((c, meta.point));
            }
        }
        best_left.or(best_right)
    }

    fn resolve_same_row_text_point_with_margin_check(&self, col: u16, row: u16) -> Option<DomTextPoint> {
        let max_row = self.rows.saturating_sub(1);
        if self.content_cols == 0 || row >= max_row || col >= self.content_cols {
            return None;
        }
        // Step 0: Exact text cell hit.
        if let Some(pt) = self.direct_text_point_at(col, row) {
            return Some(pt);
        }
        // Never treat explicit image or border cells as indirect text hits.
        if self
            .cell(col, row)
            .is_some_and(|cell| cell.image || cell.border_directions != 0)
        {
            return None;
        }

        // Step 1: Pointer is inside an enclosing TextLineBox on the same row.
        let mut best_box_hit: Option<(u16, bool, DomTextPoint)> = None;
        for lb in self
            .text_lines
            .iter()
            .filter(|lb| lb.row == row && col >= lb.min_col && col < lb.max_col)
        {
            if let Some((c, pt)) = self.row_point_before_or_after(row, col, lb.dom_order) {
                let candidate = (col.abs_diff(c), c > col, pt);
                if best_box_hit.is_none_or(|prev| candidate < prev) {
                    best_box_hit = Some(candidate);
                }
            }
        }
        if let Some((_, _, pt)) = best_box_hit {
            return Some(pt);
        }

        // Step 2: Same-row open margin hit when no adjacent column owns `col`.
        if let Some((min_c, left_pt, max_c, right_pt)) = self.row_text_extremes(row, None) {
            let blocked_on_right = self.text_lines.iter().any(|lb| {
                lb.row != row && col >= lb.min_col && col < lb.max_col && lb.min_col > max_c
            });
            let blocked_on_left = self.text_lines.iter().any(|lb| {
                lb.row != row && col >= lb.min_col && col < lb.max_col && lb.max_col <= min_c
            });
            if col > max_c && !blocked_on_right {
                return Some(right_pt);
            }
            if col < min_c && !blocked_on_left {
                return Some(left_pt);
            }
        }
        None
    }

    pub fn resolve_text_point_at(
        &self,
        col: u16,
        row: u16,
        prefer_line_end_when_below: Option<u16>,
    ) -> Option<DomTextPoint> {
        let max_row = self.rows.saturating_sub(1);
        if self.content_cols == 0 || max_row == 0 {
            return None;
        }
        let row = row.min(max_row.saturating_sub(1));
        let col = col.min(self.content_cols.saturating_sub(1));

        if let Some(pt) = self.resolve_same_row_text_point_with_margin_check(col, row) {
            return Some(pt);
        }

        // Step 3: Blank gap inside a column (matching Chromium paragraph-gap snapping).
        if let Some(anchor_row) = prefer_line_end_when_below {
            if row > anchor_row {
                let nearest_above = self
                    .text_lines
                    .iter()
                    .filter(|lb| lb.row < row && col >= lb.min_col && col < lb.max_col)
                    .max_by_key(|lb| lb.row)
                    .copied();
                if let Some(lb) = nearest_above
                    && let Some((_, _, _, right_pt)) =
                        self.row_text_extremes(lb.row, Some(lb.dom_order))
                {
                    return Some(right_pt);
                }
            } else if row < anchor_row {
                let nearest_below = self
                    .text_lines
                    .iter()
                    .filter(|lb| lb.row > row && col >= lb.min_col && col < lb.max_col)
                    .min_by_key(|lb| lb.row)
                    .copied();
                if let Some(lb) = nearest_below
                    && let Some((_, left_pt, _, _)) =
                        self.row_text_extremes(lb.row, Some(lb.dom_order))
                {
                    return Some(left_pt);
                }
            }
        }

        // Step 4: Fallback 2D nearest text cell (`dc + dr * 3`).
        let mut best: Option<(u32, u16, bool, DomTextPoint)> = None;
        for r in 0..max_row {
            let row_offset = usize::from(r) * usize::from(self.cols);
            for c in 0..self.content_cols {
                let Some(meta) = self
                    .cells
                    .get(row_offset + usize::from(c))
                    .and_then(|cell| cell.text_meta)
                else {
                    continue;
                };
                let dr = row.abs_diff(r);
                let dc = col.abs_diff(c);
                let cost = u32::from(dc) + u32::from(dr) * 3;
                let candidate = (cost, dr, c > col, meta.point);
                if best.is_none_or(|prev| candidate < prev) {
                    best = Some(candidate);
                }
            }
        }
        best.map(|(_, _, _, point)| point)
    }

    pub fn resolve_same_row_text_point_at(&self, col: u16, row: u16) -> Option<DomTextPoint> {
        self.resolve_same_row_text_point_with_margin_check(col, row)
    }

    fn collect_sorted_text_points(&self) -> Vec<(DomTextPoint, char, u16, u16)> {
        let max_row = self.rows.saturating_sub(1);
        let mut items = Vec::new();
        for r in 0..max_row {
            let row_offset = usize::from(r) * usize::from(self.cols);
            for c in 0..self.content_cols {
                let Some(cell) = self.cells.get(row_offset + usize::from(c)) else {
                    continue;
                };
                if cell.continuation {
                    continue;
                }
                if let Some(meta) = cell.text_meta {
                    items.push((meta.point, cell.symbol, c, r));
                }
            }
        }
        items.sort_by_key(|(point, _, _, _)| *point);
        items.dedup_by_key(|(point, _, _, _)| *point);
        items
    }

    pub fn word_range_at(&self, point: DomTextPoint) -> Option<(DomTextPoint, DomTextPoint)> {
        let points: Vec<(u32, char)> = self
            .collect_sorted_text_points()
            .into_iter()
            .filter(|(p, _, _, _)| p.dom_order == point.dom_order)
            .map(|(p, ch, _, _)| (p.char_offset, ch))
            .collect();
        let (start, end) = word_span_in_points(&points, point.char_offset)?;
        Some((
            DomTextPoint {
                dom_order: point.dom_order,
                char_offset: start,
                node_id: point.node_id,
            },
            DomTextPoint {
                dom_order: point.dom_order,
                char_offset: end,
                node_id: point.node_id,
            },
        ))
    }

    pub fn block_range_at(&self, dom_order: u32) -> Option<(DomTextPoint, DomTextPoint)> {
        let mut points: Vec<(DomTextPoint, char)> = self
            .collect_sorted_text_points()
            .into_iter()
            .filter(|(p, _, _, _)| p.dom_order == dom_order)
            .map(|(p, ch, _, _)| (p, ch))
            .collect();
        trim_whitespace_edges(&mut points);
        let first = points.first()?.0;
        let last = points.last()?.0;
        Some((first, last))
    }

    pub fn full_text_range(&self) -> Option<(DomTextPoint, DomTextPoint)> {
        let mut points: Vec<(DomTextPoint, char)> = self
            .collect_sorted_text_points()
            .into_iter()
            .map(|(p, ch, _, _)| (p, ch))
            .collect();
        trim_whitespace_edges(&mut points);
        let first = points.first()?.0;
        let last = points.last()?.0;
        Some((first, last))
    }

    pub fn step_point_vertically(
        &self,
        point: DomTextPoint,
        preferred_col: Option<u16>,
        delta_rows: i32,
    ) -> Option<(DomTextPoint, u16)> {
        if delta_rows == 0 {
            return None;
        }
        let max_row = self.rows.saturating_sub(1);
        if self.content_cols == 0 || max_row == 0 {
            return None;
        }
        let items = self.collect_sorted_text_points();
        let (_, _, cur_col, cur_row) = items
            .iter()
            .find(|(p, _, _, _)| *p == point)
            .or_else(|| {
                items
                    .iter()
                    .filter(|(p, _, _, _)| p.dom_order == point.dom_order)
                    .min_by_key(|(p, _, _, _)| p.char_offset.abs_diff(point.char_offset))
            })
            .copied()?;
        let target_col = preferred_col.unwrap_or(cur_col).min(self.content_cols.saturating_sub(1));
        let step_dir = delta_rows.signum();
        let mut r = cur_row as i32 + delta_rows;
        while r >= 0 && r < i32::from(max_row) {
            if let Some(next_point) = self.resolve_same_row_text_point_with_margin_check(target_col, r as u16) {
                return Some((next_point, target_col));
            }
            r += step_dir;
        }
        None
    }

    pub fn step_point_in_order(
        &self,
        point: DomTextPoint,
        forward: bool,
        by_word: bool,
    ) -> Option<DomTextPoint> {
        let items: Vec<(DomTextPoint, char)> = self
            .collect_sorted_text_points()
            .into_iter()
            .map(|(p, ch, _, _)| (p, ch))
            .collect();
        step_points_in_order(&items, point, forward, by_word)
    }

    pub fn highlight_dom_text_range(&mut self, start: DomTextPoint, end: DomTextPoint) {
        if start > end {
            return;
        }
        const SELECTION_BG: Color = Color::Rgb {
            r: 51,
            g: 120,
            b: 214,
        };
        const SELECTION_FG: Color = Color::Rgb {
            r: 255,
            g: 255,
            b: 255,
        };
        let max_row = self.rows.saturating_sub(1);
        let max_col = self.content_cols;
        for row in 0..max_row {
            let row_offset = usize::from(row) * usize::from(self.cols);
            let mut col = 0u16;
            while col < max_col {
                let is_selected = self
                    .cells
                    .get(row_offset + usize::from(col))
                    .and_then(|c| c.text_meta)
                    .is_some_and(|meta| meta.point >= start && meta.point <= end);
                if !is_selected {
                    col += 1;
                    continue;
                }
                let run_start = col;
                while col < max_col
                    && self
                        .cells
                        .get(row_offset + usize::from(col))
                        .and_then(|c| c.text_meta)
                        .is_some_and(|meta| meta.point >= start && meta.point <= end)
                {
                    col += 1;
                }
                let mut run_end = col;
                while run_end > run_start {
                    let cell = &self.cells[row_offset + usize::from(run_end - 1)];
                    if cell.symbol.is_whitespace()
                        && cell.grapheme_tail.is_none()
                        && !cell.continuation
                    {
                        run_end -= 1;
                    } else {
                        break;
                    }
                }
                for highlight_col in run_start..run_end {
                    if let Some(cell) = self.cells.get_mut(row_offset + usize::from(highlight_col)) {
                        cell.background = SELECTION_BG;
                        cell.foreground = SELECTION_FG;
                    }
                }
            }
        }
    }

    pub fn extract_dom_text_range(
        &self,
        start: DomTextPoint,
        end: DomTextPoint,
    ) -> Option<String> {
        if start > end {
            return None;
        }
        let max_row = self.rows.saturating_sub(1);
        struct SelectedCell<'a> {
            point: DomTextPoint,
            row: u16,
            col: u16,
            width: u16,
            symbol: char,
            tail: Option<&'a str>,
        }
        let mut selected = Vec::new();
        for r in 0..max_row {
            let row_offset = usize::from(r) * usize::from(self.cols);
            for c in 0..self.content_cols {
                let Some(cell) = self.cells.get(row_offset + usize::from(c)) else {
                    continue;
                };
                if cell.continuation {
                    continue;
                }
                let Some(meta) = cell.text_meta else {
                    continue;
                };
                if meta.point < start || meta.point > end {
                    continue;
                }
                let width = u16::from(
                    cell_index(self, c + 1, r)
                        .and_then(|next_idx| self.cells.get(next_idx))
                        .is_some_and(|next| next.continuation),
                ) + 1;
                selected.push(SelectedCell {
                    point: meta.point,
                    row: r,
                    col: c,
                    width,
                    symbol: cell.symbol,
                    tail: cell.grapheme_tail.as_deref(),
                });
            }
        }
        if selected.is_empty() {
            return None;
        }
        selected.sort_by_key(|c| c.point);

        let mut out = String::new();
        let mut prev: Option<(u32, u16, u16)> = None;
        for item in &selected {
            if let Some((prev_block, prev_row, prev_end_col)) = prev {
                if prev_block != item.point.dom_order {
                    if prev_row == item.row && item.col >= prev_end_col {
                        if !out.ends_with(char::is_whitespace) {
                            out.push(' ');
                        }
                    } else {
                        while out.ends_with([' ', '\t']) {
                            out.pop();
                        }
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                } else if prev_row != item.row {
                    while out.ends_with([' ', '\t']) {
                        out.pop();
                    }
                    if !out.is_empty() && !out.ends_with(['\n', '-']) {
                        out.push(' ');
                    }
                } else if item.col > prev_end_col && !out.ends_with(char::is_whitespace) {
                    out.push(' ');
                }
            }
            if prev.is_some_and(|(_, prev_row, _)| prev_row != item.row)
                && item.symbol == ' '
                && item.tail.is_none()
            {
                // Trim leading space at wrapped visual line start.
            } else {
                out.push(item.symbol);
                if let Some(tail) = item.tail {
                    out.push_str(tail);
                }
            }
            prev = Some((
                item.point.dom_order,
                item.row,
                item.col.saturating_add(item.width),
            ));
        }
        let trimmed = out.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    }

    pub fn highlight_text_selection(
        &mut self,
        anchor_col: u16,
        anchor_row: u16,
        focus_col: u16,
        focus_row: u16,
    ) {
        let Some(a) = self.resolve_text_point_at(anchor_col, anchor_row, None) else {
            return;
        };
        let Some(b) = self.resolve_text_point_at(focus_col, focus_row, Some(anchor_row)) else {
            return;
        };
        self.highlight_dom_text_range(a.min(b), a.max(b));
    }

    pub fn extract_text_selection(
        &self,
        anchor_col: u16,
        anchor_row: u16,
        focus_col: u16,
        focus_row: u16,
    ) -> Option<String> {
        let a = self.resolve_text_point_at(anchor_col, anchor_row, None)?;
        let b = self.resolve_text_point_at(focus_col, focus_row, Some(anchor_row))?;
        self.extract_dom_text_range(a.min(b), a.max(b))
    }

    pub fn button(&self) -> Option<CellRect> {
        self.button
    }

    pub fn button_contains(&self, col: u16, row: u16) -> bool {
        self.button.is_some_and(|rect| rect.contains(col, row))
    }

    pub fn scroll_target(&self) -> Option<NodeId> {
        self.scroll_target
    }

    pub fn link_at(&self, col: u16, row: u16) -> Option<NodeId> {
        if col >= self.content_cols || row >= self.rows.saturating_sub(1) {
            return None;
        }
        self.cells
            .get(usize::from(row) * usize::from(self.cols) + usize::from(col))
            .and_then(|cell| cell.link)
    }

    pub fn control_at(&self, col: u16, row: u16) -> Option<NodeId> {
        self.cells
            .get(usize::from(row) * usize::from(self.cols) + usize::from(col))
            .and_then(|cell| cell.control)
    }

    pub fn textarea_byte_offset_at(&self, control: NodeId, col: u16, row: u16) -> Option<usize> {
        self.cell(col, row)
            .filter(|cell| cell.control == Some(control))
            .and_then(Cell::textarea_byte_offset)
    }

    pub fn select_popup_option_at(&self, col: u16, row: u16) -> Option<(NodeId, usize)> {
        self.select_popup_rects
            .iter()
            .rev()
            .find(|(rect, _, _)| rect.contains(col, row))
            .map(|(_, select_id, index)| (*select_id, *index))
    }

    pub fn configure_scrollbar(&mut self, range: f64, viewport_height: f64) {
        self.scrollbar = ScrollbarGeometry::new(
            self.cols.saturating_sub(1),
            self.rows.saturating_sub(1),
            viewport_height,
            range,
            self.page_scroll_y,
        )
        .filter(|_| self.content_cols < self.cols && self.cols > 0);
        let Some(geometry) = self.scrollbar else {
            return;
        };
        for row in 0..geometry.track_height {
            set_bar_cell(
                self,
                geometry.column,
                row,
                '│',
                Color::Rgb {
                    r: 67,
                    g: 82,
                    b: 102,
                },
            );
        }
        for row in geometry.thumb_top..geometry.thumb_top + geometry.thumb_height {
            set_bar_cell(
                self,
                geometry.column,
                row,
                '█',
                Color::Rgb {
                    r: 119,
                    g: 215,
                    b: 200,
                },
            );
        }
    }

    pub fn scrollbar_geometry(&self) -> Option<ScrollbarGeometry> {
        self.scrollbar
    }

    /// Prepends a 1-row top browser chrome bar onto this rendered screen, shifting all
    /// content cells, hit targets, scrollbar track coordinates, and the bottom status bar.
    pub fn prepend_chrome_row(&mut self, mut chrome_row: Vec<Cell>) {
        let cols = usize::from(self.cols);
        if cols == 0 {
            return;
        }
        chrome_row.resize(cols, Cell::default());
        let mut combined = Vec::with_capacity(cols + self.cells.len());
        combined.extend(chrome_row);
        combined.append(&mut self.cells);
        self.cells = combined;
        self.rows = self.rows.saturating_add(1);
        for line in &mut self.text_lines {
            line.row = line.row.saturating_add(1);
        }
        if let Some(button) = self.button.as_mut() {
            button.y = button.y.saturating_add(1);
        }
        for (rect, _, _) in &mut self.select_popup_rects {
            rect.y = rect.y.saturating_add(1);
        }
        self.clip.y = self.clip.y.saturating_add(1);
        self.overflow_clip.y = self.overflow_clip.y.saturating_add(1);
        if let Some(scrollbar) = self.scrollbar.as_mut() {
            scrollbar.track_top = scrollbar.track_top.saturating_add(1);
            scrollbar.thumb_top = scrollbar.thumb_top.saturating_add(1);
        }
        draw_status(self);
    }

    pub fn row_text(&self, row: u16) -> String {
        let start = usize::from(row) * usize::from(self.cols);
        let mut text = String::new();
        for cell in &self.cells[start..start + usize::from(self.cols)] {
            if !cell.continuation {
                text.push(cell.symbol);
                if let Some(tail) = &cell.grapheme_tail {
                    text.push_str(tail);
                }
            }
        }
        text.trim_end().to_string()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VideoCellRegion {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}

fn fit_video_cell_region(
    area_width: u16,
    area_height: u16,
    source_width: u32,
    source_height: u32,
) -> VideoCellRegion {
    if area_width == 0 || area_height == 0 || source_width == 0 || source_height == 0 {
        return VideoCellRegion {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
    }
    let cell_aspect =
        (source_width as f64 / source_height as f64) * LINE_HEIGHT_PX as f64 / CHAR_WIDTH_PX as f64;
    let area_aspect = f64::from(area_width) / f64::from(area_height);
    let (width, height) = if area_aspect > cell_aspect {
        (f64::from(area_height) * cell_aspect, f64::from(area_height))
    } else {
        (f64::from(area_width), f64::from(area_width) / cell_aspect)
    };
    let width = (width.round() as u16).clamp(1, area_width);
    let height = (height.round() as u16).clamp(1, area_height);
    VideoCellRegion {
        x: (area_width - width) / 2,
        y: (area_height - height) / 2,
        width,
        height,
    }
}

pub fn render_document(
    document: &BaseDocument,
    cols: u16,
    rows: u16,
    status: impl Into<String>,
) -> Screen {
    render_document_at_scroll(document, cols, rows, status, document.viewport_scroll().y)
}

pub fn render_document_at_scroll(
    document: &BaseDocument,
    cols: u16,
    rows: u16,
    status: impl Into<String>,
    page_scroll_y: f64,
) -> Screen {
    let mut cache = RenderCache::default();
    render_document_at_scroll_with_cache(document, cols, rows, status, page_scroll_y, &mut cache)
}

pub fn render_document_at_scroll_with_cache(
    document: &BaseDocument,
    cols: u16,
    rows: u16,
    status: impl Into<String>,
    page_scroll_y: f64,
    cache: &mut RenderCache,
) -> Screen {
    render_document_at_scroll_with_forms(
        document,
        cols,
        rows,
        status,
        page_scroll_y,
        cache,
        crate::forms::FormRenderOverlay::default(),
    )
}

pub fn render_document_at_scroll_with_forms(
    document: &BaseDocument,
    cols: u16,
    rows: u16,
    status: impl Into<String>,
    page_scroll_y: f64,
    cache: &mut RenderCache,
    forms: crate::forms::FormRenderOverlay,
) -> Screen {
    cache.prepare(document);
    #[cfg(test)]
    {
        cache.test_traversal_visits = 0;
    }
    let scale = document.viewport().scale() as f64;
    let content_cols =
        ((f64::from(document.viewport().window_size.0) / scale / f64::from(CHAR_WIDTH_PX)).floor()
            as u16)
            .min(cols);
    let mut screen = Screen {
        cols,
        rows,
        content_cols,
        cells: vec![Cell::default(); usize::from(cols) * usize::from(rows)],
        text_lines: Vec::new(),
        button: None,
        select_popup_rects: Vec::new(),
        form_overlay: forms,
        scroll_target: None,
        status: status.into(),
        page_scroll_y,
        clip: CellRect {
            x: 0,
            y: 0,
            width: content_cols,
            height: rows.saturating_sub(1),
        },
        overflow_clip: CellRect {
            x: 0,
            y: 0,
            width: content_cols,
            height: rows.saturating_sub(1),
        },
        table_cell_row_shift: 0,
        scrollbar: None,
        fallback_dom_order_counter: 1_000_000_000,
    };
    let root_id = document.root_node().id;
    let canvas_background = page_canvas_background(document);
    for row in 0..screen.rows.saturating_sub(1) {
        for col in 0..screen.content_cols {
            if let Some(cell) = get_cell_mut(&mut screen, col, row) {
                cell.background = canvas_background;
            }
        }
    }
    let mut scroll_candidates = Vec::new();
    draw_subtree(
        document,
        root_id,
        &mut screen,
        true,
        false,
        cache,
        &mut scroll_candidates,
    );
    let fixed_roots = cache.fixed_roots.clone();
    for fixed_root in fixed_roots {
        draw_subtree(
            document,
            fixed_root,
            &mut screen,
            false,
            false,
            cache,
            &mut scroll_candidates,
        );
    }
    screen.scroll_target = choose_scroll_target(document, &scroll_candidates);
    if let Some((select_id, highlighted_idx)) = forms.open_select {
        draw_open_select_popup(document, select_id, highlighted_idx, cache, &mut screen);
    }
    screen.button =
        element_rect(document, "button").and_then(|rect| visible_cell_rect(rect, &screen));
    draw_status(&mut screen);
    screen
}

pub fn draw_video_node(
    document: &BaseDocument,
    node_id: NodeId,
    screen: &mut Screen,
    cache: &mut RenderCache,
    frame: Option<&crate::media::VideoFrame>,
    controls: &str,
) -> bool {
    let Some(node) = document.get_node(node_id) else {
        return false;
    };
    let Some(element) = node.element_data() else {
        return false;
    };
    if element.name.local != blitz_dom::local_name!("video") || node.try_layout_data().is_none() {
        return false;
    }
    cache.prepare(document);
    if cache.style_flags(document, node_id).hidden {
        return false;
    }
    let rect = node_rect(document, node, screen, false, cache);
    screen.draw_video_frame(rect, node_id, frame, controls);
    true
}

/// Render a blank terminal screen with only the status bar (used while waiting
/// for initial document headers or render-blocking `<head>` stylesheets).
pub fn render_status_screen(cols: u16, rows: u16, status: impl Into<String>) -> Screen {
    let mut screen = Screen {
        cols,
        rows,
        content_cols: cols,
        cells: vec![Cell::default(); usize::from(cols) * usize::from(rows)],
        text_lines: Vec::new(),
        button: None,
        select_popup_rects: Vec::new(),
        form_overlay: crate::forms::FormRenderOverlay::default(),
        scroll_target: None,
        status: status.into(),
        page_scroll_y: 0.0,
        clip: CellRect {
            x: 0,
            y: 0,
            width: cols,
            height: rows.saturating_sub(1),
        },
        overflow_clip: CellRect {
            x: 0,
            y: 0,
            width: cols,
            height: rows.saturating_sub(1),
        },
        table_cell_row_shift: 0,
        scrollbar: None,
        fallback_dom_order_counter: 1_000_000_000,
    };
    draw_status(&mut screen);
    screen
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordClass {
    Word,
    Space,
    Punct(char),
}

fn classify_selection_char(ch: char) -> WordClass {
    if ch.is_whitespace() {
        WordClass::Space
    } else if ch.is_alphanumeric() || ch == '_' {
        WordClass::Word
    } else {
        WordClass::Punct(ch)
    }
}

fn effective_char_class(points: &[(u32, char)], idx: usize) -> WordClass {
    let ch = points[idx].1;
    if matches!(ch, '\'' | '’')
        && idx > 0
        && idx + 1 < points.len()
        && classify_selection_char(points[idx - 1].1) == WordClass::Word
        && classify_selection_char(points[idx + 1].1) == WordClass::Word
    {
        return WordClass::Word;
    }
    classify_selection_char(ch)
}

fn word_span_in_points(points: &[(u32, char)], target_offset: u32) -> Option<(u32, u32)> {
    if points.is_empty() {
        return None;
    }
    let pos = match points.binary_search_by_key(&target_offset, |(offset, _)| *offset) {
        Ok(i) => i,
        Err(i) => i.min(points.len() - 1),
    };
    let target_class = effective_char_class(points, pos);
    let mut start = pos;
    while start > 0 && effective_char_class(points, start - 1) == target_class {
        start -= 1;
    }
    let mut end = pos;
    while end + 1 < points.len() && effective_char_class(points, end + 1) == target_class {
        end += 1;
    }
    Some((points[start].0, points[end].0))
}

fn trim_whitespace_edges<T>(points: &mut Vec<(T, char)>) {
    while points.last().is_some_and(|(_, ch)| ch.is_whitespace()) {
        points.pop();
    }
    let first_non_ws = points
        .iter()
        .position(|(_, ch)| !ch.is_whitespace())
        .unwrap_or(points.len());
    if first_non_ws > 0 {
        points.drain(..first_non_ws);
    }
}

fn step_points_in_order(
    items: &[(DomTextPoint, char)],
    point: DomTextPoint,
    forward: bool,
    by_word: bool,
) -> Option<DomTextPoint> {
    if items.is_empty() {
        return None;
    }
    let search = items.binary_search_by_key(&point, |(p, _)| *p);
    if !by_word {
        return match (search, forward) {
            (Ok(idx), true) => items.get(idx + 1).map(|(p, _)| *p),
            (Ok(idx), false) => idx.checked_sub(1).map(|i| items[i].0),
            (Err(ins), true) => items.get(ins).map(|(p, _)| *p),
            (Err(ins), false) => ins.checked_sub(1).map(|i| items[i].0),
        };
    }

    if forward {
        let mut cursor = match search {
            Ok(idx) => idx + 1,
            Err(ins) => ins,
        };
        while cursor < items.len() && items[cursor].1.is_whitespace() {
            cursor += 1;
        }
        if cursor >= items.len() {
            return None;
        }
        let target_dom = items[cursor].0.dom_order;
        let block_points: Vec<(u32, char)> = items
            .iter()
            .filter(|(p, _)| p.dom_order == target_dom)
            .map(|(p, ch)| (p.char_offset, *ch))
            .collect();
        let (_, end) = word_span_in_points(&block_points, items[cursor].0.char_offset)?;
        return Some(DomTextPoint {
            dom_order: target_dom,
            char_offset: end,
            node_id: items[cursor].0.node_id,
        });
    }

    let mut cursor = match search {
        Ok(idx) => idx.checked_sub(1)?,
        Err(ins) => ins.checked_sub(1)?,
    };
    while cursor > 0 && items[cursor].1.is_whitespace() {
        cursor -= 1;
    }
    let target_dom = items[cursor].0.dom_order;
    let block_points: Vec<(u32, char)> = items
        .iter()
        .filter(|(p, _)| p.dom_order == target_dom)
        .map(|(p, ch)| (p.char_offset, *ch))
        .collect();
    let (start, _) = word_span_in_points(&block_points, items[cursor].0.char_offset)?;
    Some(DomTextPoint {
        dom_order: target_dom,
        char_offset: start,
        node_id: items[cursor].0.node_id,
    })
}

enum DocumentTextBlock<'a> {
    Inline {
        dom_order: u32,
        node_id: NodeId,
        text: &'a str,
    },
    Fallback {
        dom_order: u32,
        node_id: NodeId,
        fallback: String,
    },
}

impl DocumentTextBlock<'_> {
    fn dom_order(&self) -> u32 {
        match self {
            Self::Inline { dom_order, .. } | Self::Fallback { dom_order, .. } => *dom_order,
        }
    }

    fn node_id(&self) -> NodeId {
        match self {
            Self::Inline { node_id, .. } | Self::Fallback { node_id, .. } => *node_id,
        }
    }

    fn collect_points(&self, document: &BaseDocument) -> Vec<(u32, char)> {
        let mut points = Vec::new();
        match self {
            Self::Inline { text, .. } => {
                let mut last_was_space = false;
                for (byte_idx, grapheme) in text.grapheme_indices(true) {
                    if grapheme.contains('\u{fffc}') || grapheme.chars().any(char::is_control) {
                        continue;
                    }
                    let Some(first) = grapheme.chars().next() else {
                        continue;
                    };
                    if first.is_whitespace() {
                        if !points.is_empty() && !last_was_space {
                            points.push((byte_idx as u32, ' '));
                            last_was_space = true;
                        }
                    } else {
                        points.push((byte_idx as u32, first));
                        last_was_space = false;
                    }
                }
                trim_whitespace_edges(&mut points);
            }
            Self::Fallback {
                node_id, fallback, ..
            } => {
                let runs = inline_runs(document, *node_id);
                let entries = collect_fallback_glyph_entries(&runs, fallback);
                for (idx, (grapheme, is_br)) in entries.into_iter().enumerate() {
                    if is_br {
                        points.push((idx as u32, ' '));
                    } else if let Some(first) = grapheme.chars().next() {
                        points.push((idx as u32, first));
                    }
                }
                trim_whitespace_edges(&mut points);
            }
        }
        points
    }
}

fn collect_document_text_blocks<'a>(
    document: &'a BaseDocument,
    cache: &mut RenderCache,
) -> Vec<DocumentTextBlock<'a>> {
    cache.prepare(document);
    let ordered_nodes = cache.dom_nodes_in_order.clone();
    let mut blocks = Vec::new();
    for (dom_order, node_id) in ordered_nodes {
        let Some(node) = document.get_node(node_id) else {
            continue;
        };
        if node.try_layout_data().is_none() {
            continue;
        }
        let style = cache.style_flags(document, node_id);
        if style.hidden {
            continue;
        }
        let Some(element) = node.element_data() else {
            continue;
        };
        let tag = element.name.local.as_ref();
        if matches!(
            tag,
            "html" | "head" | "script" | "style" | "meta" | "title" | "noscript" | "img"
        ) {
            continue;
        }
        if style.clips_overflow {
            let size = node.final_layout().size;
            if size.width <= 1.0 || size.height <= 1.0 {
                continue;
            }
        }
        let is_inline_span = matches!(style.display, DisplayMode::Inline | DisplayMode::InlineFlow);
        let is_anonymous_inline_owner =
            node.is_anonymous() && element.inline_layout_data.is_some();

        if let Some(inline) = element.inline_layout_data.as_ref() {
            if tag == "body" || !is_inline_span || is_anonymous_inline_owner {
                blocks.push(DocumentTextBlock::Inline {
                    dom_order,
                    node_id,
                    text: &inline.text,
                });
            }
        } else if (tag == "button"
            || (tag != "body"
                && !is_inline_span
                && anonymous_inline_owners(document, node_id).is_empty()))
            && let Some(fallback) = inline_text(document, node)
        {
            blocks.push(DocumentTextBlock::Fallback {
                dom_order,
                node_id,
                fallback,
            });
        }
    }
    blocks
}

pub fn extract_document_text_range(
    document: &BaseDocument,
    cache: &mut RenderCache,
    start: DomTextPoint,
    end: DomTextPoint,
) -> Option<String> {
    if start > end {
        return None;
    }
    let blocks = collect_document_text_blocks(document, cache);
    let mut out_blocks: Vec<String> = Vec::new();
    for block in blocks {
        let dom_order = block.dom_order();
        if dom_order < start.dom_order || dom_order > end.dom_order {
            continue;
        }
        let text = match block {
            DocumentTextBlock::Inline { text, .. } => {
                slice_inline_layout_text(text, dom_order, start, end)
            }
            DocumentTextBlock::Fallback {
                node_id, fallback, ..
            } => slice_fallback_node_text(document, node_id, &fallback, dom_order, start, end),
        };
        if let Some(block_text) = text {
            let trimmed = block_text.trim();
            if !trimmed.is_empty() {
                out_blocks.push(trimmed.to_owned());
            }
        }
    }
    if out_blocks.is_empty() {
        None
    } else {
        Some(out_blocks.join("\n"))
    }
}

pub fn document_word_range(
    document: &BaseDocument,
    cache: &mut RenderCache,
    point: DomTextPoint,
) -> Option<(DomTextPoint, DomTextPoint)> {
    let blocks = collect_document_text_blocks(document, cache);
    let block = blocks.iter().find(|b| b.dom_order() == point.dom_order)?;
    let node_id = Some(block.node_id());
    let points = block.collect_points(document);
    let (start, end) = word_span_in_points(&points, point.char_offset)?;
    Some((
        DomTextPoint {
            dom_order: point.dom_order,
            char_offset: start,
            node_id,
        },
        DomTextPoint {
            dom_order: point.dom_order,
            char_offset: end,
            node_id,
        },
    ))
}

pub fn document_block_range(
    document: &BaseDocument,
    cache: &mut RenderCache,
    dom_order: u32,
) -> Option<(DomTextPoint, DomTextPoint)> {
    let blocks = collect_document_text_blocks(document, cache);
    let block = blocks.iter().find(|b| b.dom_order() == dom_order)?;
    let node_id = Some(block.node_id());
    let points = block.collect_points(document);
    let first = points.first()?.0;
    let last = points.last()?.0;
    Some((
        DomTextPoint {
            dom_order,
            char_offset: first,
            node_id,
        },
        DomTextPoint {
            dom_order,
            char_offset: last,
            node_id,
        },
    ))
}

pub fn document_full_text_range(
    document: &BaseDocument,
    cache: &mut RenderCache,
) -> Option<(DomTextPoint, DomTextPoint)> {
    let blocks = collect_document_text_blocks(document, cache);
    let first_point = blocks.iter().find_map(|block| {
        let dom_order = block.dom_order();
        let node_id = Some(block.node_id());
        let points = block.collect_points(document);
        points.first().map(|first| DomTextPoint {
            dom_order,
            char_offset: first.0,
            node_id,
        })
    })?;
    let last_point = blocks.iter().rev().find_map(|block| {
        let dom_order = block.dom_order();
        let node_id = Some(block.node_id());
        let points = block.collect_points(document);
        points.last().map(|last| DomTextPoint {
            dom_order,
            char_offset: last.0,
            node_id,
        })
    })?;
    Some((first_point, last_point))
}

fn push_block_points(
    block: &DocumentTextBlock<'_>,
    document: &BaseDocument,
    items: &mut Vec<(DomTextPoint, char)>,
) {
    let dom_order = block.dom_order();
    let node_id = Some(block.node_id());
    for (char_offset, ch) in block.collect_points(document) {
        items.push((
            DomTextPoint {
                dom_order,
                char_offset,
                node_id,
            },
            ch,
        ));
    }
}

pub fn step_document_text_point(
    document: &BaseDocument,
    cache: &mut RenderCache,
    point: DomTextPoint,
    forward: bool,
    by_word: bool,
) -> Option<DomTextPoint> {
    let blocks = collect_document_text_blocks(document, cache);
    if let Some(block_pos) = blocks.iter().position(|b| b.dom_order() == point.dom_order) {
        let mut items = Vec::new();
        push_block_points(&blocks[block_pos], document, &mut items);
        if let Some(next) = step_points_in_order(&items, point, forward, by_word) {
            return Some(next);
        }
        if forward {
            for adj in &blocks[block_pos + 1..] {
                let before = items.len();
                push_block_points(adj, document, &mut items);
                if items.len() > before {
                    return step_points_in_order(&items, point, true, by_word);
                }
            }
        } else {
            for adj in blocks[..block_pos].iter().rev() {
                let mut prev_items = Vec::new();
                push_block_points(adj, document, &mut prev_items);
                if !prev_items.is_empty() {
                    prev_items.extend(items);
                    return step_points_in_order(&prev_items, point, false, by_word);
                }
            }
        }
        return None;
    }

    let mut items = Vec::new();
    for block in &blocks {
        push_block_points(block, document, &mut items);
    }
    step_points_in_order(&items, point, forward, by_word)
}

fn clamp_char_boundary(text: &str, mut byte_idx: usize) -> usize {
    byte_idx = byte_idx.min(text.len());
    while byte_idx > 0 && !text.is_char_boundary(byte_idx) {
        byte_idx -= 1;
    }
    byte_idx
}

fn slice_inline_layout_text(
    text: &str,
    dom_order: u32,
    start: DomTextPoint,
    end: DomTextPoint,
) -> Option<String> {
    let start_byte = if dom_order == start.dom_order {
        clamp_char_boundary(text, start.char_offset as usize)
    } else {
        0
    };
    let end_byte = if dom_order == end.dom_order {
        let pos = clamp_char_boundary(text, end.char_offset as usize);
        if pos >= text.len() {
            text.len()
        } else {
            text[pos..]
                .graphemes(true)
                .next()
                .map_or(pos, |g| pos + g.len())
        }
    } else {
        text.len()
    };
    if start_byte >= end_byte {
        return None;
    }
    let slice = &text[start_byte..end_byte];
    let mut lines = Vec::new();
    for raw_line in slice.split('\n') {
        let mut cleaned = String::new();
        let mut last_was_space = false;
        for ch in raw_line.chars() {
            if ch == '\u{fffc}' || ch.is_control() {
                continue;
            }
            if ch.is_whitespace() {
                if !cleaned.is_empty() && !last_was_space {
                    cleaned.push(' ');
                    last_was_space = true;
                }
            } else {
                cleaned.push(ch);
                last_was_space = false;
            }
        }
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_owned());
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join(" "))
    }
}

fn slice_fallback_node_text(
    document: &BaseDocument,
    node_id: NodeId,
    fallback: &str,
    dom_order: u32,
    start: DomTextPoint,
    end: DomTextPoint,
) -> Option<String> {
    let runs = inline_runs(document, node_id);
    let glyph_entries = collect_fallback_glyph_entries(&runs, fallback);
    if glyph_entries.is_empty() {
        return None;
    }
    let start_idx = if dom_order == start.dom_order {
        start.char_offset as usize
    } else {
        0
    };
    let end_idx = if dom_order == end.dom_order {
        end.char_offset as usize
    } else {
        glyph_entries.len().saturating_sub(1)
    };
    if start_idx > end_idx || start_idx >= glyph_entries.len() {
        return None;
    }
    let end_idx = end_idx.min(glyph_entries.len() - 1);
    let mut out = String::new();
    for entry in &glyph_entries[start_idx..=end_idx] {
        if entry.1 {
            if !out.is_empty() && !out.ends_with(['\n', ' ']) {
                out.push(' ');
            }
        } else {
            out.push_str(&entry.0);
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn collect_fallback_glyph_entries(runs: &[TextRun], fallback: &str) -> Vec<(String, bool)> {
    let mut glyphs: Vec<(String, bool)> = Vec::new();
    let mut pending_space = false;
    let fallback_runs;
    let effective_runs = if runs.is_empty() {
        fallback_runs = [TextRun {
            text: fallback.to_string(),
            color: Color::White,
            background: None,
            bold: false,
            italic: false,
            link: None,
            control: None,
            line_break: false,
        }];
        &fallback_runs[..]
    } else {
        runs
    };
    for run in effective_runs {
        if run.line_break {
            glyphs.push((String::new(), true));
            pending_space = false;
            continue;
        }
        for grapheme in run.text.graphemes(true) {
            if grapheme.chars().all(char::is_whitespace) {
                pending_space = true;
                continue;
            }
            if pending_space && glyphs.last().is_some_and(|(_, br)| !*br) {
                glyphs.push((" ".to_owned(), false));
            }
            glyphs.push((grapheme.to_owned(), false));
            pending_space = false;
        }
    }
    glyphs
}

fn page_canvas_background(document: &BaseDocument) -> Color {
    let root_id = document.query_selector("html").ok().flatten();
    let root_background =
        root_id.and_then(|id| parse_color(&document.resolved_style_value(id, "background-color")));
    if let Some(background) = root_background {
        return background;
    }

    let body_background = document
        .query_selector("body")
        .ok()
        .flatten()
        .and_then(|id| parse_color(&document.resolved_style_value(id, "background-color")));
    if let Some(background) = body_background {
        return background;
    }

    let color_scheme = root_id
        .map(|id| document.resolved_style_value(id, "color-scheme"))
        .unwrap_or_default();
    let supports_light = color_scheme
        .split_whitespace()
        .any(|value| value == "light");
    let supports_dark = color_scheme.split_whitespace().any(|value| value == "dark");
    // A normal root scheme does not opt the page into dark UA colors. Use the
    // default light canvas in that case, even if the terminal viewport is dark.
    let scheme = match (supports_light, supports_dark) {
        (false, false) => ColorScheme::Light,
        (true, false) => ColorScheme::Light,
        (false, true) => ColorScheme::Dark,
        _ => document.viewport().color_scheme,
    };

    // Match Blitz's Servo device system Canvas colors for the effective scheme.
    match scheme {
        ColorScheme::Light => Color::Rgb {
            r: 255,
            g: 255,
            b: 255,
        },
        ColorScheme::Dark => Color::Rgb {
            r: 30,
            g: 30,
            b: 30,
        },
    }
}

fn fixed_position_roots(document: &BaseDocument) -> Vec<NodeId> {
    document
        .tree()
        .iter()
        .filter_map(|(id, node)| {
            if node.element_data().is_none()
                || document.resolved_style_value(id, "position") != "fixed"
            {
                return None;
            }
            let mut ancestor = node.parent;
            while let Some(parent_id) = ancestor {
                let Some(parent) = document.get_node(parent_id) else {
                    break;
                };
                if document.resolved_style_value(parent_id, "position") == "fixed" {
                    return None;
                }
                ancestor = parent.parent;
            }
            Some(id)
        })
        .collect()
}

fn draw_subtree(
    document: &BaseDocument,
    node_id: NodeId,
    screen: &mut Screen,
    skip_fixed: bool,
    fixed_ancestor: bool,
    cache: &mut RenderCache,
    scroll_candidates: &mut Vec<ScrollCandidate>,
) -> SubtreePaintBounds {
    #[cfg(test)]
    {
        cache.test_traversal_visits += 1;
    }
    let Some(node) = document.get_node(node_id) else {
        return SubtreePaintBounds::default();
    };
    let is_fixed = fixed_ancestor || cache.is_fixed_root(node_id);
    if skip_fixed && is_fixed {
        return SubtreePaintBounds::default();
    }
    #[cfg(test)]
    let force_unculled = cache.test_force_unculled_traversal;
    #[cfg(not(test))]
    let force_unculled = false;
    if skip_fixed
        && !force_unculled
        && let Some(bounds) = cache.subtree_paint_bounds.get(&node_id).copied()
        && bounds.is_outside_viewport(document, screen)
    {
        return bounds;
    }
    if let Some(element) = node.element_data() {
        if node.try_layout_data().is_none() {
            let bounds = draw_subtree_children(
                document,
                node_id,
                screen,
                skip_fixed,
                is_fixed,
                cache,
                scroll_candidates,
            );
            cache.subtree_paint_bounds.insert(node_id, bounds);
            return bounds;
        }
        let style = cache.style_flags(document, node_id);
        if style.hidden {
            if let Some(control_kind) = crate::forms::classify_control(document, node_id)
                && matches!(
                    control_kind,
                    crate::forms::ControlKind::Checkbox | crate::forms::ControlKind::Radio
                )
            {
                let display = document.resolved_style_value(node_id, "display");
                let visibility = document.resolved_style_value(node_id, "visibility");
                if !display.eq_ignore_ascii_case("none")
                    && !visibility.eq_ignore_ascii_case("hidden")
                    && !visibility.eq_ignore_ascii_case("collapse")
                    && let Some(rect) =
                        scrolled_node_box_rect(document, node_id, is_fixed, screen, cache)
                {
                    set_control_in_rect(screen, rect, Some(node_id));
                }
            }
            let bounds = SubtreePaintBounds::default();
            cache.subtree_paint_bounds.insert(node_id, bounds);
            return bounds;
        }
        let anonymous_inline_owners = anonymous_inline_owners(document, node_id);
        let tag = element.name.local.as_ref();
        let raster_image = element.raster_image_data();
        let is_inline_span = matches!(style.display, DisplayMode::Inline | DisplayMode::InlineFlow);
        let renderable_tag = !matches!(
            tag,
            "html" | "head" | "body" | "script" | "style" | "meta" | "title"
        );
        let uses_fallback_text = if renderable_tag && tag == "button" {
            inline_text(document, node).is_some()
        } else if renderable_tag
            && !is_inline_span
            && element.inline_layout_data.is_none()
            && anonymous_inline_owners.is_empty()
        {
            inline_text(document, node).is_some()
        } else {
            false
        };
        let rect = node_rect(document, node, screen, is_fixed, cache);
        if let Some(score) = scroll_candidate_score(document, node, rect) {
            scroll_candidates.push(ScrollCandidate { id: node_id, score });
        }
        let viewport_width = f32::from(screen.cols) * CHAR_WIDTH_PX as f32;
        let viewport_height = f32::from(screen.rows.saturating_sub(1)) * LINE_HEIGHT_PX as f32;
        let outside_viewport = rect.x + rect.width <= 0.0
            || rect.y + rect.height <= 0.0
            || rect.x >= viewport_width
            || rect.y >= viewport_height;
        let mut paint_rect = if tag == "img" {
            raster_destination_rect(rect)
        } else {
            rect
        };
        if tag == "img" && screen.table_cell_row_shift != 0 {
            paint_rect.y -= screen.table_cell_row_shift as f32 * LINE_HEIGHT_PX as f32;
        }
        let mut bounds = SubtreePaintBounds::from_rect(document_space_rect(document, node, cache));
        if paint_rect != rect {
            bounds.include(SubtreePaintBounds::from_rect(BoxRect {
                x: paint_rect.x + document.viewport_scroll().x as f32,
                y: paint_rect.y + screen.page_scroll_y as f32,
                ..paint_rect
            }));
        }
        if outside_viewport && style.clips_overflow && !matches!(tag, "html" | "body") {
            cache.subtree_paint_bounds.insert(node_id, bounds);
            return bounds;
        }
        let old_clip = screen.clip;
        let old_overflow_clip = screen.overflow_clip;
        let old_cell_row_shift = screen.table_cell_row_shift;
        if tag == "table" {
            // Nested tables should respect ancestor CSS overflow clips without being
            // clipped to an enclosing fixed-width collapsed cell's inner box.
            screen.clip = screen.overflow_clip;
            screen.table_cell_row_shift = 0;
        }
        let clips_children = !matches!(tag, "html" | "body") && style.clips_overflow;
        if clips_children {
            if let Some(bounds) = visible_cell_rect(rect, screen) {
                screen.overflow_clip = screen.overflow_clip.intersect(bounds);
                screen.clip = screen.clip.intersect(bounds);
            }
        }
        if matches!(tag, "html" | "body") && !outside_viewport {
            if tag == "body"
                && let Some(background) =
                    parse_color(&document.resolved_style_value(node_id, "background-color"))
            {
                paint_box_background(screen, rect, background, false);
            }
            if element.inline_layout_data.is_some() {
                let dom_order = cache
                    .dom_order_for(node_id)
                    .unwrap_or_else(|| screen.allocate_fallback_dom_order());
                draw_inline_layout(document, node_id, rect, dom_order, screen);
            }
        }
        if !outside_viewport
            && !matches!(
                tag,
                "html" | "head" | "body" | "script" | "style" | "meta" | "title"
            )
        {
            let border_clip =
                collapsed_table_border_clip(document, node_id, screen, is_fixed, cache);
            if let Some(cell_inner) =
                draw_box(document, node_id, paint_rect, screen, border_clip)
            {
                screen.clip = screen.clip.intersect(cell_inner);
                let cell_rounded_bottom =
                    ((rect.y + rect.height) / LINE_HEIGHT_PX as f32).round() as i32;
                let next_divider_row = if border_clip.is_some_and(|clip| clip.gutter_y > 0.0) {
                    ((rect.y + rect.height) / LINE_HEIGHT_PX as f32).floor() as i32
                } else {
                    i32::from(cell_inner.y) + i32::from(cell_inner.height)
                };
                let cell_inner_bottom =
                    (i32::from(cell_inner.y) + i32::from(cell_inner.height)).min(next_divider_row);
                let cell_rounded_top = (rect.y / LINE_HEIGHT_PX as f32).round() as i32;
                let cell_inner_top = i32::from(cell_inner.y);
                if cell_rounded_bottom > cell_inner_bottom && cell_rounded_top > cell_inner_top {
                    screen.table_cell_row_shift = isize::from(
                        (cell_rounded_top - cell_inner_top) as i16,
                    );
                }
            }
            let control_kind = crate::forms::classify_control(document, node_id);
            if control_kind.is_some() {
                set_control_in_rect(screen, paint_rect, Some(node_id));
            }
            if tag == "img" {
                let paint_raster = raster_image.cloned().or_else(|| {
                    let Some(ImageData::Svg(svg)) = element.image_data() else {
                        return None;
                    };
                    let source = element
                        .attr(blitz_dom::local_name!("src"))
                        .unwrap_or_default();
                    cache.svg_raster(node_id, source, svg, rect)
                });
                draw_image(node, rect, paint_rect, paint_raster.as_ref(), screen);
                let image_link = nearest_link_ancestor(document, node_id);
                set_link_in_rect(screen, paint_rect, image_link);
            } else if let Some(kind) = control_kind.filter(|k| {
                matches!(
                    k,
                    crate::forms::ControlKind::Checkbox
                        | crate::forms::ControlKind::Radio
                        | crate::forms::ControlKind::Select
                        | crate::forms::ControlKind::TextInput { .. }
                )
            }) {
                draw_form_control_contents(document, node_id, kind, paint_rect, screen);
            } else {
                let is_inline_span =
                    matches!(style.display, DisplayMode::Inline | DisplayMode::InlineFlow);
                let is_anonymous_inline_owner =
                    node.is_anonymous() && element.inline_layout_data.is_some();
                if !is_inline_span || tag == "button" || is_anonymous_inline_owner {
                    let dom_order = cache
                        .dom_order_for(node_id)
                        .unwrap_or_else(|| screen.allocate_fallback_dom_order());
                    if tag == "button" {
                        if let Some(text) = inline_text(document, node) {
                            draw_text_in_box(document, node_id, rect, &text, dom_order, screen);
                        }
                    } else if !draw_inline_layout(document, node_id, rect, dom_order, screen)
                        && anonymous_inline_owners.is_empty()
                        && let Some(text) = inline_text(document, node)
                    {
                        draw_text_in_box(document, node_id, rect, &text, dom_order, screen);
                    }
                }
            }
        }
        if (tag == "img" && raster_image.is_none()) || uses_fallback_text {
            bounds.uncertain = true;
        }
        let skip_replaced_form_children = matches!(
            crate::forms::classify_control(document, node_id),
            Some(
                crate::forms::ControlKind::Select
                    | crate::forms::ControlKind::TextInput { .. }
            )
        );
        if !skip_replaced_form_children {
            let children_bounds = draw_subtree_children(
                document,
                node_id,
                screen,
                skip_fixed,
                is_fixed,
                cache,
                scroll_candidates,
            );
            if !clips_children {
                bounds.include(children_bounds);
            }
        }
        screen.table_cell_row_shift = old_cell_row_shift;
        screen.overflow_clip = old_overflow_clip;
        screen.clip = old_clip;
        cache.subtree_paint_bounds.insert(node_id, bounds);
        return bounds;
    }
    let mut bounds = SubtreePaintBounds::default();
    let children = node.children.iter().copied().collect::<Vec<_>>();
    for child in children {
        bounds.include(draw_subtree(
            document,
            child,
            screen,
            skip_fixed,
            fixed_ancestor,
            cache,
            scroll_candidates,
        ));
    }
    cache.subtree_paint_bounds.insert(node_id, bounds);
    bounds
}

struct AnonymousInlineOwner {
    id: NodeId,
    first_dom_child: Option<NodeId>,
    dom_children: Vec<NodeId>,
}

fn anonymous_inline_owners(
    document: &BaseDocument,
    parent_id: NodeId,
) -> Vec<AnonymousInlineOwner> {
    let Some(parent) = document.get_node(parent_id) else {
        return Vec::new();
    };
    if parent.anonymous_blocks.is_empty() {
        return Vec::new();
    }

    let layout_order = parent
        .layout_children
        .borrow()
        .as_ref()
        .cloned()
        .unwrap_or_else(|| parent.anonymous_blocks.iter().copied().collect());
    layout_order
        .into_iter()
        .filter(|id| parent.anonymous_blocks.contains(id))
        .filter_map(|id| {
            let owner = document.get_node(id)?;
            if !owner.is_anonymous()
                || owner
                    .element_data()
                    .is_none_or(|element| element.inline_layout_data.is_none())
            {
                return None;
            }

            let dom_children = owner.children.iter().copied().collect::<Vec<_>>();
            let first_dom_child = dom_children.iter().copied().find(|child_id| {
                document
                    .get_node(*child_id)
                    .is_some_and(|child| child.parent == Some(parent_id))
            });
            Some(AnonymousInlineOwner {
                id,
                first_dom_child,
                dom_children,
            })
        })
        .collect()
}

fn draw_subtree_children(
    document: &BaseDocument,
    parent_id: NodeId,
    screen: &mut Screen,
    skip_fixed: bool,
    fixed_ancestor: bool,
    cache: &mut RenderCache,
    scroll_candidates: &mut Vec<ScrollCandidate>,
) -> SubtreePaintBounds {
    let Some(parent) = document.get_node(parent_id) else {
        return SubtreePaintBounds::default();
    };
    let children = parent.children.iter().copied().collect::<Vec<_>>();
    let owners = anonymous_inline_owners(document, parent_id);
    let mut rendered_owners = vec![false; owners.len()];
    let mut bounds = SubtreePaintBounds::default();

    for child_id in children {
        for (index, owner) in owners.iter().enumerate() {
            if owner.first_dom_child == Some(child_id) {
                bounds.include(draw_subtree(
                    document,
                    owner.id,
                    screen,
                    skip_fixed,
                    fixed_ancestor,
                    cache,
                    scroll_candidates,
                ));
                rendered_owners[index] = true;
            }
        }
        if owners
            .iter()
            .any(|owner| owner.dom_children.contains(&child_id))
        {
            continue;
        }
        bounds.include(draw_subtree(
            document,
            child_id,
            screen,
            skip_fixed,
            fixed_ancestor,
            cache,
            scroll_candidates,
        ));
    }

    for (index, owner) in owners.iter().enumerate() {
        if !rendered_owners[index] {
            bounds.include(draw_subtree(
                document,
                owner.id,
                screen,
                skip_fixed,
                fixed_ancestor,
                cache,
                scroll_candidates,
            ));
        }
    }

    bounds
}

fn document_space_rect(document: &BaseDocument, node: &Node, cache: &mut RenderCache) -> BoxRect {
    let (x, y) = cache.layout_position(document, node.id).unwrap_or_default();
    let size = node.final_layout().size;
    BoxRect {
        x,
        y,
        width: size.width,
        height: size.height,
    }
}

#[derive(Clone, Copy)]
struct ScrollCandidate {
    id: NodeId,
    score: f32,
}

fn scroll_candidate_score(document: &BaseDocument, node: &Node, rect: BoxRect) -> Option<f32> {
    if node.id == document.root_node().id
        || node
            .element_data()
            .is_some_and(|element| element.name.local.to_string() == "body")
        || node.try_layout_data().is_none()
        || !node.is_scroll_container()
        || !matches!(
            document
                .resolved_style_value(node.id, "overflow-y")
                .as_str(),
            "auto" | "scroll"
        )
        || node.scroll_height() <= node.client_height() + 1.0
    {
        return None;
    }

    let scale = document.viewport().scale() as f32;
    let viewport_width = document.viewport().window_size.0 as f32 / scale;
    let viewport_height = document.viewport().window_size.1 as f32 / scale;
    let left = rect.x;
    let top = rect.y;
    let visible_width = (left + node.client_width()).min(viewport_width) - left.max(0.0);
    let visible_height = (top + node.client_height()).min(viewport_height) - top.max(0.0);
    let visible_area = visible_width.max(0.0) * visible_height.max(0.0);
    if visible_area <= 1.0 {
        return Some(0.0);
    }

    let element = node.element_data()?;
    let name = element.name.local.to_string();
    let attrs = format!(
        "{} {}",
        node.attr(blitz_dom::local_name!("id")).unwrap_or_default(),
        node.attr(blitz_dom::local_name!("class"))
            .unwrap_or_default()
    )
    .to_ascii_lowercase();
    let primary_content = matches!(name.as_str(), "main" | "article")
        || ["document", "article", "content"]
            .iter()
            .any(|marker| attrs.contains(marker));
    let viewport_area = viewport_width * viewport_height;
    if !primary_content && visible_area < viewport_area * 0.7 {
        return Some(0.0);
    }
    Some(visible_area * if primary_content { 4.0 } else { 1.0 })
}

fn choose_scroll_target(document: &BaseDocument, candidates: &[ScrollCandidate]) -> Option<NodeId> {
    let ids = candidates
        .iter()
        .map(|candidate| candidate.id)
        .collect::<HashSet<_>>();
    let mut ancestor = document.get_focussed_node_id();
    while let Some(id) = ancestor {
        if ids.contains(&id) || is_reader_scroll_container(document, id) {
            return Some(id);
        }
        ancestor = document.get_node(id).and_then(|node| node.parent);
    }

    candidates
        .iter()
        .filter(|candidate| candidate.score > 1.0)
        .max_by(|left, right| left.score.total_cmp(&right.score))
        .map(|candidate| candidate.id)
}

fn is_reader_scroll_container(document: &BaseDocument, id: NodeId) -> bool {
    let Some(node) = document.get_node(id) else {
        return false;
    };
    if id == document.root_node().id
        || node
            .element_data()
            .is_some_and(|element| element.name.local.to_string() == "body")
    {
        return false;
    }
    let mut ancestor = Some(id);
    while let Some(ancestor_id) = ancestor {
        let Some(ancestor_node) = document.get_node(ancestor_id) else {
            return false;
        };
        if document.resolved_style_value(ancestor_id, "display") == "none"
            || matches!(
                document
                    .resolved_style_value(ancestor_id, "visibility")
                    .as_str(),
                "hidden" | "collapse"
            )
            || document
                .resolved_style_value(ancestor_id, "opacity")
                .parse::<f32>()
                .is_ok_and(|opacity| opacity <= 0.0)
        {
            return false;
        }
        ancestor = ancestor_node.parent;
    }
    node.try_layout_data().is_some()
        && node.is_scroll_container()
        && matches!(
            document.resolved_style_value(id, "overflow-y").as_str(),
            "auto" | "scroll"
        )
        && node.scroll_height() > node.client_height() + 1.0
}

fn has_explicit_pixel_limit(document: &BaseDocument, node_id: NodeId, property: &str) -> bool {
    let value = document.resolved_style_value(node_id, property);
    value
        .strip_suffix("px")
        .and_then(|pixels| pixels.trim().parse::<f32>().ok())
        .is_some_and(|pixels| pixels >= 0.0)
}

fn node_rect(
    document: &BaseDocument,
    node: &Node,
    screen: &Screen,
    is_fixed: bool,
    cache: &mut RenderCache,
) -> BoxRect {
    let (x, y) = cache.layout_position(document, node.id).unwrap_or_default();
    let scroll = document.viewport_scroll();
    let size = node.final_layout().size;
    let page_scroll_y = if is_fixed { 0.0 } else { screen.page_scroll_y };
    BoxRect {
        x: x - scroll.x as f32,
        y: y - page_scroll_y as f32,
        width: size.width,
        height: size.height,
    }
}

fn inline_text(document: &BaseDocument, node: &Node) -> Option<String> {
    let mut result = String::new();
    let mut saw_text = false;
    for child_id in &node.children {
        let child = document.get_node(*child_id)?;
        if let Some(text) = child.text_data() {
            result.push_str(&text.content);
            saw_text = true;
        } else if child.element_data().is_some() {
            let display = document.resolved_style_value(child.id, "display");
            if display == "inline" || display == "inline flow" {
                result.push_str(&inline_text(document, child).unwrap_or_default());
                saw_text = true;
            }
        }
    }
    saw_text.then(|| result.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn collapsed_table_border_clip(
    document: &BaseDocument,
    node_id: NodeId,
    screen: &Screen,
    is_fixed: bool,
    cache: &mut RenderCache,
) -> Option<CollapsedTableBorderClip> {
    let node = document.get_node(node_id)?;
    let tag = node.element_data()?.name.local.as_ref();
    if !matches!(tag, "td" | "th")
        || document.resolved_style_value(node_id, "display") != "table-cell"
    {
        return None;
    }

    let row_id = node.parent?;
    let row = document.get_node(row_id)?;
    if row
        .element_data()
        .is_none_or(|element| element.name.local.to_string() != "tr")
        || document.resolved_style_value(row_id, "display") != "table-row"
    {
        return None;
    }

    let mut ancestor = row.parent;
    while let Some(ancestor_id) = ancestor {
        let parent = document.get_node(ancestor_id)?;
        if parent
            .element_data()
            .is_some_and(|element| element.name.local.to_string() == "table")
        {
            if !matches!(
                document
                    .resolved_style_value(ancestor_id, "display")
                    .as_str(),
                "table" | "inline table"
            ) || document.resolved_style_value(ancestor_id, "border-collapse") != "collapse"
            {
                return None;
            }
            let table_rect = node_rect(document, parent, screen, is_fixed, cache);
            let table_border = parent.final_layout().border;
            let (gutter_x, gutter_y) = if document.terminal_layout_policy().is_some() {
                (
                    if table_border.left >= CHAR_WIDTH_PX as f32 {
                        table_border.left
                    } else {
                        0.0
                    },
                    if table_border.top >= LINE_HEIGHT_PX as f32 {
                        table_border.top
                    } else {
                        0.0
                    },
                )
            } else {
                (0.0, 0.0)
            };
            let projected = ProjectedCellBox::from_css_rect(table_rect);
            let (left, top, right, bottom) = projected.inclusive_edges();
            return Some(CollapsedTableBorderClip {
                visible: projected
                    .to_visible_cell_rect(screen)
                    .unwrap_or(CellRect {
                        x: left.clamp(0, i32::from(screen.content_cols)) as u16,
                        y: top.clamp(0, i32::from(screen.rows.saturating_sub(1))) as u16,
                        width: 0,
                        height: 0,
                    })
                    .intersect(screen.clip),
                left,
                top,
                right,
                bottom,
                gutter_x,
                gutter_y,
            });
        }
        ancestor = parent.parent;
    }
    None
}

fn draw_box(
    document: &BaseDocument,
    node_id: NodeId,
    rect: BoxRect,
    screen: &mut Screen,
    border_clip: Option<CollapsedTableBorderClip>,
) -> Option<CellRect> {
    let background = parse_color(&document.resolved_style_value(node_id, "background-color"));
    let (_, _, rect_width, rect_height) = pixel_rect(rect, screen);
    if let Some(background) = background {
        let preserve_collapsed_borders =
            border_clip.is_some_and(|clip| clip.gutter_x == 0.0 && clip.gutter_y == 0.0);
        paint_box_background(screen, rect, background, preserve_collapsed_borders);
    }

    let border_rect = match border_clip {
        Some(clip) if clip.gutter_x > 0.0 || clip.gutter_y > 0.0 => BoxRect {
            x: rect.x - clip.gutter_x,
            y: rect.y - clip.gutter_y,
            width: rect.width + 2.0 * clip.gutter_x,
            height: rect.height + 2.0 * clip.gutter_y,
        },
        _ => rect,
    };
    let projected = ProjectedCellBox::from_css_rect(border_rect);
    let (original_left, original_top, original_right, original_bottom) =
        projected.inclusive_edges();
    let visible_border = projected.to_visible_cell_rect(screen);
    let (x, y, width, height) = match visible_border {
        Some(cell_rect) => (cell_rect.x, cell_rect.y, cell_rect.width, cell_rect.height),
        None => (0, 0, 0, 0),
    };

    if (width == 0 || height == 0) && (rect_width == 0 || rect_height == 0) {
        return None;
    }
    let default_border_color = Color::Rgb {
        r: 53,
        g: 73,
        b: 103,
    };
    let border_width_enabled = |edge: &str| {
        pixel_value(&document.resolved_style_value(node_id, &format!("border-{edge}-width"))) > 0.0
    };
    let border_color = |edge: &str| {
        if border_width_enabled(edge) {
            let value = document.resolved_style_value(node_id, &format!("border-{edge}-color"));
            match parse_border_color(&value) {
                Ok(Some(color)) => Some(color),
                Ok(None) => None,
                Err(()) => Some(default_border_color),
            }
        } else {
            None
        }
    };
    let top_color = border_color("top");
    let right_color = border_color("right");
    let bottom_color = border_color("bottom");
    let left_color = border_color("left");
    let top_enabled = top_color.is_some();
    let right_enabled = right_color.is_some();
    let bottom_enabled = bottom_color.is_some();
    let left_enabled = left_color.is_some();
    let inner_cell_clip = border_clip.map(|clip| {
        let mut inner_left = original_left + i32::from(left_enabled);
        let mut inner_right = original_right + 1 - i32::from(right_enabled);
        let mut inner_top = original_top + i32::from(top_enabled);
        let mut inner_bottom = original_bottom + 1 - i32::from(bottom_enabled || clip.gutter_y > 0.0);
        if clip.gutter_x > 0.0 {
            inner_left = inner_left.max(clip.left + 1);
            inner_right = inner_right.min(clip.right);
        }
        if clip.gutter_y > 0.0 {
            inner_top = inner_top.max(clip.top + 1);
            inner_bottom = inner_bottom.min(clip.bottom);
        }
        let max_cols = i32::from(screen.content_cols);
        let max_rows = i32::from(screen.rows.saturating_sub(1));
        let clamped_left = inner_left.clamp(0, max_cols);
        let clamped_right = inner_right.clamp(clamped_left, max_cols);
        let clamped_top = inner_top.clamp(0, max_rows);
        let clamped_bottom = inner_bottom.clamp(clamped_top, max_rows);
        CellRect {
            x: clamped_left as u16,
            y: clamped_top as u16,
            width: (clamped_right - clamped_left) as u16,
            height: (clamped_bottom - clamped_top) as u16,
        }
    });
    if !(top_enabled || right_enabled || bottom_enabled || left_enabled) {
        return inner_cell_clip;
    }

    let visible_bounds = CellRect {
        x,
        y,
        width,
        height,
    };
    let border_bounds = border_clip
        .map(|clip| visible_bounds.intersect(clip.visible))
        .unwrap_or(visible_bounds);
    let border_right = border_bounds.x.saturating_add(border_bounds.width);
    let border_bottom = border_bounds.y.saturating_add(border_bounds.height);
    let content_right = i32::from(screen.cols);
    let content_bottom = i32::from(screen.rows.saturating_sub(1));
    let top_visible = (0..content_bottom).contains(&original_top)
        && i32::from(border_bounds.y) <= original_top
        && original_top < i32::from(border_bottom);
    let bottom_visible = (0..content_bottom).contains(&original_bottom)
        && i32::from(border_bounds.y) <= original_bottom
        && original_bottom < i32::from(border_bottom);
    let left_visible = (0..content_right).contains(&original_left)
        && i32::from(border_bounds.x) <= original_left
        && original_left < i32::from(border_right);
    let right_visible = (0..content_right).contains(&original_right)
        && i32::from(border_bounds.x) <= original_right
        && original_right < i32::from(border_right);
    let draw_top = top_enabled && top_visible;
    let draw_bottom =
        bottom_enabled && bottom_visible && !(top_enabled && original_bottom == original_top);
    let draw_left = left_enabled && left_visible;
    let draw_right =
        right_enabled && right_visible && !(left_enabled && original_right == original_left);
    for col in border_bounds.x..border_right {
        if draw_top {
            set_box_border_symbol(
                screen,
                col,
                original_top as u16,
                '─',
                top_color.unwrap(),
                background.unwrap_or_else(|| cell_background(screen, col, original_top as u16)),
                border_clip,
            );
        }
        if draw_bottom {
            set_box_border_symbol(
                screen,
                col,
                original_bottom as u16,
                '─',
                bottom_color.unwrap(),
                background.unwrap_or_else(|| cell_background(screen, col, original_bottom as u16)),
                border_clip,
            );
        }
    }
    for row in border_bounds.y..border_bottom {
        if draw_left {
            set_box_border_symbol(
                screen,
                original_left as u16,
                row,
                '│',
                left_color.unwrap(),
                background.unwrap_or_else(|| cell_background(screen, original_left as u16, row)),
                border_clip,
            );
        }
        if draw_right {
            set_box_border_symbol(
                screen,
                original_right as u16,
                row,
                '│',
                right_color.unwrap(),
                background.unwrap_or_else(|| cell_background(screen, original_right as u16, row)),
                border_clip,
            );
        }
    }
    let corners = [
        (
            original_left as u16,
            original_top as u16,
            (draw_top && draw_left).then_some(('┌', top_color.unwrap_or(default_border_color))),
        ),
        (
            original_right as u16,
            original_top as u16,
            (draw_top && draw_right).then_some(('┐', top_color.unwrap_or(default_border_color))),
        ),
        (
            original_left as u16,
            original_bottom as u16,
            (draw_bottom && draw_left)
                .then_some(('└', bottom_color.unwrap_or(default_border_color))),
        ),
        (
            original_right as u16,
            original_bottom as u16,
            (draw_bottom && draw_right)
                .then_some(('┘', bottom_color.unwrap_or(default_border_color))),
        ),
    ];
    for (col, row, corner) in corners {
        if let Some((symbol, color)) = corner {
            set_box_border_symbol(
                screen,
                col,
                row,
                symbol,
                color,
                background.unwrap_or_else(|| cell_background(screen, col, row)),
                border_clip,
            );
        }
    }
    inner_cell_clip
}

fn paint_box_background(
    screen: &mut Screen,
    rect: BoxRect,
    background: Color,
    preserve_collapsed_borders: bool,
) {
    let (x, y, width, height) = pixel_rect(rect, screen);
    for row in y..y.saturating_add(height) {
        for col in x..x.saturating_add(width) {
            let preserve = preserve_collapsed_borders
                && get_cell_mut(screen, col, row)
                    .is_some_and(|cell| cell.border_directions != 0);
            if preserve {
                if let Some(cell) = get_cell_mut(screen, col, row) {
                    cell.background = background;
                }
                continue;
            }
            if get_cell_mut(screen, col, row).is_none() {
                continue;
            }
            clear_text_cluster_at(screen, col, row);
            if let Some(cell) = get_cell_mut(screen, col, row) {
                cell.symbol = ' ';
                cell.grapheme_tail = None;
                cell.border_directions = 0;
                cell.continuation = false;
                cell.bold = false;
                cell.italic = false;
                cell.link = None;
                cell.image = false;
                cell.text_meta = None;
                cell.background = background;
            }
        }
    }
}

fn draw_text_in_box(
    document: &BaseDocument,
    node_id: NodeId,
    rect: BoxRect,
    text: &str,
    dom_order: u32,
    screen: &mut Screen,
) {
    let node = document.get_node(node_id).unwrap();
    let layout = node.final_layout();
    // A CSS baseline close to a cell boundary should move into the next cell so it
    // cannot share the top row or left edge with the box's border glyphs.
    let x = ((rect.x + layout.border.left + layout.padding.left) / CHAR_WIDTH_PX as f32).ceil();
    let text_y_px = rect.y + layout.border.top + layout.padding.top;
    let is_button = node
        .element_data()
        .is_some_and(|element| element.name.local.to_string() == "button");
    let text_row = if is_button {
        (text_y_px / LINE_HEIGHT_PX as f32).floor()
    } else {
        (text_y_px / LINE_HEIGHT_PX as f32).ceil()
    };
    let projected_rect = ProjectedCellBox::from_css_rect(rect);
    let content_top = projected_rect.top + i32::from(layout.border.top > 0.0);
    let content_bottom = projected_rect.bottom - i32::from(layout.border.bottom > 0.0);
    // Layout coordinates can put a button's text on the same terminal row as its
    // rounded top border. Keep the label inside the box's projected content rows.
    let y = if is_button && content_top < content_bottom {
        (text_row as i32).clamp(content_top, content_bottom - 1)
    } else {
        text_row as i32
    };
    if x < 0.0 || x >= f32::from(screen.cols) {
        return;
    }
    let runs = inline_runs(document, node_id);
    draw_text_runs_with_order(
        document,
        node_id,
        rect,
        &runs,
        text,
        (x, y as isize),
        Some(dom_order),
        screen,
    );
}

fn draw_inline_layout(
    document: &BaseDocument,
    node_id: NodeId,
    rect: BoxRect,
    dom_order: u32,
    screen: &mut Screen,
) -> bool {
    let Some(node) = document.get_node(node_id) else {
        return false;
    };
    let Some(inline) = node
        .element_data()
        .and_then(|element| element.inline_layout_data.as_ref())
    else {
        return false;
    };
    if layout_position(document, node_id).is_none() {
        return true;
    }
    let layout = node.final_layout();
    let scale = inline.layout.scale().max(0.001);
    let origin_x = layout.border.left + layout.padding.left;
    let origin_y = layout.border.top + layout.padding.top + inline.block_offset;
    let focused = document.get_focussed_node_id();
    let mut previous_line: Option<InlineFlowCursor> = None;

    for line in inline.layout.lines() {
        let metrics = line.metrics();
        let items = line.items().collect::<Vec<_>>();
        let first_item_offset = items.iter().find_map(|item| match item {
            PositionedLayoutItem::GlyphRun(glyph_run) => Some(glyph_run.offset()),
            PositionedLayoutItem::InlineBox(inline_box)
                if inline_box.kind == parley::InlineBoxKind::InFlow =>
            {
                Some(inline_box.x)
            }
            _ => None,
        });
        let left_aligned = first_item_offset
            .is_some_and(|offset| (offset - metrics.inline_min_coord).abs() <= 0.5);
        let projected_rect = ProjectedCellBox::from_css_rect(rect);
        let rect_top = projected_rect.top as isize;
        let rect_bottom = projected_rect.bottom as isize;
        let clip_top = screen.clip.y as isize;
        let clip_bottom = screen.clip.y.saturating_add(screen.clip.height) as isize;
        let physical_top = rect_top + isize::from(layout.border.top > 0.0);
        let physical_bottom = rect_bottom - isize::from(layout.border.bottom > 0.0);
        let projected_base_row = ((rect.y + origin_y + metrics.block_min_coord / scale)
            / LINE_HEIGHT_PX as f32)
            .round() as isize
            - screen.table_cell_row_shift;
        let css_base_row = if physical_top < physical_bottom {
            projected_base_row.clamp(physical_top, physical_bottom - 1)
        } else {
            projected_base_row
        };
        let rect_left = projected_rect.left as isize;
        let rect_right = projected_rect.right as isize;
        let clip_left = screen.clip.x as isize;
        let clip_right = screen.clip.x.saturating_add(screen.clip.width) as isize;
        let physical_min = (rect_left + isize::from(layout.border.left > 0.0))
            .max(clip_left)
            .max(0);
        let physical_max = (rect_right - isize::from(layout.border.right > 0.0))
            .min(clip_right)
            .min(screen.cols as isize);
        let line_min = (((rect.x + origin_x + metrics.inline_min_coord / scale)
            / CHAR_WIDTH_PX as f32)
            .round() as isize)
            .max(physical_min);
        let line_max = (((rect.x + origin_x + metrics.inline_max_coord / scale)
            / CHAR_WIDTH_PX as f32)
            .round() as isize)
            .min(rect_right)
            .min(screen.cols as isize)
            .min(physical_max);
        let mut natural_col = first_item_offset
            .map_or(line_min, |offset| {
                ((rect.x + origin_x + offset / scale) / CHAR_WIDTH_PX as f32).round() as isize
            })
            .max(physical_min);
        if previous_line.is_none() {
            let ceil_col = first_item_offset
                .map_or(
                    ((rect.x + origin_x + metrics.inline_min_coord / scale)
                        / CHAR_WIDTH_PX as f32)
                        .ceil() as isize,
                    |offset| {
                        ((rect.x + origin_x + offset / scale) / CHAR_WIDTH_PX as f32).ceil()
                            as isize
                    },
                )
                .max(physical_min);
            if ceil_col > natural_col
                && natural_col > 0
                && css_base_row >= 0
                && css_base_row < screen.rows.saturating_sub(1) as isize
                && natural_col < screen.cols as isize
            {
                let prev = &screen.cells
                    [css_base_row as usize * usize::from(screen.cols) + (natural_col - 1) as usize];
                if prev.symbol != ' ' && prev.border_directions == 0 {
                    natural_col = ceil_col;
                }
            }
        }
        let mut seen_clusters = HashSet::new();
        let mut clusters = Vec::new();
        for item in items {
            match item {
                PositionedLayoutItem::GlyphRun(glyph_run) => {
                    for cluster in glyph_run.run().visual_clusters() {
                        let range = cluster.text_range();
                        let base_offset = range.start as u32;
                        let Some(text) = inline.text.get(range.clone()) else {
                            continue;
                        };
                        if !seen_clusters.insert(range) {
                            continue;
                        }
                        let brush_node = cluster.style().brush.id;
                        let color =
                            parse_color(&document.resolved_style_value(brush_node, "color"))
                                .unwrap_or(Color::Rgb {
                                    r: 220,
                                    g: 230,
                                    b: 243,
                                });
                        let background = parse_color(
                            &document.resolved_style_value(brush_node, "background-color"),
                        );
                        let link = nearest_link_ancestor(document, brush_node);
                        let control = nearest_control_ancestor(document, brush_node);
                        let (bold, italic) = resolved_text_emphasis(document, brush_node);
                        clusters.push((
                            text.to_owned(),
                            color,
                            background,
                            link,
                            control,
                            bold,
                            italic,
                            terminal_cluster_width(text, cluster.advance(), scale),
                            base_offset,
                        ));
                    }
                }
                PositionedLayoutItem::InlineBox(inline_box)
                    if inline_box.kind == parley::InlineBoxKind::InFlow =>
                {
                    let node_id = NodeId::from_u64(inline_box.id);
                    let Some(_) = document.get_node(node_id) else {
                        continue;
                    };
                    let text = "\u{fffc}";
                    let color =
                        parse_color(&document.resolved_style_value(node_id, "color")).unwrap_or(
                            Color::Rgb {
                                r: 220,
                                g: 230,
                                b: 243,
                            },
                        );
                    let background =
                        parse_color(&document.resolved_style_value(node_id, "background-color"));
                    let link = nearest_link_ancestor(document, node_id);
                    let control = nearest_control_ancestor(document, node_id);
                    let (bold, italic) = resolved_text_emphasis(document, node_id);
                    let base_offset = inline
                        .layout
                        .inline_boxes()
                        .find(|candidate| candidate.id == inline_box.id)
                        .map(|candidate| candidate.index as u32)
                        .unwrap_or_default();
                    let width = if inline_box.width.abs() <= f32::EPSILON {
                        0
                    } else {
                        terminal_cluster_width(text, inline_box.width, scale)
                    };
                    clusters.push((
                        text.to_owned(),
                        color,
                        background,
                        link,
                        control,
                        bold,
                        italic,
                        width,
                        base_offset,
                    ));
                }
                PositionedLayoutItem::InlineBox(_) => {}
            }
        }
        if clusters.is_empty() {
            let (row, col) = next_inline_flow_position(
                previous_line,
                css_base_row,
                natural_col,
                line_min,
                line_max,
                left_aligned,
            );
            previous_line = Some(InlineFlowCursor {
                row,
                col,
                line_min,
                line_max,
                break_reason: line.break_reason(),
                left_aligned,
            });
            continue;
        }

        let (mut row, mut col) = next_inline_flow_position(
            previous_line,
            css_base_row,
            natural_col,
            line_min,
            line_max,
            left_aligned,
        );
        let mut index = 0;
        while index < clusters.len() {
            let is_space = clusters[index].0.chars().all(char::is_whitespace);
            if is_space {
                let (text, color, background, link, control, bold, italic, width, base_offset) =
                    &clusters[index];
                let next_word_width: isize = clusters[index + 1..]
                    .iter()
                    .take_while(|cluster| !cluster.0.chars().all(char::is_whitespace))
                    .map(|cluster| cluster.7)
                    .sum();
                let next_word_wraps = next_word_width > 0
                    && col + *width > line_min
                    && col + *width + next_word_width > line_max;
                let has_more_words = clusters[index + 1..]
                    .iter()
                    .any(|cluster| !cluster.0.chars().all(char::is_whitespace));
                let selectable = col > line_min && has_more_words && !next_word_wraps;
                if col < line_max {
                    draw_inline_run_text(
                        screen,
                        text,
                        col,
                        row,
                        *color,
                        *background,
                        *bold,
                        *italic,
                        *link,
                        *control,
                        focused,
                        rect,
                        selectable.then_some(DomTextPoint {
                            dom_order,
                            char_offset: *base_offset,
                            node_id: Some(node_id),
                        }),
                    );
                    col += *width;
                }
                index += 1;
                continue;
            }

            let mut word_end = index + 1;
            let mut word_width = clusters[index].7;
            while word_end < clusters.len()
                && !clusters[word_end].0.chars().all(char::is_whitespace)
            {
                word_width += clusters[word_end].7;
                word_end += 1;
            }
            if col > line_min && col + word_width > line_max {
                row += 1;
                col = line_min;
            }
            let word_overflows_line = word_width > line_max.saturating_sub(line_min);
            let word_rect = if word_overflows_line {
                let last_cell = (col + word_width).min(clip_right).min(screen.cols as isize);
                let required_width = last_cell as f32 * CHAR_WIDTH_PX as f32 - rect.x;
                BoxRect {
                    width: rect.width.max(required_width),
                    ..rect
                }
            } else {
                rect
            };
            for (text, color, background, link, control, bold, italic, width, base_offset) in
                &clusters[index..word_end]
            {
                if *width > 0 && col + *width > line_max && col > line_min && !word_overflows_line {
                    row += 1;
                    col = line_min;
                }
                let word_start_col = col;
                if row >= clip_top && row < clip_bottom && row < screen.rows.saturating_sub(1) as isize {
                    draw_inline_run_text(
                        screen,
                        text,
                        col,
                        row,
                        *color,
                        *background,
                        *bold,
                        *italic,
                        *link,
                        *control,
                        focused,
                        word_rect,
                        Some(DomTextPoint {
                            dom_order,
                            char_offset: *base_offset,
                            node_id: Some(node_id),
                        }),
                    );
                    if *width > 0 && !text.contains('\u{fffc}') {
                        screen.record_text_line_box(
                            row,
                            dom_order,
                            word_start_col,
                            word_start_col + *width,
                            physical_min,
                            physical_max,
                        );
                    }
                }
                col += *width;
            }
            index = word_end;
        }
        previous_line = Some(InlineFlowCursor {
            row,
            col,
            line_min,
            line_max,
            break_reason: line.break_reason(),
            left_aligned,
        });
    }
    true
}

fn terminal_cluster_width(text: &str, advance: f32, scale: f32) -> isize {
    if text.contains('\u{fffc}') {
        return (advance / scale / CHAR_WIDTH_PX as f32).round().max(1.0) as isize;
    }
    text.graphemes(true)
        .map(|grapheme| UnicodeWidthStr::width(grapheme) as isize)
        .sum()
}

fn resolved_text_emphasis(document: &BaseDocument, node_id: NodeId) -> (bool, bool) {
    let bold = is_bold_font_weight(&document.resolved_style_value(node_id, "font-weight"));
    let italic = is_italic_font_style(&document.resolved_style_value(node_id, "font-style"));
    (bold, italic)
}

fn is_bold_font_weight(value: &str) -> bool {
    match value.trim().to_ascii_lowercase().as_str() {
        "bold" | "bolder" => true,
        "normal" | "lighter" => false,
        value => value.parse::<f32>().is_ok_and(|weight| weight >= 600.0),
    }
}

fn is_italic_font_style(value: &str) -> bool {
    let value = value.trim().to_ascii_lowercase();
    value == "italic" || value.starts_with("oblique")
}

fn nearest_link_ancestor(document: &BaseDocument, node_id: NodeId) -> Option<NodeId> {
    let mut current = Some(node_id);
    while let Some(id) = current {
        let node = document.get_node(id)?;
        if node.element_data().is_some_and(|element| element.is_link()) {
            return Some(id);
        }
        current = node.parent;
    }
    None
}

fn nearest_control_ancestor(document: &BaseDocument, node_id: NodeId) -> Option<NodeId> {
    let mut current = Some(node_id);
    while let Some(id) = current {
        if crate::forms::classify_control(document, id).is_some() {
            return Some(id);
        }
        current = document.get_node(id)?.parent;
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn draw_inline_run_text(
    screen: &mut Screen,
    text: &str,
    mut col: isize,
    row: isize,
    foreground: Color,
    background: Option<Color>,
    bold: bool,
    italic: bool,
    link: Option<NodeId>,
    control: Option<NodeId>,
    focused: Option<NodeId>,
    rect: BoxRect,
    base_point: Option<DomTextPoint>,
) {
    if row < 0 || row >= screen.rows.saturating_sub(1) as isize {
        return;
    }
    let row = row as u16;
    let min_col = (rect.x / CHAR_WIDTH_PX as f32).floor() as isize;
    let max_col = ((rect.x + rect.width) / CHAR_WIDTH_PX as f32).ceil() as isize;
    for (rel_byte, grapheme) in text.grapheme_indices(true) {
        if grapheme.contains('\u{fffc}') || grapheme.chars().any(char::is_control) {
            continue;
        }
        let point = base_point.map(|base| DomTextPoint {
            dom_order: base.dom_order,
            char_offset: base.char_offset.saturating_add(rel_byte as u32),
            node_id: base.node_id,
        });
        let width = UnicodeWidthStr::width(grapheme);
        if width == 0 {
            if col > min_col {
                let target = (col - 1).clamp(0, i16::MAX as isize) as u16;
                append_grapheme_tail(screen, target, row, grapheme);
            } else {
                write_styled_text_cell(
                    screen,
                    col.clamp(0, i16::MAX as isize) as u16,
                    row,
                    grapheme,
                    foreground,
                    background,
                    bold,
                    italic,
                    link,
                    control,
                    focused,
                    point,
                );
            }
            continue;
        }
        if col >= min_col && col + width as isize <= max_col {
            write_styled_text_cell(
                screen,
                col.clamp(0, i16::MAX as isize) as u16,
                row,
                grapheme,
                foreground,
                background,
                bold,
                italic,
                link,
                control,
                focused,
                point,
            );
        }
        col += width as isize;
    }
}

#[derive(Clone)]
struct TextRun {
    text: String,
    color: Color,
    background: Option<Color>,
    bold: bool,
    italic: bool,
    link: Option<NodeId>,
    control: Option<NodeId>,
    line_break: bool,
}

fn inline_runs(document: &BaseDocument, node_id: NodeId) -> Vec<TextRun> {
    let mut runs = Vec::new();
    if let Some(node) = document.get_node(node_id) {
        let inherited_link = node
            .element_data()
            .filter(|element| element.is_link())
            .map(|_| node_id);
        let inherited_control = crate::forms::classify_control(document, node_id).map(|_| node_id);
        for child_id in node.children.iter().copied() {
            collect_inline_runs(document, child_id, inherited_link, inherited_control, &mut runs);
        }
    }
    runs
}

fn collect_inline_runs(
    document: &BaseDocument,
    node_id: NodeId,
    inherited_link: Option<NodeId>,
    inherited_control: Option<NodeId>,
    runs: &mut Vec<TextRun>,
) {
    let Some(node) = document.get_node(node_id) else {
        return;
    };
    if let Some(text) = node.text_data() {
        let style_node = node.parent;
        let color = style_node
            .map(|style_node| document.resolved_style_value(style_node, "color"))
            .and_then(|value| parse_color(&value))
            .unwrap_or(Color::Rgb {
                r: 220,
                g: 230,
                b: 243,
            });
        let background = style_node
            .map(|style_node| document.resolved_style_value(style_node, "background-color"))
            .and_then(|value| parse_color(&value));
        let (bold, italic) = style_node
            .map(|style_node| resolved_text_emphasis(document, style_node))
            .unwrap_or((false, false));
        runs.push(TextRun {
            text: text.content.clone(),
            color,
            background,
            bold,
            italic,
            link: inherited_link,
            control: inherited_control,
            line_break: false,
        });
        return;
    }

    let Some(element) = node.element_data() else {
        return;
    };
    let display = document.resolved_style_value(node_id, "display");
    if element.name.local.to_string() == "br" {
        let (bold, italic) = resolved_text_emphasis(document, node_id);
        runs.push(TextRun {
            text: "\n".to_string(),
            color: parse_color(&document.resolved_style_value(node_id, "color")).unwrap_or(
                Color::Rgb {
                    r: 220,
                    g: 230,
                    b: 243,
                },
            ),
            background: parse_color(&document.resolved_style_value(node_id, "background-color")),
            bold,
            italic,
            link: inherited_link,
            control: inherited_control,
            line_break: true,
        });
        return;
    }
    if display != "inline" && display != "inline flow" {
        return;
    }
    let link = if element.is_link() {
        Some(node_id)
    } else {
        inherited_link
    };
    let control = if crate::forms::classify_control(document, node_id).is_some() {
        Some(node_id)
    } else {
        inherited_control
    };
    let color =
        parse_color(&document.resolved_style_value(node_id, "color")).unwrap_or(Color::Rgb {
            r: 220,
            g: 230,
            b: 243,
        });
    let background = parse_color(&document.resolved_style_value(node_id, "background-color"));
    let children = node.children.iter().copied().collect::<Vec<_>>();
    for child_id in children {
        let before = runs.len();
        collect_inline_runs(document, child_id, link, control, runs);
        for run in &mut runs[before..] {
            if run.color
                == (Color::Rgb {
                    r: 220,
                    g: 230,
                    b: 243,
                })
            {
                run.color = color;
            }
            if run.background.is_none() {
                run.background = background;
            }
        }
    }
}

#[cfg(test)]
fn draw_text_runs(
    document: &BaseDocument,
    node_id: NodeId,
    rect: BoxRect,
    runs: &[TextRun],
    fallback: &str,
    pos: (f32, isize),
    screen: &mut Screen,
) {
    draw_text_runs_with_order(document, node_id, rect, runs, fallback, pos, None, screen);
}

#[allow(clippy::too_many_arguments)]
fn draw_text_runs_with_order(
    document: &BaseDocument,
    node_id: NodeId,
    rect: BoxRect,
    runs: &[TextRun],
    fallback: &str,
    (mut col, mut row): (f32, isize),
    explicit_dom_order: Option<u32>,
    screen: &mut Screen,
) {
    let layout = document.get_node(node_id).unwrap().final_layout();
    let width = (layout.content_box_width() / CHAR_WIDTH_PX as f32)
        .floor()
        .max(1.0) as usize;
    let left = col as usize;
    let right = left.saturating_add(width);
    let focused = document.get_focussed_node_id();
    let dom_order =
        explicit_dom_order.unwrap_or_else(|| screen.allocate_fallback_dom_order());
    let runs = if runs.is_empty() {
        let (bold, italic) = resolved_text_emphasis(document, node_id);
        vec![TextRun {
            text: fallback.to_string(),
            color: parse_color(&document.resolved_style_value(node_id, "color")).unwrap_or(
                Color::Rgb {
                    r: 220,
                    g: 230,
                    b: 243,
                },
            ),
            background: parse_color(&document.resolved_style_value(node_id, "background-color")),
            bold,
            italic,
            link: None,
            control: crate::forms::classify_control(document, node_id).map(|_| node_id),
            line_break: false,
        }]
    } else {
        runs.to_vec()
    };
    #[derive(Clone, Copy)]
    struct Glyph<'a> {
        grapheme: &'a str,
        foreground: Color,
        background: Option<Color>,
        bold: bool,
        italic: bool,
        link: Option<NodeId>,
        control: Option<NodeId>,
        line_break: bool,
    }
    let mut glyphs = Vec::new();
    let mut pending_space = false;
    for run in &runs {
        if run.line_break {
            glyphs.push(Glyph {
                grapheme: "",
                foreground: run.color,
                background: run.background,
                bold: run.bold,
                italic: run.italic,
                link: run.link,
                control: run.control,
                line_break: true,
            });
            pending_space = false;
            continue;
        }
        for grapheme in run.text.graphemes(true) {
            if grapheme.chars().all(char::is_whitespace) {
                pending_space = true;
                continue;
            }
            if pending_space
                && glyphs
                    .last()
                    .is_some_and(|previous: &Glyph| !previous.line_break)
            {
                glyphs.push(Glyph {
                    grapheme: " ",
                    foreground: run.color,
                    background: run.background,
                    bold: run.bold,
                    italic: run.italic,
                    link: run.link,
                    control: run.control,
                    line_break: false,
                });
            }
            glyphs.push(Glyph {
                grapheme,
                foreground: run.color,
                background: run.background,
                bold: run.bold,
                italic: run.italic,
                link: run.link,
                control: run.control,
                line_break: false,
            });
            pending_space = false;
        }
    }
    let mut index = 0;
    let mut overflowing_word = false;
    while index < glyphs.len() {
        let glyph = glyphs[index];
        if glyph.line_break {
            row += 1;
            col = left as f32;
            overflowing_word = false;
            index += 1;
            continue;
        }
        if glyph.grapheme == " " {
            let next_word_width = glyphs[index + 1..]
                .iter()
                .take_while(|next| !next.line_break && next.grapheme != " ")
                .map(|next| UnicodeWidthStr::width(next.grapheme))
                .sum::<usize>();
            if col > left as f32 && col as usize + 1 + next_word_width > right {
                row += 1;
                col = left as f32;
            } else if col > left as f32 {
                let text_point = (next_word_width > 0).then_some(DomTextPoint {
                    dom_order,
                    char_offset: index as u32,
                    node_id: Some(node_id),
                });
                write_styled_text_cell(
                    screen,
                    col as u16,
                    row as u16,
                    glyph.grapheme,
                    glyph.foreground,
                    glyph.background,
                    glyph.bold,
                    glyph.italic,
                    glyph.link,
                    glyph.control,
                    focused,
                    text_point,
                );
                col += 1.0;
            }
            overflowing_word = false;
            index += 1;
            continue;
        }
        let at_word_start =
            index == 0 || glyphs[index - 1].line_break || glyphs[index - 1].grapheme == " ";
        if at_word_start {
            let word_width = glyphs[index..]
                .iter()
                .take_while(|next| !next.line_break && next.grapheme != " ")
                .map(|next| UnicodeWidthStr::width(next.grapheme))
                .sum::<usize>();
            if col > left as f32 && col as usize + word_width > right {
                row += 1;
                col = left as f32;
            }
            overflowing_word = word_width > width;
        }
        let grapheme_width = UnicodeWidthStr::width(glyph.grapheme);
        if grapheme_width == 0 {
            if col > left as f32 {
                let target = (col as usize).saturating_sub(1) as u16;
                append_grapheme_tail(screen, target, row as u16, glyph.grapheme);
            } else {
                write_styled_text_cell(
                    screen,
                    col as u16,
                    row as u16,
                    glyph.grapheme,
                    glyph.foreground,
                    glyph.background,
                    glyph.bold,
                    glyph.italic,
                    glyph.link,
                    glyph.control,
                    focused,
                    Some(DomTextPoint {
                        dom_order,
                        char_offset: index as u32,
                        node_id: Some(node_id),
                    }),
                );
            }
            index += 1;
            continue;
        }
        if col as usize + grapheme_width > right && col > left as f32 && !overflowing_word {
            row += 1;
            col = left as f32;
        }
        let start_col = col as isize;
        write_styled_text_cell(
            screen,
            col as u16,
            row as u16,
            glyph.grapheme,
            glyph.foreground,
            glyph.background,
            glyph.bold,
            glyph.italic,
            glyph.link,
            glyph.control,
            focused,
            Some(DomTextPoint {
                dom_order,
                char_offset: index as u32,
                node_id: Some(node_id),
            }),
        );
        screen.record_text_line_box(
            row,
            dom_order,
            start_col,
            start_col + grapheme_width as isize,
            left as isize,
            right as isize,
        );
        col += grapheme_width as f32;
        let ends_word = index + 1 == glyphs.len()
            || glyphs[index + 1].line_break
            || glyphs[index + 1].grapheme == " ";
        index += 1;
        if ends_word {
            overflowing_word = false;
        }
    }
    let _ = rect;
}

#[allow(clippy::too_many_arguments)]
fn write_styled_text_cell(
    screen: &mut Screen,
    col: u16,
    row: u16,
    grapheme: &str,
    foreground: Color,
    background: Option<Color>,
    bold: bool,
    italic: bool,
    link: Option<NodeId>,
    control: Option<NodeId>,
    focused: Option<NodeId>,
    text_point: Option<DomTextPoint>,
) {
    let is_focused = link.is_some() && link == focused;
    let foreground = if is_focused {
        Color::Rgb {
            r: 255,
            g: 255,
            b: 255,
        }
    } else {
        foreground
    };
    let background = if is_focused {
        Some(Color::Rgb {
            r: 49,
            g: 72,
            b: 105,
        })
    } else {
        background
    };
    let text_meta = text_point.map(|point| TextCellMeta { point });
    write_grapheme_cell(
        screen,
        col,
        row,
        grapheme,
        foreground,
        background,
        bold,
        italic,
        link,
        text_meta,
    );
    if let Some(ctrl) = control {
        let width = UnicodeWidthStr::width(grapheme);
        if let Some(cell) = get_cell_mut(screen, col, row) {
            cell.control = Some(ctrl);
        }
        if width > 1
            && let Some(next_col) = col.checked_add(1)
            && let Some(cell) = get_cell_mut(screen, next_col, row)
            && cell.continuation
        {
            cell.control = Some(ctrl);
        }
    }
}

fn draw_image(
    node: &Node,
    css_rect: BoxRect,
    paint_rect: BoxRect,
    raster: Option<&RasterImageData>,
    screen: &mut Screen,
) {
    if let Some(raster) = raster {
        draw_raster_image(paint_rect, raster, screen);
        return;
    }
    let alt = node
        .element_data()
        .and_then(|element| element.attr(blitz_dom::local_name!("alt")))
        .filter(|alt| !alt.trim().is_empty())
        .map(|alt| format!("[image: {alt}]"))
        .unwrap_or_else(|| "[image unavailable]".to_string());
    let layout = node.final_layout();
    let content_width = layout.content_box_width().max(0.0);
    let content_height = layout.content_box_height().max(0.0);
    if content_width <= 0.0 || content_height <= 0.0 {
        return;
    }

    let content_left = css_rect.x + layout.border.left + layout.padding.left;
    let content_right = content_left + content_width;
    let content_top = css_rect.y + layout.border.top + layout.padding.top;
    let content_bottom = content_top + content_height;
    let mut first_row = nearest_cell_row(content_top);
    let mut last_row = nearest_cell_row(content_bottom);
    if last_row <= first_row {
        first_row = (content_top + content_height * 0.5).div_euclid(LINE_HEIGHT_PX as f32) as isize;
        last_row = first_row + 1;
    }
    let outer_first_row = nearest_cell_row(paint_rect.y);
    let outer_last_row = nearest_cell_row(paint_rect.y + paint_rect.height);
    first_row = first_row.max(outer_first_row);
    last_row = last_row
        .min(outer_last_row)
        .min(screen.clip.y.saturating_add(screen.clip.height) as isize)
        .min(screen.rows.saturating_sub(1) as isize);

    draw_image_fallback_text(
        &alt,
        (content_left / CHAR_WIDTH_PX as f32).ceil() as isize,
        (content_right / CHAR_WIDTH_PX as f32).ceil() as isize,
        first_row,
        last_row,
        screen,
    );
}

fn nearest_cell_row(y: f32) -> isize {
    (y / LINE_HEIGHT_PX as f32 + 0.5).floor() as isize
}

fn draw_image_fallback_text(
    text: &str,
    first_col: isize,
    last_col: isize,
    first_row: isize,
    last_row: isize,
    screen: &mut Screen,
) {
    if first_col >= last_col || first_row >= last_row {
        return;
    }
    let line_width = last_col - first_col;
    let mut col = first_col;
    let mut row = first_row;
    for word in text.split_whitespace() {
        let word_width = UnicodeWidthStr::width(word) as isize;
        if col > first_col && col + word_width > last_col {
            row += 1;
            col = first_col;
        }
        for grapheme in word.graphemes(true) {
            let grapheme_width = UnicodeWidthStr::width(grapheme) as isize;
            if grapheme_width == 0 {
                if col > first_col {
                    if let (Ok(cell_col), Ok(cell_row)) =
                        (u16::try_from(col - 1), u16::try_from(row))
                    {
                        append_grapheme_tail(screen, cell_col, cell_row, grapheme);
                    }
                } else if let (Ok(cell_col), Ok(cell_row)) =
                    (u16::try_from(col), u16::try_from(row))
                {
                    write_grapheme_cell(
                        screen,
                        cell_col,
                        cell_row,
                        grapheme,
                        Color::White,
                        None,
                        false,
                        false,
                        None,
                        None,
                    );
                    if let Some(cell) = get_cell_mut(screen, cell_col, cell_row) {
                        cell.image = true;
                    }
                }
                continue;
            }
            if grapheme_width > line_width {
                continue;
            }
            if col + grapheme_width > last_col {
                row += 1;
                col = first_col;
            }
            if row >= last_row {
                return;
            }
            let Ok(cell_col) = u16::try_from(col) else {
                col += grapheme_width;
                continue;
            };
            let Ok(cell_row) = u16::try_from(row) else {
                col += grapheme_width;
                continue;
            };
            if !cell_is_visible(screen, cell_col, cell_row)
                || (grapheme_width == 2
                    && !cell_is_visible(screen, cell_col.saturating_add(1), cell_row))
            {
                col += grapheme_width;
                continue;
            }
            write_grapheme_cell(
                screen,
                cell_col,
                cell_row,
                grapheme,
                Color::White,
                None,
                false,
                false,
                None,
                None,
            );
            for offset in 0..grapheme_width {
                if let Some(cell) = get_cell_mut(screen, cell_col + offset as u16, cell_row) {
                    cell.image = true;
                }
            }
            col += grapheme_width;
        }
        if row >= last_row {
            return;
        }
        if col < last_col {
            if let (Ok(cell_col), Ok(cell_row)) = (u16::try_from(col), u16::try_from(row)) {
                write_text_cell(screen, cell_col, cell_row, ' ', Color::White, None);
                if let Some(cell) = get_cell_mut(screen, cell_col, cell_row) {
                    cell.image = true;
                }
            }
            col += 1;
        }
    }
}

fn cell_is_visible(screen: &Screen, col: u16, row: u16) -> bool {
    col < screen.cols && row < screen.rows.saturating_sub(1) && screen.clip.contains(col, row)
}

fn scrolled_node_box_rect(
    document: &BaseDocument,
    node_id: NodeId,
    is_fixed: bool,
    screen: &Screen,
    cache: &mut RenderCache,
) -> Option<BoxRect> {
    let node = document.get_node(node_id)?;
    let (mut x, mut y) = cache.layout_position(document, node_id)?;
    if !is_fixed {
        x -= document.viewport_scroll().x as f32;
        y -= screen.page_scroll_y as f32;
    }
    let size = node.final_layout().size;
    Some(BoxRect {
        x,
        y,
        width: size.width,
        height: size.height,
    })
}

fn set_control_in_rect(screen: &mut Screen, rect: BoxRect, control: Option<NodeId>) {
    let Some(visible) = ProjectedCellBox::from_css_rect(rect).to_visible_cell_rect(screen) else {
        return;
    };
    let clipped = visible.intersect(screen.clip).intersect(screen.overflow_clip);
    if clipped.width == 0 || clipped.height == 0 {
        return;
    }
    for row in clipped.y..clipped.y.saturating_add(clipped.height) {
        for col in clipped.x..clipped.x.saturating_add(clipped.width) {
            if let Some(cell) = get_cell_mut(screen, col, row) {
                cell.control = control;
            }
        }
    }
}

fn control_border_drawn(document: &BaseDocument, node_id: NodeId, edge: &str) -> bool {
    pixel_value(&document.resolved_style_value(node_id, &format!("border-{edge}-width"))) > 0.0
        && parse_border_color(
            &document.resolved_style_value(node_id, &format!("border-{edge}-color")),
        )
        .is_ok_and(|c| c.is_some())
}

fn inset_axis_for_borders(start: i32, end: i32, draw_start: bool, draw_end: bool) -> (i32, i32) {
    let span = end - start;
    if span >= 3 {
        (start + i32::from(draw_start), end - i32::from(draw_end))
    } else if span == 2 && (draw_start || draw_end) {
        if draw_start {
            (start + 1, end)
        } else {
            (start, end - 1)
        }
    } else {
        (start, end)
    }
}

fn control_inner_cell_rect(
    document: &BaseDocument,
    node_id: NodeId,
    kind: crate::forms::ControlKind,
    paint_rect: BoxRect,
    screen: &Screen,
) -> Option<CellRect> {
    let projected = ProjectedCellBox::from_css_rect(paint_rect);
    let draw_left = projected.right > projected.left && control_border_drawn(document, node_id, "left");
    let draw_right = projected.right > projected.left && control_border_drawn(document, node_id, "right");
    let draw_top = projected.bottom > projected.top && control_border_drawn(document, node_id, "top");
    let draw_bottom = projected.bottom > projected.top && control_border_drawn(document, node_id, "bottom");

    let (mut inner_left, mut inner_right) =
        inset_axis_for_borders(projected.left, projected.right, draw_left, draw_right);
    let (inner_top, inner_bottom) =
        inset_axis_for_borders(projected.top, projected.bottom, draw_top, draw_bottom);

    if matches!(
        kind,
        crate::forms::ControlKind::TextInput { .. } | crate::forms::ControlKind::Select
    ) && let Some(layout) = document.get_node(node_id).map(|n| n.final_layout())
    {
        let pad_l = (layout.padding.left / CHAR_WIDTH_PX as f32).floor().max(0.0) as i32;
        let pad_r = (layout.padding.right / CHAR_WIDTH_PX as f32).floor().max(0.0) as i32;
        let span = inner_right - inner_left;
        if pad_l + pad_r < span.saturating_sub(3) {
            inner_left += pad_l;
            inner_right -= pad_r;
        } else if pad_l < span.saturating_sub(3) {
            inner_left += pad_l;
        }
    }

    let max_cols = i32::from(screen.content_cols);
    let max_rows = i32::from(screen.rows.saturating_sub(1));
    let left = inner_left.clamp(0, max_cols);
    let right = inner_right.clamp(left, max_cols);
    let top = inner_top.clamp(0, max_rows);
    let bottom = inner_bottom.clamp(top, max_rows);
    let rect = (right > left && bottom > top).then_some(CellRect {
        x: left as u16,
        y: top as u16,
        width: (right - left) as u16,
        height: (bottom - top) as u16,
    })?;
    let clipped = rect.intersect(screen.clip).intersect(screen.overflow_clip);
    (clipped.width > 0 && clipped.height > 0).then_some(clipped)
}

fn contrasting_ink(bg: Color) -> Color {
    let [r, g, b] = rgb_channels(bg);
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if luma > 140.0 {
        Color::Rgb { r: 20, g: 24, b: 32 }
    } else {
        Color::Rgb {
            r: 230,
            g: 236,
            b: 244,
        }
    }
}

fn muted_ink(bg: Color) -> Color {
    let [r, g, b] = rgb_channels(bg);
    let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    if luma > 140.0 {
        Color::Rgb {
            r: 105,
            g: 112,
            b: 124,
        }
    } else {
        Color::Rgb {
            r: 135,
            g: 145,
            b: 162,
        }
    }
}

fn fill_form_rect(
    screen: &mut Screen,
    rect: CellRect,
    fg: Color,
    bg: Color,
    control: Option<NodeId>,
) {
    for row in rect.y..rect.y.saturating_add(rect.height) {
        for col in rect.x..rect.x.saturating_add(rect.width) {
            write_text_cell(screen, col, row, ' ', fg, Some(bg));
            if let Some(cell) = get_cell_mut(screen, col, row) {
                cell.control = control;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_single_line_form_text(
    screen: &mut Screen,
    col: u16,
    row: u16,
    width: u16,
    text: &str,
    fg: Color,
    bg: Color,
    bold: bool,
    caret_byte_in_line: Option<usize>,
    control: Option<NodeId>,
) {
    draw_single_line_form_text_with_offsets(
        screen,
        col,
        row,
        width,
        text,
        fg,
        bg,
        bold,
        caret_byte_in_line,
        control,
        None,
        true,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_single_line_form_text_with_offsets(
    screen: &mut Screen,
    col: u16,
    row: u16,
    width: u16,
    text: &str,
    fg: Color,
    bg: Color,
    bold: bool,
    caret_byte_in_line: Option<usize>,
    control: Option<NodeId>,
    source_byte_start: Option<usize>,
    horizontal_scroll: bool,
) {
    let max_cols = usize::from(width);
    if max_cols == 0 {
        return;
    }

    let mut glyphs: Vec<(usize, &str, usize)> = Vec::new();
    let mut byte_pos = 0usize;
    let mut total_w = 0usize;
    let mut caret_display_col = 0usize;
    let mut found_caret = false;

    for g in text.graphemes(true) {
        let w = UnicodeWidthStr::width(g);
        if let Some(caret_b) = caret_byte_in_line
            && !found_caret
            && caret_b <= byte_pos
        {
            caret_display_col = total_w;
            found_caret = true;
        }
        glyphs.push((byte_pos, g, w));
        total_w += w;
        byte_pos += g.len();
    }
    if caret_byte_in_line.is_some() && !found_caret {
        caret_display_col = total_w;
    }

    let scroll_cols = if horizontal_scroll
        && caret_byte_in_line.is_some()
        && caret_display_col >= max_cols
    {
        caret_display_col + 1 - max_cols
    } else {
        0
    };
    let line_end_byte = source_byte_start.map(|start| start + text.len());

    for offset in 0..width {
        let x = col.saturating_add(offset);
        write_text_cell(screen, x, row, ' ', fg, Some(bg));
        if let Some(cell) = get_cell_mut(screen, x, row) {
            cell.control = control;
            cell.textarea_byte_offset = line_end_byte;
        }
    }

    let mut running_col = 0usize;
    for (byte_offset, g, w) in glyphs {
        if w == 0 {
            continue;
        }
        let end_col = running_col + w;
        if end_col <= scroll_cols {
            running_col = end_col;
            continue;
        }
        let local_col = running_col.saturating_sub(scroll_cols);
        if local_col + w > max_cols {
            break;
        }
        let x = col.saturating_add(local_col as u16);
        write_grapheme_cell(screen, x, row, g, fg, Some(bg), bold, false, None, None);
        for wide_offset in 0..w {
            if let Some(cell) = get_cell_mut(screen, x.saturating_add(wide_offset as u16), row) {
                cell.control = control;
                cell.textarea_byte_offset = source_byte_start.map(|start| {
                    start
                        + byte_offset
                        + usize::from(wide_offset.saturating_mul(2) >= w) * g.len()
                });
            }
        }
        running_col = end_col;
    }

    if caret_byte_in_line.is_some() {
        let visible_caret_col = caret_display_col
            .saturating_sub(scroll_cols)
            .min(max_cols.saturating_sub(1));
        let cx = col.saturating_add(visible_caret_col as u16);
        if let Some(cell) = get_cell_mut(screen, cx, row) {
            cell.background = Color::Rgb {
                r: 77,
                g: 144,
                b: 254,
            };
            cell.foreground = Color::Rgb {
                r: 255,
                g: 255,
                b: 255,
            };
            if let Some(source_byte_start) = source_byte_start {
                cell.textarea_byte_offset =
                    Some(source_byte_start + caret_byte_in_line.unwrap_or_default());
            }
        }
    }
}

fn draw_form_control_contents(
    document: &BaseDocument,
    node_id: NodeId,
    kind: crate::forms::ControlKind,
    paint_rect: BoxRect,
    screen: &mut Screen,
) {
    let Some(inner) = control_inner_cell_rect(document, node_id, kind, paint_rect, screen) else {
        return;
    };
    let focused = document.get_focussed_node_id() == Some(node_id);
    let disabled = crate::forms::is_control_disabled(document, node_id);
    let base_bg = parse_color(&document.resolved_style_value(node_id, "background-color"))
        .unwrap_or_else(|| cell_background(screen, inner.x, inner.y));
    let mut fg = parse_color(&document.resolved_style_value(node_id, "color"))
        .filter(|&c| rgb_channels(c) != rgb_channels(base_bg))
        .unwrap_or_else(|| contrasting_ink(base_bg));
    if disabled {
        fg = muted_ink(base_bg);
    }

    let focus_bg = Color::Rgb {
        r: 34,
        g: 74,
        b: 138,
    };
    let focus_fg = Color::Rgb {
        r: 255,
        g: 255,
        b: 255,
    };

    match kind {
        crate::forms::ControlKind::Checkbox => {
            let checked = crate::forms::checkbox_checked(document, node_id);
            let label = if checked { "[x]" } else { "[ ]" };
            let (cfg, cbg) = if focused {
                (focus_fg, focus_bg)
            } else {
                (fg, base_bg)
            };
            draw_single_line_form_text(
                screen,
                inner.x,
                inner.y,
                inner.width,
                label,
                cfg,
                cbg,
                checked || focused,
                None,
                Some(node_id),
            );
        }
        crate::forms::ControlKind::Radio => {
            let checked = crate::forms::checkbox_checked(document, node_id);
            let label = if checked { "(o)" } else { "( )" };
            let (cfg, cbg) = if focused {
                (focus_fg, focus_bg)
            } else {
                (fg, base_bg)
            };
            draw_single_line_form_text(
                screen,
                inner.x,
                inner.y,
                inner.width,
                label,
                cfg,
                cbg,
                checked || focused,
                None,
                Some(node_id),
            );
        }
        crate::forms::ControlKind::Select => {
            let mut label = crate::forms::select_display_label(document, node_id);
            let max_text_cols = usize::from(inner.width.saturating_sub(2));
            let truncated = truncate_cells(&label, max_text_cols);
            label = format!("{truncated: <width$}▾", width = max_text_cols);
            let (cfg, cbg) = if focused {
                (focus_fg, focus_bg)
            } else {
                (fg, base_bg)
            };
            draw_single_line_form_text(
                screen,
                inner.x,
                inner.y,
                inner.width,
                &label,
                cfg,
                cbg,
                focused,
                None,
                Some(node_id),
            );
        }
        crate::forms::ControlKind::TextInput {
            multiline,
            password,
            ..
        } => {
            let caret_byte = screen
                .form_overlay
                .focused_text
                .filter(|(fid, _, _)| *fid == node_id)
                .map(|(_, byte_idx, _)| byte_idx)
                .or_else(|| {
                    focused.then(|| crate::forms::text_cursor_byte_index(document, node_id))
                });
            let (display_text, is_placeholder) =
                crate::forms::text_control_display_value(document, node_id, password);
            let text_fg = if is_placeholder {
                muted_ink(base_bg)
            } else {
                fg
            };

            if !multiline {
                let effective_caret = caret_byte.map(|b| if is_placeholder { 0 } else { b });
                draw_single_line_form_text(
                    screen,
                    inner.x,
                    inner.y,
                    inner.width,
                    &display_text,
                    text_fg,
                    base_bg,
                    false,
                    effective_caret,
                    Some(node_id),
                );
            } else {
                fill_form_rect(screen, inner, text_fg, base_bg, Some(node_id));
                let raw = if is_placeholder {
                    String::new()
                } else {
                    crate::forms::text_control_value(document, node_id)
                };
                if is_placeholder {
                    draw_single_line_form_text(
                        screen,
                        inner.x,
                        inner.y,
                        inner.width,
                        &display_text,
                        text_fg,
                        base_bg,
                        false,
                        caret_byte.map(|_| 0),
                        Some(node_id),
                    );
                    return;
                }
                let Some(text_input) = document
                    .get_node(node_id)
                    .and_then(|node| node.element_data())
                    .and_then(|element| element.text_input_data())
                else {
                    return;
                };
                let Some(layout) = text_input.editor.try_layout() else {
                    return;
                };
                let scale = layout.scale().max(0.001);
                let vertical_scroll = text_input.scroll_offset * scale;
                let lines = layout
                    .lines()
                    .map(|line| {
                        let metrics = line.metrics();
                        (line.text_range(), metrics.block_min_coord, metrics.line_height)
                    })
                    .collect::<Vec<_>>();
                let caret_line_range = caret_byte.and_then(|byte| {
                    layout
                        .primary_caret(byte)
                        .map(|(line, _)| line.text_range())
                });
                let wrap_off = document
                    .get_node(node_id)
                    .and_then(|node| node.attr(blitz_dom::local_name!("wrap")))
                    .is_some_and(|value| value.eq_ignore_ascii_case("off"));

                for row in inner.y..inner.y.saturating_add(inner.height) {
                    for col in inner.x..inner.x.saturating_add(inner.width) {
                        if let Some(cell) = get_cell_mut(screen, col, row) {
                            cell.textarea_byte_offset = Some(raw.len());
                        }
                    }
                }

                for (range, block_min, line_height) in lines {
                    let line_height = line_height.max(1.0);
                    let row_offset = ((block_min - vertical_scroll) / line_height).floor() as isize;
                    if row_offset < 0 || row_offset >= inner.height as isize {
                        continue;
                    }
                    let screen_row = inner.y.saturating_add(row_offset as u16);
                    let mut paint_end = range.end;
                    while paint_end > range.start
                        && raw.as_bytes().get(paint_end - 1).is_some_and(|byte| {
                            matches!(byte, b'\r' | b'\n')
                        })
                    {
                        paint_end -= 1;
                    }
                    let paint_range = range.start..paint_end;
                    let Some(line_text) = raw.get(paint_range.clone()) else {
                        continue;
                    };
                    let line_caret = caret_byte
                        .filter(|_| caret_line_range.as_ref() == Some(&range))
                        .map(|byte| byte.saturating_sub(range.start).min(line_text.len()));
                    draw_single_line_form_text_with_offsets(
                        screen,
                        inner.x,
                        screen_row,
                        inner.width,
                        line_text,
                        text_fg,
                        base_bg,
                        false,
                        line_caret,
                        Some(node_id),
                        Some(paint_range.start),
                        wrap_off,
                    );
                }
            }
        }
        _ => {}
    }
}

fn is_fixed_subtree_node(document: &BaseDocument, cache: &RenderCache, mut node_id: NodeId) -> bool {
    loop {
        if cache.fixed_root_set.contains(&node_id) {
            return true;
        }
        let Some(parent) = document.get_node(node_id).and_then(|n| n.parent) else {
            return false;
        };
        node_id = parent;
    }
}

fn draw_open_select_popup(
    document: &BaseDocument,
    select_id: NodeId,
    highlighted_idx: usize,
    cache: &mut RenderCache,
    screen: &mut Screen,
) {
    let options = crate::forms::select_options(document, select_id);
    if options.is_empty() {
        return;
    }
    let is_fixed = is_fixed_subtree_node(document, cache, select_id);
    let Some(anchor_rect) = scrolled_node_box_rect(document, select_id, is_fixed, screen, cache)
    else {
        return;
    };
    let anchor_box = ProjectedCellBox::from_css_rect(anchor_rect);
    let content_cols = screen.content_cols;
    let content_rows = screen.rows.saturating_sub(1);
    if content_cols < 4 || content_rows < 3 {
        return;
    }

    let max_opt_w = options
        .iter()
        .map(|opt| UnicodeWidthStr::width(opt.label.as_str()))
        .max()
        .unwrap_or(4);
    let anchor_cols = (anchor_box.right - anchor_box.left).max(6) as usize;
    let popup_w = ((max_opt_w + 4).max(anchor_cols)).min(usize::from(content_cols)) as u16;
    let popup_x = (anchor_box.left.clamp(0, i32::from(content_cols.saturating_sub(popup_w))) as u16)
        .min(content_cols.saturating_sub(popup_w));

    let below_start = anchor_box.bottom.max(0) as u16;
    let space_below = content_rows.saturating_sub(below_start);
    let space_above = anchor_box.top.max(0) as u16;
    let max_opts = (options.len() as u16).min(10);

    let (popup_y, visible_opts) = if space_below >= max_opts + 2 || space_below >= space_above {
        let vis = space_below.saturating_sub(2).min(max_opts);
        (below_start, vis)
    } else {
        let vis = space_above.saturating_sub(2).min(max_opts);
        (space_above.saturating_sub(vis + 2), vis)
    };
    if visible_opts == 0 {
        return;
    }
    let popup_h = visible_opts + 2;
    let inner_w = popup_w.saturating_sub(2);
    let scroll_start = if highlighted_idx >= usize::from(visible_opts) {
        highlighted_idx + 1 - usize::from(visible_opts)
    } else {
        0
    };

    let border_fg = Color::Rgb {
        r: 120,
        g: 165,
        b: 235,
    };
    let bg = Color::Rgb {
        r: 22,
        g: 28,
        b: 40,
    };
    let fg = Color::Rgb {
        r: 230,
        g: 236,
        b: 244,
    };
    let disabled_fg = Color::Rgb {
        r: 115,
        g: 122,
        b: 134,
    };
    let hi_bg = Color::Rgb {
        r: 45,
        g: 98,
        b: 175,
    };
    let hi_fg = Color::Rgb {
        r: 255,
        g: 255,
        b: 255,
    };

    let old_clip = screen.clip;
    screen.clip = CellRect {
        x: 0,
        y: 0,
        width: content_cols,
        height: content_rows,
    };

    let top_row = popup_y;
    let bottom_row = popup_y + popup_h - 1;
    let right_col = popup_x + popup_w - 1;
    set_symbol(screen, popup_x, top_row, '┌', border_fg, bg);
    set_symbol(screen, right_col, top_row, '┐', border_fg, bg);
    set_symbol(screen, popup_x, bottom_row, '└', border_fg, bg);
    set_symbol(screen, right_col, bottom_row, '┘', border_fg, bg);
    for col in popup_x + 1..right_col {
        set_symbol(screen, col, top_row, '─', border_fg, bg);
        set_symbol(screen, col, bottom_row, '─', border_fg, bg);
    }

    for row_off in 0..visible_opts {
        let opt_idx = scroll_start + usize::from(row_off);
        let row = popup_y + 1 + row_off;
        set_symbol(screen, popup_x, row, '│', border_fg, bg);
        set_symbol(screen, right_col, row, '│', border_fg, bg);
        if let Some(opt) = options.get(opt_idx) {
            let is_hi = opt_idx == highlighted_idx && !opt.disabled;
            let (row_fg, row_bg) = if opt.disabled {
                (disabled_fg, bg)
            } else if is_hi {
                (hi_fg, hi_bg)
            } else {
                (fg, bg)
            };
            let prefix = if opt.selected { "✓ " } else { "  " };
            let text = format!("{prefix}{}", opt.label);
            draw_single_line_form_text(
                screen,
                popup_x + 1,
                row,
                inner_w,
                &text,
                row_fg,
                row_bg,
                is_hi,
                None,
                None,
            );
            screen.select_popup_rects.push((
                CellRect {
                    x: popup_x,
                    y: row,
                    width: popup_w,
                    height: 1,
                },
                select_id,
                opt_idx,
            ));
        }
    }

    screen.clip = old_clip;
}

fn set_link_in_rect(screen: &mut Screen, rect: BoxRect, link: Option<NodeId>) {
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    let Some(bounds) = visible_cell_rect(rect, screen) else {
        return;
    };
    for row in bounds.y..bounds.y.saturating_add(bounds.height) {
        for col in bounds.x..bounds.x.saturating_add(bounds.width) {
            if let Some(cell) = get_cell_mut(screen, col, row) {
                cell.link = link;
            }
        }
    }
}

fn rasterize_svg(svg: &SvgImageData, width: f32, height: f32) -> Option<RasterImageData> {
    let (surface_width, surface_height) = svg_surface_dimensions(width, height)?;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(surface_width, surface_height)?;
    let transform = svg.viewport_transform(surface_width as f32, surface_height as f32);
    resvg::render(svg.tree.as_ref(), transform, &mut pixmap.as_mut());
    Some(RasterImageData::new(
        surface_width,
        surface_height,
        std::sync::Arc::new(pixmap.take_demultiplied()),
    ))
}

fn svg_surface_dimensions(width: f32, height: f32) -> Option<(u32, u32)> {
    let width = f64::from(width);
    let height = f64::from(height);
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return None;
    }

    let max_dimension = f64::from(MAX_SVG_SURFACE_DIMENSION);
    let max_pixels = MAX_SVG_SURFACE_PIXELS as f64;
    let scale = (max_dimension / width)
        .min(max_dimension / height)
        .min((max_pixels / (width * height)).sqrt())
        .min(1.0);
    let surface_width = (width * scale).floor().max(1.0) as u32;
    let surface_height = (height * scale).floor().max(1.0) as u32;
    let pixel_count = (surface_width as usize).checked_mul(surface_height as usize)?;
    (pixel_count <= MAX_SVG_SURFACE_PIXELS).then_some((surface_width, surface_height))
}

fn draw_raster_image(rect: BoxRect, image: &RasterImageData, screen: &mut Screen) {
    if image.width == 0 || image.height == 0 || rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    let bytes = image.data.data();
    let Some(required_bytes) = (image.width as usize)
        .checked_mul(image.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return;
    };
    if bytes.len() < required_bytes {
        return;
    }
    let (x, y, width, height) = pixel_rect(rect, screen);
    for row in y..y.saturating_add(height) {
        for col in x..x.saturating_add(width) {
            if get_cell_mut(screen, col, row).is_none() {
                continue;
            }
            clear_text_cluster_at(screen, col, row);
            if let Some(cell) = get_cell_mut(screen, col, row) {
                let underlay = rgb_channels(cell.background);
                let halves = sample_image_halves(rect, image, bytes, col, row, underlay);
                let (symbol, foreground, background) = fit_half_block_cell(&halves);
                cell.symbol = symbol;
                cell.grapheme_tail = None;
                cell.border_directions = 0;
                cell.foreground = foreground;
                cell.background = background;
                cell.bold = false;
                cell.italic = false;
                cell.continuation = false;
                cell.link = None;
                cell.image = true;
                cell.text_meta = None;
            }
        }
    }
}

fn raster_destination_rect(rect: BoxRect) -> BoxRect {
    ProjectedCellBox::from_css_rect(rect).to_snapped_box_rect(rect)
}

fn sample_image_halves(
    rect: BoxRect,
    image: &RasterImageData,
    bytes: &[u8],
    col: u16,
    row: u16,
    underlay: [f64; 3],
) -> [[f64; 3]; 2] {
    const X_SAMPLE_OFFSETS: [f32; 4] = [0.125, 0.375, 0.625, 0.875];
    const Y_SAMPLE_OFFSETS: [f32; 2] = [0.25, 0.75];
    let mut sums = [[0.0; 3]; 2];
    let mut counts = [0usize; 2];

    for half in 0..2 {
        let y_origin = if half == 0 { 0.0 } else { 0.5 };
        for y_offset in Y_SAMPLE_OFFSETS {
            let screen_y = (f32::from(row) + y_origin + y_offset * 0.5) * LINE_HEIGHT_PX as f32;
            if screen_y < rect.y || screen_y >= rect.y + rect.height {
                continue;
            }
            let source_y = ((screen_y - rect.y) / rect.height * image.height as f32).floor() as u32;
            for x_offset in X_SAMPLE_OFFSETS {
                let screen_x = (f32::from(col) + x_offset) * CHAR_WIDTH_PX as f32;
                if screen_x < rect.x || screen_x >= rect.x + rect.width {
                    continue;
                }
                let source_x =
                    ((screen_x - rect.x) / rect.width * image.width as f32).floor() as u32;
                if let Some(color) = sample_image_color(image, bytes, source_x, source_y, underlay)
                {
                    for channel in 0..3 {
                        sums[half][channel] += color[channel];
                    }
                    counts[half] += 1;
                }
            }
        }
    }

    std::array::from_fn(|half| {
        if counts[half] == 0 {
            underlay
        } else {
            std::array::from_fn(|channel| sums[half][channel] / counts[half] as f64)
        }
    })
}

fn sample_image_color(
    image: &RasterImageData,
    bytes: &[u8],
    x: u32,
    y: u32,
    underlay: [f64; 3],
) -> Option<[f64; 3]> {
    if x >= image.width || y >= image.height {
        return None;
    }
    let index = (y as usize)
        .checked_mul(image.width as usize)?
        .checked_add(x as usize)?
        .checked_mul(4)?;
    let pixel = bytes.get(index..index + 4)?;
    let alpha = f64::from(pixel[3]) / 255.0;
    Some(std::array::from_fn(|channel| {
        f64::from(pixel[channel]) * alpha + underlay[channel] * (1.0 - alpha)
    }))
}

/// Encode a cell's top and bottom half colors using `' '` for solid cells and `'▄'`
/// (lower half-block, `bg = top`, `fg = bottom`) for split cells.
///
/// Using `'▄'` instead of `'▀'` keeps `bg` continuous across any font top-leading padding
/// above block glyphs, avoiding horizontal streaking on terminals whose fonts do not fill
/// the top of the line box, while `' '` avoids foreground contrast shifts on solid fills.
fn fit_half_block_cell(halves: &[[f64; 3]; 2]) -> (char, Color, Color) {
    let top = rgb_color(halves[0]);
    let bottom = rgb_color(halves[1]);
    if top == bottom {
        (' ', top, top)
    } else {
        ('▄', bottom, top)
    }
}

fn rgb_color(channels: [f64; 3]) -> Color {
    Color::Rgb {
        r: channels[0].round().clamp(0.0, 255.0) as u8,
        g: channels[1].round().clamp(0.0, 255.0) as u8,
        b: channels[2].round().clamp(0.0, 255.0) as u8,
    }
}

fn rgb_channels(color: Color) -> [f64; 3] {
    let (r, g, b) = match color {
        Color::Reset => (10, 16, 32),
        Color::Black => (0, 0, 0),
        Color::DarkGrey => (128, 128, 128),
        Color::Red => (255, 0, 0),
        Color::DarkRed => (128, 0, 0),
        Color::Green => (0, 255, 0),
        Color::DarkGreen => (0, 128, 0),
        Color::Yellow => (255, 255, 0),
        Color::DarkYellow => (128, 128, 0),
        Color::Blue => (0, 0, 255),
        Color::DarkBlue => (0, 0, 128),
        Color::Magenta => (255, 0, 255),
        Color::DarkMagenta => (128, 0, 128),
        Color::Cyan => (0, 255, 255),
        Color::DarkCyan => (0, 128, 128),
        Color::White => (255, 255, 255),
        Color::Grey => (192, 192, 192),
        Color::Rgb { r, g, b } => (r, g, b),
        Color::AnsiValue(value) => ansi_rgb(value),
    };
    [f64::from(r), f64::from(g), f64::from(b)]
}

fn ansi_rgb(value: u8) -> (u8, u8, u8) {
    const ANSI_16: [(u8, u8, u8); 16] = [
        (0, 0, 0),
        (128, 0, 0),
        (0, 128, 0),
        (128, 128, 0),
        (0, 0, 128),
        (128, 0, 128),
        (0, 128, 128),
        (192, 192, 192),
        (128, 128, 128),
        (255, 0, 0),
        (0, 255, 0),
        (255, 255, 0),
        (0, 0, 255),
        (255, 0, 255),
        (0, 255, 255),
        (255, 255, 255),
    ];
    if value < 16 {
        return ANSI_16[usize::from(value)];
    }
    if value < 232 {
        let component = |index: u8| if index == 0 { 0 } else { 55 + index * 40 };
        let value = value - 16;
        return (
            component(value / 36),
            component((value / 6) % 6),
            component(value % 6),
        );
    }
    let gray = 8 + (value - 232) * 10;
    (gray, gray, gray)
}

fn draw_status(screen: &mut Screen) {
    if screen.rows == 0 {
        return;
    }
    let row = screen.rows - 1;
    let dimensions = format!("{}×{}", screen.cols, screen.rows);
    let action = if screen.status == dimensions {
        ""
    } else {
        screen.status.as_str()
    };
    let controls = if screen.cols < 100 {
        "Ctrl-L · Tab/Enter · b/f · r · q/Esc"
    } else {
        "Ctrl-L URL · Tab focus · Enter open · wheel/PgUp/PgDn · b/f history · r reload · q/Esc"
    };
    let status = if action.is_empty() {
        format!("{dimensions} · {controls}")
    } else {
        let available = usize::from(screen.cols)
            .saturating_sub(UnicodeWidthStr::width(dimensions.as_str()))
            .saturating_sub(UnicodeWidthStr::width(controls))
            .saturating_sub(6);
        let action = truncate_cells(action, available);
        format!("{dimensions} · {action} · {controls}")
    };
    let mut col = 0usize;
    for grapheme in status.graphemes(true) {
        let width = UnicodeWidthStr::width(grapheme);
        if col + width > usize::from(screen.cols) {
            break;
        }
        if width == 0 {
            if col > 0 {
                append_grapheme_tail_at(screen, (col - 1) as u16, row, grapheme);
            }
            continue;
        }
        let Some(symbol) = grapheme.chars().next() else {
            continue;
        };
        let tail = grapheme
            .get(symbol.len_utf8()..)
            .filter(|tail| !tail.is_empty())
            .map(str::to_owned);
        write_screen_cell(
            screen,
            col as u16,
            row,
            symbol,
            tail,
            width,
            Color::Rgb {
                r: 144,
                g: 162,
                b: 188,
            },
            Some(Color::Rgb {
                r: 17,
                g: 26,
                b: 43,
            }),
            false,
            false,
            None,
            None,
            false,
        );
        col += width;
    }
    let bg = Color::Rgb {
        r: 17,
        g: 26,
        b: 43,
    };
    let fg = Color::Rgb {
        r: 144,
        g: 162,
        b: 188,
    };
    for clear_col in col..usize::from(screen.cols) {
        let index = usize::from(row) * usize::from(screen.cols) + clear_col;
        if let Some(cell) = screen.cells.get_mut(index) {
            *cell = Cell::chrome(' ', fg, bg, false);
        }
    }
}

fn truncate_cells(text: &str, max_width: usize) -> String {
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    let mut result = String::new();
    let mut width = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = UnicodeWidthStr::width(grapheme);
        if width + grapheme_width > max_width.saturating_sub(1) {
            break;
        }
        result.push_str(grapheme);
        width += grapheme_width;
    }
    result.push('…');
    result
}

pub fn draw<W: Write>(writer: &mut W, screen: &Screen) -> io::Result<()> {
    queue!(writer, SetAttribute(Attribute::Reset))?;
    let mut style = None;
    for row in 0..screen.rows {
        queue!(writer, MoveTo(0, row))?;
        let scrollbar_col = screen
            .scrollbar
            .filter(|geometry| geometry.contains_track_row(row))
            .map(|geometry| usize::from(geometry.column));
        let mut col = 0usize;
        let mut run = String::new();
        while col < usize::from(screen.cols) {
            if scrollbar_col == Some(col) {
                if !run.is_empty() {
                    queue!(writer, Print(&run))?;
                    run.clear();
                }
                queue!(writer, MoveTo(col as u16, row))?;
            }
            let cell = &screen.cells[usize::from(row) * usize::from(screen.cols) + col];
            let next_style = (cell.foreground, cell.background, cell.bold, cell.italic);
            if style.is_some_and(|previous| previous != next_style) {
                queue!(writer, Print(&run))?;
                run.clear();
            }
            if style != Some(next_style) {
                queue!(
                    writer,
                    SetForegroundColor(next_style.0),
                    SetBackgroundColor(next_style.1)
                )?;
                if let Some(previous) = style {
                    if previous.2 != next_style.2 {
                        queue!(
                            writer,
                            SetAttribute(if next_style.2 {
                                Attribute::Bold
                            } else {
                                Attribute::NormalIntensity
                            })
                        )?;
                    }
                    if previous.3 != next_style.3 {
                        queue!(
                            writer,
                            SetAttribute(if next_style.3 {
                                Attribute::Italic
                            } else {
                                Attribute::NoItalic
                            })
                        )?;
                    }
                } else {
                    if next_style.2 {
                        queue!(writer, SetAttribute(Attribute::Bold))?;
                    }
                    if next_style.3 {
                        queue!(writer, SetAttribute(Attribute::Italic))?;
                    }
                }
                style = Some(next_style);
            }
            if !cell.continuation {
                run.push(cell.symbol);
                if let Some(tail) = &cell.grapheme_tail {
                    run.push_str(tail);
                }
            }
            col += 1;
        }
        queue!(writer, Print(&run))?;
    }
    queue!(writer, ResetColor, SetAttribute(Attribute::Reset))
}

/// Terminal cell grid interval `[left, right) × [top, bottom)` projected from a CSS rect.
///
/// Snapping both start and end boundaries onto nearest shared cell edges ensures adjacent
/// boxes meeting at a fractional coordinate stay in disjoint terminal cells rather than
/// colliding onto the same border row or column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProjectedCellBox {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

fn snap_axis_interval(start: f32, size: f32, cell_px: f32) -> (i32, i32) {
    if size <= 0.0 {
        let edge = (start / cell_px + 0.5).floor() as i32;
        return (edge, edge);
    }
    let mut start_cell = (start / cell_px + 0.5).floor() as i32;
    let mut end_cell = ((start + size) / cell_px + 0.5).floor() as i32;
    if end_cell <= start_cell {
        start_cell = ((start + size * 0.5) / cell_px).floor() as i32;
        end_cell = start_cell + 1;
    }
    (start_cell, end_cell)
}

impl ProjectedCellBox {
    fn from_css_rect(rect: BoxRect) -> Self {
        let (left, right) = snap_axis_interval(rect.x, rect.width, CHAR_WIDTH_PX as f32);
        let (top, bottom) = snap_axis_interval(rect.y, rect.height, LINE_HEIGHT_PX as f32);
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    fn inclusive_edges(self) -> (i32, i32, i32, i32) {
        (
            self.left,
            self.top,
            self.right.saturating_sub(1),
            self.bottom.saturating_sub(1),
        )
    }

    fn to_visible_cell_rect(self, screen: &Screen) -> Option<CellRect> {
        let max_cols = i32::from(screen.content_cols);
        let max_rows = i32::from(screen.rows.saturating_sub(1));
        let left = self.left.clamp(0, max_cols);
        let top = self.top.clamp(0, max_rows);
        let right = self.right.clamp(0, max_cols);
        let bottom = self.bottom.clamp(0, max_rows);
        (right > left && bottom > top).then_some(CellRect {
            x: left as u16,
            y: top as u16,
            width: (right - left) as u16,
            height: (bottom - top) as u16,
        })
    }

    fn to_snapped_box_rect(self, original: BoxRect) -> BoxRect {
        if original.width <= 0.0 || original.height <= 0.0 {
            return original;
        }
        BoxRect {
            x: self.left as f32 * CHAR_WIDTH_PX as f32,
            y: self.top as f32 * LINE_HEIGHT_PX as f32,
            width: (self.right - self.left) as f32 * CHAR_WIDTH_PX as f32,
            height: (self.bottom - self.top) as f32 * LINE_HEIGHT_PX as f32,
        }
    }
}

fn pixel_rect(rect: BoxRect, screen: &Screen) -> (u16, u16, u16, u16) {
    let projected = ProjectedCellBox::from_css_rect(rect);
    if let Some(cell_rect) = projected.to_visible_cell_rect(screen) {
        (cell_rect.x, cell_rect.y, cell_rect.width, cell_rect.height)
    } else {
        let max_cols = i32::from(screen.content_cols);
        let max_rows = i32::from(screen.rows.saturating_sub(1));
        (
            projected.left.clamp(0, max_cols) as u16,
            projected.top.clamp(0, max_rows) as u16,
            0,
            0,
        )
    }
}

fn visible_cell_rect(rect: BoxRect, screen: &Screen) -> Option<CellRect> {
    ProjectedCellBox::from_css_rect(rect).to_visible_cell_rect(screen)
}

fn set_symbol(
    screen: &mut Screen,
    col: u16,
    row: u16,
    symbol: char,
    foreground: Color,
    background: Color,
) {
    if get_cell_mut(screen, col, row).is_none() {
        return;
    }
    clear_text_cluster_at(screen, col, row);
    if let Some(cell) = get_cell_mut(screen, col, row) {
        cell.symbol = symbol;
        cell.grapheme_tail = None;
        cell.border_directions = border_directions(symbol).unwrap_or(0);
        cell.foreground = foreground;
        cell.background = background;
        cell.bold = false;
        cell.italic = false;
        cell.image = false;
        cell.text_meta = None;
    }
}

fn set_bar_cell(screen: &mut Screen, col: u16, row: u16, symbol: char, foreground: Color) {
    if col >= screen.cols || row >= screen.rows.saturating_sub(1) {
        return;
    }
    let index = usize::from(row) * usize::from(screen.cols) + usize::from(col);
    clear_text_cluster_at(screen, col, row);
    if col < screen.cols
        && row < screen.rows.saturating_sub(1)
        && let Some(cell) = screen.cells.get_mut(index)
    {
        cell.symbol = symbol;
        cell.grapheme_tail = None;
        cell.border_directions = 0;
        cell.foreground = foreground;
        cell.background = Color::Rgb {
            r: 10,
            g: 16,
            b: 32,
        };
        cell.bold = false;
        cell.italic = false;
        cell.continuation = false;
        cell.link = None;
        cell.image = false;
        cell.text_meta = None;
    }
}

fn set_box_border_symbol(
    screen: &mut Screen,
    col: u16,
    row: u16,
    symbol: char,
    foreground: Color,
    background: Color,
    border_clip: Option<CollapsedTableBorderClip>,
) {
    let mut symbol = symbol;
    if let Some(clip) = border_clip {
        let at_table_edge = i32::from(col) == clip.left
            || i32::from(col) == clip.right
            || i32::from(row) == clip.top
            || i32::from(row) == clip.bottom;
        if at_table_edge {
            let index = usize::from(row) * usize::from(screen.cols) + usize::from(col);
            if let Some(existing) = screen
                .cells
                .get(index)
                .map(|cell| cell.border_directions)
                .filter(|directions| *directions != 0)
                && let Some(new) = border_directions(symbol)
            {
                let mut directions = existing | new;
                if i32::from(col) == clip.left {
                    directions &= !BORDER_LEFT;
                }
                if i32::from(col) == clip.right {
                    directions &= !BORDER_RIGHT;
                }
                if i32::from(row) == clip.top {
                    directions &= !BORDER_UP;
                }
                if i32::from(row) == clip.bottom {
                    directions &= !BORDER_DOWN;
                }
                symbol = border_symbol(directions).unwrap_or(symbol);
            }
        }
    }
    set_symbol(screen, col, row, symbol, foreground, background);
}

const BORDER_LEFT: u8 = 0b0001;
const BORDER_RIGHT: u8 = 0b0010;
const BORDER_UP: u8 = 0b0100;
const BORDER_DOWN: u8 = 0b1000;

fn border_directions(symbol: char) -> Option<u8> {
    Some(match symbol {
        '─' => BORDER_LEFT | BORDER_RIGHT,
        '│' => BORDER_UP | BORDER_DOWN,
        '┌' => BORDER_RIGHT | BORDER_DOWN,
        '┐' => BORDER_LEFT | BORDER_DOWN,
        '└' => BORDER_RIGHT | BORDER_UP,
        '┘' => BORDER_LEFT | BORDER_UP,
        '├' => BORDER_RIGHT | BORDER_UP | BORDER_DOWN,
        '┤' => BORDER_LEFT | BORDER_UP | BORDER_DOWN,
        '┬' => BORDER_LEFT | BORDER_RIGHT | BORDER_DOWN,
        '┴' => BORDER_LEFT | BORDER_RIGHT | BORDER_UP,
        '┼' => BORDER_LEFT | BORDER_RIGHT | BORDER_UP | BORDER_DOWN,
        _ => return None,
    })
}

fn border_symbol(directions: u8) -> Option<char> {
    Some(match directions {
        0b0011 => '─',
        0b1100 => '│',
        0b1010 => '┌',
        0b1001 => '┐',
        0b0110 => '└',
        0b0101 => '┘',
        0b1110 => '├',
        0b1101 => '┤',
        0b1011 => '┬',
        0b0111 => '┴',
        0b1111 => '┼',
        _ => return None,
    })
}

fn write_text_cell(
    screen: &mut Screen,
    col: u16,
    row: u16,
    symbol: char,
    foreground: Color,
    background: Option<Color>,
) {
    write_cell(
        screen,
        col,
        row,
        symbol,
        None,
        UnicodeWidthChar::width(symbol).unwrap_or(0),
        foreground,
        background,
        false,
        false,
        None,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn write_grapheme_cell(
    screen: &mut Screen,
    col: u16,
    row: u16,
    grapheme: &str,
    foreground: Color,
    background: Option<Color>,
    bold: bool,
    italic: bool,
    link: Option<NodeId>,
    text_meta: Option<TextCellMeta>,
) {
    let Some(symbol) = grapheme.chars().next() else {
        return;
    };
    let tail = grapheme
        .get(symbol.len_utf8()..)
        .filter(|tail| !tail.is_empty())
        .map(str::to_owned);
    write_cell(
        screen,
        col,
        row,
        symbol,
        tail,
        UnicodeWidthStr::width(grapheme),
        foreground,
        background,
        bold,
        italic,
        link,
        text_meta,
    );
}

#[allow(clippy::too_many_arguments)]
fn write_cell(
    screen: &mut Screen,
    col: u16,
    row: u16,
    symbol: char,
    grapheme_tail: Option<String>,
    width: usize,
    foreground: Color,
    background: Option<Color>,
    bold: bool,
    italic: bool,
    link: Option<NodeId>,
    text_meta: Option<TextCellMeta>,
) {
    if get_cell_mut(screen, col, row).is_none() {
        return;
    }
    write_screen_cell(
        screen,
        col,
        row,
        symbol,
        grapheme_tail,
        width,
        foreground,
        background,
        bold,
        italic,
        link,
        text_meta,
        true,
    );
}

#[allow(clippy::too_many_arguments)]
fn write_screen_cell(
    screen: &mut Screen,
    col: u16,
    row: u16,
    symbol: char,
    grapheme_tail: Option<String>,
    width: usize,
    foreground: Color,
    background: Option<Color>,
    bold: bool,
    italic: bool,
    link: Option<NodeId>,
    text_meta: Option<TextCellMeta>,
    respect_clip: bool,
) {
    if cell_index(screen, col, row).is_none() {
        return;
    }
    let merge_leading_marks = width > 0
        && cell_index(screen, col, row).is_some_and(|index| {
            let cell = &screen.cells[index];
            !cell.continuation && UnicodeWidthChar::width(cell.symbol).unwrap_or(0) == 0
        });
    let (symbol, grapheme_tail, text_meta) = if merge_leading_marks {
        let index = cell_index(screen, col, row).unwrap();
        let existing = &screen.cells[index];
        let mut tail = existing.grapheme_tail.clone().unwrap_or_default();
        tail.push(symbol);
        if let Some(new_tail) = grapheme_tail {
            tail.push_str(&new_tail);
        }
        (existing.symbol, Some(tail), existing.text_meta.or(text_meta))
    } else {
        clear_text_cluster_at(screen, col, row);
        (symbol, grapheme_tail, text_meta)
    };
    for offset in 1..width {
        let Some(next) = col.checked_add(offset as u16) else {
            break;
        };
        if next >= screen.cols || (respect_clip && !screen.clip.contains(next, row)) {
            break;
        }
        clear_text_cluster_at(screen, next, row);
    }

    if let Some(index) = cell_index(screen, col, row) {
        let cell = &mut screen.cells[index];
        cell.symbol = symbol;
        cell.grapheme_tail = grapheme_tail;
        cell.border_directions = 0;
        cell.foreground = foreground;
        cell.bold = bold;
        cell.italic = italic;
        if let Some(background) = background {
            cell.background = background;
        }
        cell.continuation = false;
        cell.link = link;
        cell.image = false;
        cell.text_meta = text_meta;
        cell.textarea_byte_offset = None;
    }

    for offset in 1..width {
        let Some(next) = col.checked_add(offset as u16) else {
            break;
        };
        let Some(lead_index) = cell_index(screen, col, row) else {
            break;
        };
        let lead_foreground = screen.cells[lead_index].foreground;
        let lead_background = background;
        if next >= screen.cols || (respect_clip && !screen.clip.contains(next, row)) {
            break;
        }
        if let Some(index) = cell_index(screen, next, row) {
            let cell = &mut screen.cells[index];
            cell.symbol = ' ';
            cell.grapheme_tail = None;
            cell.border_directions = 0;
            cell.foreground = lead_foreground;
            cell.bold = bold;
            cell.italic = italic;
            if let Some(background) = lead_background {
                cell.background = background;
            }
            cell.continuation = true;
            cell.link = link;
            cell.image = false;
            cell.text_meta = text_meta;
            cell.textarea_byte_offset = None;
        }
    }
}

fn append_grapheme_tail(screen: &mut Screen, col: u16, row: u16, tail: &str) {
    append_grapheme_tail_in_area(screen, col, row, tail, true);
}

fn append_grapheme_tail_at(screen: &mut Screen, col: u16, row: u16, tail: &str) {
    append_grapheme_tail_in_area(screen, col, row, tail, false);
}

fn append_grapheme_tail_in_area(
    screen: &mut Screen,
    col: u16,
    row: u16,
    tail: &str,
    respect_clip: bool,
) {
    if tail.is_empty() {
        return;
    }
    let Some(index) = cell_index(screen, col, row) else {
        return;
    };
    let lead_col = if screen.cells[index].continuation && col > 0 {
        col - 1
    } else {
        col
    };
    let allowed = !respect_clip || screen.clip.contains(lead_col, row);
    let cell_index = if allowed {
        cell_index(screen, lead_col, row)
    } else {
        None
    };
    if let Some(index) = cell_index {
        let cell = &mut screen.cells[index];
        cell.grapheme_tail
            .get_or_insert_with(String::new)
            .push_str(tail);
        cell.border_directions = 0;
    }
}

fn cell_index(screen: &Screen, col: u16, row: u16) -> Option<usize> {
    (col < screen.cols && row < screen.rows)
        .then(|| usize::from(row) * usize::from(screen.cols) + usize::from(col))
}

fn clear_text_cluster_at(screen: &mut Screen, col: u16, row: u16) {
    let Some(index) = cell_index(screen, col, row) else {
        return;
    };
    let start_col = if screen.cells[index].continuation && col > 0 {
        col - 1
    } else {
        col
    };
    let Some(start_index) = cell_index(screen, start_col, row) else {
        return;
    };
    let end_col = start_col.saturating_add(1);
    let has_continuation = end_col < screen.cols
        && cell_index(screen, end_col, row)
            .is_some_and(|next_index| screen.cells[next_index].continuation);
    let end_index = has_continuation
        .then(|| cell_index(screen, end_col, row))
        .flatten();
    for index in [Some(start_index), end_index].into_iter().flatten() {
        let cell = &mut screen.cells[index];
        cell.symbol = ' ';
        cell.grapheme_tail = None;
        cell.border_directions = 0;
        cell.continuation = false;
        cell.link = None;
        cell.image = false;
        cell.text_meta = None;
        cell.textarea_byte_offset = None;
        cell.bold = false;
        cell.italic = false;
    }
}

fn get_cell_mut(screen: &mut Screen, col: u16, row: u16) -> Option<&mut Cell> {
    if col >= screen.cols || row >= screen.rows.saturating_sub(1) || !screen.clip.contains(col, row)
    {
        return None;
    }
    let index = usize::from(row) * usize::from(screen.cols) + usize::from(col);
    screen.cells.get_mut(index)
}

fn cell_background(screen: &Screen, col: u16, row: u16) -> Color {
    let index = usize::from(row) * usize::from(screen.cols) + usize::from(col);
    screen
        .cells
        .get(index)
        .map(|cell| cell.background)
        .unwrap_or(Color::Rgb {
            r: 10,
            g: 16,
            b: 32,
        })
}

fn parse_color(value: &str) -> Option<Color> {
    let value = value.trim().to_ascii_lowercase();
    if value == "transparent" || value.contains("0, 0, 0, 0") {
        return None;
    }
    if let Some(hex) = value.strip_prefix('#') {
        let (r, g, b) = match hex.len() {
            3 => (
                u8::from_str_radix(&hex[0..1].repeat(2), 16).ok()?,
                u8::from_str_radix(&hex[1..2].repeat(2), 16).ok()?,
                u8::from_str_radix(&hex[2..3].repeat(2), 16).ok()?,
            ),
            6 => (
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
            ),
            _ => return None,
        };
        return Some(Color::Rgb { r, g, b });
    }
    if let Some(contents) = value
        .strip_prefix("rgb(")
        .and_then(|value| value.strip_suffix(')'))
    {
        let channels = contents
            .split(',')
            .take(3)
            .map(|part| part.trim().parse::<u8>().ok())
            .collect::<Option<Vec<_>>>()?;
        return Some(Color::Rgb {
            r: channels[0],
            g: channels[1],
            b: channels[2],
        });
    }
    match value.as_str() {
        "white" => Some(Color::White),
        "black" => Some(Color::Black),
        _ => None,
    }
}

fn parse_border_color(value: &str) -> Result<Option<Color>, ()> {
    let value = value.trim().to_ascii_lowercase();
    if value == "transparent" {
        return Ok(None);
    }
    if let Some(contents) = value
        .strip_prefix("rgba(")
        .and_then(|value| value.strip_suffix(')'))
    {
        let components = contents.split(',').map(str::trim).collect::<Vec<_>>();
        if components.len() != 4 {
            return Err(());
        }
        let r = parse_color_channel(components[0])?;
        let g = parse_color_channel(components[1])?;
        let b = parse_color_channel(components[2])?;
        let alpha = components[3]
            .strip_suffix('%')
            .map(|percent| percent.parse::<f32>().map(|percent| percent / 100.0))
            .unwrap_or_else(|| components[3].parse::<f32>())
            .map_err(|_| ())?;
        if alpha <= 0.0 {
            return Ok(None);
        }
        return Ok(Some(Color::Rgb { r, g, b }));
    }
    parse_color(&value).map(Some).ok_or(())
}

fn parse_color_channel(value: &str) -> Result<u8, ()> {
    if let Some(percent) = value.strip_suffix('%') {
        let percent = percent.parse::<f32>().map_err(|_| ())?;
        return Ok((percent.clamp(0.0, 100.0) * 2.55).round() as u8);
    }
    let channel = value.parse::<f32>().map_err(|_| ())?;
    Ok(channel.clamp(0.0, 255.0).round() as u8)
}

fn pixel_value(value: &str) -> f32 {
    value.trim_end_matches("px").trim().parse().unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use blitz_dom::DocumentConfig;
    use blitz_html::HtmlDocument;
    use blitz_traits::shell::{ColorScheme, Viewport};
    use std::{
        fs,
        io::Cursor,
        path::PathBuf,
        sync::Arc,
        sync::atomic::{AtomicU64, Ordering},
        time::Instant,
    };

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn video_frame_fit_preserves_display_aspect_inside_control_box() {
        let fit = fit_video_cell_region(80, 40, 16, 9);
        assert_eq!((fit.x, fit.y, fit.width, fit.height), (0, 11, 80, 18));
    }

    #[test]
    fn video_pixels_and_click_targets_stay_inside_the_clipped_box() {
        let mut screen = raster_screen(12, 8);
        let node = NodeId::from_u64(7);
        let frame = crate::media::VideoFrame {
            pts_ms: 0,
            source_offset: 1,
            width: 2,
            height: 1,
            rgb: vec![255, 0, 0, 0, 0, 255],
        };
        screen.draw_video_frame(
            BoxRect {
                x: 16.0,
                y: 20.0,
                width: 64.0,
                height: 100.0,
            },
            node,
            Some(&frame),
            "▶ Play · V · R replay",
        );
        assert_eq!(screen.control_at(2, 2), Some(node));
        assert_eq!(screen.control_at(9, 5), Some(node));
        assert_eq!(screen.control_at(1, 2), None);
        assert_eq!(screen.control_at(10, 5), None);
        assert!(
            screen
                .cells
                .iter()
                .any(|cell| cell.control == Some(node) && cell.image)
        );
    }

    #[test]
    fn scrollbar_geometry_clamps_track_clicks_and_preserves_drag_offset() {
        let geometry = ScrollbarGeometry::new(79, 32, 900.0, 900.0, 450.0).unwrap();
        assert_eq!(geometry.thumb_height, 16);
        assert_eq!(geometry.thumb_top, 8);
        assert_eq!(geometry.track_click_scroll(0, 450.0), 0.0);
        assert_eq!(geometry.track_click_scroll(31, 450.0), 900.0);
        assert_eq!(geometry.drag_scroll(31, 3), 900.0);
        assert_eq!(geometry.drag_scroll(0, 3), 0.0);
        assert!(ScrollbarGeometry::new(79, 32, 900.0, 0.0, 0.0).is_none());
    }

    #[test]
    fn scrollbar_uses_reserved_gutter_and_preserves_right_edge_link_hits() {
        let html = r##"<!doctype html><html><head><style>
            html,body{margin:0} body{width:632px}
            a{display:block;width:8px;margin-left:624px}
        </style></head><body><a href="#edge">X</a><div style="height:1200px"></div></body></html>"##;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_reader_terminal(80, 25)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let link = document.query_selector("a").unwrap().unwrap();
        let mut screen = render_document_at_scroll(&document, 80, 25, "page", 0.0);
        screen.configure_scrollbar(1200.0, 480.0);
        assert_eq!(screen.content_cols, 79);
        assert_eq!(screen.link_at(78, 0), Some(link));
        assert_eq!(screen.link_at(79, 0), None);
        assert_eq!(screen.cells[79].symbol, '█');
        assert_eq!(screen.scrollbar_geometry().unwrap().track_height, 24);
        assert!(
            screen.row_text(24).contains("page"),
            "status row: {:?}",
            screen.row_text(24)
        );

        let mut short = HtmlDocument::from_html(
            "<html><body>short</body></html>",
            DocumentConfig {
                viewport: Some(crate::viewport_for_reader_terminal(80, 25)),
                ..DocumentConfig::default()
            },
        );
        short.resolve(0.0);
        let mut screen = render_document_at_scroll(&short, 80, 25, "short", 0.0);
        screen.configure_scrollbar(0.0, 480.0);
        assert!(screen.scrollbar_geometry().is_none());
        assert_eq!(screen.content_cols, 79);
    }

    struct FixtureDir(PathBuf);

    impl FixtureDir {
        fn new() -> Self {
            let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("blitz-renderer-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for FixtureDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn visible_frame(screen: &Screen) -> String {
        (0..screen.rows.saturating_sub(1))
            .map(|row| format!("{row:02} {}", screen.row_text(row)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn rect_frame(screen: &Screen, rect: BoxRect) -> String {
        let Some(visible) = ProjectedCellBox::from_css_rect(rect).to_visible_cell_rect(screen)
        else {
            return String::new();
        };
        let left = usize::from(visible.x);
        let right = usize::from(visible.x.saturating_add(visible.width));
        let top = usize::from(visible.y);
        let bottom = usize::from(visible.y.saturating_add(visible.height));
        (top..bottom)
            .map(|row| {
                (left..right)
                    .map(|col| screen.cells[row * usize::from(screen.cols) + col].symbol)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn link_cell_count(screen: &Screen, link: NodeId) -> usize {
        screen
            .cells
            .iter()
            .filter(|cell| cell.link == Some(link))
            .count()
    }

    fn assert_same_cell_frame(actual: &Screen, expected: &Screen) {
        assert_eq!(actual.cols, expected.cols);
        assert_eq!(actual.rows, expected.rows);
        assert_eq!(actual.content_cols, expected.content_cols);
        assert_eq!(actual.scroll_target, expected.scroll_target);
        assert_eq!(actual.button, expected.button);
        assert_eq!(actual.cells.len(), expected.cells.len());
        for (index, (actual, expected)) in actual.cells.iter().zip(&expected.cells).enumerate() {
            assert_eq!(actual.symbol, expected.symbol, "cell {index} symbol");
            assert_eq!(
                actual.foreground, expected.foreground,
                "cell {index} foreground"
            );
            assert_eq!(
                actual.background, expected.background,
                "cell {index} background"
            );
            assert_eq!(
                actual.border_directions, expected.border_directions,
                "cell {index} border"
            );
            assert_eq!(
                actual.continuation, expected.continuation,
                "cell {index} continuation"
            );
            assert_eq!(actual.link, expected.link, "cell {index} link");
        }
    }

    fn long_culling_fixture() -> String {
        let rows = (0..240)
            .map(|index| format!("<p><a href=\"#row-{index}\">Row {index} content</a></p>"))
            .collect::<String>();
        let nested = (0..12)
            .map(|index| format!("<p><a href=\"#nested-{index}\">Nested {index}</a></p>"))
            .collect::<String>();
        let (before_nested, after_nested) =
            rows.split_at(rows.find("<p><a href=\"#row-25\">").unwrap());
        format!(
            r##"<!doctype html><html><head><style>
                html,body{{margin:0}}
                p{{height:20px;margin:0;font:16px/20px monospace}}
                #escape-parent,#clip-parent{{position:relative;width:288px;height:4px}}
                #escape-parent{{overflow:visible}}
                #clip-parent{{overflow:hidden}}
                #escape-link,#clip-link{{position:absolute;left:120px;top:160px}}
                #fixed{{position:fixed;left:0;top:40px}}
                #nested{{height:150px;overflow-y:auto}}
            </style></head><body>
                <div id="escape-parent"><a id="escape-link" href="#escape">ESCAPED</a></div>
                <div id="clip-parent"><a id="clip-link" href="#clip">CLIPPED</a></div>
                <a id="fixed" href="#fixed">FIXED</a>
                {before_nested}
                <div id="nested">{nested}</div>
                {after_nested}
            </body></html>"##
        )
    }

    #[test]
    fn cached_subtree_culling_matches_full_traversal_across_scroll_states() {
        let html = long_culling_fixture();
        let mut document = HtmlDocument::from_html(
            &html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(36, 10)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let escape_link = document.query_selector("#escape-link").unwrap().unwrap();
        let clip_link = document.query_selector("#clip-link").unwrap().unwrap();
        let fixed_link = document.query_selector("#fixed").unwrap().unwrap();
        let nested = document.query_selector("#nested").unwrap().unwrap();
        let nested_link = document.query_selector("#nested a").unwrap().unwrap();

        let mut cached_cache = RenderCache::default();
        let mut warmed_visits = None;
        for offset in [0.0, 160.0, 500.0, 900.0, 1_600.0] {
            let cached = render_document_at_scroll_with_cache(
                &document,
                36,
                10,
                "culling",
                offset,
                &mut cached_cache,
            );
            let cached_visits = cached_cache.test_traversal_visits;
            let mut full_cache = RenderCache::default();
            full_cache.test_force_unculled_traversal = true;
            let full = render_document_at_scroll_with_cache(
                &document,
                36,
                10,
                "culling",
                offset,
                &mut full_cache,
            );
            assert_same_cell_frame(&cached, &full);
            if offset == 160.0 {
                assert!(cached.row_text(0).contains("ESCAPED"));
                assert_eq!(cached.link_at(15, 0), Some(escape_link));
                assert!(!(0..9).any(|row| cached.row_text(row).contains("CLIPPED")));
                assert!(cached.row_text(2).contains("FIXED"));
                assert_eq!(cached.link_at(0, 2), Some(fixed_link));
                assert!(
                    !(0..9)
                        .any(|row| (0..36).any(|col| cached.link_at(col, row) == Some(clip_link)))
                );
            }
            if offset == 500.0 {
                assert_eq!(cached.scroll_target(), Some(nested));
                let nested_row = (0..9)
                    .find(|row| cached.row_text(*row).contains("Nested 0"))
                    .expect("nested scroller text is visible");
                assert_eq!(cached.link_at(0, nested_row), Some(nested_link));
            }
            eprintln!(
                "offset={offset:.0}px visits: cached={} uncullled={}",
                cached_visits, full_cache.test_traversal_visits
            );
            if offset == 160.0 {
                warmed_visits = Some((cached_visits, full_cache.test_traversal_visits));
            }
        }

        let (cached_visits, full_visits) = warmed_visits.unwrap();
        assert!(
            cached_visits < full_visits,
            "expected warmed culling to reduce node visits: cached={cached_visits}, full={full_visits}"
        );

        document.scroll_node_by(nested, 0.0, 40.0);
        cached_cache.invalidate_positions();
        cached_cache.note_scroll(&document);
        let cached_after_nested_scroll = render_document_at_scroll_with_cache(
            &document,
            36,
            10,
            "culling",
            500.0,
            &mut cached_cache,
        );
        let invalidated_visits = cached_cache.test_traversal_visits;
        let mut full_cache = RenderCache::default();
        full_cache.test_force_unculled_traversal = true;
        let full_after_nested_scroll = render_document_at_scroll_with_cache(
            &document,
            36,
            10,
            "culling",
            500.0,
            &mut full_cache,
        );
        assert_same_cell_frame(&cached_after_nested_scroll, &full_after_nested_scroll);
        eprintln!(
            "nested scroll rebuild visits: cached={} uncullled={}",
            invalidated_visits, full_cache.test_traversal_visits
        );
        let cached_after_nested_scroll = render_document_at_scroll_with_cache(
            &document,
            36,
            10,
            "culling",
            520.0,
            &mut cached_cache,
        );
        let mut full_cache = RenderCache::default();
        full_cache.test_force_unculled_traversal = true;
        let full_after_nested_scroll = render_document_at_scroll_with_cache(
            &document,
            36,
            10,
            "culling",
            520.0,
            &mut full_cache,
        );
        assert_same_cell_frame(&cached_after_nested_scroll, &full_after_nested_scroll);
        assert!(
            cached_cache.test_traversal_visits < full_cache.test_traversal_visits,
            "nested-scroll cache rebuild should restore culling on the next warm frame"
        );
        eprintln!(
            "nested scroll warmed visits: cached={} uncullled={}",
            cached_cache.test_traversal_visits, full_cache.test_traversal_visits
        );

        for scale in [1.0, 2.0] {
            let cols = 40;
            let rows = 10;
            let viewport = if scale == 1.0 {
                crate::viewport_for_terminal(cols, rows)
            } else {
                blitz_traits::shell::Viewport::new(
                    u32::from(cols) * CHAR_WIDTH_PX,
                    u32::from(rows.saturating_sub(1)) * LINE_HEIGHT_PX,
                    scale,
                    blitz_traits::shell::ColorScheme::Dark,
                )
            };
            document.set_viewport(viewport);
            document.resolve(0.0);

            let cold_after_viewport_change = render_document_at_scroll_with_cache(
                &document,
                cols,
                rows,
                "culling",
                500.0,
                &mut cached_cache,
            );
            let cold_visits = cached_cache.test_traversal_visits;
            let mut full_cache = RenderCache::default();
            full_cache.test_force_unculled_traversal = true;
            let full_after_viewport_change = render_document_at_scroll_with_cache(
                &document,
                cols,
                rows,
                "culling",
                500.0,
                &mut full_cache,
            );
            assert_same_cell_frame(&cold_after_viewport_change, &full_after_viewport_change);
            assert_eq!(
                cold_visits, full_cache.test_traversal_visits,
                "viewport and scale changes must rebuild cached bounds"
            );
            eprintln!(
                "viewport scale={scale} rebuild visits: cached={cold_visits} uncullled={}",
                full_cache.test_traversal_visits
            );

            let warm_after_viewport_change = render_document_at_scroll_with_cache(
                &document,
                cols,
                rows,
                "culling",
                540.0,
                &mut cached_cache,
            );
            let warm_visits = cached_cache.test_traversal_visits;
            let mut full_cache = RenderCache::default();
            full_cache.test_force_unculled_traversal = true;
            let full_after_viewport_change = render_document_at_scroll_with_cache(
                &document,
                cols,
                rows,
                "culling",
                540.0,
                &mut full_cache,
            );
            assert_same_cell_frame(&warm_after_viewport_change, &full_after_viewport_change);
            assert!(
                warm_visits < full_cache.test_traversal_visits,
                "culling should resume after a viewport/scale rebuild"
            );
        }

        let nested = document.query_selector("#nested").unwrap().unwrap();
        document.set_style_property(nested, "height", "80px");
        document.resolve(0.0);
        let after_geometry_change = render_document_at_scroll_with_cache(
            &document,
            40,
            10,
            "culling",
            500.0,
            &mut cached_cache,
        );
        let geometry_visits = cached_cache.test_traversal_visits;
        let mut full_cache = RenderCache::default();
        full_cache.test_force_unculled_traversal = true;
        let full_after_geometry_change = render_document_at_scroll_with_cache(
            &document,
            40,
            10,
            "culling",
            500.0,
            &mut full_cache,
        );
        assert_same_cell_frame(&after_geometry_change, &full_after_geometry_change);
        assert_eq!(
            geometry_visits, full_cache.test_traversal_visits,
            "geometry changes must rebuild cached subtree bounds"
        );

        let replacement_html = long_culling_fixture();
        let mut replacement = HtmlDocument::from_html(
            &replacement_html,
            DocumentConfig {
                viewport: Some(document.get_viewport()),
                ..DocumentConfig::default()
            },
        );
        replacement.resolve(0.0);
        let after_document_change = render_document_at_scroll_with_cache(
            &replacement,
            40,
            10,
            "culling",
            500.0,
            &mut cached_cache,
        );
        let document_visits = cached_cache.test_traversal_visits;
        let mut full_cache = RenderCache::default();
        full_cache.test_force_unculled_traversal = true;
        let full_after_document_change = render_document_at_scroll_with_cache(
            &replacement,
            40,
            10,
            "culling",
            500.0,
            &mut full_cache,
        );
        assert_same_cell_frame(&after_document_change, &full_after_document_change);
        assert_eq!(
            document_visits, full_cache.test_traversal_visits,
            "document replacement must rebuild cached subtree bounds"
        );
    }

    fn benchmark_saved_document(label: &str, relative_path: &str, cols: u16, rows: u16) {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative_path);
        let mut document = crate::reader::load_page(&path, cols, rows).unwrap();
        let node_count = document.tree().iter().count();
        let root_id = document.root_element().id;
        let root_height = document
            .get_node(root_id)
            .map(|root| root.scroll_height())
            .unwrap_or_default();
        let body_height = document
            .query_selector("body")
            .ok()
            .flatten()
            .and_then(|body_id| document.get_node(body_id))
            .map(|body| body.scroll_height())
            .unwrap_or_default();
        let document_height = f64::from(root_height.max(body_height));
        let viewport_height =
            f64::from(document.viewport().window_size.1) / document.viewport().scale() as f64;
        let scroll_range = (document_height - viewport_height).max(0.0);

        let mut cache = RenderCache::default();
        let cold_started = Instant::now();
        let _cold =
            render_document_at_scroll_with_cache(&document, cols, rows, label, 0.0, &mut cache);
        let cold_elapsed = cold_started.elapsed();
        let cold_visits = cache.test_traversal_visits;

        let mut full_cold_cache = RenderCache::default();
        full_cold_cache.test_force_unculled_traversal = true;
        let full_cold_started = Instant::now();
        let full_cold = render_document_at_scroll_with_cache(
            &document,
            cols,
            rows,
            label,
            0.0,
            &mut full_cold_cache,
        );
        let full_cold_elapsed = full_cold_started.elapsed();
        assert_same_cell_frame(&_cold, &full_cold);

        let page_down_offset = (scroll_range * 0.55).max(0.0);
        let warm_started = Instant::now();
        let warm = render_document_at_scroll_with_cache(
            &document,
            cols,
            rows,
            label,
            page_down_offset,
            &mut cache,
        );
        let warm_elapsed = warm_started.elapsed();
        let warm_visits = cache.test_traversal_visits;

        let mut full_cache = RenderCache::default();
        full_cache.test_force_unculled_traversal = true;
        let full_started = Instant::now();
        let full = render_document_at_scroll_with_cache(
            &document,
            cols,
            rows,
            label,
            page_down_offset,
            &mut full_cache,
        );
        let full_elapsed = full_started.elapsed();
        assert_same_cell_frame(&warm, &full);
        assert!(
            warm_visits < full_cache.test_traversal_visits,
            "saved {label} document should cull offscreen descendants"
        );

        let resize_cols = cols.saturating_add(20);
        let resize_rows = rows.saturating_add(6);
        let resize_layout_started = Instant::now();
        document.set_viewport(crate::viewport_for_reader_terminal(
            resize_cols,
            resize_rows,
        ));
        document.resolve(0.0);
        let resize_layout_elapsed = resize_layout_started.elapsed();
        let resize_started = Instant::now();
        let resized = render_document_at_scroll_with_cache(
            &document,
            resize_cols,
            resize_rows,
            label,
            0.0,
            &mut cache,
        );
        let resize_elapsed = resize_started.elapsed();
        let resize_visits = cache.test_traversal_visits;
        let mut full_resize_cache = RenderCache::default();
        full_resize_cache.test_force_unculled_traversal = true;
        let full_resized = render_document_at_scroll_with_cache(
            &document,
            resize_cols,
            resize_rows,
            label,
            0.0,
            &mut full_resize_cache,
        );
        assert_same_cell_frame(&resized, &full_resized);
        assert_eq!(resize_visits, full_resize_cache.test_traversal_visits);

        eprintln!(
            "{label}: nodes={node_count}; page-down={page_down_offset:.0}px; visits cold={cold_visits}, full-cold={}; warm={warm_visits}, full={}; time cold={cold_elapsed:?}, full-cold={full_cold_elapsed:?}, warm={warm_elapsed:?}, full={full_elapsed:?}; resize layout={resize_layout_elapsed:?}, resize render/rebuild={resize_elapsed:?}, visits={resize_visits}",
            full_cold_cache.test_traversal_visits, full_cache.test_traversal_visits,
        );
    }

    #[test]
    fn saved_documents_measure_cold_warm_resize_rendering_with_full_frame_parity() {
        benchmark_saved_document(
            "Philippines",
            "tests/fixtures/wikipedia/en.wikipedia.org/wiki/Philippines.html",
            127,
            39,
        );
        benchmark_saved_document(
            "Read the Docs",
            "tests/fixtures/rtd/sphinx-rtd-theme.readthedocs.io/en/stable/index.html",
            80,
            25,
        );
    }

    fn linked_row(screen: &Screen, link: NodeId) -> Option<u16> {
        screen
            .cells
            .iter()
            .enumerate()
            .find(|(_, cell)| cell.link == Some(link))
            .map(|(index, _)| (index / usize::from(screen.cols)) as u16)
    }

    fn has_raster_color(cell: &Cell, color: Color) -> bool {
        (cell.symbol == '▄' && (cell.foreground == color || cell.background == color))
            || (cell.symbol == ' ' && cell.background == color)
    }

    fn canvas_test_document(html: &str, color_scheme: ColorScheme) -> HtmlDocument {
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(Viewport::new(320, 180, 1.0, color_scheme)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        document
    }

    #[test]
    fn page_canvas_uses_light_ua_canvas_for_normal_scheme_with_dark_reader_viewport() {
        let document = canvas_test_document(
            "<!doctype html><html><body><p>BLACK</p></body></html>",
            ColorScheme::Dark,
        );
        let screen = render_document(&document, 40, 10, "page");

        let black_text = screen
            .cells
            .iter()
            .find(|cell| cell.symbol == 'B')
            .unwrap_or_else(|| panic!("page text is not painted:\n{}", visible_frame(&screen)));
        assert_eq!(
            black_text.background,
            Color::Rgb {
                r: 255,
                g: 255,
                b: 255
            },
            "transparent root and body backgrounds should reveal the light UA canvas"
        );
        assert_eq!(black_text.foreground, Color::Rgb { r: 0, g: 0, b: 0 });
        let status = &screen.cells[9 * usize::from(screen.cols)];
        assert_eq!(
            status.background,
            Color::Rgb {
                r: 17,
                g: 26,
                b: 43
            },
            "page canvas must not change the status row"
        );
    }

    #[test]
    fn dark_supported_root_uses_canvas_text_default_but_preserves_authored_black() {
        let fixture = FixtureDir::new();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r##"<!doctype html><html style="color-scheme:dark"><head><style>
                body{margin:0;font:16px/20px monospace}
                p{margin:0}
            </style></head><body>
                <p>Night log</p>
                <p style="color:black">Authored black</p>
            </body></html>"##,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 40, 10).unwrap();
        let screen = render_document(&document, 40, 10, "page");
        let night_log = document
            .query_selector("p")
            .unwrap()
            .expect("default-color paragraph exists");
        let computed_default_color =
            parse_color(&document.resolved_style_value(night_log, "color"));
        let default_text = screen
            .cells
            .iter()
            .find(|cell| cell.symbol == 'N')
            .expect("default root text is painted");
        let authored_black = screen
            .cells
            .iter()
            .find(|cell| cell.symbol == 'A')
            .expect("explicitly black text is painted");

        assert_eq!(
            computed_default_color,
            Some(Color::Rgb {
                r: 232,
                g: 232,
                b: 232
            }),
            "dark-scheme CanvasText currently computes to the engine's #e8e8e8 palette"
        );
        assert_eq!(
            authored_black.foreground,
            Color::Rgb { r: 0, g: 0, b: 0 },
            "an authored black color should continue to override the user-agent default"
        );
        assert_eq!(
            default_text.foreground,
            Color::Rgb {
                r: 232,
                g: 232,
                b: 232
            },
            "the inherited default color should resolve to CanvasText for a dark-supported root"
        );
        assert_eq!(
            default_text.background,
            Color::Rgb {
                r: 30,
                g: 30,
                b: 30
            },
            "the dark root canvas should remain unchanged"
        );
    }

    #[test]
    fn default_root_keeps_light_canvas_text_under_dark_terminal_scheme() {
        let fixture = FixtureDir::new();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><body><p style="margin:0;font:16px/20px monospace">Day log</p></body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 40, 10).unwrap();
        let screen = render_document(&document, 40, 10, "page");
        let text = screen
            .cells
            .iter()
            .find(|cell| cell.symbol == 'D')
            .expect("default root text is painted");

        assert_eq!(
            text.foreground,
            Color::Rgb { r: 0, g: 0, b: 0 },
            "the default light root should use light-scheme CanvasText"
        );
        assert_eq!(
            text.background,
            Color::Rgb {
                r: 255,
                g: 255,
                b: 255
            },
            "the default light root should keep its white canvas"
        );
        let root = document
            .query_selector("html")
            .unwrap()
            .expect("document root exists");
        assert_eq!(
            document.resolved_style_value(root, "color-scheme"),
            "normal",
            "the terminal UA color default should preserve CSSOM's normal initial value"
        );
    }

    #[test]
    fn explicit_normal_system_colors_use_light_on_dark_preference() {
        let fixture = FixtureDir::new();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html style="color-scheme:normal"><head><style>
                body{margin:0;font:16px/20px monospace}
                p{margin:0}
            </style></head><body>
                <p style="color:CanvasText;background-color:Canvas">Day log</p>
                <p style="color:black">Authored black</p>
            </body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 40, 10).unwrap();
        let screen = render_document(&document, 40, 10, "page");
        let day_log = document
            .query_selector("p")
            .unwrap()
            .expect("CanvasText paragraph exists");
        let computed_default_color = parse_color(&document.resolved_style_value(day_log, "color"));
        let default_text = screen
            .cells
            .iter()
            .find(|cell| cell.symbol == 'D')
            .expect("default root text is painted");
        let authored_black = screen
            .cells
            .iter()
            .find(|cell| cell.symbol == 'A')
            .expect("explicitly black text is painted");

        assert_eq!(
            computed_default_color,
            Some(Color::Rgb { r: 0, g: 0, b: 0 }),
            "normal-scheme CanvasText should remain light even with a dark system preference"
        );
        assert_eq!(default_text.foreground, Color::Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(
            default_text.background,
            Color::Rgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
        assert_eq!(authored_black.foreground, Color::Rgb { r: 0, g: 0, b: 0 });
    }

    #[test]
    fn nested_normal_system_colors_use_light_on_dark_preference() {
        let fixture = FixtureDir::new();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html style="color-scheme:light"><body>
                <p id="root" style="color:CanvasText;background-color:Canvas">Root light</p>
                <p id="nested" style="color-scheme:normal;color:CanvasText;background-color:Canvas">Nested normal</p>
            </body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 40, 10).unwrap();
        let nested = document
            .query_selector("#nested")
            .unwrap()
            .expect("nested normal element exists");
        assert_eq!(
            document.resolved_style_value(nested, "color-scheme"),
            "normal"
        );
        assert_eq!(
            parse_color(&document.resolved_style_value(nested, "color")),
            Some(Color::Rgb { r: 0, g: 0, b: 0 }),
            "nested normal should use light CanvasText under a dark preference"
        );
        assert_eq!(
            parse_color(&document.resolved_style_value(nested, "background-color")),
            Some(Color::Rgb {
                r: 255,
                g: 255,
                b: 255
            })
        );
    }

    #[test]
    fn light_dark_system_colors_still_follow_dark_preference() {
        let fixture = FixtureDir::new();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html style="color-scheme:light dark"><p id="text" style="color:CanvasText;background-color:Canvas">Either log</p></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 40, 10).unwrap();
        let text = document
            .query_selector("#text")
            .unwrap()
            .expect("light dark text exists");
        assert_eq!(
            parse_color(&document.resolved_style_value(text, "color")),
            Some(Color::Rgb {
                r: 232,
                g: 232,
                b: 232
            })
        );
        assert_eq!(
            parse_color(&document.resolved_style_value(text, "background-color")),
            Some(Color::Rgb {
                r: 30,
                g: 30,
                b: 30
            })
        );
    }

    #[test]
    fn normal_scheme_does_not_change_dark_prefers_color_scheme_media() {
        let fixture = FixtureDir::new();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html style="color-scheme:normal"><style>
                @media(prefers-color-scheme:dark){#media{background-color:#010203}}
            </style><p id="media">Media log</p></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 40, 10).unwrap();
        let media = document
            .query_selector("#media")
            .unwrap()
            .expect("media query control exists");
        assert_eq!(
            parse_color(&document.resolved_style_value(media, "background-color")),
            Some(Color::Rgb { r: 1, g: 2, b: 3 }),
            "prefers-color-scheme:dark should remain active independently of system-color mapping"
        );
    }

    #[test]
    fn page_canvas_propagates_body_background_below_a_short_body() {
        let document = canvas_test_document(
            "<!doctype html><html><body style='background-color:#123456'>short</body></html>",
            ColorScheme::Light,
        );
        let screen = render_document(&document, 40, 10, "page");

        assert_eq!(
            screen.cells[7 * usize::from(screen.cols)].background,
            Color::Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56
            },
            "the propagated body canvas should continue below the body's short box"
        );
    }

    #[test]
    fn transparent_canvas_uses_explicit_root_color_scheme() {
        let dark_document = canvas_test_document(
            "<!doctype html><html style='color-scheme:dark'><body>dark</body></html>",
            ColorScheme::Light,
        );
        let dark_screen = render_document(&dark_document, 40, 10, "dark");
        assert_eq!(
            dark_screen.cells[0].background,
            Color::Rgb {
                r: 30,
                g: 30,
                b: 30
            }
        );

        let listed_scheme_document = canvas_test_document(
            "<!doctype html><html style='color-scheme:light dark'><body>either</body></html>",
            ColorScheme::Dark,
        );
        let listed_scheme_screen = render_document(&listed_scheme_document, 40, 10, "either");
        assert_eq!(
            listed_scheme_screen.cells[0].background,
            Color::Rgb {
                r: 30,
                g: 30,
                b: 30
            },
            "a root that supports both schemes should follow the viewport preference"
        );

        let light_document = canvas_test_document(
            "<!doctype html><html style='color-scheme:light'><body>light</body></html>",
            ColorScheme::Dark,
        );
        let light_screen = render_document(&light_document, 40, 10, "light");
        assert_eq!(
            light_screen.cells[0].background,
            Color::Rgb {
                r: 255,
                g: 255,
                b: 255
            },
            "an explicit root color-scheme should select its supported UA Canvas palette"
        );
    }

    #[test]
    fn long_body_canvas_preserves_white_background_under_transparent_image() {
        let fixture = FixtureDir::new();
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_fn(80, 40, |x, _| {
            if x < 40 {
                image::Rgba([0, 0, 0, 0])
            } else {
                image::Rgba([0, 0x6d, 0xa2, 255])
            }
        })
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
        fs::write(fixture.0.join("trail.png"), png.into_inner()).unwrap();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r##"<!doctype html><html><head><style>
                body{background:white;color:#222;margin:0;font:16px/20px monospace}
                p{margin:0}
                img{display:block;width:80px;height:40px}
                section{height:1100px}
            </style></head><body>
                <p>Trail register</p>
                <a href="north.html"><img src="trail.png" alt="North trail"></a>
                <section>Trail conditions</section>
                <p>Last stop</p>
            </body></html>"##,
        )
        .unwrap();
        let document = crate::reader::load_page(&page, 40, 10).unwrap();
        let screen = render_document(&document, 40, 10, "page");
        let image_id = document.query_selector("img").unwrap().unwrap();
        let image = document
            .get_node(image_id)
            .unwrap()
            .element_data()
            .unwrap()
            .raster_image_data();
        assert!(image.is_some(), "the local raster image should be loaded");

        let title = screen
            .cells
            .iter()
            .find(|cell| cell.symbol == 'T')
            .expect("long body title is painted");
        assert_eq!(
            title.foreground,
            Color::Rgb {
                r: 34,
                g: 34,
                b: 34
            }
        );
        assert_eq!(
            title.background,
            Color::Rgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
        assert_eq!(
            screen.cells[usize::from(screen.cols)].background,
            Color::Rgb {
                r: 255,
                g: 255,
                b: 255
            },
            "the transparent half of the image should retain the propagated white body backdrop"
        );
        assert!(
            screen.cells[usize::from(screen.cols) + 7].background
                != (Color::Rgb {
                    r: 255,
                    g: 255,
                    b: 255
                })
                || screen.cells[usize::from(screen.cols) + 7].foreground
                    != (Color::Rgb {
                        r: 255,
                        g: 255,
                        b: 255
                    })
                || screen.cells[usize::from(screen.cols) + 7].symbol != ' ',
            "the image's painted blue half should remain visible: {:?}",
            screen.cells[usize::from(screen.cols) + 7]
        );
    }

    #[test]
    fn page_root_background_is_canvas_while_body_background_stays_box_painted() {
        let document = canvas_test_document(
            "<!doctype html><html style='background-color:#112233'><body style='margin:0;height:20px;background-color:#445566'>short</body></html>",
            ColorScheme::Light,
        );
        let screen = render_document(&document, 40, 10, "page");

        assert_eq!(
            screen.cells[5 * usize::from(screen.cols)].background,
            Color::Rgb {
                r: 0x11,
                g: 0x22,
                b: 0x33
            },
            "an opaque root background should remain the canvas outside the body box"
        );
        assert_eq!(
            screen.cells[0].background,
            Color::Rgb {
                r: 0x44,
                g: 0x55,
                b: 0x66
            },
            "the body's own background should still paint its box"
        );
    }

    fn raster_caption_screen(
        css: &str,
        content: &str,
    ) -> (FixtureDir, Screen, BoxRect, BoxRect, NodeId) {
        let fixture = FixtureDir::new();
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(8, 8, image::Rgba([128, 128, 128, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        fs::write(fixture.0.join("raster.png"), png.into_inner()).unwrap();
        let page = fixture.0.join("index.html");
        let html = format!(
            r#"<!doctype html><html><head><style>
                html,body{{margin:0}}
                #raster{{display:block;width:16px;height:44px}}
                #caption{{margin:0;font:16px/20px monospace}}
                a{{font:16px/20px monospace}}
                {css}
            </style></head><body>{content}</body></html>"#
        );
        fs::write(&page, html).unwrap();
        let document = crate::reader::load_page(&page, 12, 12).unwrap();
        let raster_rect = crate::element_rect(&document, "#raster").unwrap();
        let caption_rect = crate::element_rect(&document, "#caption").unwrap();
        let caption_link = document.query_selector("#caption-link").unwrap().unwrap();
        let screen = render_document(&document, 12, 12, "12×12");
        (fixture, screen, raster_rect, caption_rect, caption_link)
    }

    fn missing_image_fixture(
        css: &str,
        content: &str,
        cols: u16,
        rows: u16,
    ) -> (FixtureDir, HtmlDocument, BoxRect, BoxRect, NodeId) {
        let fixture = FixtureDir::new();
        let page = fixture.0.join("index.html");
        let html = format!(
            r#"<!doctype html><html><head><style>
                *{{box-sizing:border-box}}
                html,body{{margin:0}}
                body{{font:16px/20px monospace}}
                #missing{{display:block;width:112px;height:44px;border:1px solid gray;padding:2px}}
                #following{{display:block;font:16px/20px monospace}}
                {css}
            </style></head><body>{content}</body></html>"#
        );
        fs::write(&page, html).unwrap();
        let document = crate::reader::load_page(&page, cols, rows).unwrap();
        let image_rect = crate::element_rect(&document, "#missing").unwrap();
        let following_rect = crate::element_rect(&document, "#following").unwrap();
        let link = document.query_selector("#following").unwrap().unwrap();
        (fixture, document, image_rect, following_rect, link)
    }

    fn raster_link_fixture(
        css: &str,
        content: &str,
        cols: u16,
        rows: u16,
    ) -> (FixtureDir, HtmlDocument, Screen) {
        let fixture = FixtureDir::new();
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 0]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        fs::write(fixture.0.join("image.png"), png.into_inner()).unwrap();
        fs::write(
            fixture.0.join("detail.html"),
            "<!doctype html><title>Sample details</title><main>Mineral inventory</main>",
        )
        .unwrap();
        let page = fixture.0.join("index.html");
        let html = format!(
            r#"<!doctype html><html><head><title>Inventory</title><style>
                html,body{{margin:0}}
                img{{display:block;width:80px;height:40px}}
                {css}
            </style></head><body>{content}</body></html>"#
        );
        fs::write(&page, html).unwrap();
        let document = crate::reader::load_page(&page, cols, rows).unwrap();
        let screen = render_document(&document, cols, rows, format!("{cols}×{rows}"));
        (fixture, document, screen)
    }

    fn raster_screen(cols: u16, rows: u16) -> Screen {
        Screen {
            cols,
            rows,
            content_cols: cols,
            cells: vec![Cell::default(); usize::from(cols) * usize::from(rows)],
            text_lines: Vec::new(),
            button: None,
            select_popup_rects: Vec::new(),
            form_overlay: crate::forms::FormRenderOverlay::default(),
            scroll_target: None,
            status: String::new(),
            clip: CellRect {
                x: 0,
                y: 0,
                width: cols,
                height: rows.saturating_sub(1),
            },
            overflow_clip: CellRect {
                x: 0,
                y: 0,
                width: cols,
                height: rows.saturating_sub(1),
            },
            table_cell_row_shift: 0,
            page_scroll_y: 0.0,
            scrollbar: None,
            fallback_dom_order_counter: 1_000_000_000,
        }
    }

    fn grapheme_projection_document() -> HtmlDocument {
        HtmlDocument::from_html(
            r##"<!doctype html><html><head><style>html,body,p{margin:0;padding:0}p{font:16px/16px monospace}</style></head><body><p id="text">e&#x301; กิ <a id="link" href="#">👨‍👩‍👧‍👦</a>X</p></body></html>"##,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(32, 4)),
                ..DocumentConfig::default()
            },
        )
    }

    const GRAPHEME_SAMPLE: &str = "e\u{301} กิ 👨‍👩‍👧‍👦X";

    #[test]
    fn inline_text_keeps_complete_graphemes_in_rows_ansi_and_hit_cells() {
        let mut document = grapheme_projection_document();
        document.resolve(0.0);
        let link = document.query_selector("#link").unwrap().unwrap();
        let actual_screen = render_document(&document, 32, 4, "32×4");
        let (actual_row, actual_text) = (0..3)
            .find_map(|row| {
                let text = actual_screen.row_text(row);
                text.contains(GRAPHEME_SAMPLE).then_some((row, text))
            })
            .expect("the actual inline layout retains the complete graphemes");
        assert!(actual_text.starts_with(GRAPHEME_SAMPLE));
        let actual_start = usize::from(actual_row) * usize::from(actual_screen.cols);
        let emoji_col = actual_screen.cells
            [actual_start..actual_start + usize::from(actual_screen.cols)]
            .iter()
            .position(|cell| cell.symbol == '👨')
            .expect("the linked emoji cell is painted") as u16;
        assert!(actual_screen.cells[actual_start + usize::from(emoji_col) + 1].continuation);
        assert_eq!(actual_screen.link_at(emoji_col, actual_row), Some(link));
        assert_eq!(actual_screen.link_at(emoji_col + 1, actual_row), Some(link));
        let mut actual_ansi = Cursor::new(Vec::new());
        draw(&mut actual_ansi, &actual_screen).unwrap();
        let actual_ansi = String::from_utf8(actual_ansi.into_inner()).unwrap();
        for grapheme in ["e\u{301}", "กิ", "👨‍👩‍👧‍👦", "X"] {
            assert!(
                actual_ansi.contains(grapheme),
                "ANSI output: {actual_ansi:?}"
            );
        }

        let mut screen = raster_screen(32, 4);
        let rect = BoxRect {
            x: 0.0,
            y: 0.0,
            width: 32.0 * CHAR_WIDTH_PX as f32,
            height: 4.0 * LINE_HEIGHT_PX as f32,
        };

        draw_inline_run_text(
            &mut screen,
            GRAPHEME_SAMPLE,
            0,
            0,
            Color::White,
            None,
            false,
            false,
            None,
            None,
            None,
            rect,
            None,
        );
        let row = screen.row_text(0);
        assert!(row.starts_with(GRAPHEME_SAMPLE), "row text: {row:?}");
        assert_eq!(screen.cells[4].symbol, '👨');
        assert!(
            screen.cells[5].continuation,
            "the wide grapheme owns two cells"
        );
        assert_eq!(
            screen.cells[6].symbol, 'X',
            "the next glyph follows at cell six"
        );
        assert!(
            screen.cells[6].grapheme_tail.is_none(),
            "plain chars need no tail allocation"
        );

        let mut linked = raster_screen(32, 4);
        draw_inline_run_text(
            &mut linked,
            "👨‍👩‍👧‍👦X",
            0,
            0,
            Color::White,
            None,
            false,
            false,
            Some(link),
            None,
            None,
            rect,
            None,
        );
        assert_eq!(linked.link_at(0, 0), Some(link));
        assert_eq!(linked.link_at(1, 0), Some(link));
        assert_eq!(
            linked.cells[2].symbol, 'X',
            "the hit cells match the two-cell width"
        );
        assert_eq!(linked.link_at(3, 0), None);

        let mut output = Cursor::new(Vec::new());
        draw(&mut output, &screen).unwrap();
        let output = String::from_utf8(output.into_inner()).unwrap();
        assert!(output.contains(GRAPHEME_SAMPLE), "ANSI output: {output:?}");
    }

    #[test]
    fn broken_image_fallback_keeps_complete_grapheme_clusters() {
        let text = "e\u{301}กิ👨‍👩‍👧‍👦X";
        let mut screen = raster_screen(12, 3);

        draw_image_fallback_text(text, 0, 12, 0, 2, &mut screen);

        assert!(
            screen.row_text(0).starts_with(text),
            "row: {:?}",
            screen.row_text(0)
        );
        assert_eq!(screen.cells[2].symbol, '👨');
        assert!(screen.cells[3].continuation);
        assert_eq!(screen.cells[4].symbol, 'X');
    }

    #[test]
    fn backup_text_path_keeps_complete_graphemes_in_rows_and_ansi() {
        let mut document = grapheme_projection_document();
        document.resolve(0.0);
        let paragraph = document.query_selector("#text").unwrap().unwrap();
        let rect = crate::element_rect(&document, "#text").unwrap();
        let runs = [TextRun {
            text: GRAPHEME_SAMPLE.to_string(),
            color: Color::White,
            background: None,
            bold: false,
            italic: false,
            link: None,
            control: None,
            line_break: false,
        }];
        let mut screen = raster_screen(32, 4);

        draw_text_runs(&document, paragraph, rect, &runs, "", (0.0, 0), &mut screen);

        let row = screen.row_text(0);
        assert!(row.starts_with(GRAPHEME_SAMPLE), "row text: {row:?}");
        assert_eq!(screen.cells[4].symbol, '👨');
        assert!(
            screen.cells[5].continuation,
            "the wide grapheme owns two cells"
        );
        assert_eq!(
            screen.cells[6].symbol, 'X',
            "the next glyph follows at cell six"
        );

        let mut output = Cursor::new(Vec::new());
        draw(&mut output, &screen).unwrap();
        let output = String::from_utf8(output.into_inner()).unwrap();
        assert!(output.contains(GRAPHEME_SAMPLE), "ANSI output: {output:?}");
    }

    #[test]
    fn repainting_a_wide_grapheme_clears_its_stale_hit_cells() {
        let mut document = grapheme_projection_document();
        document.resolve(0.0);
        let link = document.query_selector("#link").unwrap().unwrap();
        let mut screen = raster_screen(8, 2);
        let rect = BoxRect {
            x: 0.0,
            y: 0.0,
            width: 8.0 * CHAR_WIDTH_PX as f32,
            height: 2.0 * LINE_HEIGHT_PX as f32,
        };

        draw_inline_run_text(
            &mut screen,
            "👨‍👩‍👧‍👦",
            0,
            0,
            Color::White,
            None,
            false,
            false,
            Some(link),
            None,
            None,
            rect,
            None,
        );
        draw_inline_run_text(
            &mut screen,
            "x",
            0,
            0,
            Color::White,
            None,
            false,
            false,
            None,
            None,
            None,
            rect,
            None,
        );

        assert_eq!(screen.row_text(0), "x");
        assert_eq!(
            screen.link_at(1, 0),
            None,
            "the old wide continuation is cleared"
        );
        assert!(!screen.cells[1].continuation);
    }

    #[test]
    fn leading_combining_marks_survive_a_base_at_the_same_cell() {
        let mut document = grapheme_projection_document();
        document.resolve(0.0);
        let paragraph = document.query_selector("#text").unwrap().unwrap();
        let link = document.query_selector("#link").unwrap().unwrap();
        let rect = BoxRect {
            x: 0.0,
            y: 0.0,
            width: 32.0 * CHAR_WIDTH_PX as f32,
            height: 4.0 * LINE_HEIGHT_PX as f32,
        };
        let text = "\u{301}a";

        let mut inline = raster_screen(32, 4);
        draw_inline_run_text(
            &mut inline,
            text,
            0,
            0,
            Color::White,
            None,
            false,
            false,
            Some(link),
            None,
            None,
            rect,
            None,
        );
        assert!(inline.row_text(0).starts_with(text));
        assert_eq!(inline.cells[0].grapheme_tail.as_deref(), Some("a"));

        let runs = [TextRun {
            text: text.to_string(),
            color: Color::White,
            background: None,
            bold: false,
            italic: false,
            link: None,
            control: None,
            line_break: false,
        }];
        let mut backup = raster_screen(32, 4);
        draw_text_runs(&document, paragraph, rect, &runs, "", (0.0, 0), &mut backup);
        assert!(backup.row_text(0).starts_with(text));
        assert_eq!(backup.cells[0].grapheme_tail.as_deref(), Some("a"));
    }

    fn emphasis_projection_document() -> HtmlDocument {
        HtmlDocument::from_html(
            r##"<!doctype html><html><head><style>
                html,body,p{margin:0;padding:0}
                p{font:16px/16px monospace}
                .bold{font-weight:700}
                .semi{font-weight:600}
                .medium{font-weight:500}
                .italic{font-style:italic}
                .oblique{font-style:oblique}
                .bold-italic{font-weight:700;font-style:italic}
                .normal{font-weight:normal;font-style:normal}
            </style></head><body><p id="text">plain <span class="bold">bold</span> <span class="semi">semi</span> <span class="medium">medium</span> <span class="italic">italic</span> <span class="oblique">oblique</span> <span class="bold-italic"><span class="normal">regular</span></span> <a id="link" href="#">link</a> tail</p></body></html>"##,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(80, 6)),
                ..DocumentConfig::default()
            },
        )
    }

    fn ansi_text_attributes(ansi: &str) -> (String, Vec<(bool, bool)>) {
        let mut bold = false;
        let mut italic = false;
        let mut text = String::new();
        let mut attributes = Vec::new();
        let mut chars = ansi.chars().peekable();
        while let Some(character) = chars.next() {
            if character == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
                let mut sequence = String::new();
                while let Some(character) = chars.next() {
                    if character == 'm' {
                        let codes = sequence
                            .split(';')
                            .map(|code| code.parse::<u16>().unwrap_or_default())
                            .collect::<Vec<_>>();
                        let mut index = 0;
                        while index < codes.len() {
                            match codes[index] {
                                0 => {
                                    bold = false;
                                    italic = false;
                                }
                                1 => bold = true,
                                3 => italic = true,
                                22 => bold = false,
                                23 => italic = false,
                                38 | 48 if codes.get(index + 1) == Some(&2) => index += 4,
                                38 | 48 if codes.get(index + 1) == Some(&5) => index += 2,
                                _ => {}
                            }
                            index += 1;
                        }
                        break;
                    }
                    if character == 'H' || character == 'J' || character == 'K' {
                        break;
                    }
                    sequence.push(character);
                }
                continue;
            }
            text.push(character);
            attributes.push((bold, italic));
        }
        (text, attributes)
    }

    fn assert_ansi_run_attributes(
        ansi: &str,
        label: &str,
        expected_bold: bool,
        expected_italic: bool,
    ) {
        let (text, attributes) = ansi_text_attributes(ansi);
        let byte_start = text
            .find(label)
            .unwrap_or_else(|| panic!("missing {label:?} in {text:?}"));
        let char_start = text[..byte_start].chars().count();
        let observed = &attributes[char_start..char_start + label.chars().count()];
        assert_eq!(
            observed,
            vec![(expected_bold, expected_italic); label.chars().count()],
            "SGR state for {label:?} in {ansi:?}"
        );
    }

    fn assert_emphasis_labels(ansi: &str) {
        for (label, bold, italic) in [
            ("plain", false, false),
            ("bold", true, false),
            ("semi", true, false),
            ("medium", false, false),
            ("italic", false, true),
            ("oblique", false, true),
            ("regular", false, false),
            ("link", false, false),
            ("tail", false, false),
        ] {
            assert_ansi_run_attributes(ansi, label, bold, italic);
        }
        let reset = ansi
            .rfind("\u{1b}[0m")
            .expect("the frame ends with an SGR reset");
        let last_text = ansi.find("tail").expect("the unstyled text is emitted");
        assert!(reset > last_text, "frame reset follows the text: {ansi:?}");
    }

    #[test]
    fn inline_computed_emphasis_survives_to_cells_and_terminal_sgr() {
        let mut document = emphasis_projection_document();
        document.resolve(0.0);
        let screen = render_document(&document, 80, 6, "80×6");
        let rendered = (0..5)
            .map(|row| screen.row_text(row))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(rendered.contains("plain bold semi medium italic oblique regular link tail"));
        let mut output = Cursor::new(Vec::new());
        draw(&mut output, &screen).unwrap();
        assert_emphasis_labels(&String::from_utf8(output.into_inner()).unwrap());
    }

    #[test]
    fn backup_text_path_preserves_computed_emphasis_and_nested_overrides() {
        let mut document = emphasis_projection_document();
        document.resolve(0.0);
        let paragraph = document.query_selector("#text").unwrap().unwrap();
        let rect = crate::element_rect(&document, "#text").unwrap();
        let runs = inline_runs(&document, paragraph);
        let mut screen = raster_screen(80, 6);

        draw_text_runs(&document, paragraph, rect, &runs, "", (0.0, 0), &mut screen);

        let mut output = Cursor::new(Vec::new());
        draw(&mut output, &screen).unwrap();
        assert_emphasis_labels(&String::from_utf8(output.into_inner()).unwrap());
    }

    #[test]
    fn chrome_status_and_raster_cells_reset_text_emphasis() {
        let mut chrome = raster_screen(8, 3);
        write_styled_text_cell(
            &mut chrome,
            0,
            0,
            "x",
            Color::White,
            None,
            true,
            true,
            None,
            None,
            None,
            None,
        );
        set_box_border_symbol(&mut chrome, 0, 0, '─', Color::White, Color::Black, None);
        assert!(!chrome.cells[0].bold && !chrome.cells[0].italic);

        let status_index = usize::from(chrome.rows - 1) * usize::from(chrome.cols);
        chrome.cells[status_index].bold = true;
        chrome.cells[status_index].italic = true;
        draw_status(&mut chrome);
        assert!(!chrome.cells[status_index].bold && !chrome.cells[status_index].italic);

        let mut raster = raster_screen(1, 2);
        raster.cells[0].bold = true;
        raster.cells[0].italic = true;
        draw_raster_css_rect(
            BoxRect {
                x: 0.0,
                y: 0.0,
                width: CHAR_WIDTH_PX as f32,
                height: LINE_HEIGHT_PX as f32,
            },
            &quadrant_raster([[255, 0, 0, 255]; 4]),
            &mut raster,
        );
        assert!(!raster.cells[0].bold && !raster.cells[0].italic);
    }

    fn draw_raster_css_rect(rect: BoxRect, image: &RasterImageData, screen: &mut Screen) {
        draw_raster_image(raster_destination_rect(rect), image, screen);
    }

    fn raster_cell(image: RasterImageData, background: Color) -> Cell {
        let mut screen = raster_screen(1, 2);
        screen.cells[0].background = background;
        draw_raster_css_rect(
            BoxRect {
                x: 0.0,
                y: 0.0,
                width: CHAR_WIDTH_PX as f32,
                height: LINE_HEIGHT_PX as f32,
            },
            &image,
            &mut screen,
        );
        screen.cells[0].clone()
    }

    fn quadrant_raster(colors: [[u8; 4]; 4]) -> RasterImageData {
        let width = 16;
        let height = 16;
        let mut pixels = vec![0; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let quadrant = usize::from(y >= height / 2) * 2 + usize::from(x >= width / 2);
                let index = (y * width + x) * 4;
                pixels[index..index + 4].copy_from_slice(&colors[quadrant]);
            }
        }
        RasterImageData::new(width as u32, height as u32, Arc::new(pixels))
    }

    fn collapsed_infobox_screen() -> (Screen, CellRect, u16) {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            table{width:320px;table-layout:fixed;border:2px solid #34445a;border-collapse:collapse}
            td{height:32px;padding:0 4px;border-top:2px solid #a2a9b1}
            td:first-child{width:88px}
        </style></head><body>
            <table id="target">
                <tbody>
                    <tr><td colspan="2">Infobox title</td></tr>
                    <tr><td>Born</td><td id="divider">Place and date</td></tr>
                    <tr><td>Service</td><td>Years and details</td></tr>
                </tbody>
            </table>
        </body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(60, 12)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let table_rect = crate::element_rect(&document, "#target").unwrap();
        let divider_rect = crate::element_rect(&document, "#divider").unwrap();
        let screen = render_document(&document, 60, 12, "60×12");
        let (x, y, width, height) = pixel_rect(table_rect, &screen);
        let (_, divider_y, divider_width, _) = pixel_rect(divider_rect, &screen);
        assert!(width > 0 && height > 0 && divider_width > 0);
        (
            screen,
            CellRect {
                x,
                y,
                width,
                height,
            },
            divider_y,
        )
    }

    fn border_frame(screen: &Screen) -> String {
        (0..screen.rows.saturating_sub(1))
            .map(|row| format!("{row:02} {}", screen.row_text(row)))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn inline_links_keep_their_visible_cells_as_click_targets() {
        let html = r#"<!doctype html><html><head><style>body { margin: 0; } main { padding: 0; }</style></head><body><main><p>Before <a href="next.html">linked</a>, after.</p></main></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(80, 25)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let link = document.query_selector("a").unwrap().unwrap();
        let screen = render_document(&document, 80, 25, "80×25");
        let target = (0..24).find_map(|row| {
            let text = screen.row_text(row);
            text.find("linked").map(|column| (column as u16, row))
        });
        let (column, row) = target.expect("link label is rendered");
        assert_eq!(screen.link_at(column, row), Some(link));
        assert_eq!(screen.link_at(column + 2, row), Some(link));
    }

    #[test]
    fn offscreen_inline_lines_do_not_leave_text_or_links_in_the_viewport() {
        let html = r##"<!doctype html><html><head><style>
            html,body{margin:0}
            #flow{width:160px;margin:0}
        </style></head><body>
            <p id="flow"><a id="offscreen" href="#target">OFFSCREEN-TAIL</a><br>short</p>
            <p id="target">Target</p>
        </body></html>"##;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(10, 4)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);

        let mut cache = RenderCache::default();
        let _initial =
            render_document_at_scroll_with_cache(&document, 10, 4, "10×4", 0.0, &mut cache);
        let cached =
            render_document_at_scroll_with_cache(&document, 10, 4, "10×4", 20.0, &mut cache);
        let uncached = render_document_at_scroll(&document, 10, 4, "10×4", 20.0);

        assert_eq!(cached.row_text(0), "short");
        assert_eq!(uncached.row_text(0), "short");
        assert_eq!(cached.link_at(6, 0), None);
        assert_eq!(uncached.link_at(6, 0), None);
    }

    #[test]
    fn anonymous_inline_flow_owners_render_between_block_lines_and_survive_reflow() {
        let html = r##"<!doctype html><html><head><style>
            body{background:white;color:black;font:16px/20px monospace;margin:0}
            p{margin:0}
        </style></head><body><main><p>Trail starts</p>Loose text <a id="open" href="detail.html">Open record</a><p>Trail ends</p></main><section><p>Wrapped text <a id="wrapped" href="detail.html">Wrapped record</a></p></section></body></html>"##;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_reader_terminal(90, 27)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);

        let open = document.query_selector("#open").unwrap().unwrap();
        let wrapped = document.query_selector("#wrapped").unwrap().unwrap();
        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_cache(
            &document,
            90,
            27,
            "route markers",
            0.0,
            &mut cache,
        );
        assert_eq!(screen.row_text(0), "Trail starts");
        assert_eq!(screen.row_text(1), "Loose text Open record");
        assert_eq!(screen.row_text(2), "Trail ends");
        assert_eq!(screen.row_text(3), "Wrapped text Wrapped record");
        assert_eq!(screen.link_at(11, 1), Some(open));
        assert_eq!(screen.link_at(12, 0), None);
        assert_eq!(screen.link_at(13, 3), Some(wrapped));

        let scrolled = render_document_at_scroll_with_cache(
            &document,
            90,
            27,
            "route markers",
            20.0,
            &mut cache,
        );
        assert_eq!(scrolled.row_text(0), "Loose text Open record");
        assert_eq!(scrolled.link_at(11, 0), Some(open));

        document.set_viewport(crate::viewport_for_reader_terminal(24, 27));
        document.resolve(0.0);
        let resized = render_document_at_scroll_with_cache(
            &document,
            24,
            27,
            "route markers",
            0.0,
            &mut cache,
        );
        let rows = (0..26).map(|row| resized.row_text(row)).collect::<Vec<_>>();
        assert!(rows.iter().any(|line| line.contains("Loose")), "{rows:?}");
        assert!(rows.iter().any(|line| line.contains("Open")), "{rows:?}");
        assert!(
            (0..26).any(|row| (0..24).any(|col| resized.link_at(col, row) == Some(open))),
            "resized link hit is missing: {rows:?}"
        );
    }

    #[test]
    fn bare_footer_anchor_renders_and_keeps_its_hit_after_scrolling_into_view() {
        let html = r##"<!doctype html><html><head><style>
            body{margin:0;background:white;color:black}
            img{display:block;width:80px;height:40px}
        </style></head><body><p>Field register</p><img src="sample.png" alt="Awaiting sample"><p>Survey notes</p><div style="height:650px"></div><a id="footer" href="detail.html">Open record</a></body></html>"##;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_reader_terminal(90, 27)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let footer = document.query_selector("#footer").unwrap().unwrap();
        let initial = render_document_at_scroll(&document, 90, 27, "footer", 0.0);
        assert!((0..26).all(|row| !initial.row_text(row).contains("Open record")));
        assert!((0..26).all(|row| (0..89).all(|col| initial.link_at(col, row).is_none())));

        let revealed = render_document_at_scroll(&document, 90, 27, "footer", 291.0);
        assert_eq!(revealed.row_text(25), "Open record");
        assert_eq!(revealed.link_at(0, 25), Some(footer));
        assert_eq!(revealed.link_at(10, 25), Some(footer));
    }

    #[test]
    fn progressive_prefix_renders_early_paragraph_and_bare_link_before_tail() {
        let html = r##"<!doctype html><html><head><meta charset="utf-8"><title>Progressive loading plain</title><style>
            html,body{margin:0;min-height:100%;background:#fff;color:#141e28;font:18px/1.5 Arial,sans-serif}
            main{padding:28px}
            #early-link{color:rgb(10,80,200)}
        </style></head><body><main><h1 id="early-heading">Progressive loading before the tail</h1><p id="early-paragraph">This paragraph arrived as a complete node before the streamed tail.</p><a id="early-link" href="/destination?from=early&amp;run=r17">Open the early destination</a>"##;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_reader_terminal(90, 27)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let link = document.query_selector("#early-link").unwrap().unwrap();
        let screen = render_document(&document, 90, 27, "progressive");
        let rows = (0..26).map(|row| screen.row_text(row)).collect::<Vec<_>>();
        assert!(
            rows.iter().any(|line| line.contains("paragraph arrived")),
            "early paragraph is missing: {rows:?}"
        );
        let (link_row, link_column) = rows
            .iter()
            .enumerate()
            .find_map(|(row, line)| {
                line.find("Open the early destination")
                    .map(|column| (row as u16, column as u16))
            })
            .expect("bare early link should render before the held tail");
        assert_eq!(screen.link_at(link_column, link_row), Some(link));
        assert!(!rows.iter().any(|line| line.contains("held tail")));
    }

    #[test]
    fn mixed_inline_article_sentence_keeps_text_and_link_cells() {
        let html = r#"<!doctype html><html><head><style>body{margin:0}</style></head><body><main><p>The <a id="country" href="country.html">Philippines</a>, <sup><a href="note.html">[g]</a></sup> officially the <a href="republic.html"><span>Republic of the Philippines</span></a> is an <em>archipelagic</em> country in Southeast Asia.</p></main></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(80, 25)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let country_link = document.query_selector("#country").unwrap().unwrap();
        let screen = render_document(&document, 80, 25, "80×25");
        let rendered = (0..24)
            .map(|row| screen.row_text(row))
            .collect::<Vec<_>>()
            .join(" ");
        let normalized = rendered.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            normalized.contains(
                "The Philippines, [g] officially the Republic of the Philippines is an archipelagic country in Southeast Asia."
            ),
            "article sentence lost words or inline spacing: {normalized:?}"
        );
        for word in [
            "Philippines",
            "officially",
            "Republic of the Philippines",
            "archipelagic country in Southeast Asia",
        ] {
            assert!(rendered.contains(word), "missing {word:?} in {rendered:?}");
        }
        let (column, row) = (0..24)
            .find_map(|row| {
                screen
                    .row_text(row)
                    .find("Philippines")
                    .map(|column| (column as u16, row))
            })
            .unwrap();
        assert_eq!(screen.link_at(column, row), Some(country_link));
    }

    #[test]
    fn inline_tab_labels_stay_whole_across_terminal_sizes() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            nav{display:flex;align-items:stretch}
            nav a{display:inline-flex;align-items:center;margin-right:16px;height:32px;line-height:20px;font:16px/20px monospace}
            #active{width:42px}
            #tools{width:25px}
        </style></head><body><nav><a id="active" href="article">Article</a><a id="tools" href="tools">Tools</a></nav></body></html>"#;
        for (cols, rows) in [(74, 12), (95, 24), (147, 33), (200, 33), (240, 48)] {
            let mut document = HtmlDocument::from_html(
                html,
                DocumentConfig {
                    viewport: Some(crate::viewport_for_terminal(cols, rows)),
                    ..DocumentConfig::default()
                },
            );
            document.resolve(0.0);
            let screen = render_document(&document, cols, rows, format!("{cols}×{rows}"));
            let frame = (0..rows)
                .map(|row| format!("{row:02} {}", screen.row_text(row)))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                (0..rows.saturating_sub(1)).any(|row| screen.row_text(row).contains("Article")),
                "the active tab label must stay on one line at {cols}×{rows}:\n{frame}"
            );
            assert!(
                (0..rows.saturating_sub(1)).any(|row| screen.row_text(row).contains("Tools")),
                "the adjacent tab label must stay on one line at {cols}×{rows}:\n{frame}"
            );
            let active = document.query_selector("#active").unwrap().unwrap();
            let tools = document.query_selector("#tools").unwrap().unwrap();
            let active_row = (0..rows.saturating_sub(1))
                .find(|row| screen.row_text(*row).contains("Article"))
                .unwrap();
            let tools_row = (0..rows.saturating_sub(1))
                .find(|row| screen.row_text(*row).contains("Tools"))
                .unwrap();
            assert_eq!(
                active_row, tools_row,
                "adjacent tabs share one row:\n{frame}"
            );
            let active_cols = (0..cols)
                .filter(|col| screen.link_at(*col, active_row) == Some(active))
                .collect::<Vec<_>>();
            assert_eq!(
                active_cols.len(),
                "Article".len(),
                "Article link cells:\n{frame}"
            );
            let tools_cols = (0..cols)
                .filter(|col| screen.link_at(*col, tools_row) == Some(tools))
                .collect::<Vec<_>>();
            assert_eq!(
                tools_cols.len(),
                "Tools".len(),
                "Tools link cells:\n{frame}"
            );
        }
    }

    #[test]
    fn field_guide_actions_keep_terminal_spaces_targets_and_wrap_when_tight() {
        let html = r##"<!doctype html><html><head><style>
            html,body{margin:0}
            #guide{width:300px;font:16px/20px monospace}
            nav.actions{display:flex;flex-wrap:wrap;gap:8px;width:300px}
            nav.actions a{display:block;flex:0 0 auto;white-space:nowrap}
            #tight{width:272px}
            p{margin:0;font:16px/20px monospace}
        </style></head><body><main id="guide">
            <nav class="actions" aria-label="Field guide actions">
                <a id="nav-trail" href="#trail">Trail notes</a>
                <a id="nav-species" href="#species">Species list</a>
                <a id="nav-safety" href="#safety">Safety guide</a>
            </nav>
            <nav class="actions" id="tight" aria-label="Tight actions">
                <a id="tight-trail" href="#trail">Trail notes</a>
                <a id="tight-species" href="#species">Species list</a>
                <a id="tight-safety" href="#safety">Safety guide</a>
            </nav>
            <p id="mixed">Look for <strong>bold</strong>, <em>italic</em>, and <a href="#map">map notes</a>.</p>
            <p id="break">Before the turn<br>After the turn</p>
            <p id="trail">Trail details</p><p id="species">Species details</p>
            <p id="safety">Safety details</p><p id="map">Map details</p>
        </main></body></html>"##;

        for cols in [80, 40] {
            let mut document = HtmlDocument::from_html(
                html,
                DocumentConfig {
                    viewport: Some(crate::viewport_for_terminal(cols, 18)),
                    ..DocumentConfig::default()
                },
            );
            crate::configure_terminal_text_layout(&mut document);
            document.resolve(0.0);
            let screen = render_document(&document, cols, 18, &format!("field guide {cols}"));
            let frame = (0..18)
                .map(|row| format!("{row:02} {}", screen.row_text(row)))
                .collect::<Vec<_>>()
                .join("\n");

            let links = [
                ("nav-trail", "Trail notes", "#trail"),
                ("nav-species", "Species list", "#species"),
                ("nav-safety", "Safety guide", "#safety"),
            ]
            .map(|(selector, label, target)| {
                let id = document
                    .query_selector(&format!("#{selector}"))
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    document
                        .get_node(id)
                        .unwrap()
                        .attr(blitz_dom::local_name!("href")),
                    Some(target),
                    "correct target for {label}"
                );
                assert!(
                    document.query_selector(target).unwrap().is_some(),
                    "the {label} fragment target exists"
                );
                let row = (0..17)
                    .find(|row| screen.row_text(*row).contains(label))
                    .unwrap_or_else(|| panic!("complete {label} should be visible:\n{frame}"));
                let columns = (0..cols)
                    .filter(|col| screen.link_at(*col, row) == Some(id))
                    .collect::<Vec<_>>();
                assert_eq!(
                    columns.len(),
                    label.len(),
                    "all {label} cells should point to their link at {cols} columns:\n{frame}"
                );
                (id, row, columns[0], *columns.last().unwrap())
            });

            assert_eq!(
                links.map(|link| link.1),
                [links[0].1; 3],
                "all three field guide actions should share a row at {cols} columns:\n{frame}"
            );
            assert_eq!(
                links[1].2 - links[0].3,
                2,
                "one clear blank cell separates Trail notes and Species list:\n{frame}"
            );
            assert_eq!(
                links[2].2 - links[1].3,
                2,
                "one clear blank cell separates Species list and Safety guide:\n{frame}"
            );

            let tight_trail = document.query_selector("#tight-trail").unwrap().unwrap();
            let tight_safety = document.query_selector("#tight-safety").unwrap().unwrap();
            let trail_row = (0..17)
                .find(|row| (0..cols).any(|col| screen.link_at(col, *row) == Some(tight_trail)))
                .unwrap();
            let safety_row = (0..17)
                .find(|row| (0..cols).any(|col| screen.link_at(col, *row) == Some(tight_safety)))
                .unwrap();
            assert!(
                safety_row > trail_row,
                "the tighter action row should wrap at its flex boundary:\n{frame}"
            );
            let visible_text = (0..17)
                .map(|row| screen.row_text(row))
                .collect::<Vec<_>>()
                .join(" ");
            for text in ["bold", "italic", "map notes"] {
                assert!(
                    visible_text.contains(text),
                    "mixed text keeps {text:?}:\n{frame}"
                );
            }
            let before_row = (0..17)
                .find(|row| screen.row_text(*row).contains("Before the turn"))
                .unwrap();
            let after_row = (0..17)
                .find(|row| screen.row_text(*row).contains("After the turn"))
                .unwrap();
            assert_eq!(
                after_row,
                before_row + 1,
                "the explicit break stays explicit:\n{frame}"
            );
            let break_node = document.query_selector("#break").unwrap().unwrap();
            let break_layout = &document
                .get_node(break_node)
                .unwrap()
                .element_data()
                .unwrap()
                .inline_layout_data
                .as_ref()
                .unwrap()
                .layout;
            assert_eq!(
                break_layout.lines().next().unwrap().break_reason(),
                BreakReason::Explicit,
                "the line break remains explicit, rather than a width-induced wrap"
            );
        }
    }

    #[test]
    fn terminal_advance_policy_preserves_vertical_metrics_and_inline_objects() {
        let html = r##"<!doctype html><html><head><style>
            html,body{margin:0}
            p{margin:0;font:16px/20px monospace}
            img{width:24px;height:16px}
            #wrap{width:16px}
        </style></head><body>
            <p id="sample">Alpha<img id="marker" src="missing.png" alt=""/>Omega</p>
            <p id="mark">&#x301;A</p>
            <p id="bidi">Latin <bdi dir="rtl">אבג 123</bdi> end</p>
            <p id="wrap">A A</p>
        </body></html>"##;
        let mut natural = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(80, 8)),
                ..DocumentConfig::default()
            },
        );
        natural.resolve(0.0);
        let mut terminal = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(80, 8)),
                ..DocumentConfig::default()
            },
        );
        crate::configure_terminal_text_layout(&mut terminal);
        terminal.resolve(0.0);

        let natural_paragraph = natural.query_selector("#sample").unwrap().unwrap();
        let natural_layout = &natural
            .get_node(natural_paragraph)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap()
            .layout;
        let terminal_paragraph = terminal.query_selector("#sample").unwrap().unwrap();
        let terminal_layout = &terminal
            .get_node(terminal_paragraph)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap()
            .layout;
        assert_eq!(
            natural_layout.root_span_metrics(),
            terminal_layout.root_span_metrics(),
            "grapheme advances do not change font ascent/descent"
        );
        let natural_line = natural_layout.lines().next().unwrap();
        let terminal_line = terminal_layout.lines().next().unwrap();
        assert_eq!(
            natural_line.metrics().line_height,
            terminal_line.metrics().line_height,
            "CSS line-height is unchanged"
        );
        assert_eq!(
            natural_line.metrics().baseline,
            terminal_line.metrics().baseline,
            "baseline placement is unchanged"
        );
        assert!(
            (terminal_layout.width() - 104.0).abs() < 0.01,
            "five 8px cells on either side plus the 24px inline object: got {}",
            terminal_layout.width()
        );
        assert!(
            (natural_layout.width() - 104.0).abs() > 0.01,
            "the default layout retains browser shaping advances when no provider is configured"
        );

        let marker = terminal.query_selector("#marker").unwrap().unwrap();
        let marker_layout = terminal_layout
            .inline_boxes()
            .find(|inline_box| inline_box.id == marker.as_u64())
            .expect("the replaced img should remain an inline box");
        assert_eq!(
            marker_layout.width, 24.0,
            "CSS replaced-element width is retained"
        );
        assert_eq!(
            marker_layout.height, 16.0,
            "CSS replaced-element height is retained"
        );

        let mark = terminal.query_selector("#mark").unwrap().unwrap();
        let mark_layout = &terminal
            .get_node(mark)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap()
            .layout;
        assert!(
            (mark_layout.width() - 8.0).abs() < 0.01,
            "a leading zero-cell combining grapheme adds no width: got {}",
            mark_layout.width()
        );

        let bidi_clusters = |layout: &parley::layout::Layout<blitz_dom::node::TextBrush>| {
            layout
                .lines()
                .next()
                .unwrap()
                .runs()
                .flat_map(|run| {
                    run.visual_clusters()
                        .map(|cluster| (cluster.text_range(), cluster.is_rtl()))
                })
                .collect::<Vec<_>>()
        };
        let natural_bidi = natural.query_selector("#bidi").unwrap().unwrap();
        let natural_bidi_layout = &natural
            .get_node(natural_bidi)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap()
            .layout;
        let terminal_bidi = terminal.query_selector("#bidi").unwrap().unwrap();
        let terminal_bidi_layout = &terminal
            .get_node(terminal_bidi)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap()
            .layout;
        assert_eq!(
            bidi_clusters(natural_bidi_layout),
            bidi_clusters(terminal_bidi_layout),
            "terminal advances preserve Parley's visual cluster ordering and bidi levels"
        );

        let wrap = terminal.query_selector("#wrap").unwrap().unwrap();
        let wrap_layout = &terminal
            .get_node(wrap)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap()
            .layout;
        assert_eq!(
            wrap_layout.lines().len(),
            2,
            "the narrow text paragraph wraps"
        );
        assert_eq!(
            wrap_layout.lines().next().unwrap().break_reason(),
            BreakReason::Regular,
            "the width policy retains Parley's regular soft-wrap reason"
        );
    }

    #[test]
    fn clipped_boxes_do_not_leak_overflowing_inline_words() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #clip{width:16px;height:20px;overflow:hidden;font:16px/20px monospace}
        </style></head><body><div id="clip">MainPage</div></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(40, 8)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let screen = render_document(&document, 40, 8, "40×8");
        assert_eq!(
            screen.row_text(0),
            "Ma",
            "overflow:hidden clips the box's own text to its two visible cells"
        );
    }

    #[test]
    fn bottom_only_border_does_not_create_a_box_outline() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #tab{width:56px;height:32px;border-bottom:2px solid #a2a9b1}
        </style></head><body><div id="tab"></div></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(40, 8)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let rect = crate::element_rect(&document, "#tab").unwrap();
        let screen = render_document(&document, 40, 8, "40×8");
        let (x, y, width, height) = pixel_rect(rect, &screen);
        assert!(width >= 7 && height >= 2);
        let top_row = (0..width)
            .map(|col| {
                screen.cells[usize::from(y) * usize::from(screen.cols) + usize::from(x + col)]
                    .symbol
            })
            .collect::<String>();
        let bottom_row = (0..width)
            .map(|col| {
                screen.cells
                    [usize::from(y + height - 1) * usize::from(screen.cols) + usize::from(x + col)]
                .symbol
            })
            .collect::<String>();
        assert_eq!(
            top_row, "       ",
            "a bottom-only tab border has no top edge"
        );
        assert_eq!(bottom_row, "───────", "the underline spans the tab width");
        assert_eq!(
            screen.cells[usize::from(y + height - 1) * usize::from(screen.cols) + usize::from(x)]
                .foreground,
            Color::Rgb {
                r: 162,
                g: 169,
                b: 177,
            },
            "the underline keeps its CSS border color"
        );
    }

    #[test]
    fn collapsed_infobox_divider_stops_at_the_outer_border() {
        let (screen, table, divider_row) = collapsed_infobox_screen();
        let right = table.x + table.width - 1;
        let divider = screen.row_text(divider_row);
        let last_border_col = divider
            .chars()
            .enumerate()
            .filter(|(_, ch)| {
                matches!(
                    *ch,
                    '─' | '│' | '┌' | '┐' | '└' | '┘' | '├' | '┤' | '┬' | '┴' | '┼'
                )
            })
            .map(|(col, _)| col as u16)
            .max();
        assert_eq!(
            last_border_col,
            Some(right),
            "divider row:\n{}",
            border_frame(&screen)
        );
    }

    #[test]
    fn collapsed_infobox_divider_keeps_outer_corners_and_joins() {
        let (screen, table, divider_row) = collapsed_infobox_screen();
        let left = table.x;
        let right = table.x + table.width - 1;
        let bottom = table.y + table.height - 1;
        let cell = |col: u16, row: u16| {
            screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(col)].symbol
        };
        let observed = [
            cell(left, table.y),
            cell(right, table.y),
            cell(left, bottom),
            cell(right, bottom),
            cell(left, divider_row),
            cell(right, divider_row),
        ];
        assert_eq!(
            observed,
            ['┌', '┐', '└', '┘', '├', '┤'],
            "table corners and divider joins (table={table:?}, divider row={divider_row}):\n{}",
            border_frame(&screen)
        );
    }

    #[test]
    fn neighboring_independent_boxes_keep_their_own_corners() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #first,#second{position:absolute;top:0;width:40px;height:40px;border:1px solid #34445a}
            #first{left:0}
            #second{left:64px}
        </style></head><body><div id="first"></div><div id="second"></div></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(20, 6)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let screen = render_document(&document, 20, 6, "20×6");
        let corners = ["#first", "#second"].map(|selector| {
            let rect = crate::element_rect(&document, selector).unwrap();
            let (x, y, width, height) = pixel_rect(rect, &screen);
            (x, y, x + width - 1, y + height - 1)
        });
        let cell = |col: u16, row: u16| {
            screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(col)].symbol
        };
        for (left, top, right, bottom) in corners {
            assert_eq!(cell(left, top), '┌');
            assert_eq!(cell(right, top), '┐');
            assert_eq!(cell(left, bottom), '└');
            assert_eq!(cell(right, bottom), '┘');
        }
        assert_eq!(cell(7, 0), ' ', "the gap between boxes stays clear");
    }

    #[test]
    fn nested_separate_table_keeps_its_own_divider_extent() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #outer{width:80px;table-layout:fixed;border-collapse:collapse;border:1px solid #34445a}
            #outer>tbody>tr>td{padding:0}
            #inner{width:160px;border-collapse:separate;border-spacing:0;border:1px solid #a2a9b1}
            #inner td{padding:0;border-top:1px solid #a2a9b1}
        </style></head><body>
            <table id="outer"><tbody><tr><td>
                <table id="inner"><tbody>
                    <tr><td>first</td></tr>
                    <tr><td id="inner-divider">second</td></tr>
                </tbody></table>
            </td></tr></tbody></table>
        </body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(40, 8)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let screen = render_document(&document, 40, 8, "40×8");
        let outer_rect = crate::element_rect(&document, "#outer").unwrap();
        let inner_rect = crate::element_rect(&document, "#inner").unwrap();
        let divider_rect = crate::element_rect(&document, "#inner-divider").unwrap();
        let (outer_x, _, outer_width, _) = pixel_rect(outer_rect, &screen);
        let (inner_x, _, inner_width, _) = pixel_rect(inner_rect, &screen);
        let (_, divider_row, _, _) = pixel_rect(divider_rect, &screen);
        let outer_right = outer_x + outer_width - 1;
        let inner_right = inner_x + inner_width - 1;
        assert!(
            inner_right > outer_right,
            "inner table must overflow the fixed outer table"
        );
        let last_border_col = screen
            .row_text(divider_row)
            .chars()
            .enumerate()
            .filter(|(_, ch)| *ch == '─')
            .map(|(col, _)| col as u16)
            .max();
        assert_eq!(
            last_border_col,
            Some(inner_right),
            "separate nested table divider should reach its own edge, not outer edge:\n{}",
            border_frame(&screen)
        );
    }

    #[test]
    fn block_display_cells_are_not_clipped_as_table_cells() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            table{width:80px;border-collapse:collapse;border:1px solid #34445a}
            #cell{display:block;width:160px;border-top:1px solid #a2a9b1}
        </style></head><body>
            <table><tbody><tr><td id="cell">content</td></tr></tbody></table>
        </body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(40, 8)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let cell = document.query_selector("#cell").unwrap().unwrap();
        assert_eq!(document.resolved_style_value(cell, "display"), "block");
        let screen = render_document(&document, 40, 8, "40×8");
        let mut cache = RenderCache::default();
        cache.prepare(&document);
        assert!(collapsed_table_border_clip(&document, cell, &screen, false, &mut cache).is_none());
    }

    #[test]
    fn text_border_glyph_does_not_create_a_table_junction() {
        let clip = CollapsedTableBorderClip {
            visible: CellRect {
                x: 0,
                y: 0,
                width: 3,
                height: 3,
            },
            left: 0,
            top: 0,
            right: 2,
            bottom: 2,
            gutter_x: 0.0,
            gutter_y: 0.0,
        };
        let mut screen = Screen {
            cols: 3,
            rows: 4,
            content_cols: 3,
            cells: vec![Cell::default(); 12],
            text_lines: Vec::new(),
            button: None,
            select_popup_rects: Vec::new(),
            form_overlay: crate::forms::FormRenderOverlay::default(),
            scroll_target: None,
            status: String::new(),
            clip: CellRect {
                x: 0,
                y: 0,
                width: 3,
                height: 3,
            },
            overflow_clip: CellRect {
                x: 0,
                y: 0,
                width: 3,
                height: 3,
            },
            table_cell_row_shift: 0,
            page_scroll_y: 0.0,
            scrollbar: None,
            fallback_dom_order_counter: 1_000_000_000,
        };
        let index = usize::from(screen.cols) + 2;
        screen.cells[index].symbol = '│';
        screen.cells[index].grapheme_tail = None;
        assert_eq!(screen.cells[index].border_directions, 0);

        set_box_border_symbol(
            &mut screen,
            2,
            1,
            '─',
            Color::White,
            Color::Black,
            Some(clip),
        );

        assert_eq!(screen.cells[index].symbol, '─');
    }

    #[test]
    fn saved_infobox_dividers_stop_at_the_outer_table_and_keep_joins() {
        let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wikipedia/en.wikipedia.org/wiki/Philippines.html");
        let document = crate::reader::load_page(&page, 127, 39).unwrap();
        let table_rect = crate::element_rect(&document, ".infobox").unwrap();
        let header_rect = crate::element_rect(&document, ".infobox-above").unwrap();
        let divider_rect = crate::element_rect(&document, ".infobox-image").unwrap();
        let screen = render_document_at_scroll(&document, 127, 39, "127×39", 0.0);
        let table = document
            .get_node(document.query_selector(".infobox").unwrap().unwrap())
            .unwrap();
        let gutter_y = if document.terminal_layout_policy().is_some()
            && table.final_layout().border.top >= LINE_HEIGHT_PX as f32
        {
            table.final_layout().border.top
        } else {
            0.0
        };
        let (left, top, width, _) = pixel_rect(table_rect, &screen);
        let right = left + width - 1;
        let (_, header_row, _, _) = pixel_rect(header_rect, &screen);
        let divider_row = ProjectedCellBox::from_css_rect(BoxRect {
            y: divider_rect.y - gutter_y,
            height: divider_rect.height + 2.0 * gutter_y,
            ..divider_rect
        })
        .top
        .max(0) as u16;
        let frame = border_frame(&screen);
        let cell = |col: u16, row: u16| {
            screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(col)].symbol
        };
        let overrun = [header_row, divider_row].into_iter().find_map(|row| {
            (right.saturating_add(1)..screen.cols).find(|col| cell(*col, row) == '─')
        });
        assert_eq!(
            overrun, None,
            "collapsed table line extends past the outer border; table={table_rect:?}, header={header_rect:?}, divider={divider_rect:?}:\n{frame}"
        );
        assert_eq!(
            [
                cell(left, top),
                cell(right, top),
                cell(left, divider_row),
                cell(right, divider_row),
            ],
            ['┌', '┐', '├', '┤'],
            "collapsed table corners and divider joins; table={table_rect:?}, header={header_rect:?}, divider={divider_rect:?}:\n{frame}"
        );
    }

    #[test]
    fn transparent_border_colors_are_not_replaced_with_visible_defaults() {
        for (border_color, expected_symbol, expected_foreground) in [
            ("rgba(40, 50, 60, 0)", ' ', None),
            (
                "rgba(40, 50, 60, 0.5)",
                '┌',
                Some(Color::Rgb {
                    r: 40,
                    g: 50,
                    b: 60,
                }),
            ),
            (
                "rgba(0, 0, 0, 1)",
                '┌',
                Some(Color::Rgb { r: 0, g: 0, b: 0 }),
            ),
        ] {
            let html = format!(
                "<!doctype html><html><head><style>html,body{{margin:0}}#box{{width:24px;height:20px;border:2px solid {border_color}}}</style></head><body><div id='box'></div></body></html>"
            );
            let mut document = HtmlDocument::from_html(
                &html,
                DocumentConfig {
                    viewport: Some(crate::viewport_for_terminal(20, 6)),
                    ..DocumentConfig::default()
                },
            );
            document.resolve(0.0);
            let rect = crate::element_rect(&document, "#box").unwrap();
            let screen = render_document(&document, 20, 6, "20×6");
            let (x, y, _, _) = pixel_rect(rect, &screen);
            let corner = &screen.cells[usize::from(y) * usize::from(screen.cols) + usize::from(x)];
            assert_eq!(
                corner.symbol, expected_symbol,
                "border color: {border_color}"
            );
            assert_eq!(
                corner.background,
                Color::Rgb {
                    r: 255,
                    g: 255,
                    b: 255,
                },
                "border color: {border_color}"
            );
            if let Some(expected_foreground) = expected_foreground {
                assert_eq!(
                    corner.foreground, expected_foreground,
                    "border color: {border_color}"
                );
            }
        }
    }

    #[test]
    fn cropped_boxes_do_not_draw_edges_at_the_viewport_boundary() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #top-left{position:absolute;left:-8px;top:-20px;width:56px;height:80px;border:1px solid #ff0000}
            #bottom{position:absolute;left:80px;top:0;width:56px;height:120px;border:1px solid #00ff00}
        </style></head><body><div id="top-left"></div><div id="bottom"></div></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(20, 5)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let screen = render_document(&document, 20, 5, "20×5");
        let row_text = |row| screen.row_text(row);
        let top_left_rect = crate::element_rect(&document, "#top-left").unwrap();
        let top_left_right = ProjectedCellBox::from_css_rect(top_left_rect)
            .inclusive_edges()
            .2 as usize;
        let bottom_rect = crate::element_rect(&document, "#bottom").unwrap();
        let bottom_left = ProjectedCellBox::from_css_rect(bottom_rect).left as usize;

        assert_eq!(row_text(0).chars().nth(1), Some(' '), "cropped top border");
        assert_eq!(
            row_text(0).chars().nth(top_left_right),
            Some('│'),
            "visible right side"
        );
        assert_eq!(row_text(0).chars().nth(0), Some(' '), "cropped left side");
        assert_eq!(
            row_text(3).chars().nth(bottom_left),
            Some('│'),
            "visible side above cropped bottom"
        );
        assert_eq!(
            row_text(3).chars().nth(bottom_left + 1),
            Some(' '),
            "cropped bottom border"
        );
    }

    #[test]
    fn raster_image_averages_horizontal_edges_into_half_blocks() {
        let image = quadrant_raster([
            [240, 20, 30, 255],
            [10, 30, 230, 255],
            [240, 20, 30, 255],
            [10, 30, 230, 255],
        ]);
        let cell = raster_cell(image, Color::Rgb { r: 0, g: 0, b: 0 });
        let blended = Color::Rgb {
            r: 125,
            g: 25,
            b: 130,
        };
        assert_eq!(cell.symbol, ' ');
        assert_eq!(cell.foreground, blended);
        assert_eq!(cell.background, blended);
    }

    #[test]
    fn raster_image_uses_lower_half_block_for_vertical_color_transitions() {
        let image = quadrant_raster([
            [240, 20, 30, 255],
            [240, 20, 30, 255],
            [10, 30, 230, 255],
            [10, 30, 230, 255],
        ]);
        let cell = raster_cell(image, Color::Rgb { r: 0, g: 0, b: 0 });

        assert_eq!(cell.symbol, '▄');
        assert_eq!(
            cell.background,
            Color::Rgb {
                r: 240,
                g: 20,
                b: 30
            }
        );
        assert_eq!(
            cell.foreground,
            Color::Rgb {
                r: 10,
                g: 30,
                b: 230
            }
        );
    }

    #[test]
    fn raster_image_composites_transparent_pixels_over_the_cell_background() {
        let background = Color::Rgb {
            r: 20,
            g: 40,
            b: 60,
        };
        let transparent = RasterImageData::new(1, 1, Arc::new(vec![255, 0, 0, 0]));
        let cell = raster_cell(transparent, background);
        assert_eq!(cell.foreground, background);
        assert_eq!(cell.background, background);

        let translucent = RasterImageData::new(1, 1, Arc::new(vec![220, 20, 60, 128]));
        let cell = raster_cell(translucent, background);
        let blended = Color::Rgb {
            r: 120,
            g: 30,
            b: 60,
        };
        assert_eq!(cell.foreground, blended);
        assert_eq!(cell.background, blended);
    }

    #[test]
    fn solid_raster_image_uses_space_with_solid_background() {
        let image = quadrant_raster([[220, 20, 60, 255]; 4]);
        let cell = raster_cell(image, Color::Rgb { r: 0, g: 0, b: 0 });

        assert_eq!(cell.symbol, ' ');
        let red = Color::Rgb {
            r: 220,
            g: 20,
            b: 60,
        };
        assert_eq!(cell.foreground, red);
        assert_eq!(cell.background, red);
    }

    #[test]
    fn raster_destination_preserves_source_bands_and_scroll_alignment() {
        let red = Color::Rgb {
            r: 240,
            g: 20,
            b: 30,
        };
        let blue = Color::Rgb {
            r: 10,
            g: 30,
            b: 230,
        };
        let image = RasterImageData::new(1, 2, Arc::new(vec![240, 20, 30, 255, 10, 30, 230, 255]));
        let rect = BoxRect {
            x: 0.0,
            y: 0.0,
            width: 8.0,
            height: 44.0,
        };

        let mut full = raster_screen(1, 4);
        draw_raster_css_rect(rect, &image, &mut full);
        assert!(has_raster_color(&full.cells[0], red));
        assert!(
            has_raster_color(&full.cells[1], blue),
            "the final source band is retained"
        );
        assert_eq!(full.cells[2].symbol, ' ');

        let mut clipped = raster_screen(1, 4);
        draw_raster_css_rect(BoxRect { y: -20.0, ..rect }, &image, &mut clipped);
        assert!(
            has_raster_color(&clipped.cells[0], blue),
            "sampling retains the full destination before viewport clipping"
        );

        let half_row = BoxRect {
            y: 10.0,
            height: 20.0,
            ..rect
        };
        let mut before_scroll = raster_screen(1, 4);
        draw_raster_css_rect(half_row, &image, &mut before_scroll);
        let mut after_scroll = raster_screen(1, 4);
        draw_raster_css_rect(
            BoxRect {
                y: -10.0,
                ..half_row
            },
            &image,
            &mut after_scroll,
        );
        assert!(has_raster_color(&before_scroll.cells[1], red));
        assert!(
            has_raster_color(&after_scroll.cells[0], red),
            "one-row scroll preserves the half-row tie"
        );
    }

    #[test]
    fn raster_destination_keeps_tiny_images_in_their_midpoint_row_and_preserves_empty_boxes() {
        let red = Color::Rgb {
            r: 240,
            g: 20,
            b: 30,
        };
        let image = RasterImageData::new(1, 1, Arc::new(vec![240, 20, 30, 255]));
        for (y, height) in [(8.0, 1.0), (14.0, 2.0)] {
            let mut screen = raster_screen(1, 4);
            draw_raster_css_rect(
                BoxRect {
                    x: 0.0,
                    y,
                    width: 8.0,
                    height,
                },
                &image,
                &mut screen,
            );
            assert!(
                has_raster_color(&screen.cells[0], red),
                "tiny image at y={y} stays in its midpoint row"
            );
            assert_eq!(screen.cells[1].symbol, ' ');
        }

        for rect in [
            BoxRect {
                x: 0.0,
                y: 14.0,
                width: 8.0,
                height: 0.0,
            },
            BoxRect {
                x: 0.0,
                y: 14.0,
                width: 0.0,
                height: 20.0,
            },
        ] {
            assert_eq!(raster_destination_rect(rect), rect);
            let mut screen = raster_screen(1, 4);
            draw_raster_css_rect(rect, &image, &mut screen);
            assert!(screen.cells.iter().all(|cell| cell.symbol == ' '));
        }
    }

    #[test]
    fn raster_caption_projection_separates_flow_and_preserves_overlay() {
        let content = r##"<img id="raster" src="raster.png"><p id="caption"><a id="caption-link" href="#detail">X</a></p>"##;
        let gray = Color::Rgb {
            r: 128,
            g: 128,
            b: 128,
        };
        let (_fixture, screen, image, caption, link) = raster_caption_screen("", content);
        let row = linked_row(&screen, link).unwrap();
        assert!(
            image.y + image.height <= caption.y,
            "CSS boxes are adjacent: {image:?} / {caption:?}"
        );
        assert!(has_raster_color(&screen.cells[0], gray));
        assert!(has_raster_color(
            &screen.cells[usize::from(screen.cols)],
            gray
        ));
        assert_eq!(screen.link_at(0, row), Some(link));
        let start = usize::from(row) * usize::from(screen.cols);
        assert!(
            (0..usize::from(screen.cols))
                .all(|col| !has_raster_color(&screen.cells[start + col], gray)),
            "raster cells stay above the linked caption:\n{}",
            visible_frame(&screen)
        );

        let css = "#scene{position:relative;height:180px} #raster{position:absolute;top:100px;left:0} #caption{position:absolute;top:120px;left:0}";
        let content = r##"<div id="scene"><img id="raster" src="raster.png"><p id="caption"><a id="caption-link" href="#detail">X</a></p></div>"##;
        let (_fixture, overlay, image, caption, link) = raster_caption_screen(css, content);
        let row = linked_row(&overlay, link).unwrap();
        assert!(image.y < caption.y + caption.height && caption.y < image.y + image.height);
        let start = usize::from(row) * usize::from(overlay.cols);
        assert_eq!(overlay.link_at(0, row), Some(link));
        assert_eq!(overlay.cells[start].symbol, 'X');
        assert!(has_raster_color(&overlay.cells[start + 1], gray));
    }

    #[test]
    fn raster_img_border_does_not_project_into_following_linked_caption() {
        let content = r##"<img id="raster" src="raster.png"><p id="caption"><a id="caption-link" href="#detail">X</a></p>"##;
        let (_fixture, screen, image, caption, link) =
            raster_caption_screen("#raster{border:1px solid #ff00ff}", content);
        let row = linked_row(&screen, link).unwrap();
        let border = Color::Rgb {
            r: 255,
            g: 0,
            b: 255,
        };
        assert!(
            image.y + image.height <= caption.y,
            "CSS boxes are adjacent: {image:?} / {caption:?}"
        );
        assert_eq!(screen.link_at(0, row), Some(link));
        let start = usize::from(row) * usize::from(screen.cols);
        assert!(
            (start..start + usize::from(screen.cols)).all(|index| {
                let cell = &screen.cells[index];
                cell.border_directions == 0 || cell.foreground != border
            }),
            "IMG border crosses the caption row:\n{}",
            visible_frame(&screen)
        );
    }

    #[test]
    fn broken_image_fallback_stays_inside_projected_box_before_following_link() {
        let content = r##"<section><img id="missing" src="missing.png" alt="Rock and mineral specimens in storage"><a id="following" href="#notes">Details</a></section>"##;
        let (_fixture, document, image, following, link) =
            missing_image_fixture("", content, 20, 8);
        let screen = render_document(&document, 20, 8, "20×8");
        let link_row = linked_row(&screen, link).unwrap();

        assert!(
            image.y + image.height <= following.y,
            "CSS boxes are adjacent: {image:?} / {following:?}"
        );
        assert!(
            screen.row_text(0).contains("[image: Rock"),
            "first alt row is missing:\n{}",
            visible_frame(&screen)
        );
        assert!(
            screen.row_text(1).contains("mineral"),
            "second alt row is missing:\n{}",
            visible_frame(&screen)
        );
        assert_eq!(screen.row_text(link_row).trim(), "Details");
        assert_eq!(screen.link_at(0, link_row), Some(link));
    }

    #[test]
    fn broken_image_fallback_keeps_positioned_link_overlay_visible() {
        let css = "#scene{position:relative;height:100px} #missing{position:absolute;top:0;left:0} #following{position:absolute;top:20px;left:0}";
        let content = r##"<section id="scene"><img id="missing" src="missing.png" alt="Collection cover"><a id="following" href="#notes">Overlay</a></section>"##;
        let (_fixture, document, image, following, link) =
            missing_image_fixture(css, content, 20, 8);
        let screen = render_document(&document, 20, 8, "20×8");
        let row = linked_row(&screen, link).unwrap();

        assert!(
            image.y < following.y + following.height && following.y < image.y + image.height,
            "CSS boxes overlap: {image:?} / {following:?}"
        );
        assert!(screen.row_text(row).contains("Overlay"));
        assert_eq!(screen.link_at(0, row), Some(link));
    }

    #[test]
    fn broken_image_fallback_respects_content_clip_wide_glyphs_and_scroll() {
        let content = r##"<img id="missing" src="missing.png" alt="界界界"><a id="following" href="#notes">Details</a>"##;
        let css = "#missing{width:80px;height:44px}";
        let (_fixture, document, _image, _following, _link) =
            missing_image_fixture(css, content, 20, 8);
        let screen = render_document(&document, 20, 8, "20×8");
        assert_eq!(screen.row_text(1).matches('界').count(), 3);
        for row in 0u16..2 {
            for col in 0..usize::from(screen.cols) {
                let cell = &screen.cells[usize::from(row) * usize::from(screen.cols) + col];
                if cell.continuation {
                    assert!(col > 0 && col < 10, "wide glyph escaped content edge");
                    assert_eq!(
                        screen.cells[usize::from(row) * usize::from(screen.cols) + col - 1].symbol,
                        '界'
                    );
                }
            }
        }

        let clipped_content = r##"<div id="clip"><img id="missing" src="missing.png" alt="Rock and mineral specimens"></div><a id="following" href="#notes">Details</a>"##;
        let clipped_css = "#clip{width:16px;height:20px;overflow:hidden} #missing{width:80px;height:44px;border:0;padding:0} #following{margin-top:60px}";
        let (_fixture, clipped_document, _image, _following, _link) =
            missing_image_fixture(clipped_css, clipped_content, 20, 8);
        let clipped = render_document(&clipped_document, 20, 8, "20×8");
        assert!(clipped.row_text(0).chars().count() <= 2);
        assert!(clipped.row_text(1).is_empty());

        let scroll_content = r##"<img id="missing" src="missing.png" alt="Rock and mineral specimens in storage"><a id="following" href="#notes">Details</a>"##;
        let (_fixture, scroll_document, image, _following, _link) =
            missing_image_fixture("", scroll_content, 20, 8);
        let node = scroll_document
            .get_node(scroll_document.query_selector("#missing").unwrap().unwrap())
            .unwrap();
        let layout = node.final_layout();
        let content_start = image.y - 20.0 + layout.border.top + layout.padding.top;
        assert!(
            content_start < 0.0,
            "test starts above viewport: {content_start}"
        );
        let unscrolled = render_document(&scroll_document, 20, 8, "20×8");
        let scrolled = render_document_at_scroll(&scroll_document, 20, 8, "20×8", 20.0);
        assert!(
            scrolled.row_text(0).contains("and mineral"),
            "fallback disappeared under one-row scroll:\n{}",
            visible_frame(&scrolled)
        );
        assert_eq!(scrolled.row_text(0), unscrolled.row_text(1));
    }

    #[test]
    fn image_link_hit_target_covers_box_and_respects_later_paint_order() {
        let content = r##"<a id="image-link" href="detail.html"><img id="linked-image" src="image.png" alt="Sample details"></a>"##;
        let (_fixture, document, screen) = raster_link_fixture("", content, 20, 8);
        let link = document.query_selector("#image-link").unwrap().unwrap();

        let image_rect = crate::element_rect(&document, "#linked-image").unwrap();
        let image_cells = ProjectedCellBox::from_css_rect(image_rect);
        let image_rows = (image_cells.bottom - image_cells.top) as u16;
        // CSS pixel (28, 30) lands in zero-based terminal cell (3, 1).
        let transparent_cell = &screen.cells[usize::from(screen.cols) + 3];
        assert_eq!(transparent_cell.foreground, transparent_cell.background);
        assert_eq!(screen.link_at(3, 1), Some(link));
        for row in 0..image_rows {
            for col in 0..10 {
                assert_eq!(screen.link_at(col, row), Some(link), "cell {col},{row}");
            }
        }
        let href = document
            .get_node(link)
            .unwrap()
            .attr(blitz_dom::local_name!("href"))
            .unwrap();
        let location =
            crate::reader::PageLocation::from_path(&_fixture.0.join("index.html")).unwrap();
        let crate::reader::LinkTarget::Page(target) = location.resolve_link(href) else {
            panic!("image click should resolve to detail.html");
        };
        let detail = crate::reader::load_location(&target, 20, 8).unwrap();
        let title = detail
            .query_selector("title")
            .unwrap()
            .and_then(|id| detail.get_node(id))
            .unwrap()
            .text_content();
        assert_eq!(title, "Sample details");
        assert_eq!(screen.link_at(10, 1), None);
        assert_eq!(screen.link_at(3, image_rows), None);
        assert_eq!(screen.link_at(3, 7), None);

        let fallback = r##"<a id="image-link" href="detail.html"><img id="linked-image" src="missing.png" alt="Sample details"></a>"##;
        let (_fixture, document, screen) = raster_link_fixture("", fallback, 20, 8);
        let link = document.query_selector("#image-link").unwrap().unwrap();
        assert_eq!(screen.cells[usize::from(screen.cols) + 9].symbol, ' ');
        assert_eq!(screen.link_at(9, 1), Some(link));

        let clipped = r##"<div id="clip"><a id="image-link" href="detail.html"><img id="linked-image" src="image.png"></a></div>"##;
        let css = "#clip{width:16px;height:20px;overflow:hidden}";
        let (_fixture, document, screen) = raster_link_fixture(css, clipped, 20, 8);
        let link = document.query_selector("#image-link").unwrap().unwrap();
        assert_eq!(screen.link_at(1, 0), Some(link));
        assert_eq!(screen.link_at(2, 0), None);
        assert_eq!(screen.link_at(1, 1), None);

        let gutter_content = r##"<a id="image-link" href="detail.html"><img id="linked-image" src="image.png"></a>"##;
        let (_fixture, document, screen) = raster_link_fixture("", gutter_content, 10, 8);
        let link = document.query_selector("#image-link").unwrap().unwrap();
        assert_eq!(screen.content_cols, 9);
        assert_eq!(screen.link_at(8, 1), Some(link));
        assert_eq!(screen.link_at(9, 1), None);

        let adjacent = r##"<img id="bare-image" src="image.png"><p><a id="next-link" href="detail.html">Details</a></p>"##;
        let (_fixture, document, screen) = raster_link_fixture("", adjacent, 20, 8);
        let adjacent_link = document.query_selector("#next-link").unwrap().unwrap();
        assert_eq!(screen.link_at(3, 1), None);
        let link_row = linked_row(&screen, adjacent_link).unwrap();
        assert_eq!(screen.link_at(0, link_row), Some(adjacent_link));

        let css = "#scene{position:relative;height:40px} #bare-image{position:absolute;top:0;left:0} #overlay-link{display:block;position:absolute;top:20px;left:0}";
        let overlay = r##"<div id="scene"><img id="bare-image" src="image.png"><a id="overlay-link" href="overlay.html">Overlay</a></div>"##;
        let (_fixture, document, screen) = raster_link_fixture(css, overlay, 20, 8);
        let overlay_link = document.query_selector("#overlay-link").unwrap().unwrap();
        assert!(screen.row_text(1).contains("Overlay"));
        assert_eq!(screen.link_at(0, 1), Some(overlay_link));
    }

    #[test]
    fn image_hit_targets_follow_paint_order_and_ignore_zero_area_boxes() {
        let css = "#scene{position:relative;width:128px;height:40px} #underlay{display:block;position:absolute;top:0;left:0} #image-link{display:block;position:absolute;top:0;left:0} #bare-image{position:absolute;top:0;left:0}";
        let underlay = r##"<div id="scene"><a id="underlay" href="underlay.html">Underlay<br>LINKTEXTTOOUTSIDE</a></div>"##;
        let (_fixture, document, baseline) = raster_link_fixture(css, underlay, 20, 8);
        let underlay_link = document.query_selector("#underlay").unwrap().unwrap();
        assert_eq!(baseline.link_at(1, 1), Some(underlay_link));

        let unlinked = r##"<div id="scene"><a id="underlay" href="underlay.html">Underlay<br>LINKTEXTTOOUTSIDE</a><img id="bare-image" src="missing.png" alt="A"></div>"##;
        let (_fixture, document, screen) = raster_link_fixture(css, unlinked, 20, 8);
        let underlay_link = document.query_selector("#underlay").unwrap().unwrap();
        assert!(screen.row_text(0).contains("[image: A]"));
        assert_eq!(screen.link_at(1, 1), None);
        assert_eq!(screen.link_at(11, 1), Some(underlay_link));

        let linked = r##"<div id="scene"><a id="underlay" href="underlay.html">Underlay<br>LINKTEXTTOOUTSIDE</a><a id="image-link" href="detail.html"><img id="linked-image" src="image.png"></a></div>"##;
        let (_fixture, document, screen) = raster_link_fixture(css, linked, 20, 8);
        let image_link = document.query_selector("#image-link").unwrap().unwrap();
        let underlay_link = document.query_selector("#underlay").unwrap().unwrap();
        assert_eq!(screen.link_at(1, 1), Some(image_link));
        assert_eq!(screen.link_at(11, 1), Some(underlay_link));

        let zero_css = "#image-link{display:block;position:relative;width:40px;height:20px} #linked-image{position:absolute;left:8.5px;top:0;width:0;height:20px}";
        let zero = r##"<a id="image-link" href="detail.html"><img id="linked-image" src="image.png"></a>"##;
        let (_fixture, _document, screen) = raster_link_fixture(zero_css, zero, 20, 8);
        assert!(
            (0..2).all(|row| (0..4).all(|col| screen.link_at(col, row).is_none())),
            "zero-width image gained a hit cell:\n{}",
            visible_frame(&screen)
        );
    }

    #[test]
    fn wrapped_inline_paragraph_does_not_add_blank_terminal_rows() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            main{font:16px/20px monospace;width:100%}
            p{margin:0}
        </style></head><body><main><p id="article">A page has several words that make the normal wrapping clear across the measured row boundary without any visual gaps between lines.</p></main></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(40, 10)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let screen = render_document(&document, 40, 10, "40×10");
        let rows = (0..9)
            .filter(|row| !screen.row_text(*row).is_empty())
            .collect::<Vec<_>>();
        let frame = (0..10)
            .map(|row| format!("{row:02} {}", screen.row_text(row)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rows.len() >= 3, "the paragraph should wrap: {frame}");
        assert_eq!(
            (*rows.last().unwrap() - *rows.first().unwrap() + 1) as usize,
            rows.len(),
            "wrapped paragraph lines should occupy consecutive terminal rows:\n{frame}"
        );
    }

    #[test]
    fn soft_css_lines_continue_in_remaining_terminal_cells() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #article{font:16px/20px monospace;width:320px;margin:0}
        </style></head><body><p id="article">alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu</p></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(40, 8)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let screen = render_document(&document, 40, 8, "40×8");
        let frame = (0..8)
            .map(|row| format!("{row:02} {}", screen.row_text(row)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            screen.row_text(0).contains("zeta eta"),
            "same-bounds soft CSS lines continue while the terminal row has room:\n{frame}"
        );
    }

    #[test]
    fn floated_wikipedia_caption_remains_painted_above_full_width_prose() {
        let fixture = FixtureDir::new();
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(212, 93, image::Rgba([40, 90, 130, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        fs::write(fixture.0.join("ioc.png"), png.into_inner()).unwrap();
        let page = fixture.0.join("index.html");
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #frame{width:447.125px;font-family:Arial,sans-serif}
            #float{float:right;width:212px;margin-left:8px}
            #float img{display:block;width:212px;height:93px}
            #caption{padding:5px 0;font:13px/20px Arial,sans-serif;word-wrap:break-word}
            #prose{margin:0;font:16px/26px Arial,sans-serif}
            #following{margin:0;font:16px/26px Arial,sans-serif}
        </style></head><body><div id="frame">
            <div id="float"><a id="image-link" href="file.html"><img src="ioc.png" alt="IOC headquarters"></a>
                <div id="caption">Headquarters of the <a id="caption-link" href="ioc.html">International Olympic Committee</a> in <a href="lausanne.html">Lausanne</a>, Switzerland</div>
            </div>
            <div id="prose">This week's article for improvement is sports governing body, a type of organisation that regulates specific sports. Some may cover a range of sports at an international level, while others may only cover a single sport at a national level. Full-width continuation below the caption confirms clearance.</div>
            <div id="following">You can improve this article by:</div>
        </div></body></html>"#;
        fs::write(&page, html).unwrap();

        let document = crate::reader::load_page(&page, 80, 20).unwrap();
        let screen = render_document(&document, 80, 20, "80×20");
        let frame = visible_frame(&screen);
        let caption_link = document.query_selector("#caption-link").unwrap().unwrap();
        let painted_caption_cells = link_cell_count(&screen, caption_link);

        let caption_rect = crate::element_rect(&document, "#caption").unwrap();
        let prose_rect = crate::element_rect(&document, "#prose").unwrap();
        let following_rect = crate::element_rect(&document, "#following").unwrap();
        let caption_bottom =
            ((caption_rect.y + caption_rect.height) / LINE_HEIGHT_PX as f32).ceil() as usize;
        let caption_frame = rect_frame(&screen, caption_rect);
        let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            normalize(&caption_frame).contains(
                "Headquarters of the International Olympic Committee in Lausanne, Switzerland"
            ) && painted_caption_cells == 31,
            "the complete multiline caption remains visible and clickable after prose painting; link cells={painted_caption_cells}/31:\n{frame}"
        );
        assert!(
            (0..19).any(|row| screen.row_text(row).contains("This week's article for")),
            "the original paragraph remains visible:\n{frame}"
        );
        let prose_left_end = (caption_rect.x / CHAR_WIDTH_PX as f32).floor() as usize;
        let prose_only_text = (0..19)
            .map(|row| {
                let text = screen.row_text(row);
                if usize::from(row) < caption_bottom {
                    text.chars().take(prose_left_end).collect::<String>()
                } else {
                    text
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            normalize(&prose_only_text).contains("single sport at a national level."),
            "prose tail remains painted cleanly:\n{frame}"
        );
        let prose_tail_row = (0..19)
            .find(|row| screen.row_text(*row).contains("clearance."))
            .unwrap_or_else(|| panic!("prose tail end remains painted:\n{frame}"));
        let following_row = (0..19)
            .find(|row| {
                screen
                    .row_text(*row)
                    .contains("You can improve this article by:")
            })
            .expect("following block remains painted");
        assert!(
            usize::from(prose_tail_row) >= caption_bottom
                && prose_tail_row < following_row
                && following_rect.y >= prose_rect.y + prose_rect.height,
            "following block stays after the full paragraph: tail row={prose_tail_row}, next row={following_row}, prose={prose_rect:?}, next={following_rect:?}\n{frame}"
        );
    }

    #[test]
    fn unrelated_float_sides_and_alignments_keep_text_after_caption() {
        let fixture = FixtureDir::new();
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(180, 76, image::Rgba([80, 120, 70, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        fs::write(fixture.0.join("diagram.png"), png.into_inner()).unwrap();

        let prose_prefix = "The renderer reads markup, builds a <a id=\"prose-link\" href=\"#tree\">layout tree</a>, and paints text around each figure. Figure captions and inline links remain part of the same flow. Resizing the viewport changes available cells while preserving the text and link targets. ";
        let short_prose = format!("{prose_prefix}This final marker stays visible.");
        let long_prose = format!("{prose_prefix}{prose_prefix}This final marker stays visible.");
        let cases = [
            (
                "left float, left-aligned text, short caption",
                74,
                24,
                "left",
                "left",
                76,
                "Figure 2: ",
                "rendering stages",
                " in the docs.",
                true,
            ),
            (
                "right float, right-aligned text, long caption",
                52,
                30,
                "right",
                "right",
                56,
                "Diagram 3: ",
                "parsing, layout, and painting",
                " through the output pipeline.",
                false,
            ),
            (
                "left float, right-aligned text, long caption",
                100,
                28,
                "left",
                "right",
                56,
                "Diagram 3: ",
                "parsing, layout, and painting",
                " through the output pipeline.",
                false,
            ),
        ];
        for (
            index,
            (name, cols, rows, side, align, image_height, before, link_text, after, long),
        ) in cases.into_iter().enumerate()
        {
            let margin_side = if side == "left" { "right" } else { "left" };
            let caption_text = format!("{before}{link_text}{after}");
            let case_prose = if long { &long_prose } else { &short_prose };
            let html = format!(
                r##"<!doctype html><html><head><style>
                    html,body{{margin:0}}
                    #frame{{width:calc(100vw - 32px);max-width:560px;font-family:Arial,sans-serif}}
                    #figure{{float:{side};width:180px;margin-{margin_side}:12px}}
                    #figure img{{display:block;width:180px;height:{image_height}px}}
                    #caption{{padding:5px 0;font:13px/20px Arial,sans-serif;word-wrap:break-word}}
                    #text{{margin:0;font:16px/26px Arial,sans-serif;text-align:{align}}}
                    #following{{clear:both;margin:40px 0 0;font:16px/26px Arial,sans-serif}}
                </style></head><body><div id="frame">
                    <div id="figure"><a href="diagram.png"><img src="diagram.png" alt="Process diagram"></a>
                        <div id="caption">{before}<a id="caption-link" href="#diagram">{link_text}</a>{after}</div>
                    </div>
                    <div id="text">{case_prose}</div>
                    <div id="following">The following section stays below the figure.</div>
                </div></body></html>"##
            );
            let page = fixture.0.join(format!("case-{index}.html"));
            fs::write(&page, html).unwrap();

            let document = crate::reader::load_page(&page, cols, rows).unwrap();
            let screen = render_document(&document, cols, rows, format!("{cols}×{rows}"));
            let frame = visible_frame(&screen);
            let caption_rect = crate::element_rect(&document, "#caption").unwrap();
            let text_rect = crate::element_rect(&document, "#text").unwrap();
            let following_rect = crate::element_rect(&document, "#following").unwrap();
            let caption_bottom =
                ((caption_rect.y + caption_rect.height) / LINE_HEIGHT_PX as f32).ceil() as usize;
            let caption_frame = rect_frame(&screen, caption_rect);
            let caption_link = document.query_selector("#caption-link").unwrap().unwrap();
            let painted_caption_cells = link_cell_count(&screen, caption_link);
            let prose_link = document.query_selector("#prose-link").unwrap().unwrap();
            let painted_prose_link_cells = link_cell_count(&screen, prose_link);
            let caption_is_intact = caption_frame
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .contains(&caption_text);
            let tail_row =
                (0..rows.saturating_sub(1)).find(|row| screen.row_text(*row).contains("visible."));
            let following_row = (0..rows.saturating_sub(1)).find(|row| {
                screen
                    .row_text(*row)
                    .contains("The following section stays below the figure.")
            });
            assert!(
                caption_is_intact && painted_caption_cells == link_text.len(),
                "{name}: caption/link incomplete ({painted_caption_cells}/{}): {caption_frame:?}\n{frame}",
                link_text.len()
            );
            let expected_prose_link_cells = "layout tree"
                .chars()
                .filter(|character| !character.is_whitespace())
                .count();
            assert!(
                painted_prose_link_cells >= expected_prose_link_cells,
                "{name}: prose link has {painted_prose_link_cells} painted cells, needs {expected_prose_link_cells}\n{frame}"
            );
            let caption_col_start = (caption_rect.x / CHAR_WIDTH_PX as f32).floor() as usize;
            let caption_col_end =
                ((caption_rect.x + caption_rect.width) / CHAR_WIDTH_PX as f32).ceil() as usize;
            let tail_clear_of_caption = tail_row.is_some_and(|row| {
                usize::from(row) >= caption_bottom
                    || screen
                        .row_text(row)
                        .find("stays visible.")
                        .is_some_and(|start| {
                            let end = start + "stays visible.".len();
                            end <= caption_col_start || start >= caption_col_end
                        })
            });
            assert!(
                (0..rows.saturating_sub(1))
                    .any(|row| screen.row_text(row).contains("The renderer reads"))
                    && tail_clear_of_caption,
                "{name}: paragraph start and tail remain visible without colliding with caption; tail={tail_row:?}, caption_end={caption_bottom}\n{frame}"
            );
            assert!(
                following_row.is_some_and(|row| tail_row.is_some_and(|tail| row > tail))
                    && following_rect.y >= text_rect.y + text_rect.height,
                "{name}: following block stays after the paragraph; tail={tail_row:?}, next={following_row:?}, text={text_rect:?}, following={following_rect:?}\n{frame}"
            );
        }
    }

    #[test]
    fn explicit_inline_break_starts_a_new_terminal_row() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #article{font:16px/20px monospace;width:320px;margin:0}
        </style></head><body><p id="article">alpha<br>beta</p></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(40, 8)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let screen = render_document(&document, 40, 8, "40×8");
        let frame = (0..8)
            .map(|row| format!("{row:02} {}", screen.row_text(row)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.row_text(0).contains("alpha"), "first line:\n{frame}");
        assert!(
            screen.row_text(1).contains("beta"),
            "explicit line break:\n{frame}"
        );
        assert!(
            !screen.row_text(0).contains("beta"),
            "an explicit CSS break is not merged into the preceding row:\n{frame}"
        );
    }

    #[test]
    fn transparent_table_borders_keep_the_painted_box_background() {
        for (parent, expected) in [
            (
                "<div style='background:#f8f9fa;padding:4px;width:320px;height:100px'>",
                Color::Rgb {
                    r: 248,
                    g: 249,
                    b: 250,
                },
            ),
            (
                "<div style='background:#111a2b;padding:4px;width:320px;height:100px'>",
                Color::Rgb {
                    r: 17,
                    g: 26,
                    b: 43,
                },
            ),
            (
                "",
                Color::Rgb {
                    r: 255,
                    g: 255,
                    b: 255,
                },
            ),
        ] {
            let html = format!(
                "<!doctype html><html><head><style>html,body{{margin:0}}table{{width:240px;border:2px double #333;border-collapse:collapse}}td{{padding:4px;border:1px solid #333;background:transparent}}</style></head><body>{parent}<table id='target'><tbody><tr><td>cell</td></tr></tbody></table>{}</body></html>",
                if parent.is_empty() { "" } else { "</div>" }
            );
            let mut document = HtmlDocument::from_html(
                &html,
                DocumentConfig {
                    viewport: Some(crate::viewport_for_terminal(40, 10)),
                    ..DocumentConfig::default()
                },
            );
            document.resolve(0.0);
            let rect = crate::element_rect(&document, "#target").unwrap();
            let screen = render_document(&document, 40, 10, "40×10");
            let (x, y, _, _) = pixel_rect(rect, &screen);
            let border = &screen.cells[usize::from(y) * usize::from(screen.cols) + usize::from(x)];
            assert_eq!(
                border.background, expected,
                "transparent table border should retain its existing painted underlay"
            );
        }
    }

    #[test]
    fn max_height_panel_clips_overflowing_sidebar_text() {
        let html = r#"<!doctype html><html><head><style>
            body{margin:0}
            main{position:absolute;left:0;top:40px}
            aside{position:absolute;left:0;top:0;width:160px;max-height:40px}
            aside p{margin:0;height:20px}
        </style></head><body>
            <main>Article remains readable</main>
            <aside><p>Contents first</p><p>Contents second</p><p>Contents third</p></aside>
        </body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(40, 8)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let screen = render_document(&document, 40, 8, "40×8");
        assert!(screen.row_text(2).contains("Article remains readable"));
        assert!(!screen.row_text(2).contains("Contents third"));
    }

    #[test]
    fn block_link_text_remains_clickable_after_wrapping() {
        let html = r#"<!doctype html><html><head><style>body{margin:0} a{display:block;width:100px}</style></head><body><a href="installing.html"><span>Installation guide</span></a></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(74, 12)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let link = document.query_selector("a").unwrap().unwrap();
        let screen = render_document(&document, 74, 12, "74×12");
        let target = (0..11).find_map(|row| {
            let text = screen.row_text(row);
            text.find("Installation").map(|column| (column as u16, row))
        });
        let (column, row) = target.expect("block link text is rendered");
        assert_eq!(screen.link_at(column, row), Some(link));
    }

    #[test]
    fn saved_svg_images_render_as_terminal_color_cells() {
        let fixture = FixtureDir::new();
        fs::write(
            fixture.0.join("shape.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4" viewBox="0 0 4 4"><rect width="4" height="4" fill="#dc143c"/></svg>"##,
        )
        .unwrap();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><head><style>body { margin: 0; } img { width: 16px; height: 20px; }</style></head><body><p><img src="shape.svg" alt="A red shape"></p></body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 80, 25).unwrap();
        let screen = render_document(&document, 80, 25, "80×25");
        let red = Color::Rgb {
            r: 220,
            g: 20,
            b: 60,
        };
        assert!(
            screen.cells.iter().any(|cell| has_raster_color(cell, red)),
            "loaded SVG should occupy visible color cells"
        );
    }

    #[test]
    fn svg_intrinsic_layout_and_viewbox_rendering_keep_ratio_and_alpha() {
        let fixture = FixtureDir::new();
        fs::write(
            fixture.0.join("wide.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" viewBox="0 0 4 2"><rect x="1" y="0" width="2" height="2" fill="#dc143c" fill-opacity="0.5"/></svg>"##,
        )
        .unwrap();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><head><style>
                html,body{margin:0}
                #intrinsic{display:block;width:32px;height:auto}
                #square{display:block;width:16px;height:16px}
            </style></head><body>
                <img id="intrinsic" src="wide.svg" alt="wide">
                <img id="square" src="wide.svg" alt="square">
            </body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 80, 25).unwrap();
        let intrinsic_rect = crate::element_rect(&document, "#intrinsic").unwrap();
        assert_eq!((intrinsic_rect.width, intrinsic_rect.height), (32.0, 16.0));

        let square_id = document.query_selector("#square").unwrap().unwrap();
        let square = document
            .get_node(square_id)
            .unwrap()
            .element_data()
            .unwrap();
        let Some(ImageData::Svg(svg)) = square.image_data() else {
            panic!("external SVG should have Blitz-parsed SVG image data");
        };
        let raster = rasterize_svg(svg, 16.0, 16.0).unwrap();
        let pixels = raster.data.data();
        let rgba_at = |x: usize, y: usize| {
            let offset = (y * raster.width as usize + x) * 4;
            &pixels[offset..offset + 4]
        };
        assert_eq!(rgba_at(8, 1)[3], 0, "meet leaves transparent letterboxing");
        let center = rgba_at(8, 8);
        assert!((219..=220).contains(&center[0]));
        assert_eq!(center[3], 128, "SVG opacity remains straight alpha");
    }

    #[test]
    fn svg_render_cache_reuses_and_invalidates_by_source_size_scroll_and_document() {
        let fixture = FixtureDir::new();
        fs::write(
            fixture.0.join("wide.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2" viewBox="0 0 4 2"><rect width="4" height="2" fill="red"/></svg>"#,
        )
        .unwrap();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><head><style>html,body{margin:0} img{display:block;width:16px;height:8px}</style></head><body><img id="target" src="wide.svg" alt="wide"><div style="height:400px"></div></body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 80, 25).unwrap();
        let node_id = document.query_selector("#target").unwrap().unwrap();
        let node = document.get_node(node_id).unwrap();
        let Some(ImageData::Svg(svg)) = node.element_data().unwrap().image_data() else {
            panic!("external SVG should have Blitz-parsed SVG image data");
        };
        let rect = crate::element_rect(&document, "#target").unwrap();
        let mut cache = RenderCache::default();
        cache.prepare(&document);
        let first = cache.svg_raster(node_id, "wide.svg", svg, rect).unwrap();
        let repeated = cache.svg_raster(node_id, "wide.svg", svg, rect).unwrap();
        assert!(std::ptr::eq(
            first.data.data().as_ptr(),
            repeated.data.data().as_ptr()
        ));

        let resized = cache
            .svg_raster(
                node_id,
                "wide.svg",
                svg,
                BoxRect {
                    width: 32.0,
                    height: 16.0,
                    ..rect
                },
            )
            .unwrap();
        assert_eq!((resized.width, resized.height), (32, 16));
        assert!(!std::ptr::eq(
            repeated.data.data().as_ptr(),
            resized.data.data().as_ptr()
        ));

        let changed_source = cache.svg_raster(node_id, "alias.svg", svg, rect).unwrap();
        assert!(!std::ptr::eq(
            resized.data.data().as_ptr(),
            changed_source.data.data().as_ptr()
        ));

        let _first_screen =
            render_document_at_scroll_with_cache(&document, 80, 25, "80×25", 0.0, &mut cache);
        let cached_before_scroll = cache
            .svg_images
            .get(&node_id)
            .expect("render stores the current SVG raster")
            .image
            .data
            .data()
            .as_ptr();
        let _scrolled_screen =
            render_document_at_scroll_with_cache(&document, 80, 25, "80×25", 20.0, &mut cache);
        let cached_after_scroll = cache
            .svg_images
            .get(&node_id)
            .expect("scroll redraw keeps the SVG raster")
            .image
            .data
            .data()
            .as_ptr();
        assert!(std::ptr::eq(cached_before_scroll, cached_after_scroll));

        let replacement_document = crate::reader::load_page(&page, 80, 25).unwrap();
        cache.prepare(&replacement_document);
        assert!(
            cache.svg_images.is_empty(),
            "new documents clear SVG rasters"
        );
        assert_eq!(cache.svg_image_pixels, 0);
    }

    #[test]
    fn cached_culling_preserves_offscreen_svg_and_placeholder_image_paint_and_hits() {
        let fixture = FixtureDir::new();
        fs::write(
            fixture.0.join("partial.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2" viewBox="0 0 4 2"><rect width="4" height="2" fill="#dc143c"/></svg>"##,
        )
        .unwrap();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r##"<!doctype html><html><head><style>
                html,body{margin:0} body{font:16px/20px monospace}
                #spacer{height:800px} a,img{display:block}
                #svg{width:32px;height:16px} #missing{width:160px;height:44px}
            </style></head><body><div id="spacer"></div>
                <a id="svg-link" href="#svg"><img id="svg" src="partial.svg" alt="SVG"></a>
                <a id="fallback-link" href="#fallback"><img id="missing" src="missing.png" alt="Fallback text"></a>
            </body></html>"##,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 20, 8).unwrap();
        let svg = document.query_selector("#svg").unwrap().unwrap();
        let missing = document.query_selector("#missing").unwrap().unwrap();
        let svg_link = document.query_selector("#svg-link").unwrap().unwrap();
        let fallback_link = document.query_selector("#fallback-link").unwrap().unwrap();
        let mut cached_cache = RenderCache::default();

        let offscreen = render_document_at_scroll_with_cache(
            &document,
            20,
            8,
            "image culling",
            0.0,
            &mut cached_cache,
        );
        assert!(
            cached_cache.svg_images.is_empty(),
            "offscreen SVG was rasterized"
        );
        assert!(cached_cache.subtree_paint_bounds[&svg].uncertain);
        assert!(cached_cache.subtree_paint_bounds[&missing].uncertain);
        assert!(!(0..7).any(|row| {
            (0..20).any(|col| {
                offscreen.link_at(col, row) == Some(svg_link)
                    || offscreen.link_at(col, row) == Some(fallback_link)
            })
        }));

        let warm = render_document_at_scroll_with_cache(
            &document,
            20,
            8,
            "image culling",
            800.0,
            &mut cached_cache,
        );
        assert!(cached_cache.svg_images.contains_key(&svg));
        let mut full_cache = RenderCache::default();
        full_cache.test_force_unculled_traversal = true;
        let full = render_document_at_scroll_with_cache(
            &document,
            20,
            8,
            "image culling",
            800.0,
            &mut full_cache,
        );
        assert_same_cell_frame(&warm, &full);
        let svg_link_row = linked_row(&warm, svg_link).expect("visible SVG link cells");
        assert_eq!(warm.link_at(0, svg_link_row), Some(svg_link));
        assert!(warm.cells.iter().any(|cell| {
            cell.link == Some(svg_link)
                && has_raster_color(
                    cell,
                    Color::Rgb {
                        r: 220,
                        g: 20,
                        b: 60,
                    },
                )
        }));
        let fallback_row = linked_row(&warm, fallback_link).expect("visible fallback link cells");
        assert!(
            warm.row_text(fallback_row).contains("[image: Fallback"),
            "fallback row {fallback_row} missing:\n{}",
            visible_frame(&warm)
        );
        assert_eq!(warm.link_at(0, fallback_row), Some(fallback_link));
    }

    #[test]
    fn svg_surfaces_and_cache_are_bounded_and_images_respect_clipping() {
        let (wide_width, wide_height) = svg_surface_dimensions(30_000.0, 6_000.0).unwrap();
        assert!(wide_width <= MAX_SVG_SURFACE_DIMENSION);
        assert!(wide_height <= MAX_SVG_SURFACE_DIMENSION);
        assert!((wide_width as usize) * (wide_height as usize) <= MAX_SVG_SURFACE_PIXELS);
        let (tall_width, tall_height) = svg_surface_dimensions(6_000.0, 30_000.0).unwrap();
        assert!(tall_height > tall_width);
        assert!(svg_surface_dimensions(0.0, 24.0).is_none());

        let fixture = FixtureDir::new();
        fs::write(
            fixture.0.join("wide.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2" viewBox="0 0 4 2"><rect width="4" height="2" fill="#dc143c"/></svg>"##,
        )
        .unwrap();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><head><style>
                html,body{margin:0}
                #clip{width:16px;height:20px;overflow:hidden}
                #clip img{display:block;width:32px;height:20px}
            </style></head><body><div id="clip"><img src="wide.svg" alt="clipped"></div></body></html>"#,
        )
        .unwrap();
        let document = crate::reader::load_page(&page, 12, 10).unwrap();
        let clip_rect = crate::element_rect(&document, "#clip").unwrap();
        let screen = render_document(&document, 12, 10, "12×10");
        let red = Color::Rgb {
            r: 220,
            g: 20,
            b: 60,
        };
        let clipped_right = ((clip_rect.x + clip_rect.width) / CHAR_WIDTH_PX as f32).ceil() as u16;
        let red_columns = screen
            .cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| has_raster_color(cell, red))
            .map(|(index, _)| (index % usize::from(screen.cols)) as u16)
            .collect::<Vec<_>>();
        assert!(
            !red_columns.is_empty(),
            "the visible part of the SVG is painted"
        );
        assert!(
            red_columns.iter().all(|column| *column < clipped_right),
            "SVG pixels outside the overflow clip must not be drawn: {red_columns:?}"
        );
    }

    #[test]
    fn missing_svg_image_keeps_the_alt_fallback() {
        let fixture = FixtureDir::new();
        fs::write(fixture.0.join("unreadable.svg"), "not an SVG document").unwrap();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><head><style>html,body{margin:0} img{display:block;width:240px;height:20px}</style></head><body><img src="missing.svg" alt="Missing vector"><img src="unreadable.svg" alt="Unreadable vector"></body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 80, 25).unwrap();
        let screen = render_document(&document, 80, 25, "80×25");
        let rows = (0..24).map(|row| screen.row_text(row)).collect::<Vec<_>>();
        assert!(
            rows.iter()
                .any(|row| row.contains("[image: Missing vector]")),
            "unreadable SVG images retain their alt text: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("[image: Unreadable vector]")),
            "malformed SVG images retain their alt text: {rows:?}"
        );
    }

    #[test]
    fn linked_svg_image_keeps_hits_in_transparent_pixels() {
        let fixture = FixtureDir::new();
        fs::write(
            fixture.0.join("partial.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2" viewBox="0 0 4 2"><rect x="0" y="0" width="1" height="2" fill="#dc143c"/></svg>"##,
        )
        .unwrap();
        fs::write(
            fixture.0.join("detail.html"),
            "<!doctype html><title>Sample details</title>",
        )
        .unwrap();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><head><style>html,body{margin:0} #svg{display:block;width:32px;height:16px}</style></head><body><a id="image-link" href="detail.html"><img id="svg" src="partial.svg" alt="detail"></a></body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 20, 8).unwrap();
        let link = document.query_selector("#image-link").unwrap().unwrap();
        let screen = render_document(&document, 20, 8, "20×8");
        let opaque = Color::Rgb {
            r: 220,
            g: 20,
            b: 60,
        };
        let transparent = &screen.cells[1];
        assert!(has_raster_color(&screen.cells[0], opaque));
        assert_eq!(transparent.foreground, transparent.background);
        assert_eq!(screen.link_at(1, 0), Some(link));
    }

    #[test]
    fn svg_render_cache_evicts_to_its_image_and_pixel_limits() {
        let fixture = FixtureDir::new();
        fs::write(
            fixture.0.join("small.svg"),
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"><rect width="1" height="1" fill="#dc143c"/></svg>"##,
        )
        .unwrap();
        let page = fixture.0.join("index.html");
        let mut html = String::from(
            r#"<!doctype html><html><head><style>html,body{margin:0} img{display:block;width:1px;height:1px}</style></head><body>"#,
        );
        for index in 0..MAX_CACHED_SVG_IMAGES + 1 {
            html.push_str(&format!(
                r#"<img id="image-{index}" src="small.svg" alt="small">"#
            ));
        }
        html.push_str("</body></html>");
        fs::write(&page, html).unwrap();

        let document = crate::reader::load_page(&page, 80, 25).unwrap();
        let images = document.query_selector_all("img").unwrap();
        let mut cache = RenderCache::default();
        cache.prepare(&document);
        for node_id in images {
            let node = document.get_node(node_id).unwrap();
            let Some(ImageData::Svg(svg)) = node.element_data().unwrap().image_data() else {
                panic!("external SVG should have Blitz-parsed SVG image data");
            };
            cache
                .svg_raster(
                    node_id,
                    "small.svg",
                    svg,
                    BoxRect {
                        x: 0.0,
                        y: 0.0,
                        width: 1.0,
                        height: 1.0,
                    },
                )
                .unwrap();
        }
        assert!(cache.svg_images.len() <= MAX_CACHED_SVG_IMAGES);
        assert!(cache.svg_image_pixels <= MAX_CACHED_SVG_PIXELS);
    }

    #[test]
    fn saved_raster_images_render_as_terminal_color_cells() {
        let fixture = FixtureDir::new();
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(4, 4, image::Rgba([220, 20, 60, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        fs::write(fixture.0.join("photo.png"), png.into_inner()).unwrap();
        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><head><style>body { margin: 0; } img { width: 16px; height: 20px; }</style></head><body><p><img src="photo.png" alt="A red square"></p></body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 80, 25).unwrap();
        let screen = render_document(&document, 80, 25, "80×25");
        let red = Color::Rgb {
            r: 220,
            g: 20,
            b: 60,
        };
        assert!(
            screen.cells.iter().any(|cell| has_raster_color(cell, red)),
            "loaded image should occupy visible color cells"
        );
    }

    #[test]
    fn demo_script_text_stays_inside_callout_across_terminal_widths() {
        use std::{cell::RefCell, rc::Rc};

        let normalize = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut observed_text_rows = Vec::new();
        for (cols, rows, expected_text_rows) in [(85, 27, 3), (92, 27, 2)] {
            let document = Rc::new(RefCell::new(crate::load_document(cols, rows)));
            let page_script = {
                let page = document.borrow();
                let script_id = page.query_selector("script").unwrap().unwrap();
                page.get_node(script_id).unwrap().text_content()
            };
            let click_handler = {
                let page = document.borrow();
                let button_id = page.query_selector("button").unwrap().unwrap();
                page.get_node(button_id)
                    .unwrap()
                    .attr(blitz_dom::local_name!("onclick"))
                    .unwrap()
                    .to_owned()
            };
            let mut runtime =
                crate::runtime::PageRuntime::new(document.clone(), page_script).unwrap();
            runtime.run_handler(&click_handler).unwrap();
            document.borrow_mut().resolve(0.0);

            let page = document.borrow();
            let message_id = page.query_selector("#message").unwrap().unwrap();
            let message_text = page.get_node(message_id).unwrap().text_content();
            let message_rect = crate::element_rect(&page, "#message").unwrap();
            let button_rect = crate::element_rect(&page, "button").unwrap();
            let screen = render_document(&page, cols, rows, format!("{cols}×{rows}"));
            let frame = (0..rows)
                .map(|row| format!("{row:02} {}", screen.row_text(row)))
                .collect::<Vec<_>>()
                .join("\n");

            let left_border = (message_rect.x / CHAR_WIDTH_PX as f32).floor() as u16;
            let right_border =
                ((message_rect.x + message_rect.width) / CHAR_WIDTH_PX as f32).ceil() as u16 - 1;
            let top_border = (message_rect.y / LINE_HEIGHT_PX as f32).floor() as u16;
            let bottom_border =
                ((message_rect.y + message_rect.height) / LINE_HEIGHT_PX as f32).ceil() as u16 - 1;
            let content_rows = (top_border + 1)..bottom_border;
            let rendered_message = content_rows
                .clone()
                .map(|row| {
                    let start =
                        usize::from(row) * usize::from(screen.cols) + usize::from(left_border + 1);
                    let end =
                        usize::from(row) * usize::from(screen.cols) + usize::from(right_border);
                    screen.cells[start..end]
                        .iter()
                        .filter(|cell| !cell.continuation)
                        .map(|cell| cell.symbol)
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join(" ");
            observed_text_rows.push(content_rows.len());
            assert_eq!(
                content_rows.len(),
                expected_text_rows,
                "callout line count at {cols}×{rows}; rect={message_rect:?}\n{frame}"
            );
            assert_eq!(
                normalize(&rendered_message),
                normalize(&message_text),
                "the click result appears exactly once inside the callout at {cols}×{rows}; rect={message_rect:?}\n{frame}"
            );
            assert_eq!(message_text.matches("Run 1:").count(), 1);

            let cell_at = |col: u16, row: u16| {
                screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(col)].symbol
            };
            assert_eq!(cell_at(left_border, top_border), '┌', "upper-left corner");
            assert_eq!(cell_at(right_border, top_border), '┐', "upper-right corner");
            assert!(
                (left_border + 1..right_border).all(|col| cell_at(col, top_border) == '─'),
                "callout top border must remain continuous at {cols}×{rows}:\n{frame}"
            );
            for row in content_rows.clone() {
                assert_eq!(
                    cell_at(left_border, row),
                    '│',
                    "left side border at row {row}"
                );
                assert_eq!(
                    cell_at(right_border, row),
                    '│',
                    "right side border at row {row}"
                );
            }
            assert_eq!(
                cell_at(left_border, bottom_border),
                '└',
                "lower-left corner"
            );
            assert_eq!(
                cell_at(right_border, bottom_border),
                '┘',
                "lower-right corner"
            );
            assert!(
                (left_border + 1..right_border).all(|col| cell_at(col, bottom_border) == '─'),
                "callout bottom border must remain continuous at {cols}×{rows}:\n{frame}"
            );
            assert!(
                right_border < cols,
                "callout right border must stay in the viewport"
            );

            let button_cells = screen.button().unwrap();
            assert!(
                button_rect.y >= message_rect.y + message_rect.height
                    && button_cells.y > bottom_border
                    && (button_cells.y..button_cells.y + button_cells.height)
                        .any(|row| screen.row_text(row).contains("Run JS")),
                "button should remain clear and below callout at {cols}×{rows}: {message_rect:?} / {button_rect:?} / {button_cells:?}\n{frame}"
            );
        }
        assert_eq!(
            observed_text_rows,
            [3, 2],
            "measured 85→88 column transition"
        );
    }

    #[test]
    fn fractional_inline_origins_project_to_adjacent_rows_and_fit_short_label() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            .note{position:absolute;left:0;width:160px;margin:0;font:16px/26px monospace}
            #first{top:479px}
            #second{top:505px}
            #login{position:absolute;left:946px;top:0;width:42px;margin:0;font:11px/20px monospace}
        </style></head><body>
            <p class="note" id="first">First note</p>
            <p class="note" id="second">Second note</p>
            <div id="login">Log in</div>
        </body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(125, 40)),
                ..DocumentConfig::default()
            },
        );
        document.resolve(0.0);
        let screen = render_document(&document, 125, 40, "125×40");
        let frame = (0..40)
            .map(|row| format!("{row:02} {}", screen.row_text(row)))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            screen.row_text(24).contains("First note"),
            "first note row:\n{frame}"
        );
        assert!(
            screen.row_text(25).contains("Second note"),
            "second note row:\n{frame}"
        );
        assert!(
            !screen.row_text(26).contains("Second note"),
            "second note must not skip a row:\n{frame}"
        );
        assert!(
            screen.row_text(0).contains("Log in"),
            "short label should fit one row:\n{frame}"
        );
        assert!(
            !screen.row_text(1).contains("Log in"),
            "short label should not wrap:\n{frame}"
        );
    }

    #[test]
    fn terminal_layout_normalizes_line_height_supers_paragraph_rhythm_and_toc_spacing() {
        let html = r##"<!doctype html><html><head><style>
            html,body{margin:0;padding:0}
            body{font:16px/26px Arial,sans-serif}
            .wrap{display:flex;align-items:flex-start}
            nav{flex:0 0 160px}
            nav ul{margin:0;padding:0;list-style:none}
            nav li{margin:0}
            nav a{display:block;font:14px/22px Arial,sans-serif;padding:6px 0}
            main{flex:1 1 0;min-width:0}
            p{margin:0.5em 0 1em 0;line-height:26px}
            sup{font-size:75%;vertical-align:super}
            #collapsed{line-height:0;font-size:0}
        </style></head><body><div class="wrap">
            <nav>
                <ul>
                    <li><a href="#top">(Top)</a></li>
                    <li><a href="#etym">Etymology</a></li>
                    <li><a href="#hist">History</a></li>
                    <li><a href="#geo">Geography</a></li>
                </ul>
            </nav>
            <main>
                <div id="collapsed"></div>
                <p id="p1">The Philippines,<sup>[g]</sup> officially the Republic of the Philippines,<sup>[h]</sup> is an archipelagic country in Southeast Asia.</p>
                <p id="p2">The Philippines is bounded by the South China Sea to the west and the Philippine Sea to the east.</p>
            </main>
        </div></body></html>"##;
        let config = crate::configure_page_document(DocumentConfig {
            viewport: Some(crate::viewport_for_reader_terminal(100, 20)),
            ..DocumentConfig::default()
        });
        let mut document = HtmlDocument::from_html(html, config);
        crate::configure_terminal_text_layout(&mut document);
        document.resolve(0.0);

        let collapsed = crate::element_rect(&document, "#collapsed").unwrap();
        assert_eq!(
            collapsed.height, 0.0,
            "explicit zero line-height/font-size spacer stays collapsed"
        );

        let p1 = crate::element_rect(&document, "#p1").unwrap();
        let p2 = crate::element_rect(&document, "#p2").unwrap();
        let p1_node = document.query_selector("#p1").unwrap().unwrap();
        let p1_lines = document
            .get_node(p1_node)
            .unwrap()
            .element_data()
            .unwrap()
            .inline_layout_data
            .as_ref()
            .unwrap()
            .layout
            .lines()
            .count();
        assert!(p1_lines >= 2, "p1 should wrap across lines: lines={p1_lines}");
        assert!(
            (p1.height - (p1_lines as f32 * LINE_HEIGHT_PX as f32)).abs() < 0.5,
            "p1 height should equal lines * LINE_HEIGHT_PX even with 26px CSS line-height and <sup>: p1={p1:?}, lines={p1_lines}"
        );
        assert!(
            ((p2.y - (p1.y + p1.height)) - LINE_HEIGHT_PX as f32).abs() < 0.5,
            "consecutive paragraphs should have one blank terminal row (20px) between them: p1={p1:?}, p2={p2:?}"
        );

        let screen = render_document(&document, 100, 20, "layout");
        let frame = visible_frame(&screen);
        let nav_rows = ["(Top)", "Etymology", "History", "Geography"]
            .iter()
            .map(|label| {
                (0..19)
                    .find(|row| screen.row_text(*row).contains(label))
                    .unwrap_or_else(|| panic!("missing TOC label {label:?}:\n{frame}"))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            nav_rows,
            vec![0, 1, 2, 3],
            "compact TOC items should stack on consecutive rows without blank gaps:\n{frame}"
        );
    }

    #[test]
    fn terminal_layout_reserves_cell_budgets_for_collapsed_table_dividers_and_borders() {
        let html = r##"<!doctype html><html><head><style>
            html,body{margin:0;padding:0}
            table.info{border-collapse:collapse;width:296px;border:1px solid #a2a9b1;font:14px/21px sans-serif}
            table.info th, table.info td{border:1px solid #a2a9b1;padding:3px 6px}
        </style></head><body>
            <table class="info" id="info">
                <tr><th colspan="2">Republic of the Philippines</th></tr>
                <tr><td>Flag</td><td>Coat of arms</td></tr>
                <tr><th>Motto:</th><td>Makabansa</td></tr>
            </table>
        </body></html>"##;
        let config = crate::configure_page_document(DocumentConfig {
            viewport: Some(crate::viewport_for_reader_terminal(60, 16)),
            ..DocumentConfig::default()
        });
        let mut document = HtmlDocument::from_html(html, config);
        crate::configure_terminal_text_layout(&mut document);
        document.resolve(0.0);

        let table_rect = crate::element_rect(&document, "#info").unwrap();
        let screen = render_document(&document, 60, 16, "table");
        let frame = visible_frame(&screen);
        let (left, top, width, height) = pixel_rect(table_rect, &screen);
        let right = left + width - 1;

        for row in top..top + height {
            let text = screen.row_text(row);
            let left_sym = screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(left)].symbol;
            let right_sym = screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(right)].symbol;
            assert!(
                matches!(left_sym, '┌' | '├' | '└' | '│'),
                "missing left table border on row {row} (sym={left_sym:?}):\n{frame}"
            );
            assert!(
                matches!(right_sym, '┐' | '┤' | '┘' | '│'),
                "missing right table border on row {row} (sym={right_sym:?}):\n{frame}"
            );
            if text.contains('─') {
                assert!(
                    !text.contains("Republic") && !text.contains("Motto") && !text.contains("Flag") && !text.contains("Makabansa"),
                    "horizontal divider row {row} collided with cell text:\n{frame}"
                );
            }
        }
        let motto_row = (0..15)
            .find(|row| screen.row_text(*row).contains("Motto:") && screen.row_text(*row).contains("Makabansa"))
            .unwrap_or_else(|| panic!("expected clean Motto/Makabansa row:\n{frame}"));
        assert!(
            !screen.row_text(motto_row).contains('─'),
            "Motto row {motto_row} must not contain horizontal divider glyphs:\n{frame}"
        );
    }

    #[test]
    fn terminal_layout_wikipedia_philippines_compact_lead_and_infobox_at_163x35() {
        let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wikipedia/en.wikipedia.org/wiki/Philippines.html");
        let document = crate::reader::load_page(&page, 163, 35).unwrap();
        let screen = render_document_at_scroll(&document, 163, 35, "Philippines", 0.0);
        let frame = (0..34)
            .map(|row| format!("{row:02} {}", screen.row_text(row)))
            .collect::<Vec<_>>()
            .join("\n");

        let p1_start = (0..34)
            .find(|row| screen.row_text(*row).contains("The Philippines,"))
            .unwrap_or_else(|| panic!("missing lead paragraph 1 start:\n{frame}"));
        let p1_end = (p1_start..34)
            .find(|row| screen.row_text(*row).contains("thirteenth-most-populous"))
            .unwrap_or_else(|| panic!("missing lead paragraph 1 end:\n{frame}"));
        let p2_start = (p1_end + 1..34)
            .find(|row| screen.row_text(*row).contains("The Philippines is bounded"))
            .unwrap_or_else(|| panic!("missing lead paragraph 2 start:\n{frame}"));

        assert_eq!(
            p2_start - p1_end,
            2,
            "lead paragraphs should be separated by exact 1 blank row (p1={p1_start}..{p1_end}, p2={p2_start}):\n{frame}"
        );

        let infobox = crate::element_rect(&document, ".infobox").unwrap();
        let (left, top, width, height) = pixel_rect(infobox, &screen);
        let right = left + width - 1;
        let motto_row = (0..34)
            .find(|row| screen.row_text(*row).contains("Motto:"))
            .unwrap_or_else(|| panic!("missing infobox Motto row:\n{frame}"));
        assert!(
            !screen.row_text(motto_row).contains('─'),
            "Motto label must not collide onto a horizontal border row {motto_row}:\n{frame}"
        );
        for row in top..top + height.min(34 - top) {
            let right_sym = screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(right)].symbol;
            assert!(
                matches!(right_sym, '┐' | '┤' | '┘' | '│'),
                "infobox right border missing at row {row} col {right} (got {right_sym:?}):\n{frame}"
            );
        }
    }

    #[test]
    fn terminal_layout_wikipedia_philippines_infobox_containment_and_borders() {
        let page = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/wikipedia/en.wikipedia.org/wiki/Philippines.html");
        for (cols, rows) in [(163u16, 35u16), (127u16, 39u16)] {
            let document = crate::reader::load_page(&page, cols, rows).unwrap();
            let infobox = crate::element_rect(&document, ".infobox").unwrap();
            let scroll_y = if cols == 127 {
                // At 127×39 Contents stacks above the article so Motto sits near row 38;
                // scroll slightly so the entire top of the infobox through Motto is in view.
                (infobox.y - 4.0 * LINE_HEIGHT_PX as f32).max(0.0) as f64
            } else {
                0.0
            };
            let screen = render_document_at_scroll(&document, cols, rows, "Philippines", scroll_y);
            let visible_rows = rows.saturating_sub(1);
            let frame = (0..visible_rows)
                .map(|row| format!("{row:02} {}", screen.row_text(row)))
                .collect::<Vec<_>>()
                .join("\n");

            let infobox = BoxRect {
                y: infobox.y - scroll_y as f32,
                ..infobox
            };
            let (left, top, width, height) = pixel_rect(infobox, &screen);
            let right = left + width - 1;
            let end_row = (top + height).min(visible_rows);

            for row in top..end_row {
                let left_sym = screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(left)].symbol;
                let right_sym = screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(right)].symbol;
                assert!(
                    matches!(left_sym, '┌' | '├' | '└' | '│'),
                    "{cols}×{rows}: infobox left border broken at row {row} col {left} (got {left_sym:?}):\n{frame}"
                );
                assert!(
                    matches!(right_sym, '┐' | '┤' | '┘' | '│'),
                    "{cols}×{rows}: infobox right border broken at row {row} col {right} (got {right_sym:?}):\n{frame}"
                );

                let slice: String = (left + 1..right)
                    .map(|col| screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(col)].symbol)
                    .collect();
                if slice.contains('─') {
                    assert!(
                        !slice.chars().any(|c| c.is_alphanumeric()),
                        "{cols}×{rows}: horizontal divider row {row} collided with text ({slice:?}):\n{frame}"
                    );
                }

                // Nothing from the infobox should spill to the right of `right` inside its row span
                // (other than the right sidebar or scrollbar in the last column).
                if cols == 163 {
                    let after_infobox: String = (right + 1..cols - 1)
                        .map(|col| screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(col)].symbol)
                        .collect();
                    assert!(
                        after_infobox.trim().is_empty(),
                        "{cols}×{rows}: infobox spilled past col {right} on row {row} ({after_infobox:?}):\n{frame}"
                    );
                }
            }

            let motto_row = (top..end_row)
                .find(|row| {
                    let text = screen.row_text(*row);
                    text.contains("For God, People, Nature,") && text.contains("Country\"")
                })
                .unwrap_or_else(|| panic!("{cols}×{rows}: expected full motto line inside infobox:\n{frame}"));
            assert!(
                !screen.row_text(motto_row).contains('─'),
                "{cols}×{rows}: motto row {motto_row} collided with divider:\n{frame}"
            );

            let republika_row = (top..end_row)
                .find(|row| {
                    screen
                        .row_text(*row)
                        .replace('\u{00a0}', " ")
                        .contains("Republika ng Pilipinas (Filipino)")
                })
                .unwrap_or_else(|| panic!("{cols}×{rows}: expected Republika ng Pilipinas (Filipino) on single clean row:\n{frame}"));
            assert!(
                !screen.row_text(republika_row).contains('─'),
                "{cols}×{rows}: Republika row {republika_row} collided with divider:\n{frame}"
            );

            let mid = left + width / 2;
            let row_slice = |row: u16, start_col: u16, end_col: u16| -> String {
                (start_col..end_col)
                    .map(|col| screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(col)].symbol)
                    .collect()
            };
            let flag_row = (top..end_row)
                .find(|row| row_slice(*row, left + 1, mid).contains("Flag"))
                .unwrap_or_else(|| panic!("{cols}×{rows}: expected Flag caption inside infobox left half:\n{frame}"));
            let flag_slice = row_slice(flag_row, left + 1, mid);
            assert!(
                !flag_slice.contains('─') && !flag_slice.contains('▀') && !flag_slice.contains('▄'),
                "{cols}×{rows}: Flag caption row {flag_row} collided with border or image ({flag_slice:?}):\n{frame}"
            );
            let coat_row = (top..end_row)
                .find(|row| row_slice(*row, mid, right).contains("Coat of arms"))
                .unwrap_or_else(|| panic!("{cols}×{rows}: expected Coat of arms[b] caption inside infobox right half:\n{frame}"));
            let coat_slice = row_slice(coat_row, mid, right);
            assert!(
                !coat_slice.contains('─') && !coat_slice.contains('▀') && !coat_slice.contains('▄'),
                "{cols}×{rows}: Coat of arms caption row {coat_row} collided with border or image ({coat_slice:?}):\n{frame}"
            );
        }
    }

    #[test]
    fn async_loaded_image_in_floated_figure_reflows_cached_sibling_prose_and_heading_rule() {
        let html = r##"<!doctype html><html><head><style>
            html,body{margin:0}
            #article{width:960px;font:16px/26px sans-serif}
            #sidebar{display:table;float:right;clear:right;width:300px;border-collapse:collapse;border:1px solid #666}
            #sidebar td{border:1px solid #666;padding:4px 8px}
            #heading{display:flow-root;overflow:hidden;border-bottom:1px solid #888;margin:0 0 8px 0}
            figure{display:table;border-collapse:collapse;float:left;clear:left;margin:8px 16px 8px 0;border:1px solid #777;border-bottom:0;background:#f8f9fa}
            figure a{display:block;border:0}
            figcaption{display:table-caption;caption-side:bottom;border:1px solid #777;border-top:0;padding:0 6px 6px 6px}
        </style></head><body><main id="article">
            <table id="sidebar"><tbody><tr><td>Side Panel</td><td>Right Info</td></tr></tbody></table>
            <h2 id="heading">History</h2>
            <figure id="fig"><a href="#img"><img id="fig-img" src="delayed.png" width="190" height="214"></a><figcaption id="fig-cap">Ceramic burial jar excavated inside the cave system.</figcaption></figure>
            <p id="prose">First cached sentence beside the sidebar and figure. Second cached sentence detailing archaeological finds before later paragraphs. Third cached sentence confirming full width prose wraps past the floated figure cleanly without erasing caption characters.</p>
            <p id="next-para">Fourth long sentence extending across several lines so it fills the narrow slot beside the float and continues underneath the caption bottom border at column zero once clearance is reached.</p>
        </main></body></html>"##;

        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(126, 38)),
                base_url: Some("https://example.com/index.html".into()),
                ..DocumentConfig::default()
            },
        );
        crate::configure_terminal_text_layout(&mut document);
        document.resolve(0.0);

        // Simulate asynchronous image decode completing after initial cached layout.
        document.load_resource(blitz_dom::net::ResourceLoadResponse {
            request_id: 0,
            node_id: None,
            resolved_url: Some("https://example.com/delayed.png".into()),
            result: Ok(blitz_dom::net::Resource::Image(
                blitz_dom::util::ImageType::Image,
                190,
                214,
                std::sync::Arc::new(vec![160u8; 190 * 214 * 4]),
            )),
        });
        document.resolve(0.0);

        let screen = render_document(&document, 127, 39, "async-float");
        let frame = visible_frame(&screen);
        let sidebar = crate::element_rect(&document, "#sidebar").unwrap();
        let fig = crate::element_rect(&document, "#fig").unwrap();
        let fig_cap = crate::element_rect(&document, "#fig-cap").unwrap();
        let prose = crate::element_rect(&document, "#prose").unwrap();
        let (sb_left, sb_top, _, sb_h) = pixel_rect(sidebar, &screen);
        let (fig_left, fig_top, fig_w, fig_h) = pixel_rect(fig, &screen);

        // History heading divider must not cross the right-floated sidebar table.
        for row in sb_top..sb_top + sb_h {
            let sym = screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(sb_left)].symbol;
            assert!(
                matches!(sym, '┌' | '├' | '└' | '│'),
                "sidebar left edge corrupted at row {row} col {sb_left} ({sym:?}):\n{frame}"
            );
        }

        assert!(
            fig.height >= 200.0 && fig_cap.y >= fig.y + 180.0,
            "figure height did not grow after async image decode: fig={fig:?}, cap={fig_cap:?}, prose={prose:?}"
        );

        let cap_text: String = (fig_top..fig_top + fig_h)
            .map(|r| {
                (fig_left + 1..fig_left + fig_w - 1)
                    .map(|c| screen.cells[usize::from(r) * usize::from(screen.cols) + usize::from(c)].symbol)
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" ");
        let normalized_cap = cap_text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            normalized_cap.contains("Ceramic burial jar excavated inside the cave system."),
            "figure caption overwritten or incomplete inside figure borders ({normalized_cap:?}):\n{frame}"
        );
        let fig_bottom_slice: String = (fig_left..fig_left + fig_w)
            .map(|c| {
                screen.cells
                    [usize::from(fig_top + fig_h - 1) * usize::from(screen.cols) + usize::from(c)]
                    .symbol
            })
            .collect();
        assert!(
            fig_bottom_slice
                .chars()
                .all(|c| matches!(c, '└' | '─' | '┘')),
            "figure bottom border corrupted by sibling prose ({fig_bottom_slice:?}):\n{frame}"
        );
    }

    #[test]
    fn cellless_collapsed_table_figure_preserves_outer_borders_around_image_and_caption() {
        let fixture = FixtureDir::new();
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(190, 120, image::Rgba([60, 110, 150, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        fs::write(fixture.0.join("fig.png"), png.into_inner()).unwrap();

        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><head><style>
                html,body{margin:0}
                figure{display:table;border-collapse:collapse;border:1px solid #666;border-bottom:0;margin:8px 0}
                figure a{display:block;border:0}
                figcaption{display:table-caption;caption-side:bottom;border:1px solid #666;border-top:0;padding:0 6px 6px 6px}
            </style></head><body>
                <figure id="fig"><a href="fig.png"><img src="fig.png" width="190" height="120"></a><figcaption>Sample caption text inside bordered frame.</figcaption></figure>
            </body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 127, 39).unwrap();
        let screen = render_document(&document, 127, 39, "cellless-table");
        let frame = visible_frame(&screen);

        let fig_id = document.query_selector("#fig").unwrap().unwrap();
        let fig_border = document.get_node(fig_id).unwrap().final_layout().border;
        assert!(
            fig_border.left >= CHAR_WIDTH_PX as f32
                && fig_border.right >= CHAR_WIDTH_PX as f32
                && fig_border.top >= LINE_HEIGHT_PX as f32
                && fig_border.bottom == 0.0,
            "cell-less collapsed table lost its outer CSS borders: {fig_border:?}"
        );

        let fig = crate::element_rect(&document, "#fig").unwrap();
        let (left, top, width, height) = pixel_rect(fig, &screen);
        let right = left + width - 1;
        let bottom = top + height - 1;
        let cell = |c: u16, r: u16| screen.cells[usize::from(r) * usize::from(screen.cols) + usize::from(c)].symbol;
        assert_eq!(cell(left, top), '┌', "missing figure top-left corner:\n{frame}");
        assert_eq!(cell(right, top), '┐', "missing figure top-right corner:\n{frame}");
        assert_eq!(cell(left, bottom), '└', "missing figure bottom-left corner:\n{frame}");
        assert_eq!(cell(right, bottom), '┘', "missing figure bottom-right corner:\n{frame}");
        for row in top + 1..bottom {
            assert_eq!(cell(left, row), '│', "left figure border broken at row {row}:\n{frame}");
            assert_eq!(cell(right, row), '│', "right figure border broken at row {row}:\n{frame}");
        }
    }

    #[test]
    fn shared_fractional_boundaries_keep_card_borders_separate_from_floated_content_and_siblings() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #portal{display:flex;width:1008px}
            #left{flex:1 1 46%;border:1px solid #777;padding:0 4px 4px;margin-right:2px}
            #right{flex:1 1 54%;border:1px solid #777;padding:0 4px 4px;margin-left:2px}
            .card-head{border:1px solid #777;margin:4px 0;padding:6px 4px;font-size:19px}
            .thumb{float:left;width:80px;height:80px;background:#3a6a9a;margin:0 8px 4px 0}
        </style></head><body><div id="portal">
            <div id="left">
                <h2 id="left-head" class="card-head">Featured Card</h2>
                <div class="thumb"></div>
                <p id="left-prose">Opening sentence sits cleanly below the card heading bottom rule.</p>
            </div>
            <div id="right">
                <h2 id="right-head" class="card-head">Second Card</h2>
                <p>Right column prose stays isolated inside its own box.</p>
            </div>
        </div></body></html>"#;

        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(126, 20)),
                ..DocumentConfig::default()
            },
        );
        crate::configure_terminal_text_layout(&mut document);
        document.resolve(0.0);

        let screen = render_document(&document, 127, 20, "fractional-cards");
        let frame = visible_frame(&screen);

        let left_card = crate::element_rect(&document, "#left").unwrap();
        let right_card = crate::element_rect(&document, "#right").unwrap();
        let left_head = crate::element_rect(&document, "#left-head").unwrap();
        let (l_x, l_y, l_w, _) = pixel_rect(left_card, &screen);
        let (r_x, r_y, _, _) = pixel_rect(right_card, &screen);
        let (_, lh_y, _, lh_h) = pixel_rect(left_head, &screen);

        assert!(
            l_x + l_w <= r_x,
            "adjacent flex cards overlap horizontally ({l_x}..{}, {r_x}):\n{frame}",
            l_x + l_w
        );
        assert_eq!(
            screen.cells[usize::from(l_y) * usize::from(screen.cols) + usize::from(l_x + l_w - 1)].symbol,
            '┐',
            "left card top-right corner overwritten by right card:\n{frame}"
        );
        assert_eq!(
            screen.cells[usize::from(r_y) * usize::from(screen.cols) + usize::from(r_x)].symbol,
            '┌',
            "right card top-left corner overwritten:\n{frame}"
        );

        let head_bottom = lh_y + lh_h - 1;
        let head_bottom_row = screen.row_text(head_bottom);
        assert!(
            !head_bottom_row.contains("Opening") && !head_bottom_row.contains('▀') && !head_bottom_row.contains('▄'),
            "card heading bottom border at row {head_bottom} collided with floated thumb or prose:\n{frame}"
        );
    }

    #[test]
    fn opaque_overflowing_child_background_occludes_ancestor_border() {
        let html = r#"<!doctype html><html><head><style>
            html,body{margin:0}
            #outer{width:160px;border:1px solid #666;background:#ffffff;padding:0}
            #inner{width:280px;border:1px solid #666;background:#f7f7f7;padding:0}
            #inner p{margin:0;white-space:nowrap}
        </style></head><body>
            <div id="outer">
                <p style="margin:0">Outer title</p>
                <div id="inner"><p>Short inner</p></div>
            </div>
        </body></html>"#;

        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(50, 12)),
                ..DocumentConfig::default()
            },
        );
        crate::configure_terminal_text_layout(&mut document);
        document.resolve(0.0);

        let screen = render_document(&document, 50, 12, "opaque-occlusion");
        let frame = visible_frame(&screen);
        let outer = crate::element_rect(&document, "#outer").unwrap();
        let inner = crate::element_rect(&document, "#inner").unwrap();
        let (ox, _, ow, _) = pixel_rect(outer, &screen);
        let (_, iy, _, ih) = pixel_rect(inner, &screen);
        let outer_right = ox + ow - 1;

        assert!(ih >= 3, "expected inner box with interior rows, got {ih}:\n{frame}");
        for row in iy + 1..iy + ih - 1 {
            let cell = &screen.cells[usize::from(row) * usize::from(screen.cols) + usize::from(outer_right)];
            assert_ne!(
                cell.symbol, '│',
                "outer vertical border leaked through opaque child at row {row} col {outer_right}:\n{frame}"
            );
            assert_eq!(
                cell.border_directions, 0,
                "outer border_directions survived opaque child background at row {row} col {outer_right}:\n{frame}"
            );
        }
    }

    #[test]
    fn terminal_layout_preserves_image_aspect_ratio_for_two_to_one_cells() {
        let fixture = FixtureDir::new();
        let write_png = |name: &str, w: u32, h: u32| {
            let mut png = Cursor::new(Vec::new());
            image::RgbaImage::from_pixel(w, h, image::Rgba([40, 100, 180, 255]))
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            fs::write(fixture.0.join(name), png.into_inner()).unwrap();
        };
        write_png("flag.png", 130, 65);
        write_png("circle.png", 200, 200);
        write_png("portrait.png", 190, 214);
        write_png("icon.png", 16, 16);

        let page = fixture.0.join("index.html");
        fs::write(
            &page,
            r#"<!doctype html><html><head><style>
                html,body{margin:0}
                img{display:block;margin:4px 0}
            </style></head><body>
                <img id="flag" src="flag.png" width="130" height="65">
                <img id="circle" src="circle.png" width="200" height="200">
                <img id="portrait" src="portrait.png" width="190" height="214">
                <img id="icon" src="icon.png" width="16" height="16">
            </body></html>"#,
        )
        .unwrap();

        let document = crate::reader::load_page(&page, 127, 60).unwrap();
        let check_aspect = |selector: &str, natural_w: f32, natural_h: f32| {
            let rect = crate::element_rect(&document, selector).unwrap();
            let projected = ProjectedCellBox::from_css_rect(rect);
            let cols = (projected.right - projected.left) as f32;
            let rows = (projected.bottom - projected.top) as f32;
            let visual_ratio = cols / (rows * 2.0);
            let natural_ratio = natural_w / natural_h;
            let rel_err = (visual_ratio - natural_ratio).abs() / natural_ratio;
            assert!(
                rel_err <= 0.12,
                "{selector}: cell box {cols}x{rows} has 1:2 visual ratio {visual_ratio:.2} vs natural {natural_ratio:.2} (err={:.1}%, rect={rect:?})",
                rel_err * 100.0
            );
            (cols as i32, rows as i32)
        };

        let (flag_c, flag_r) = check_aspect("#flag", 130.0, 65.0);
        assert_eq!((flag_c, flag_r), (16, 4), "2:1 flag should render 16x4 cells");
        check_aspect("#circle", 200.0, 200.0);
        check_aspect("#portrait", 190.0, 214.0);

        let icon_proj = ProjectedCellBox::from_css_rect(crate::element_rect(&document, "#icon").unwrap());
        assert_eq!(icon_proj.bottom - icon_proj.top, 1, "tiny inline icon should stay 1 row tall");
    }

    #[test]
    fn scrollbar_stays_pinned_to_rightmost_column_and_draw_anchors_cursor() {
        let mut screen = Screen {
            cols: 81,
            rows: 10,
            content_cols: 79,
            cells: vec![Cell::default(); 81 * 10],
            text_lines: Vec::new(),
            button: None,
            select_popup_rects: Vec::new(),
            form_overlay: crate::forms::FormRenderOverlay::default(),
            scroll_target: None,
            status: "resize-test".into(),
            clip: CellRect {
                x: 0,
                y: 0,
                width: 79,
                height: 9,
            },
            overflow_clip: CellRect {
                x: 0,
                y: 0,
                width: 79,
                height: 9,
            },
            table_cell_row_shift: 0,
            page_scroll_y: 0.0,
            scrollbar: None,
            fallback_dom_order_counter: 1_000_000_000,
        };
        screen.configure_scrollbar(1000.0, 200.0);
        let geometry = screen.scrollbar_geometry().expect("scrollbar must be configured");
        assert_eq!(
            geometry.column, 80,
            "scrollbar must pin to rightmost column (cols - 1), not stale content_cols"
        );

        let mut output = Cursor::new(Vec::new());
        draw(&mut output, &screen).unwrap();
        let ansi = String::from_utf8(output.into_inner()).unwrap();
        assert!(
            ansi.contains("\x1b[1;81H"),
            "draw must explicitly move cursor to scrollbar column (row 1, col 81); ansi={ansi:?}"
        );
    }

    #[test]
    fn raster_image_uses_lower_half_blocks_and_spaces_for_solid_cells() {
        let blue = Color::Rgb {
            r: 0,
            g: 56,
            b: 168,
        };
        let white = Color::Rgb {
            r: 255,
            g: 255,
            b: 255,
        };
        let red = Color::Rgb {
            r: 206,
            g: 17,
            b: 38,
        };

        // Top half blue, bottom half white -> lower half-block '▄' with bg=top, fg=bottom.
        let split = quadrant_raster([
            [0, 56, 168, 255],
            [0, 56, 168, 255],
            [255, 255, 255, 255],
            [255, 255, 255, 255],
        ]);
        let split_cell = raster_cell(split, Color::Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(
            split_cell.symbol, '▄',
            "split top/bottom cells must use lower half-block to avoid top-leading streaks"
        );
        assert_eq!(split_cell.background, blue, "top half maps to background");
        assert_eq!(split_cell.foreground, white, "bottom half maps to foreground");

        // Solid red cell -> space ' ' with solid background (no glyph).
        let solid = quadrant_raster([[206, 17, 38, 255]; 4]);
        let solid_cell = raster_cell(solid, Color::Rgb { r: 0, g: 0, b: 0 });
        assert_eq!(
            solid_cell.symbol, ' ',
            "solid cells must emit space instead of a block glyph"
        );
        assert_eq!(solid_cell.background, red);

        // Diagonal cell must also stay within {' ', '▄'} without emitting top-touching quadrants.
        let diag = quadrant_raster([
            [0, 56, 168, 255],
            [255, 255, 255, 255],
            [255, 255, 255, 255],
            [206, 17, 38, 255],
        ]);
        let diag_cell = raster_cell(diag, Color::Rgb { r: 0, g: 0, b: 0 });
        assert!(
            matches!(diag_cell.symbol, '▄' | ' '),
            "diagonal cells should render as half-blocks without top-leading quadrants, got {:?}",
            diag_cell.symbol
        );
    }

    fn resolve_terminal_html(html: &str, cols: u16, rows: u16) -> HtmlDocument {
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(cols, rows)),
                ..DocumentConfig::default()
            },
        );
        crate::configure_terminal_text_layout(&mut document);
        document.resolve(0.0);
        document
    }

    #[test]
    fn inline_only_html_body_content_renders_visibly_and_preserves_links() {
        for (html, expected) in [
            (
                "<!doctype html><html><body>Bare body text</body></html>",
                "Bare body text",
            ),
            (
                "<!doctype html><html><body><span>Bare span</span></body></html>",
                "Bare span",
            ),
            (
                "<!doctype html><html><body><p>Block text</p></body></html>",
                "Block text",
            ),
        ] {
            let document = resolve_terminal_html(html, 80, 10);
            let screen = render_document(&document, 80, 10, "inline-body");
            let frame = visible_frame(&screen);
            assert!(
                frame.contains(expected),
                "expected {expected:?} to render visibly:\n{frame}"
            );
            assert_eq!(
                frame.matches(expected).count(),
                1,
                "expected {expected:?} exactly once (no double paint):\n{frame}"
            );
        }

        let link_html = r#"<!doctype html><html><body><a href="x.html">Bare link</a></body></html>"#;
        let document = resolve_terminal_html(link_html, 80, 10);
        let link_id = document.query_selector("a").unwrap().unwrap();
        let screen = render_document(&document, 80, 10, "inline-link");
        let frame = visible_frame(&screen);
        assert!(
            frame.contains("Bare link"),
            "bare body link text should render visibly:\n{frame}"
        );
        let link_row = linked_row(&screen, link_id).expect("bare body link should have a hit cell");
        assert!(
            screen.row_text(link_row).contains("Bare link"),
            "bare link hit target row should match its painted text:\n{frame}"
        );
    }

    #[test]
    fn float_margin_and_wrapping_stay_aligned_across_fractional_widths() {
        // 1. Left float (129x152 + margin-right: 0.9em) inside a fractional-offset container:
        //    prose must not orphan-wrap or leave empty indented rows below the floated image.
        for width_px in [449, 450, 451, 452, 453] {
            let html = format!(
                r#"<!doctype html><html><head><style>
                    html,body{{margin:0;font:16px/20px monospace}}
                    #card{{position:absolute;left:50px;top:0;width:{width_px}px;border:1px solid #888;padding:8px}}
                    #pic{{float:left;margin:0 0.9em 0.4em 0;width:129px;height:152px;background:#444}}
                    #card p{{margin:0}}
                    #footer{{margin-top:8px;text-align:right}}
                </style></head><body>
                    <div id="card">
                        <div id="pic"></div>
                        <p>Louis Slotin (1910-1946) was a Canadian physicist and chemist who took part in the Manhattan Project, where he experimented with radioactive cores. After World War II, he continued his research at Los Alamos National Laboratory in New Mexico. On 21 May 1946, he accidentally triggered a supercritical nuclear chain reaction, which released an intense burst of ionizing radiation. He died nine days later on 30 May.</p>
                        <div id="footer">Recently featured</div>
                    </div>
                </body></html>"#
            );
            let document = resolve_terminal_html(&html, 80, 26);
            let screen = render_document(&document, 80, 26, "left-float-wrap");
            let frame = visible_frame(&screen);
            let pic_proj = ProjectedCellBox::from_css_rect(
                crate::element_rect(&document, "#pic").unwrap(),
            );
            let card_proj = ProjectedCellBox::from_css_rect(
                crate::element_rect(&document, "#card").unwrap(),
            );
            let card_inner_left = (card_proj.left + 2) as usize;
            let pic_bottom_row = pic_proj.bottom as usize;

            // The first prose row below the float must start near the card's left margin,
            // not indented past the float leaving empty rows underneath the picture.
            let below_row = screen.row_text(pic_bottom_row as u16);
            let first_non_border = below_row
                .chars()
                .enumerate()
                .skip_while(|&(i, ch)| i < card_inner_left || ch == ' ')
                .next()
                .map(|(i, _)| i)
                .unwrap_or(usize::MAX);
            assert!(
                first_non_border <= card_inner_left + 1,
                "width={width_px}px: prose below left float at row {pic_bottom_row} is still indented (col {first_non_border} vs inner_left {card_inner_left}):\n{frame}"
            );
            assert!(
                !frame.contains("May.Recently") && !frame.contains("30 May.Recently"),
                "width={width_px}px: wrapped prose collided with footer:\n{frame}"
            );
        }

        // 2. Right float (171px + margin-left: 0.5em) at fractional x offsets:
        //    prose must keep >= 1 blank column before the float, and the float's caption
        //    must align horizontally with the float's left edge.
        let fixture = FixtureDir::new();
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(4, 4, image::Rgba([60, 120, 180, 255]))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let img_path = fixture.0.join("hq.png");
        fs::write(&img_path, png.into_inner()).unwrap();

        for left_px in [505, 507, 509, 511, 513] {
            let page_path = fixture.0.join(format!("right_{left_px}.html"));
            let html = format!(
                r#"<!doctype html><html><head><style>
                    html,body{{margin:0;font:16px/20px monospace}}
                    #panel{{position:absolute;left:{left_px}px;top:0;width:512px;border:1px solid #888;padding:8px}}
                    #float{{float:right;margin-left:0.5em;width:171px}}
                    #float img{{display:block;width:171px;height:114px}}
                    #panel p{{margin:0}}
                </style></head><body>
                    <div id="panel">
                        <div id="float">
                            <img id="hq" src="hq.png" alt="HQ">
                            <div id="cap">Headquarters of the Federation</div>
                        </div>
                        <p>This week's article for improvement is sports governing body, a type of organisation that regulates specific sports. Some may cover a range of sports at an international level, while others may only cover a single sport at a national level.</p>
                    </div>
                </body></html>"#
            );
            fs::write(&page_path, html).unwrap();
            let document = crate::reader::load_page(&page_path, 140, 20).unwrap();
            let screen = render_document(&document, 140, 20, "right-float-margin");
            let frame = visible_frame(&screen);
            let hq_proj = ProjectedCellBox::from_css_rect(
                crate::element_rect(&document, "#hq").unwrap(),
            );
            let hq_left = hq_proj.left as usize;

            for row in hq_proj.top..hq_proj.bottom {
                let gap_cell = &screen.cells[usize::from(row as u16) * usize::from(screen.cols) + (hq_left - 1)];
                assert_eq!(
                    gap_cell.symbol, ' ',
                    "left={left_px}px row {row}: prose touched right-floated image (col {} had {:?}):\n{frame}",
                    hq_left - 1,
                    gap_cell.symbol
                );
            }

            let cap_row_text = screen.row_text(hq_proj.bottom as u16);
            let cap_byte = cap_row_text
                .find("Headquarters")
                .expect("caption should be painted directly below the image");
            let cap_col = cap_row_text[..cap_byte].chars().count();
            assert_eq!(
                cap_col, hq_left,
                "left={left_px}px: caption col {cap_col} should align with image left col {hq_left}:\n{frame}"
            );
        }
    }

    #[test]
    fn prepend_chrome_row_shifts_links_scrollbar_and_updates_status_dimensions() {
        let html = r#"<!doctype html><html><body style="margin:0"><a id="lnk" href="next.html">Open</a><div style="height:1200px"></div></body></html>"#;
        let mut document = HtmlDocument::from_html(
            html,
            DocumentConfig {
                viewport: Some(crate::viewport_for_reader_terminal(80, 19)),
                ..DocumentConfig::default()
            },
        );
        crate::configure_terminal_text_layout(&mut document);
        document.resolve(0.0);
        let link_id = document.query_selector("#lnk").unwrap().unwrap();
        let mut screen = render_document(&document, 80, 19, "Example");
        screen.configure_scrollbar(1000.0, 360.0);
        assert_eq!(screen.link_at(0, 0), Some(link_id));
        let before_sb = screen.scrollbar_geometry().unwrap();
        assert_eq!(before_sb.track_top, 0);
        assert_eq!(before_sb.thumb_top, 0);

        let chrome = crate::chrome::BrowserChrome::new("https://example.test/");
        screen.prepend_chrome_row(chrome.render_cells(80));
        assert_eq!(screen.rows, 20);
        assert!(screen.row_text(0).contains("https://example.test/"));
        assert_eq!(screen.link_at(0, 0), None);
        assert_eq!(screen.link_at(0, 1), Some(link_id));
        let after_sb = screen.scrollbar_geometry().unwrap();
        assert_eq!(after_sb.track_top, 1);
        assert_eq!(after_sb.thumb_top, 1);
        assert!(!after_sb.contains_track_row(0));
        assert!(after_sb.contains_track_row(1));
        assert_eq!(after_sb.drag_scroll(1, 0), 0.0);
        assert!(screen.row_text(19).contains("80×20"));
    }

    #[test]
    fn wide_wikitable_clears_below_right_floated_figure_leaving_figure_intact() {
        let html = r#"<!doctype html><html><head><style>
            html, body { margin: 0; font: 16px/20px monospace; }
            main { width: 960px; }
            #fig {
                float: right;
                width: 240px;
                border: 1px solid #888;
                padding: 8px;
                margin: 0 0 20px 16px;
            }
            #fig .imgbox { height: 100px; }
            table { border-collapse: collapse; border: 1px solid #888; }
            th, td { border: 1px solid #888; padding: 4px 8px; white-space: nowrap; }
        </style></head><body><main>
            <figure id="fig">
                <div class="imgbox">MAP_ART</div>
                <figcaption id="cap">Political map caption</figcaption>
            </figure>
            <section>
                <table id="tbl">
                    <thead><tr>
                        <th>State_Name</th><th>Capital_City</th><th>Area_km2</th><th>Population</th><th>Density_km2</th><th>Official_Language</th>
                    </tr></thead>
                    <tbody><tr>
                        <td>Brunei_Darussalam</td><td>Bandar_Seri_Begawan</td><td>5,765</td><td>460,345</td><td>80</td><td>Malay_Language</td>
                    </tr></tbody>
                </table>
            </section>
        </main></body></html>"#;
        let doc = resolve_terminal_html(html, 130, 30);
        let screen = render_document(&doc, 130, 30, "float-vs-table");
        let frame = visible_frame(&screen);
        let fig = crate::element_rect(&doc, "#fig").unwrap();
        let tbl = crate::element_rect(&doc, "#tbl").unwrap();
        assert!(
            tbl.y + 1.0 >= fig.y + fig.height,
            "terminal mode wide table must clear below right float: fig={fig:?}, tbl={tbl:?}\n{frame}"
        );
        assert!(
            frame.contains("MAP_ART") && frame.contains("Political map caption"),
            "figure content must stay intact above table:\n{frame}"
        );
        assert!(
            frame.contains("Bandar_Seri_Begawan"),
            "table content must render intact below figure:\n{frame}"
        );
    }

    fn find_display_pos(screen: &Screen, max_rows: u16, needle: &str, from_bottom: bool) -> (u16, u16) {
        let mut rows: Vec<u16> = (0..max_rows).collect();
        if from_bottom {
            rows.reverse();
        }
        rows.into_iter()
            .find_map(|r| {
                let row = screen.row_text(r);
                row.find(needle)
                    .map(|byte_idx| (UnicodeWidthStr::width(&row[..byte_idx]) as u16, r))
            })
            .unwrap_or_else(|| panic!("could not find {needle:?} in screen:\n{}", visible_frame(screen)))
    }

    fn resolve_form_html(html: &str, cols: u16, rows: u16) -> HtmlDocument {
        let mut document = HtmlDocument::from_html(
            html,
            crate::configure_page_document(DocumentConfig {
                viewport: Some(crate::viewport_for_terminal(cols, rows)),
                ..DocumentConfig::default()
            }),
        );
        crate::configure_terminal_text_layout(&mut document);
        document.resolve(0.0);
        document
    }

    #[test]
    fn render_form_controls_paints_inputs_checkboxes_radios_selects_and_popups() {
        let doc = resolve_form_html(
            r#"<!doctype html><html><body style="margin:0;font:16px/20px monospace">
                <div>
                    <input id="cb_off" type="checkbox">
                    <input id="cb_on" type="checkbox" checked>
                    <input id="rad_off" type="radio" name="g">
                    <input id="rad_on" type="radio" name="g" checked>
                </div>
                <div>
                    <input id="txt" type="text" value="hello">
                    <input id="ph" type="search" placeholder="Search Wikipedia">
                    <input id="pw" type="password" value="secret">
                </div>
                <div>
                    <textarea id="ta" rows="2" cols="12">line1
line2</textarea>
                    <select id="sel">
                        <option value="ph">Philippines</option>
                        <option value="sg" disabled>Singapore</option>
                        <option value="jp">Japan</option>
                    </select>
                </div>
            </body></html>"#,
            100,
            24,
        );
        let q = |sel: &str| doc.query_selector(sel).unwrap().unwrap();
        let cb_off = q("#cb_off");
        let rad_on = q("#rad_on");
        let txt = q("#txt");
        let ta = q("#ta");
        let sel = q("#sel");

        let mut cache = RenderCache::default();
        let overlay = crate::forms::FormRenderOverlay {
            focused_text: Some((txt, 2, false)),
            open_select: Some((sel, 2)),
        };
        let mut screen = render_document_at_scroll_with_forms(&doc, 100, 24, "forms", 0.0, &mut cache, overlay);
        let frame = visible_frame(&screen);

        assert!(frame.contains("[ ]"), "unchecked checkbox missing:\n{frame}");
        assert!(frame.contains("[x]"), "checked checkbox missing:\n{frame}");
        assert!(frame.contains("( )"), "unchecked radio missing:\n{frame}");
        assert!(frame.contains("(o)"), "checked radio missing:\n{frame}");
        assert!(frame.contains("hello"), "text value missing:\n{frame}");
        assert!(frame.contains("Search Wikipedia"), "placeholder missing:\n{frame}");
        assert!(!frame.contains("secret"), "password leaked raw text:\n{frame}");
        assert!(frame.contains("••••••"), "password bullets missing:\n{frame}");
        assert!(frame.contains("line1") && frame.contains("line2"), "textarea lines missing:\n{frame}");
        assert!(frame.contains("Philippines"), "select label/option missing:\n{frame}");
        assert!(frame.contains("Singapore") && frame.contains("Japan"), "open select popup options missing:\n{frame}");

        let cb_pos = find_display_pos(&screen, 23, "[ ]", false);
        assert_eq!(screen.control_at(cb_pos.0, cb_pos.1), Some(cb_off));

        let rad_pos = find_display_pos(&screen, 23, "(o)", false);
        assert_eq!(screen.control_at(rad_pos.0, rad_pos.1), Some(rad_on));

        let txt_pos = find_display_pos(&screen, 23, "hello", false);
        assert_eq!(screen.control_at(txt_pos.0, txt_pos.1), Some(txt));
        // Focused caret at byte 2 ('l') must contrast visually with adjacent text cells
        let caret_cell = screen.cell(txt_pos.0 + 2, txt_pos.1).unwrap();
        let adj_cell = screen.cell(txt_pos.0, txt_pos.1).unwrap();
        assert_ne!(
            caret_cell.background_color(),
            adj_cell.background_color(),
            "focused caret cell must have distinct cursor highlight"
        );

        let ta_pos = find_display_pos(&screen, 23, "line1", false);
        assert_eq!(screen.control_at(ta_pos.0, ta_pos.1), Some(ta));

        let japan_popup_pos = find_display_pos(&screen, 23, "Japan", true);
        assert_eq!(
            screen.select_popup_option_at(japan_popup_pos.0, japan_popup_pos.1),
            Some((sel, 2))
        );

        let chrome = crate::chrome::BrowserChrome::new("https://example.test/");
        screen.prepend_chrome_row(chrome.render_cells(100));
        assert_eq!(screen.control_at(cb_pos.0, cb_pos.1 + 1), Some(cb_off));
        assert_eq!(
            screen.select_popup_option_at(japan_popup_pos.0, japan_popup_pos.1 + 1),
            Some((sel, 2))
        );
    }

    #[test]
    fn textarea_soft_wrap_keeps_ascii_and_wide_continuations_visible_at_the_caret() {
        let mut doc = resolve_form_html(
            r#"<!doctype html><html><head><style>
                html,body{margin:0;font:16px/20px monospace}
                textarea{box-sizing:border-box;width:128px;height:240px;padding:0;border:1px solid #888;font:inherit}
            </style></head><body>
                <textarea id="soft">alpha beta gamma delta epsilon
Wide: 界界界界界界界界界界界界</textarea>
                <textarea id="off" wrap="off">abcdefghijklmnopqrstuv
wide 界界界界界界</textarea>
            </body></html>"#,
            100,
            32,
        );
        let ta = doc.query_selector("#soft").unwrap().unwrap();
        let raw = crate::forms::text_control_value(&doc, ta);
        let off = doc.query_selector("#off").unwrap().unwrap();
        let soft_line_count = doc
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
        let off_lines_actual = doc
            .get_node(off)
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
        assert!(soft_line_count > 2, "soft wrapping should create visual continuation rows");
        assert_eq!(off_lines_actual, 2, "wrap=off should preserve explicit lines without editor soft wraps");
        let off_raw = crate::forms::text_control_value(&doc, off);
        doc.set_focus_to(off);
        crate::forms::set_text_cursor_byte_index(&mut doc, off, 0);
        let down = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Down,
            crossterm::event::KeyModifiers::NONE,
        );
        assert_eq!(
            crate::forms::apply_text_key(&mut doc, off, down, true, false),
            crate::forms::TextEditOutcome::Unchanged
        );
        assert_eq!(
            crate::forms::text_cursor_byte_index(&doc, off),
            off_raw.find("wide").unwrap(),
            "wrap=off vertical navigation follows explicit lines rather than visual wrapping"
        );
        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            100,
            32,
            "textarea-soft-wrap",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay {
                focused_text: Some((ta, raw.len(), false)),
                open_select: None,
            },
        );
        let frame = visible_frame(&screen);
        let lines: Vec<_> = frame.lines().collect();
        let alpha_row = lines.iter().position(|line| line.contains("alpha"));
        let gamma_row = lines.iter().position(|line| line.contains("gamma"));
        let epsilon_row = lines.iter().position(|line| line.contains("epsilon"));
        let wide_row = lines.iter().position(|line| line.contains("Wide:"));

        assert!(
            alpha_row.is_some() && gamma_row.is_some() && epsilon_row.is_some() && wide_row.is_some(),
            "soft wrapping should keep the complete ASCII and CJK line starts visible with the caret at the end:\n{frame}"
        );
        assert!(
            alpha_row < gamma_row && gamma_row < epsilon_row && epsilon_row < wide_row,
            "soft wrapped visual rows should follow the source order:\n{frame}"
        );
        let gamma_pos = find_display_pos(&screen, 32, "gamma", false);
        assert_eq!(
            screen.textarea_byte_offset_at(ta, gamma_pos.0, gamma_pos.1),
            raw.find("gamma"),
            "clicking a soft-wrapped continuation must map to its source bytes"
        );
        let wide_label = find_display_pos(&screen, 32, "Wide:", false);
        let wide_pos = (wide_label.0 + UnicodeWidthStr::width("Wide: ") as u16, wide_label.1);
        let wide_byte = raw.find("界").unwrap();
        assert_eq!(screen.textarea_byte_offset_at(ta, wide_pos.0, wide_pos.1), Some(wide_byte));
        assert_eq!(
            screen.textarea_byte_offset_at(ta, wide_pos.0 + 1, wide_pos.1),
            Some(wide_byte + "界".len()),
            "the second terminal cell of a wide grapheme maps after it"
        );
        assert_eq!(crate::forms::text_control_value(&doc, ta), raw, "painting must not insert visual wraps into the textarea value");
        let off_raw = crate::forms::text_control_value(&doc, off);
        assert_eq!(off_raw, "abcdefghijklmnopqrstuv\nwide 界界界界界界");
        let off_scroll_caret = off_raw.find('\n').unwrap();
        let off_screen = render_document_at_scroll_with_forms(
            &doc,
            100,
            32,
            "textarea-wrap-off-horizontal-scroll",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay {
                focused_text: Some((off, off_scroll_caret, false)),
                open_select: None,
            },
        );
        let off_tail = find_display_pos(&off_screen, 32, "jklmnopqrstuv", false);
        assert_eq!(
            off_screen.textarea_byte_offset_at(off, off_tail.0, off_tail.1),
            Some(9),
            "horizontal scrolling in wrap=off keeps click offsets aligned with visible bytes"
        );
    }

    #[test]
    fn textarea_caret_at_exact_terminal_width_does_not_scroll_away_first_character() {
        let doc = resolve_form_html(
            r#"<!doctype html><html><head><style>
                html,body{margin:0;font:16px/20px monospace}
                textarea{box-sizing:border-box;width:128px;height:60px;padding:0;border:1px solid #888;font:inherit}
            </style></head><body><textarea id="exact">abcdefghijklmn</textarea></body></html>"#,
            40,
            8,
        );
        let ta = doc.query_selector("#exact").unwrap().unwrap();
        let raw = crate::forms::text_control_value(&doc, ta);
        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            40,
            8,
            "textarea-exact-width",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay {
                focused_text: Some((ta, raw.len(), false)),
                open_select: None,
            },
        );
        let frame = visible_frame(&screen);
        assert!(
            frame.contains("│abcdefghijklmn│"),
            "a caret exactly after a full-width wrapped line should retain all source glyphs:\n{frame}"
        );
        assert_eq!(crate::forms::text_control_value(&doc, ta), raw);
    }

    #[test]
    fn textarea_explicit_line_breaks_do_not_reach_terminal_cells_or_ansi() {
        let mut doc = resolve_form_html(
            r#"<!doctype html><html><head><style>
                html,body{margin:0;font:16px/20px monospace}
                textarea{box-sizing:border-box;width:128px;height:120px;padding:0;border:1px solid #888;font:inherit}
            </style></head><body><textarea id="lines">initial</textarea></body></html>"#,
            40,
            12,
        );
        let ta = doc.query_selector("#lines").unwrap().unwrap();
        let raw = "first\n\nwide 界e\u{301}界\r\nlast";
        crate::forms::set_text_control_value(&mut doc, ta, raw);
        doc.resolve(0.0);
        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            40,
            12,
            "textarea-explicit-breaks",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay {
                focused_text: Some((ta, raw.len(), false)),
                open_select: None,
            },
        );
        let frame = visible_frame(&screen);
        let first = find_display_pos(&screen, 12, "first", false);
        let wide = find_display_pos(&screen, 12, "wide", false);
        let last = find_display_pos(&screen, 12, "last", false);
        assert_eq!(wide.1, first.1 + 2, "the explicit empty line should remain visible:\n{frame}");
        assert_eq!(last.1, wide.1 + 1, "CRLF should create one explicit line break:\n{frame}");
        assert_eq!(
            screen.textarea_byte_offset_at(ta, first.0, first.1 + 1),
            Some(raw.find("\n\n").unwrap() + 1),
            "a blank explicit line maps to its delimiter without adding a visual byte"
        );
        assert_eq!(
            screen.textarea_byte_offset_at(ta, wide.0 + 13, wide.1),
            Some(raw.find("\r\n").unwrap()),
            "blank tail cells map to the byte before the CRLF delimiter"
        );
        assert_eq!(
            screen.textarea_byte_offset_at(ta, last.0, last.1),
            raw.find("last"),
            "the next line keeps its raw byte offset after CRLF"
        );
        let combining = find_display_pos(&screen, 12, "e\u{301}", false);
        assert_eq!(
            screen.textarea_byte_offset_at(ta, combining.0, combining.1),
            raw.find("e\u{301}"),
            "combining marks stay attached to their grapheme's byte offset"
        );
        assert!(
            screen
                .cells
                .iter()
                .filter(|cell| cell.control == Some(ta))
                .all(|cell| !cell.symbol.is_control()
                    && cell.grapheme_tail.as_deref().is_none_or(|tail| !tail.chars().any(char::is_control))),
            "textarea line delimiters must not be stored as printable cells:\n{frame}"
        );
        let mut ansi = Vec::new();
        draw(&mut ansi, &screen).unwrap();
        assert!(!ansi.contains(&b'\n') && !ansi.contains(&b'\r'), "raw line breaks must not enter ANSI Print runs");
        assert_eq!(crate::forms::text_control_value(&doc, ta), raw, "visual wrapping must preserve explicit source breaks");
    }

    #[test]
    fn textarea_explicit_newline_keeps_all_borders_and_printable_ansi() {
        let mut doc = resolve_form_html(
            r#"<!doctype html><html><head><style>
                html,body{margin:0;font:16px/20px monospace}
                textarea{box-sizing:border-box;width:240px;height:100px;padding:4px 8px;border:1px solid #888;font:inherit}
            </style></head><body><textarea id="lines">initial</textarea></body></html>"#,
            100,
            45,
        );
        let ta = doc.query_selector("#lines").unwrap().unwrap();
        let raw = "ASCII: 0123456789 abcdefghijklmnopqrstuvwxyz 0123456789\nWide: 界界界界界界界界界界界界界界界界";
        crate::forms::set_text_control_value(&mut doc, ta, raw);
        doc.resolve(0.0);
        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            100,
            45,
            "textarea-explicit-newline",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay {
                focused_text: Some((ta, raw.len(), false)),
                open_select: None,
            },
        );
        let frame = visible_frame(&screen);
        let top_row = (0..screen.rows())
            .find(|row| screen.row_text(*row).contains('┌'))
            .unwrap();
        let bottom_row = (0..screen.rows())
            .find(|row| screen.row_text(*row).contains('└'))
            .unwrap();
        let top = screen.row_text(top_row);
        let left = unicode_width::UnicodeWidthStr::width(&top[..top.find('┌').unwrap()]) as u16;
        let right = unicode_width::UnicodeWidthStr::width(&top[..top.rfind('┐').unwrap()]) as u16;
        assert!(top.contains('┐'), "top-right border should remain visible:\n{frame}");
        let bottom = screen.row_text(bottom_row);
        assert!(bottom.contains('┘'), "bottom-right border should remain visible:\n{frame}");
        for row in top_row + 1..bottom_row {
            assert_eq!(screen.cell(left, row).unwrap().symbol_char(), '│', "left border row {row} was lost:\n{frame}");
            assert_eq!(screen.cell(right, row).unwrap().symbol_char(), '│', "right border row {row} was lost:\n{frame}");
        }
        assert!(
            screen
                .cells
                .iter()
                .filter(|cell| cell.control == Some(ta))
                .all(|cell| !cell.symbol.is_control()
                    && cell.grapheme_tail.as_deref().is_none_or(|tail| !tail.chars().any(char::is_control))),
            "explicit line separators must not be stored as terminal symbols:\n{frame}"
        );
        let mut ansi = Vec::new();
        draw(&mut ansi, &screen).unwrap();
        assert!(!ansi.contains(&b'\n') && !ansi.contains(&b'\r'), "terminal Print runs must not contain line control bytes");
        assert_eq!(crate::forms::text_control_value(&doc, ta), raw);
    }

    #[test]
    fn render_form_controls_hides_transparent_checkbox_glyphs_while_keeping_hit_target() {
        let doc = resolve_form_html(
            r#"<!doctype html><html><body style="margin:0;font:16px/20px monospace">
                <div style="position:relative;display:inline-block">
                    <input id="menu-cb" type="checkbox" style="position:absolute;top:0;left:0;width:100%;height:100%;opacity:0;z-index:1;margin:0;padding:0">
                    <span>Main menu</span>
                </div>
            </body></html>"#,
            80,
            10,
        );
        let menu_cb = doc.query_selector("#menu-cb").unwrap().unwrap();
        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            80,
            10,
            "vector",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay::default(),
        );
        let frame = visible_frame(&screen);
        assert!(frame.contains("Main menu"), "label text covered up:\n{frame}");
        assert!(
            !frame.contains("[ ]") && !frame.contains("[x]"),
            "opacity:0 checkbox leaked visible glyphs:\n{frame}"
        );
        let pos = find_display_pos(&screen, 9, "Main menu", false);
        assert_eq!(screen.control_at(pos.0 + 2, pos.1), Some(menu_cb));
    }

    #[test]
    fn render_two_row_padded_input_keeps_placeholder_visible() {
        let doc = resolve_form_html(
            r#"<!doctype html><html><body style="margin:0;font:16px/20px monospace">
                <div style="position:relative;width:400px">
                    <input id="q" type="search" placeholder="Search Wikipedia"
                        style="box-sizing:border-box;width:100%;height:32px;padding:4px 8px 4px 32px;border:1px solid #72777d;background:#fff">
                    <span style="position:absolute;left:8px;top:6px;width:16px;height:16px;background:#fff"></span>
                </div>
            </body></html>"#,
            80,
            10,
        );
        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            80,
            10,
            "searchbox",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay::default(),
        );
        let frame = visible_frame(&screen);
        assert!(
            frame.contains("Search Wikipedia"),
            "2-row padded input lost placeholder:\n{frame}"
        );
    }

    #[test]
    fn bordered_border_box_input_reserves_inner_text_row_matching_button_height() {
        let doc = resolve_form_html(
            r#"<!doctype html><html><body style="margin:0;font:16px/20px monospace">
                <div style="display:flex;align-items:center">
                    <input id="q" type="search" placeholder="Search Wikipedia"
                        style="box-sizing:border-box;height:32px;border:1px solid #72777d;padding:4px 8px;width:240px">
                    <button id="go" style="min-height:32px;border:1px solid #72777d;padding:4px 12px">Search</button>
                </div>
            </body></html>"#,
            100,
            12,
        );
        let input_rect = crate::element_rect(&doc, "#q").unwrap();
        let btn_rect = crate::element_rect(&doc, "#go").unwrap();
        assert!(
            input_rect.height >= 60.0,
            "bordered input border-box height should expand to at least 3 terminal rows (60px): {input_rect:?}"
        );
        assert_eq!(
            input_rect.height, btn_rect.height,
            "bordered input height should match adjacent button height: input={input_rect:?}, btn={btn_rect:?}"
        );

        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            100,
            12,
            "flex-search",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay::default(),
        );
        let frame = visible_frame(&screen);
        let (_button_left, button_top, _button_width, button_height) = pixel_rect(btn_rect, &screen);
        assert!(button_height >= 3, "button should have a separate content row: {frame}");
        assert!(
            !screen.row_text(button_top).contains("Search")
                && screen.row_text(button_top + 1).contains("Search"),
            "aligned-origin button label should occupy its content row:\n{frame}"
        );
        let ph_pos = find_display_pos(&screen, 11, "Search Wikipedia", false);
        assert!(
            ph_pos.1 >= 1 && ph_pos.1 + 1 < 11,
            "placeholder row must have room for top and bottom borders:\n{frame}"
        );
        let (left, _top, width, _height) = pixel_rect(input_rect, &screen);
        let top_row_slice: String = (left..left + width)
            .map(|c| screen.cell(c, ph_pos.1 - 1).unwrap().symbol)
            .collect();
        let text_row_slice: String = (left..left + width)
            .map(|c| screen.cell(c, ph_pos.1).unwrap().symbol)
            .collect();
        let bot_row_slice: String = (left..left + width)
            .map(|c| screen.cell(c, ph_pos.1 + 1).unwrap().symbol)
            .collect();
        assert!(
            top_row_slice.contains('┌') && top_row_slice.contains('─'),
            "expected top border above placeholder row: {top_row_slice:?}\n{frame}"
        );
        assert!(
            !text_row_slice.contains('─') && !text_row_slice.contains('└'),
            "placeholder row must not collide with border glyphs: {text_row_slice:?}\n{frame}"
        );
        assert!(
            bot_row_slice.contains('└') && bot_row_slice.contains('─'),
            "expected bottom border below placeholder row: {bot_row_slice:?}\n{frame}"
        );
    }

    #[test]
    fn terminal_button_and_select_defaults_use_border_box_but_author_content_box_wins() {
        let doc = resolve_form_html(
            r#"<!doctype html><html><body style="margin:0;font:16px/20px monospace">
                <button id="default-button" style="min-height:32px;border:1px solid #72777d;padding:4px 8px">Save</button>
                <button id="content-box-button" style="box-sizing:content-box;min-height:32px;border:1px solid #72777d;padding:4px 8px">Save</button>
                <select id="default-select" style="height:32px"><option>One</option></select>
                <select id="content-box-select" style="box-sizing:content-box;height:32px"><option>One</option></select>
            </body></html>"#,
            80,
            12,
        );

        for selector in ["#default-button", "#default-select"] {
            let id = doc.query_selector(selector).unwrap().unwrap();
            assert_eq!(
                doc.resolved_style_value(id, "box-sizing"),
                "border-box",
                "TUI UA default should use border-box for {selector}"
            );
        }
        for selector in ["#content-box-button", "#content-box-select"] {
            let id = doc.query_selector(selector).unwrap().unwrap();
            assert_eq!(
                doc.resolved_style_value(id, "box-sizing"),
                "content-box",
                "author box-sizing should override the TUI UA default for {selector}"
            );
        }

        let default_button = crate::element_rect(&doc, "#default-button").unwrap();
        let content_box_button = crate::element_rect(&doc, "#content-box-button").unwrap();
        assert_eq!(default_button.height, 60.0, "default button should fit a 3-row field");
        assert_eq!(
            content_box_button.height, 72.0,
            "explicit content-box button should retain its authored sizing"
        );
    }

    #[test]
    fn adjacent_inline_checkbox_boxes_preserve_labels_and_neighboring_text() {
        let doc = resolve_form_html(
            r#"<!doctype html><html><body style="margin:0;font:16px/20px monospace">
                <p id="plain">Plain text stays in order: alpha beta.</p>
                <div id="controls">
                    Text before <label><input id="first" type="checkbox" checked> First</label>
                    Text between <label><input id="second" type="checkbox"> Second</label> Text after
                </div>
            </body></html>"#,
            100,
            12,
        );
        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            100,
            12,
            "inline-control-gaps",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay::default(),
        );
        let frame = visible_frame(&screen);

        assert!(
            frame.contains("Plain text stays in order: alpha beta."),
            "plain text without inline boxes should keep its text order:\n{frame}"
        );
        assert!(frame.contains("Text before"), "leading plain text was lost:\n{frame}");
        assert!(
            frame.contains("[x] First"),
            "text after the first inline checkbox was lost:\n{frame}"
        );
        assert!(frame.contains("Text between"), "intervening text was lost:\n{frame}");
        assert!(
            frame.contains("[ ] Second"),
            "text after a non-leading inline checkbox was lost:\n{frame}"
        );
        assert!(frame.contains("Text after"), "trailing plain text was lost:\n{frame}");
    }

    #[test]
    fn button_labels_stay_inside_borders_after_upstream_form_layout() {
        let doc = resolve_form_html(
            include_str!("../tests/fixtures/forms-kitchen-sink.html"),
            100,
            45,
        );
        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            100,
            45,
            "form-kitchen-sink-buttons",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay::default(),
        );
        let frame = visible_frame(&screen);

        for selector in ["#search-submit", "#submit-form", "#reset-form"] {
            let id = doc.query_selector(selector).unwrap().unwrap();
            let label = inline_text(&doc, doc.get_node(id).unwrap()).unwrap();
            let rect = crate::element_rect(&doc, selector).unwrap();
            let projected = ProjectedCellBox::from_css_rect(rect);
            let top = projected.top as u16;
            let height = projected.bottom - projected.top;
            assert!(height >= 3, "{selector} needs a content row: {rect:?}\n{frame}");
            assert!(
                !screen.row_text(top).contains(label.as_str()),
                "{selector} text {label:?} collided with its top border at row {top}:\n{frame}"
            );
            assert!(
                ((projected.top + 1)..projected.bottom.saturating_sub(1))
                    .any(|row| screen.row_text(row as u16).contains(label.as_str())),
                "{selector} text {label:?} is missing from the button interior: {rect:?}\n{frame}"
            );
        }
    }

    #[test]
    fn borderless_and_zero_height_controls_are_not_inflated() {
        let doc = resolve_form_html(
            r#"<!doctype html><html><body style="margin:0;font:16px/20px monospace">
                <input id="flat" type="text" value="ok" style="border:0;height:20px;padding:0;width:80px">
                <button id="sr" style="border:0;height:1px;padding:0;overflow:hidden">skip</button>
                <input id="zero" type="text" style="border:1px solid #999;height:0;box-sizing:border-box;padding:0;width:80px">
            </body></html>"#,
            80,
            12,
        );
        let flat = crate::element_rect(&doc, "#flat").unwrap();
        let sr = crate::element_rect(&doc, "#sr").unwrap();
        let zero = crate::element_rect(&doc, "#zero").unwrap();
        assert_eq!(flat.height, 20.0, "borderless 20px input stays 1 row: {flat:?}");
        assert!(sr.height <= 2.0, "borderless sr-only button stays collapsed: {sr:?}");
        assert!(
            zero.height < 60.0,
            "explicit height:0 input must not be inflated to 3 content rows: {zero:?}"
        );
    }

    #[test]
    fn checkbox_radio_are_borderless_inline_and_select_is_bordered_three_rows() {
        let doc = resolve_form_html(
            r#"<!doctype html><html><body style="margin:0;font:16px/20px monospace">
                <div>
                    <label><input id="cb" type="checkbox"> Agree</label>
                    <label><input id="rad" type="radio" name="r" checked> One</label>
                </div>
                <div>
                    <select id="sel"><option>Alpha</option></select>
                </div>
            </body></html>"#,
            80,
            12,
        );
        let cb = crate::element_rect(&doc, "#cb").unwrap();
        let rad = crate::element_rect(&doc, "#rad").unwrap();
        let sel = crate::element_rect(&doc, "#sel").unwrap();
        assert_eq!(cb.width, 24.0, "checkbox width should be 3 cells: {cb:?}");
        assert_eq!(cb.height, 20.0, "checkbox height should be 1 row (no box border): {cb:?}");
        assert_eq!(rad.width, 24.0, "radio width should be 3 cells: {rad:?}");
        assert_eq!(rad.height, 20.0, "radio height should be 1 row: {rad:?}");
        assert!(sel.height >= 60.0, "default select should be 3 bordered rows: {sel:?}");

        let mut cache = RenderCache::default();
        let screen = render_document_at_scroll_with_forms(
            &doc,
            80,
            12,
            "inline-widgets",
            0.0,
            &mut cache,
            crate::forms::FormRenderOverlay::default(),
        );
        let frame = visible_frame(&screen);
        let cb_pos = find_display_pos(&screen, 11, "[ ]", false);
        assert!(
            screen.row_text(cb_pos.1).contains("[ ] Agree")
                && screen.row_text(cb_pos.1).contains("(o) One"),
            "checkbox and radio should align inline with their labels on one row:\n{frame}"
        );
        let alpha_pos = find_display_pos(&screen, 11, "Alpha", false);
        assert!(
            alpha_pos.1 >= 1
                && screen.row_text(alpha_pos.1).contains('▾')
                && screen.row_text(alpha_pos.1 - 1).contains('─')
                && screen.row_text(alpha_pos.1 + 1).contains('─'),
            "select should have Alpha + ▾ cleanly inside top and bottom borders:\n{frame}"
        );
    }
}
