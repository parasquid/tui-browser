use std::ops::Deref;

use style::{
    Atom,
    logical_geometry::WritingMode,
    properties::ComputedValues,
    values::specified::border::BorderStyle,
};
use stylo_taffy::{CopyStyleGetters, TaffyStyloStyle};

use crate::node::ComputedStyleRef;

/// Grid metrics for laying out HTML/CSS directly for character-cell terminals.
///
/// When enabled on a [`BaseDocument`](crate::BaseDocument), inline text and Taffy box-model
/// metrics quantize to terminal cell multiples before layout solves, instead of relying only
/// on paint-time cell snapping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminalLayoutPolicy {
    pub cell_width_px: f32,
    pub cell_height_px: f32,
}

impl TerminalLayoutPolicy {
    pub const fn new(cell_width_px: f32, cell_height_px: f32) -> Self {
        Self {
            cell_width_px,
            cell_height_px,
        }
    }

    #[inline]
    pub fn is_active(self) -> bool {
        self.cell_width_px > 0.0 && self.cell_height_px > 0.0
    }

    #[inline]
    pub fn axis_cell_sizes(self, inline_is_vertical: bool) -> (f32, f32) {
        if inline_is_vertical {
            (self.cell_height_px, self.cell_width_px)
        } else {
            (self.cell_width_px, self.cell_height_px)
        }
    }

    #[inline]
    pub fn quantize_block_margin(self, value: f32, block_cell: f32) -> f32 {
        let abs = value.abs();
        let quantized = if abs <= block_cell * 0.5 {
            0.0
        } else if abs <= block_cell * 1.5 {
            block_cell
        } else {
            (abs / block_cell).round() * block_cell
        };
        if quantized == 0.0 {
            0.0
        } else {
            value.signum() * quantized
        }
    }

    #[inline]
    pub fn quantize_inline_margin(self, value: f32, inline_cell: f32) -> f32 {
        if value <= 0.0 {
            return value;
        }
        if value < inline_cell * 0.5 {
            0.0
        } else {
            (value / inline_cell).round().max(1.0) * inline_cell
        }
    }

    #[inline]
    pub fn quantize_block_padding(self, value: f32, block_cell: f32, has_border: bool) -> f32 {
        if value <= 0.0 {
            return 0.0;
        }
        if has_border {
            if value <= block_cell * 1.25 {
                0.0
            } else {
                ((value - block_cell) / block_cell).round().max(1.0) * block_cell
            }
        } else if value < block_cell * 0.75 {
            0.0
        } else {
            (value / block_cell).round().max(1.0) * block_cell
        }
    }

    #[inline]
    pub fn quantize_inline_padding(self, value: f32, inline_cell: f32) -> f32 {
        if value < inline_cell * 0.5 {
            0.0
        } else {
            (value / inline_cell).round().max(1.0) * inline_cell
        }
    }

    #[inline]
    pub fn quantize_border(self, visible: bool, width: f32, cell_size: f32) -> f32 {
        if visible && width > 0.0 {
            cell_size
        } else {
            0.0
        }
    }

    #[inline]
    pub fn quantize_gap(self, value: f32, cell_size: f32) -> f32 {
        if value < cell_size * 0.5 {
            0.0
        } else {
            (value / cell_size).round().max(1.0) * cell_size
        }
    }

    /// Normalize a definite `table-layout: auto` width for monospace terminal metrics.
    ///
    /// When CSS specifies a reduced font-size (such as `88%`) on an `em`-sized table,
    /// Stylo shrinks the box width while terminal text normalization keeps characters at
    /// `cell_width_px` (`8px`). Scaling back up to normalized font metrics and compensating
    /// for quantized collapsed-table borders preserves proportional-text line capacities.
    pub fn normalize_auto_table_width(
        self,
        width: f32,
        raw_font_size: f32,
        has_collapsed_borders: bool,
    ) -> f32 {
        let normalized_font_size = self.cell_height_px * 0.8;
        if raw_font_size <= 0.0 || raw_font_size >= normalized_font_size {
            return width;
        }
        let font_scale = (normalized_font_size / raw_font_size).min(1.5);
        let border_compensation = if has_collapsed_borders {
            4.0 * self.cell_width_px
        } else {
            0.0
        };
        let adjusted = width * font_scale + border_compensation;
        (adjusted / self.cell_width_px).ceil() * self.cell_width_px
    }

    /// Compensate replaced `<img>` height for standard `~1:2` monospace terminal cell proportions.
    ///
    /// CSS layout uses `cell_width_px × cell_height_px` (e.g. `8×20` = `1:2.5`) so text tracks
    /// stay readable, which would otherwise flatten images horizontally on `~1:2` terminals.
    /// Scaling heights above one row to whole `cell_height_px` multiples preserves natural aspect
    /// ratios in layout and prevents fractional-origin snapping from dropping rows during paint.
    #[inline]
    pub fn normalize_replaced_image_height(self, height: f32) -> f32 {
        if !self.is_active() || height <= self.cell_height_px {
            return height;
        }
        let visual_scale = (self.cell_height_px / (2.0 * self.cell_width_px)).max(1.0);
        let target_rows = (height * visual_scale / self.cell_height_px)
            .round()
            .max(1.0);
        target_rows * self.cell_height_px
    }
}

#[inline]
pub(crate) fn border_side_is_visible(
    style: BorderStyle,
    color: &style::values::computed::Color,
    current_color: &style::color::AbsoluteColor,
) -> bool {
    !style.none_or_hidden() && color.resolve_to_absolute(current_color).alpha > 0.0
}

/// Physical `[left, right, top, bottom]` visible border flags mapped into Taffy axes.
pub(crate) fn visible_border_edges(styles: &ComputedValues) -> taffy::Rect<bool> {
    let border = styles.get_border();
    let current_color = styles.clone_color();
    taffy::Rect {
        left: border_side_is_visible(
            border.border_left_style,
            &border.border_left_color,
            &current_color,
        ),
        right: border_side_is_visible(
            border.border_right_style,
            &border.border_right_color,
            &current_color,
        ),
        top: border_side_is_visible(
            border.border_top_style,
            &border.border_top_color,
            &current_color,
        ),
        bottom: border_side_is_visible(
            border.border_bottom_style,
            &border.border_bottom_color,
            &current_color,
        ),
    }
}

#[inline]
fn map_lpa(
    val: taffy::LengthPercentageAuto,
    quantize: impl FnOnce(f32) -> f32,
) -> taffy::LengthPercentageAuto {
    let raw = val.into_raw();
    if raw.tag() == taffy::CompactLength::LENGTH_TAG {
        taffy::LengthPercentageAuto::length(quantize(raw.value()))
    } else {
        val
    }
}

#[inline]
fn map_lp(
    val: taffy::LengthPercentage,
    quantize: impl FnOnce(f32) -> f32,
) -> taffy::LengthPercentage {
    let raw = val.into_raw();
    if raw.tag() == taffy::CompactLength::LENGTH_TAG {
        taffy::LengthPercentage::length(quantize(raw.value()))
    } else {
        val
    }
}

pub(crate) fn quantize_taffy_rect_margin(
    rect: taffy::Rect<taffy::LengthPercentageAuto>,
    policy: TerminalLayoutPolicy,
    inline_is_vertical: bool,
) -> taffy::Rect<taffy::LengthPercentageAuto> {
    let (inline_cell, block_cell) = policy.axis_cell_sizes(inline_is_vertical);
    taffy::Rect {
        left: map_lpa(rect.left, |v| policy.quantize_inline_margin(v, inline_cell)),
        right: map_lpa(rect.right, |v| policy.quantize_inline_margin(v, inline_cell)),
        top: map_lpa(rect.top, |v| policy.quantize_block_margin(v, block_cell)),
        bottom: map_lpa(rect.bottom, |v| policy.quantize_block_margin(v, block_cell)),
    }
}

pub(crate) fn quantize_taffy_rect_border(
    rect: taffy::Rect<taffy::LengthPercentage>,
    visible: taffy::Rect<bool>,
    policy: TerminalLayoutPolicy,
    inline_is_vertical: bool,
) -> taffy::Rect<taffy::LengthPercentage> {
    let (inline_cell, block_cell) = policy.axis_cell_sizes(inline_is_vertical);
    taffy::Rect {
        left: map_lp(rect.left, |v| {
            policy.quantize_border(visible.left, v, inline_cell)
        }),
        right: map_lp(rect.right, |v| {
            policy.quantize_border(visible.right, v, inline_cell)
        }),
        top: map_lp(rect.top, |v| {
            policy.quantize_border(visible.top, v, block_cell)
        }),
        bottom: map_lp(rect.bottom, |v| {
            policy.quantize_border(visible.bottom, v, block_cell)
        }),
    }
}

pub(crate) fn quantize_taffy_rect_padding(
    rect: taffy::Rect<taffy::LengthPercentage>,
    visible_borders: taffy::Rect<bool>,
    policy: TerminalLayoutPolicy,
    inline_is_vertical: bool,
) -> taffy::Rect<taffy::LengthPercentage> {
    let (inline_cell, block_cell) = policy.axis_cell_sizes(inline_is_vertical);
    taffy::Rect {
        left: map_lp(rect.left, |v| policy.quantize_inline_padding(v, inline_cell)),
        right: map_lp(rect.right, |v| {
            policy.quantize_inline_padding(v, inline_cell)
        }),
        top: map_lp(rect.top, |v| {
            policy.quantize_block_padding(v, block_cell, visible_borders.top)
        }),
        bottom: map_lp(rect.bottom, |v| {
            policy.quantize_block_padding(v, block_cell, visible_borders.bottom)
        }),
    }
}

pub(crate) fn quantize_taffy_gap(
    gap: taffy::Size<taffy::LengthPercentage>,
    policy: TerminalLayoutPolicy,
    inline_is_vertical: bool,
) -> taffy::Size<taffy::LengthPercentage> {
    let (inline_cell, block_cell) = policy.axis_cell_sizes(inline_is_vertical);
    taffy::Size {
        width: map_lp(gap.width, |v| policy.quantize_gap(v, inline_cell)),
        height: map_lp(gap.height, |v| policy.quantize_gap(v, block_cell)),
    }
}

#[cfg(feature = "writing-mode")]
fn logical_visible_borders(
    styles: &ComputedValues,
    wm: WritingMode,
) -> taffy::Rect<bool> {
    use stylo_taffy::WritingModeExt;
    wm.logical_rect(visible_border_edges(styles))
}

#[cfg(not(feature = "writing-mode"))]
fn logical_visible_borders(
    styles: &ComputedValues,
    _wm: WritingMode,
) -> taffy::Rect<bool> {
    visible_border_edges(styles)
}

pub(crate) fn quantize_table_style(
    style: &mut taffy::Style<Atom>,
    stylo: &ComputedValues,
    wm: WritingMode,
    policy: TerminalLayoutPolicy,
) {
    let inline_is_vertical = wm.is_vertical();
    let visible_borders = logical_visible_borders(stylo, wm);
    style.margin = quantize_taffy_rect_margin(style.margin, policy, inline_is_vertical);
    style.border =
        quantize_taffy_rect_border(style.border, visible_borders, policy, inline_is_vertical);
    style.padding = quantize_taffy_rect_padding(
        style.padding,
        visible_borders,
        policy,
        inline_is_vertical,
    );
    style.gap = quantize_taffy_gap(style.gap, policy, inline_is_vertical);
}

/// Taffy style wrapper that applies [`TerminalLayoutPolicy`] quantization consistently across
/// block, flex, grid, inline, and out-of-flow layout passes.
pub struct TerminalLayoutStyle<'a> {
    pub(crate) inner: TaffyStyloStyle<ComputedStyleRef<'a>>,
    pub(crate) policy: Option<TerminalLayoutPolicy>,
    pub(crate) inline_is_vertical: bool,
    pub(crate) visible_borders: taffy::Rect<bool>,
    pub(crate) collapsed_table_cell: bool,
    pub(crate) min_inline_size_override: Option<f32>,
    pub(crate) min_block_size_override: Option<f32>,
}

impl<'a> TerminalLayoutStyle<'a> {
    pub fn new(
        inner: TaffyStyloStyle<ComputedStyleRef<'a>>,
        styles: &ComputedValues,
        policy: Option<TerminalLayoutPolicy>,
    ) -> Self {
        Self::new_with_collapsed_cell(inner, styles, policy, false)
    }

    pub fn new_with_collapsed_cell(
        inner: TaffyStyloStyle<ComputedStyleRef<'a>>,
        styles: &ComputedValues,
        policy: Option<TerminalLayoutPolicy>,
        collapsed_table_cell: bool,
    ) -> Self {
        #[cfg(feature = "writing-mode")]
        let wm = inner.layout_wm;
        #[cfg(not(feature = "writing-mode"))]
        let wm = styles.writing_mode;
        Self {
            inner,
            policy,
            inline_is_vertical: wm.is_vertical(),
            visible_borders: if collapsed_table_cell {
                taffy::Rect {
                    left: false,
                    right: false,
                    top: false,
                    bottom: false,
                }
            } else {
                logical_visible_borders(styles, wm)
            },
            collapsed_table_cell,
            min_inline_size_override: None,
            min_block_size_override: None,
        }
    }

    #[inline]
    pub fn set_percent_basis(&mut self, basis: Option<f32>) {
        self.inner.set_percent_basis(basis);
    }

    #[inline]
    pub(crate) fn set_min_inline_size_override(&mut self, min_width: Option<f32>) {
        self.min_inline_size_override = min_width;
    }

    #[inline]
    pub(crate) fn set_min_block_size_override(&mut self, floor: f32) {
        self.min_block_size_override = Some(floor);
    }
}

impl<'a> Deref for TerminalLayoutStyle<'a> {
    type Target = TaffyStyloStyle<ComputedStyleRef<'a>>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl taffy::CoreStyle for TerminalLayoutStyle<'_> {
    type CustomIdent = Atom;

    #[inline]
    fn box_generation_mode(&self) -> taffy::BoxGenerationMode {
        self.inner.box_generation_mode()
    }
    #[inline]
    fn is_block(&self) -> bool {
        self.inner.is_block()
    }
    #[inline]
    fn is_compressible_replaced(&self) -> bool {
        self.inner.is_compressible_replaced()
    }
    #[inline]
    fn is_replaced(&self) -> bool {
        self.inner.is_replaced()
    }
    #[inline]
    fn box_sizing(&self) -> taffy::BoxSizing {
        self.inner.box_sizing()
    }
    #[inline]
    fn direction(&self) -> taffy::Direction {
        self.inner.direction()
    }
    #[inline]
    fn overflow(&self) -> taffy::Point<taffy::Overflow> {
        self.inner.overflow()
    }
    #[inline]
    fn scrollbar_width(&self) -> f32 {
        self.inner.scrollbar_width()
    }
    #[inline]
    fn contain(&self) -> taffy::Contain {
        self.inner.contain()
    }
    #[inline]
    fn position(&self) -> taffy::Position {
        self.inner.position()
    }
    #[inline]
    fn is_containing_block(&self) -> taffy::ContainingBlockClaims {
        self.inner.is_containing_block()
    }
    #[inline]
    fn inset(&self) -> taffy::Rect<taffy::LengthPercentageAuto> {
        self.inner.inset()
    }
    #[inline]
    fn size(&self) -> taffy::Size<taffy::Dimension> {
        self.inner.size()
    }
    #[inline]
    fn min_size(&self) -> taffy::Size<taffy::LengthPercentageAuto> {
        let mut min_size = self.inner.min_size();
        if let Some(floor) = self.min_inline_size_override {
            min_size.width = taffy::LengthPercentageAuto::length(floor);
        }
        if let Some(floor) = self.min_block_size_override {
            let raw = min_size.height.into_raw();
            if raw.tag() == taffy::CompactLength::AUTO_TAG
                || (raw.tag() == taffy::CompactLength::LENGTH_TAG && raw.value() < floor)
            {
                min_size.height = taffy::LengthPercentageAuto::length(floor);
            }
        }
        min_size
    }
    #[inline]
    fn max_size(&self) -> taffy::Size<taffy::LengthPercentageAuto> {
        self.inner.max_size()
    }
    #[inline]
    fn aspect_ratio(&self) -> Option<f32> {
        self.inner.aspect_ratio()
    }
    #[inline]
    fn margin(&self) -> taffy::Rect<taffy::LengthPercentageAuto> {
        let raw = self.inner.margin();
        match self.policy {
            Some(policy) if policy.is_active() => {
                quantize_taffy_rect_margin(raw, policy, self.inline_is_vertical)
            }
            _ => raw,
        }
    }
    #[inline]
    fn padding(&self) -> taffy::Rect<taffy::LengthPercentage> {
        let raw = self.inner.padding();
        if self.inner.is_replaced() {
            return raw;
        }
        match self.policy {
            Some(policy) if policy.is_active() => quantize_taffy_rect_padding(
                raw,
                self.visible_borders,
                policy,
                self.inline_is_vertical,
            ),
            _ => raw,
        }
    }
    #[inline]
    fn border(&self) -> taffy::Rect<taffy::LengthPercentage> {
        let raw = self.inner.border();
        if self.inner.is_replaced() {
            return raw;
        }
        match self.policy {
            Some(policy) if policy.is_active() => {
                if self.collapsed_table_cell {
                    return taffy::Rect::ZERO.map(taffy::style_helpers::length);
                }
                quantize_taffy_rect_border(
                    raw,
                    self.visible_borders,
                    policy,
                    self.inline_is_vertical,
                )
            }
            _ => raw,
        }
    }
}

impl taffy::BlockContainerStyle for TerminalLayoutStyle<'_> {
    #[inline]
    fn text_align(&self) -> taffy::TextAlign {
        taffy::BlockContainerStyle::text_align(&self.inner)
    }
    #[inline]
    fn align_content(&self) -> taffy::AlignContent {
        taffy::BlockContainerStyle::align_content(&self.inner)
    }
    #[inline]
    fn justify_items(&self) -> taffy::AlignItems {
        taffy::BlockContainerStyle::justify_items(&self.inner)
    }
}

impl taffy::BlockItemStyle for TerminalLayoutStyle<'_> {
    #[inline]
    fn is_table(&self) -> bool {
        taffy::BlockItemStyle::is_table(&self.inner)
    }
    #[inline]
    fn align_self(&self) -> Option<taffy::AlignSelf> {
        taffy::BlockItemStyle::align_self(&self.inner)
    }
    #[inline]
    fn justify_self(&self) -> Option<taffy::AlignSelf> {
        taffy::BlockItemStyle::justify_self(&self.inner)
    }
    #[inline]
    fn align_content(&self) -> taffy::AlignContent {
        taffy::BlockItemStyle::align_content(&self.inner)
    }
    #[cfg(feature = "floats")]
    #[inline]
    fn float(&self) -> taffy::Float {
        taffy::BlockItemStyle::float(&self.inner)
    }
    #[cfg(feature = "floats")]
    #[inline]
    fn clear(&self) -> taffy::Clear {
        taffy::BlockItemStyle::clear(&self.inner)
    }
}

impl taffy::FlexboxContainerStyle for TerminalLayoutStyle<'_> {
    #[inline]
    fn flex_direction(&self) -> taffy::FlexDirection {
        self.inner.flex_direction()
    }
    #[inline]
    fn flex_wrap(&self) -> taffy::FlexWrap {
        self.inner.flex_wrap()
    }
    #[inline]
    fn flex_line_count(&self) -> u16 {
        self.inner.flex_line_count()
    }
    #[inline]
    fn gap(&self) -> taffy::Size<taffy::LengthPercentage> {
        let raw = taffy::FlexboxContainerStyle::gap(&self.inner);
        match self.policy {
            Some(policy) if policy.is_active() => {
                quantize_taffy_gap(raw, policy, self.inline_is_vertical)
            }
            _ => raw,
        }
    }
    #[inline]
    fn align_content(&self) -> taffy::AlignContent {
        taffy::FlexboxContainerStyle::align_content(&self.inner)
    }
    #[inline]
    fn align_items(&self) -> taffy::AlignItems {
        taffy::FlexboxContainerStyle::align_items(&self.inner)
    }
    #[inline]
    fn justify_content(&self) -> taffy::JustifyContent {
        taffy::FlexboxContainerStyle::justify_content(&self.inner)
    }
}

impl taffy::FlexboxItemStyle for TerminalLayoutStyle<'_> {
    #[inline]
    fn flex_basis(&self) -> taffy::Dimension {
        self.inner.flex_basis()
    }
    #[inline]
    fn flex_grow(&self) -> f32 {
        self.inner.flex_grow()
    }
    #[inline]
    fn flex_shrink(&self) -> f32 {
        self.inner.flex_shrink()
    }
    #[inline]
    fn align_self(&self) -> Option<taffy::AlignSelf> {
        taffy::FlexboxItemStyle::align_self(&self.inner)
    }
}

impl taffy::GridContainerStyle for TerminalLayoutStyle<'_> {
    type Repetition<'a>
        = <TaffyStyloStyle<ComputedStyleRef<'a>> as taffy::GridContainerStyle>::Repetition<'a>
    where
        Self: 'a;
    type TemplateTrackList<'a>
        = <TaffyStyloStyle<ComputedStyleRef<'a>> as taffy::GridContainerStyle>::TemplateTrackList<'a>
    where
        Self: 'a;
    type AutoTrackList<'a>
        = <TaffyStyloStyle<ComputedStyleRef<'a>> as taffy::GridContainerStyle>::AutoTrackList<'a>
    where
        Self: 'a;
    type TemplateLineNames<'a>
        = <TaffyStyloStyle<ComputedStyleRef<'a>> as taffy::GridContainerStyle>::TemplateLineNames<'a>
    where
        Self: 'a;
    type GridTemplateAreas<'a>
        = <TaffyStyloStyle<ComputedStyleRef<'a>> as taffy::GridContainerStyle>::GridTemplateAreas<'a>
    where
        Self: 'a;

    #[inline]
    fn grid_template_rows(&self) -> Option<Self::TemplateTrackList<'_>> {
        self.inner.grid_template_rows()
    }
    #[inline]
    fn grid_template_columns(&self) -> Option<Self::TemplateTrackList<'_>> {
        self.inner.grid_template_columns()
    }
    #[inline]
    fn grid_auto_rows(&self) -> Self::AutoTrackList<'_> {
        self.inner.grid_auto_rows()
    }
    #[inline]
    fn grid_auto_columns(&self) -> Self::AutoTrackList<'_> {
        self.inner.grid_auto_columns()
    }
    #[inline]
    fn grid_template_areas(&self) -> Option<Self::GridTemplateAreas<'_>> {
        self.inner.grid_template_areas()
    }
    #[inline]
    fn grid_template_area_row_count(&self) -> u16 {
        self.inner.grid_template_area_row_count()
    }
    #[inline]
    fn grid_template_area_column_count(&self) -> u16 {
        self.inner.grid_template_area_column_count()
    }
    #[inline]
    fn grid_template_column_names(&self) -> Option<Self::TemplateLineNames<'_>> {
        self.inner.grid_template_column_names()
    }
    #[inline]
    fn grid_template_row_names(&self) -> Option<Self::TemplateLineNames<'_>> {
        self.inner.grid_template_row_names()
    }
    #[inline]
    fn grid_auto_flow(&self) -> taffy::GridAutoFlow {
        self.inner.grid_auto_flow()
    }
    #[inline]
    fn gap(&self) -> taffy::Size<taffy::LengthPercentage> {
        let raw = taffy::GridContainerStyle::gap(&self.inner);
        match self.policy {
            Some(policy) if policy.is_active() => {
                quantize_taffy_gap(raw, policy, self.inline_is_vertical)
            }
            _ => raw,
        }
    }
    #[inline]
    fn align_content(&self) -> taffy::AlignContent {
        taffy::GridContainerStyle::align_content(&self.inner)
    }
    #[inline]
    fn justify_content(&self) -> taffy::JustifyContent {
        taffy::GridContainerStyle::justify_content(&self.inner)
    }
    #[inline]
    fn align_items(&self) -> taffy::AlignItems {
        taffy::GridContainerStyle::align_items(&self.inner)
    }
    #[inline]
    fn justify_items(&self) -> taffy::AlignItems {
        taffy::GridContainerStyle::justify_items(&self.inner)
    }
}

impl taffy::GridItemStyle for TerminalLayoutStyle<'_> {
    #[inline]
    fn grid_row(&self) -> taffy::Line<taffy::GridPlacement<Atom>> {
        taffy::GridItemStyle::grid_row(&self.inner)
    }
    #[inline]
    fn grid_column(&self) -> taffy::Line<taffy::GridPlacement<Atom>> {
        taffy::GridItemStyle::grid_column(&self.inner)
    }
    #[inline]
    fn align_self(&self) -> Option<taffy::AlignSelf> {
        taffy::GridItemStyle::align_self(&self.inner)
    }
    #[inline]
    fn justify_self(&self) -> Option<taffy::AlignSelf> {
        taffy::GridItemStyle::justify_self(&self.inner)
    }
}

impl taffy::OofItemStyle for TerminalLayoutStyle<'_> {
    #[inline]
    fn align_self(&self) -> Option<taffy::AlignSelf> {
        taffy::OofItemStyle::align_self(&self.inner)
    }
    #[inline]
    fn justify_self(&self) -> Option<taffy::AlignSelf> {
        taffy::OofItemStyle::justify_self(&self.inner)
    }
    #[inline]
    fn is_table(&self) -> bool {
        taffy::OofItemStyle::is_table(&self.inner)
    }
    #[inline]
    fn grid_row(&self) -> taffy::Line<taffy::GridPlacement<Atom>> {
        taffy::OofItemStyle::grid_row(&self.inner)
    }
    #[inline]
    fn grid_column(&self) -> taffy::Line<taffy::GridPlacement<Atom>> {
        taffy::OofItemStyle::grid_column(&self.inner)
    }
}
