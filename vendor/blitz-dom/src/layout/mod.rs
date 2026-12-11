//! Enable the dom to lay itself out using taffy
//!
//! In servo, style and layout happen together during traversal
//! However, in Blitz, we do a style pass then a layout pass.
//! This is slower, yes, but happens fast enough that it's not a huge issue.

use crate::node::{ImageData, NodeData, SpecialElementData};
use crate::{document::BaseDocument, dom_node_id, node::Node, taffy_node_id};
use blitz_traits::node_id::NodeId as DomNodeId;
use markup5ever::{LocalName, local_name};
use std::cell::Ref;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use style::Atom;
use style::properties::ComputedValues;
use style::values::computed::CSSPixelLength;
use stylo_taffy::TaffyStyloStyle;
use crate::node::ComputedStyleRef;
use style::values::computed::length_percentage::CalcLengthPercentage;
use stylo_taffy::CopyStyleGetters;
use taffy::{
    AxisStaticEdge, AxisStaticPosition, BlockContext, CalcHandle, CoreStyle as _,
    DetailedLayoutInfo, FlexDirection, LayoutContainingBlock, LayoutPartialTree, MaybeMath as _,
    MaybeResolve as _, NodeId, OofCandidate, ResolveOrZero, RoundTree, RunMode, TraversePartialTree, TraverseTree,
    compute_block_layout, compute_cached_layout, compute_flexbox_layout, compute_grid_layout,
    compute_leaf_layout, compute_oof_layout, prelude::*,
};

pub(crate) mod construct;
pub(crate) mod damage;
pub(crate) mod inline;
pub(crate) mod list;
pub(crate) mod paint_tree;
pub(crate) mod replaced;
pub(crate) mod table;
pub(crate) mod terminal;
pub(crate) mod text_transform;
#[cfg(feature = "writing-mode")]
pub(crate) mod writing_mode;

use self::terminal::{TerminalLayoutPolicy, TerminalLayoutStyle};

#[inline]
fn lp_length(val: taffy::LengthPercentage) -> f32 {
    let raw = val.into_raw();
    if raw.tag() == taffy::CompactLength::LENGTH_TAG {
        raw.value()
    } else {
        0.0
    }
}

/// Ensure bordered form controls preserve enough block height for quantized borders plus at
/// least one content row (or `rows` lines for `<textarea>`) even when author CSS specifies a
/// compact `border-box` height designed for sub-pixel GUI borders.
fn apply_terminal_form_control_min_block(node: &Node, style: &mut TerminalLayoutStyle<'_>) {
    let Some(policy) = style.policy.filter(|p| p.is_active()) else {
        return;
    };
    let Some(el) = node.element_data() else {
        return;
    };
    let tag = &el.name.local;
    let content_rows = if *tag == local_name!("textarea") {
        el.attr(local_name!("rows"))
            .and_then(|val| val.trim().parse::<u32>().ok())
            .filter(|&rows| rows > 0)
            .unwrap_or(2) as f32
    } else if *tag == local_name!("input") {
        let is_non_text_input = el
            .attr(local_name!("type"))
            .map(str::trim)
            .is_some_and(|t| {
                t.eq_ignore_ascii_case("hidden")
                    || t.eq_ignore_ascii_case("checkbox")
                    || t.eq_ignore_ascii_case("radio")
                    || t.eq_ignore_ascii_case("file")
            });
        if is_non_text_input {
            return;
        }
        1.0
    } else if *tag == local_name!("select") || *tag == local_name!("button") {
        1.0
    } else {
        return;
    };

    let border = style.border();
    let border_top = lp_length(border.top);
    let border_bottom = lp_length(border.bottom);
    if border_top <= 0.0 && border_bottom <= 0.0 {
        return;
    }

    let raw_height = style.size().height.into_raw();
    if raw_height.tag() == taffy::CompactLength::LENGTH_TAG && raw_height.value() <= 0.0 {
        return;
    }
    let raw_max_height = style.max_size().height.into_raw();
    if raw_max_height.tag() == taffy::CompactLength::LENGTH_TAG && raw_max_height.value() <= 0.0 {
        return;
    }

    let (_, block_cell) = policy.axis_cell_sizes(style.inline_is_vertical);
    let content_min = content_rows * block_cell;
    let floor = match style.box_sizing() {
        taffy::BoxSizing::BorderBox => {
            let padding = style.padding();
            border_top
                + border_bottom
                + lp_length(padding.top)
                + lp_length(padding.bottom)
                + content_min
        }
        taffy::BoxSizing::ContentBox => content_min,
    };
    style.set_min_block_size_override(floor);
}

#[inline]
fn build_terminal_layout_style<'a>(
    node: &'a Node,
    inner: TaffyStyloStyle<ComputedStyleRef<'a>>,
    styles: &ComputedValues,
    policy: Option<TerminalLayoutPolicy>,
    collapsed_table_cell: bool,
) -> TerminalLayoutStyle<'a> {
    let mut style = TerminalLayoutStyle::new_with_collapsed_cell(
        inner,
        styles,
        policy,
        collapsed_table_cell,
    );
    apply_terminal_form_control_min_block(node, &mut style);
    style
}

#[inline]
fn wrap_node_style<'a>(
    node: &'a Node,
    policy: Option<TerminalLayoutPolicy>,
) -> TerminalLayoutStyle<'a> {
    let styles = node
        .try_stylo_element_data()
        .and_then(|stylo| stylo.computed_styles())
        .expect("wrap_node_style() called on a node without computed styles");
    build_terminal_layout_style(node, node.layout_style(), &styles, policy, false)
}

use self::replaced::{
    IntrinsicSizes, ReplacedContext, compute_replaced_layout, is_replaced_element,
};
use self::table::{TableContext, TableTreeWrapper};

/// The default object size for replaced elements
/// (https://drafts.csswg.org/css-images/#default-object-size).
const DEFAULT_OBJECT_SIZE: taffy::Size<f32> = taffy::Size {
    width: 300.0,
    height: 150.0,
};

/// The intrinsic dimensions and default object size for a replaced element
/// whose intrinsic dimensions are determined by its tag: an image with no
/// loaded resource has no intrinsic dimensions and a zero default object size;
/// a canvas has an intrinsic size and aspect ratio given by its width/height
/// attributes (defaulting to 300x150); other replaced elements (video, iframe,
/// embed) have no intrinsic dimensions and the 300x150 default object size.
fn tag_intrinsic_sizes(
    tag_name: &LocalName,
    attr_size: taffy::Size<Option<f32>>,
) -> (IntrinsicSizes, taffy::Size<f32>) {
    if *tag_name == local_name!("img") || *tag_name == local_name!("svg") {
        return (IntrinsicSizes::default(), taffy::Size::ZERO);
    }
    if *tag_name == local_name!("canvas") {
        let width = attr_size.width.unwrap_or(300.0);
        let height = attr_size.height.unwrap_or(150.0);
        return (
            IntrinsicSizes {
                width: Some(width),
                height: Some(height),
                ratio: Some(width / height),
            },
            DEFAULT_OBJECT_SIZE,
        );
    }
    (IntrinsicSizes::default(), DEFAULT_OBJECT_SIZE)
}

pub(crate) fn resolve_calc_value(calc: CalcHandle, parent_size: f32) -> f32 {
    let calc = unsafe { &*(calc.ptr() as *const CalcLengthPercentage) };
    let result = calc.resolve(CSSPixelLength::new(parent_size));
    result.px()
}

/// Per-pass layout state: wraps the document for the duration of a layout pass and carries
/// the Taffy tree trait implementations. Derefs to [`BaseDocument`].
///
/// Public so that embedders can drive Taffy over a Blitz document themselves (e.g. a
/// custom `LayoutPartialTree` wrapper which intercepts some nodes — multi-column or
/// paginated layout — and delegates everything else to Blitz).
pub struct LayoutPassState<'doc> {
    doc: &'doc mut BaseDocument,
    /// The writing mode of the box whose layout algorithm is currently running (see
    /// `layout::writing_mode`). Child styles read during that algorithm are expressed in its axes.
    #[cfg(feature = "writing-mode")]
    pub(crate) layout_wm: stylo_taffy::WritingMode,
    /// The root element and the writing mode its algorithm runs in (see `BaseDocument::root_layout_wm`).
    #[cfg(feature = "writing-mode")]
    root_id: Option<crate::NodeId>,
    #[cfg(feature = "writing-mode")]
    root_wm: stylo_taffy::WritingMode,
    /// Whether the node whose layout algorithm is running aligns its children's `align-self` in its
    /// inline axis (a column flex container).
    #[cfg(feature = "writing-mode")]
    pub(crate) current_align_axis_is_inline: bool,
    /// The box currently being laid out in an orthogonal flow and its containing block's inline
    /// size, against which its percentage padding resolves (see `layout::writing_mode`).
    #[cfg(feature = "writing-mode")]
    pub(crate) orthogonal_percent_basis: Option<(crate::NodeId, f32)>,
    /// Precomputed min-content inline-size floors for direct in-flow table children inside block
    /// containers with BFC floats so Taffy's float-slot check clears tables that cannot fit.
    table_float_min_width_floors: HashMap<crate::NodeId, f32>,
}

impl<'doc> LayoutPassState<'doc> {
    /// The containing block's inline size when `dom_id` is the box currently laid out in an orthogonal
    /// flow: its percentage padding resolves against it (see `layout::writing_mode`).
    #[inline]
    fn orthogonal_percent_basis_of(&self, dom_id: crate::NodeId) -> Option<f32> {
        #[cfg(feature = "writing-mode")]
        {
            self.orthogonal_percent_basis
                .filter(|(node, _)| *node == dom_id)
                .map(|(_, basis)| basis)
        }
        #[cfg(not(feature = "writing-mode"))]
        {
            let _ = dom_id;
            None
        }
    }

    /// Start a layout pass over `doc`.
    pub fn new(doc: &'doc mut BaseDocument) -> Self {
        #[cfg(feature = "writing-mode")]
        let root_id = doc.try_root_element().map(|root| root.id);
        Self {
            #[cfg(feature = "writing-mode")]
            root_wm: root_id.map_or(stylo_taffy::WritingMode::empty(), |id| {
                doc.root_layout_wm(id)
            }),
            doc,
            #[cfg(feature = "writing-mode")]
            root_id,
            #[cfg(feature = "writing-mode")]
            layout_wm: stylo_taffy::WritingMode::empty(),
            #[cfg(feature = "writing-mode")]
            current_align_axis_is_inline: false,
            #[cfg(feature = "writing-mode")]
            orthogonal_percent_basis: None,
            table_float_min_width_floors: HashMap::new(),
        }
    }
}

impl Deref for LayoutPassState<'_> {
    type Target = BaseDocument;
    fn deref(&self) -> &BaseDocument {
        self.doc
    }
}

impl DerefMut for LayoutPassState<'_> {
    fn deref_mut(&mut self) -> &mut BaseDocument {
        self.doc
    }
}

impl BaseDocument {
    /// Recursively clear hoisted child lists for this node and its subtree,
    /// including anonymous blocks and pseudo-elements.
    pub(crate) fn clear_subtree_hoisted_children(&self, node_id: DomNodeId) {
        let Some(node) = self.nodes.get(node_id) else {
            return;
        };
        self.clear_hoisted_children(node);
        for &child in &node.anonymous_blocks {
            self.clear_subtree_hoisted_children(child);
        }
        // Anonymous blocks borrow their children from the DOM tree.
        if !node.is_anonymous() {
            for child in node
                .children
                .iter()
                .copied()
                .chain(node.before())
                .chain(node.after())
            {
                self.clear_subtree_hoisted_children(child);
            }
        }
    }

    fn clear_hoisted_children(&self, containing_block: &Node) {
        let mut hoisted = containing_block.hoisted_children.borrow_mut();
        for &hoisted_id in hoisted.iter() {
            // A box which has since been claimed by another containing block
            // must keep pointing at that one.
            if let Some(node) = self.nodes.get(hoisted_id) {
                if node.oof_containing_block.get() == Some(containing_block.id) {
                    node.oof_containing_block.set(None);
                }
            }
        }
        hoisted.clear();
    }
}

impl LayoutPassState<'_> {
    fn node_from_id(&self, node_id: taffy::prelude::NodeId) -> &Node {
        &self.nodes[dom_node_id(node_id)]
    }
    fn node_from_id_mut(&mut self, node_id: taffy::prelude::NodeId) -> &mut Node {
        &mut self.nodes[dom_node_id(node_id)]
    }

    /// Run the node's layout algorithm, then lay out the out-of-flow (absolute/fixed)
    /// boxes for which it is the containing block. Must be called inside the layout
    /// cache wrapper so that cache hits do not re-run the out-of-flow pass.
    fn compute_child_layout_internal(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> taffy::tree::LayoutOutput {
        #[cfg(feature = "writing-mode")]
        {
            self.compute_child_layout_in_own_wm(node_id, inputs, block_ctx)
        }
        #[cfg(not(feature = "writing-mode"))]
        {
            self.compute_child_layout_in_current_wm(node_id, inputs, block_ctx)
        }
    }

    /// Lay out `node_id` in the writing mode of the currently running algorithm (its parent's)
    pub(crate) fn compute_child_layout_in_current_wm(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> taffy::tree::LayoutOutput {
        let mut output = self.dispatch_child_layout(node_id, inputs, block_ctx);
        if inputs.run_mode == RunMode::PerformLayout {
            compute_oof_layout(self, node_id, &mut output);
        }
        output
    }

    /// The style of a node being laid out *by* the node whose algorithm is currently running,
    /// expressed in that node's writing mode (see `layout::writing_mode`).
    #[inline]
    pub(crate) fn child_layout_style<'a>(
        &self,
        node: &'a Node,
    ) -> TerminalLayoutStyle<'a> {
        let styles = node
            .try_stylo_element_data()
            .and_then(|stylo| stylo.computed_styles())
            .expect("child_layout_style() called on a node without computed styles");
        #[cfg(feature = "writing-mode")]
        {
            let mut inner = node.layout_style_in(self.layout_wm);
            inner.align_axis_is_inline = self.current_align_axis_is_inline;
            build_terminal_layout_style(node, inner, &styles, self.doc.terminal_layout_policy, false)
        }
        #[cfg(not(feature = "writing-mode"))]
        {
            build_terminal_layout_style(
                node,
                node.layout_style(),
                &styles,
                self.doc.terminal_layout_policy,
                false,
            )
        }
    }

    #[inline]
    fn is_collapsed_table_cell(&self, dom_id: DomNodeId) -> bool {
        let Some(display) = self.nodes[dom_id].display_style() else {
            return false;
        };
        if display.inside() != style::values::specified::box_::DisplayInside::TableCell {
            return false;
        }
        let mut parent = self.nodes[dom_id].parent;
        while let Some(parent_id) = parent {
            let parent_node = &self.nodes[parent_id];
            if parent_node.display_style().is_some_and(|d| {
                d.inside() == style::values::specified::box_::DisplayInside::Table
            }) {
                return parent_node.primary_styles().is_some_and(|s| {
                    s.clone_border_collapse()
                        == style::computed_values::border_collapse::T::Collapse
                });
            }
            parent = parent_node.parent;
        }
        false
    }

    #[inline]
    pub(crate) fn node_layout_style(&self, dom_id: DomNodeId) -> TerminalLayoutStyle<'_> {
        let collapsed = self.is_collapsed_table_cell(dom_id);
        let node = &self.nodes[dom_id];
        let styles = node
            .try_stylo_element_data()
            .and_then(|stylo| stylo.computed_styles())
            .expect("node_layout_style() called on a node without computed styles");
        build_terminal_layout_style(
            node,
            node.layout_style(),
            &styles,
            self.doc.terminal_layout_policy,
            collapsed,
        )
    }

    #[inline]
    #[cfg(feature = "writing-mode")]
    pub(crate) fn node_layout_style_in(
        &self,
        dom_id: DomNodeId,
        layout_wm: stylo_taffy::WritingMode,
    ) -> TerminalLayoutStyle<'_> {
        let collapsed = self.is_collapsed_table_cell(dom_id);
        let node = &self.nodes[dom_id];
        let styles = node
            .try_stylo_element_data()
            .and_then(|stylo| stylo.computed_styles())
            .expect("node_layout_style_in() called on a node without computed styles");
        build_terminal_layout_style(
            node,
            node.layout_style_in(layout_wm),
            &styles,
            self.doc.terminal_layout_policy,
            collapsed,
        )
    }

    /// Lay out a block container child while keeping shared BFC float state coherent.
    ///
    /// Taffy's layout cache keys solely on `LayoutInput`, omitting active floats in
    /// `BlockContext` and floats a child places into `BlockContext`. Bypassing cache
    /// whenever active floats are present or the child contributes BFC floats prevents
    /// sibling prose/headings from reusing stale unfloated layouts after async image
    /// loads or incremental streaming.
    fn compute_table_min_content_width(
        &mut self,
        node_id: NodeId,
        context: &Arc<TableContext>,
        inputs: taffy::LayoutInput,
    ) -> f32 {
        let mut probe_style = context.style.clone();
        probe_style.size.width = taffy::Dimension::auto();
        let mut probe_wrapper = TableTreeWrapper {
            doc: self,
            ctx: Arc::clone(context),
            override_style: Some(probe_style),
        };
        let probe_inputs = taffy::LayoutInput {
            run_mode: RunMode::ComputeSize,
            sizing_mode: taffy::SizingMode::InherentSize,
            axis: taffy::RequestedAxis::Horizontal,
            known_dimensions: taffy::Size {
                width: None,
                height: inputs.known_dimensions.height,
            },
            known_dimensions_are_definite: taffy::Size {
                width: false,
                height: inputs.known_dimensions_are_definite.height,
            },
            available_space: taffy::Size {
                width: taffy::AvailableSpace::MinContent,
                height: inputs.available_space.height,
            },
            ..inputs
        };
        let mut min_width = compute_grid_layout(&mut probe_wrapper, node_id, probe_inputs)
            .size
            .width;
        if context.style.size.width.is_auto() {
            min_width = min_width.max(compute_table_captions_min_width(
                self,
                context,
                inputs.parent_size,
            ));
        }
        let pb = (context
            .style
            .padding
            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
            + context
                .style
                .border
                .resolve_or_zero(inputs.parent_size.width, resolve_calc_value))
        .horizontal_axis_sum();
        let max_width = context
            .style
            .max_size
            .width
            .maybe_resolve(inputs.parent_size.width, resolve_calc_value)
            .map(|max_w| {
                if context.style.box_sizing == taffy::BoxSizing::ContentBox {
                    max_w + pb
                } else {
                    max_w
                }
            });
        max_width.map_or(min_width, |max_w| min_width.min(max_w))
    }

    fn node_contains_same_bfc_float(&self, dom_id: DomNodeId) -> bool {
        let node = &self.nodes[dom_id];
        if node
            .try_stylo_element_data()
            .and_then(|s| s.computed_styles())
            .is_none()
        {
            return false;
        }
        let style = self.child_layout_style(node);
        if style.box_generation_mode() == taffy::BoxGenerationMode::None
            || style.position().is_out_of_flow()
        {
            return false;
        }
        #[cfg(feature = "floats")]
        if taffy::BlockItemStyle::float(&style) != taffy::Float::None {
            return true;
        }
        let overflow = style.overflow();
        let is_scroll_container =
            overflow.x.is_scroll_container() || overflow.y.is_scroll_container();
        let establishes_bfc = node.flags.is_table_root()
            || (!node.flags.is_inline_root() && node.taffy_display() != Display::Block)
            || is_scroll_container
            || style.contain().establishes_independent_formatting_context()
            || taffy::BlockItemStyle::align_content(&style).keyword
                != taffy::AlignContentKeyword::Normal;
        if establishes_bfc {
            return false;
        }
        let layout_children = node.layout_children.borrow().as_ref().cloned();
        if let Some(children) = layout_children {
            if children
                .into_iter()
                .any(|child| self.node_contains_same_bfc_float(child))
            {
                return true;
            }
        }
        if node.flags.is_inline_root() {
            let raw_children = node.children.clone();
            return raw_children
                .into_iter()
                .any(|child| self.node_contains_same_bfc_float(child));
        }
        false
    }

    fn has_preceding_same_bfc_float(&self, children: &[DomNodeId], before_index: usize) -> bool {
        children[..before_index]
            .iter()
            .any(|&child_id| self.node_contains_same_bfc_float(child_id))
    }

    fn resolve_block_container_inner_width(
        &self,
        node_id: NodeId,
        inputs: taffy::LayoutInput,
    ) -> Option<f32> {
        let dom_id = dom_node_id(node_id);
        let node = &self.nodes[dom_id];
        if node
            .try_stylo_element_data()
            .and_then(|s| s.computed_styles())
            .is_none()
        {
            return inputs
                .known_dimensions
                .width
                .or_else(|| inputs.available_space.width.into_option());
        }
        let style = self.get_core_container_style(node_id);
        let padding = style
            .padding()
            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value);
        let border = style
            .border()
            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value);
        let scrollbar_w = {
            let overflow = style.overflow();
            match overflow.y {
                taffy::Overflow::Scroll => style.scrollbar_width(),
                _ => 0.0,
            }
        };
        let pb_inset = (padding + border).horizontal_axis_sum() + scrollbar_w;
        let box_adj = if style.box_sizing() == taffy::BoxSizing::ContentBox {
            (padding + border).horizontal_axis_sum()
        } else {
            0.0
        };
        let style_width = style
            .size()
            .width
            .maybe_resolve(inputs.parent_size.width, resolve_calc_value)
            .map(|w| w + box_adj);
        let outer_width = inputs
            .known_dimensions
            .width
            .or(style_width)
            .or_else(|| inputs.available_space.width.into_option())?;
        Some((outer_width - pb_inset).max(0.0))
    }

    fn compute_block_layout_with_table_float_floors(
        &mut self,
        node_id: NodeId,
        inputs: taffy::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> taffy::LayoutOutput {
        let dom_id = dom_node_id(node_id);
        let bfc_has_floats = block_ctx.as_ref().is_some_and(|ctx| ctx.has_floats());
        let direct_children = self.nodes[dom_id]
            .layout_children
            .borrow()
            .as_ref()
            .cloned();

        let Some(children) = direct_children else {
            return compute_block_layout(self, node_id, inputs, block_ctx);
        };

        let mut candidate_tables: Vec<(usize, DomNodeId, Arc<TableContext>)> = Vec::new();
        for (idx, &child_id) in children.iter().enumerate() {
            let child = &self.nodes[child_id];
            if !child.flags.is_table_root()
                || child
                    .try_stylo_element_data()
                    .and_then(|s| s.computed_styles())
                    .is_none()
            {
                continue;
            }
            let Some(SpecialElementData::TableRoot(context)) =
                child.data.downcast_element().map(|el| &el.special_data)
            else {
                continue;
            };
            if !(context.is_auto_table_layout || context.style.size.width.is_auto()) {
                continue;
            }
            let child_style = self.child_layout_style(child);
            if child_style.box_generation_mode() == taffy::BoxGenerationMode::None
                || child_style.position().is_out_of_flow()
            {
                continue;
            }
            #[cfg(feature = "floats")]
            if taffy::BlockItemStyle::float(&child_style) != taffy::Float::None {
                continue;
            }
            candidate_tables.push((idx, child_id, Arc::clone(context)));
        }

        let Some(&(last_table_idx, _, _)) = candidate_tables.last() else {
            return compute_block_layout(self, node_id, inputs, block_ctx);
        };
        if !bfc_has_floats && !self.has_preceding_same_bfc_float(&children, last_table_idx) {
            return compute_block_layout(self, node_id, inputs, block_ctx);
        }
        let container_inner_width = self.resolve_block_container_inner_width(node_id, inputs);
        if inputs.run_mode == RunMode::ComputeSize && container_inner_width.is_none() {
            return compute_block_layout(self, node_id, inputs, block_ctx);
        }

        let probe_inputs = taffy::LayoutInput {
            run_mode: RunMode::ComputeSize,
            sizing_mode: taffy::SizingMode::InherentSize,
            axis: taffy::RequestedAxis::Horizontal,
            known_dimensions: taffy::Size::NONE,
            known_dimensions_are_definite: taffy::Size {
                width: false,
                height: false,
            },
            parent_size: taffy::Size {
                width: container_inner_width,
                height: None,
            },
            available_space: taffy::Size {
                width: taffy::AvailableSpace::MinContent,
                height: taffy::AvailableSpace::MaxContent,
            },
            vertical_margins_are_collapsible: taffy::Line::FALSE,
        };

        let mut saved_floors: Vec<(DomNodeId, Option<f32>)> =
            Vec::with_capacity(candidate_tables.len());
        for (idx, child_id, context) in candidate_tables {
            if !bfc_has_floats && !self.has_preceding_same_bfc_float(&children, idx) {
                continue;
            }
            let min_border_box =
                self.compute_table_min_content_width(taffy_node_id(child_id), &context, probe_inputs);
            let (is_content_box, pb_width, existing_min) = {
                let child = &self.nodes[child_id];
                let child_style = self.child_layout_style(child);
                let pb_width = (child_style
                    .padding()
                    .resolve_or_zero(container_inner_width, resolve_calc_value)
                    + child_style
                        .border()
                        .resolve_or_zero(container_inner_width, resolve_calc_value))
                .horizontal_axis_sum();
                let existing_min = child_style
                    .min_size()
                    .width
                    .maybe_resolve(container_inner_width, resolve_calc_value)
                    .unwrap_or(0.0);
                (
                    child_style.box_sizing() == taffy::BoxSizing::ContentBox,
                    pb_width,
                    existing_min,
                )
            };
            let adjusted_floor = if is_content_box {
                (min_border_box - pb_width).max(0.0)
            } else {
                min_border_box
            };
            let prev = self
                .table_float_min_width_floors
                .insert(child_id, adjusted_floor.max(existing_min));
            saved_floors.push((child_id, prev));
        }

        let output = compute_block_layout(self, node_id, inputs, block_ctx);
        for (child_id, prev) in saved_floors.into_iter().rev() {
            match prev {
                Some(old) => {
                    self.table_float_min_width_floors.insert(child_id, old);
                }
                None => {
                    self.table_float_min_width_floors.remove(&child_id);
                }
            }
        }
        output
    }

    fn compute_block_child_with_floats(
        &mut self,
        node_id: NodeId,
        inputs: taffy::LayoutInput,
        ctx: &mut BlockContext<'_>,
    ) -> taffy::LayoutOutput {
        use crate::node::NodeFlags;

        let active_floats = ctx.has_active_floats(0.0);
        let contributes_floats = self
            .node_from_id(node_id)
            .flags
            .contains(NodeFlags::CONTRIBUTES_BFC_FLOATS);
        let mark = ctx.float_mark();
        let before_contrib = ctx.floated_content_height_contribution();

        if active_floats || contributes_floats {
            self.node_from_id_mut(node_id).clear_layout_cache();
            let output = self.compute_child_layout_internal(node_id, inputs, Some(ctx));
            if inputs.run_mode == RunMode::PerformLayout {
                let placed_floats = ctx.floats_placed_since(mark).next().is_some()
                    || ctx.floated_content_height_contribution() > before_contrib;
                self.node_from_id_mut(node_id)
                    .flags
                    .set(NodeFlags::CONTRIBUTES_BFC_FLOATS, placed_floats);
            }
            return output;
        }

        let mut ran_layout = false;
        let output = compute_cached_layout(self, node_id, inputs, |tree, node_id, inputs| {
            ran_layout = true;
            tree.compute_child_layout_internal(node_id, inputs, Some(ctx))
        });
        if ran_layout
            && (ctx.floats_placed_since(mark).next().is_some()
                || ctx.floated_content_height_contribution() > before_contrib)
        {
            let node = self.node_from_id_mut(node_id);
            node.flags.insert(NodeFlags::CONTRIBUTES_BFC_FLOATS);
            node.clear_layout_cache();
        }
        output
    }

    fn measure_select_terminal_cols(&self, select_id: blitz_traits::node_id::NodeId) -> usize {
        let mut stack = self.nodes[select_id]
            .children
            .iter()
            .copied()
            .rev()
            .collect::<Vec<_>>();
        let mut max_label_chars = 4usize;

        while let Some(id) = stack.pop() {
            let node = &self.nodes[id];
            if let Some(el) = node.element_data() {
                if el.name.local == local_name!("option") {
                    let label_len = if let Some(attr_label) = el.attr(local_name!("label")) {
                        attr_label.trim().chars().count()
                    } else {
                        let mut text_stack = node.children.iter().copied().rev().collect::<Vec<_>>();
                        let mut raw = String::new();
                        while let Some(tid) = text_stack.pop() {
                            let tn = &self.nodes[tid];
                            if let NodeData::Text(data) = &tn.data {
                                raw.push_str(&data.content);
                            }
                            for &child in tn.children.iter().rev() {
                                text_stack.push(child);
                            }
                        }
                        raw.split_whitespace().collect::<Vec<_>>().join(" ").chars().count()
                    };
                    max_label_chars = max_label_chars.max(label_len);
                    continue;
                }
            }
            for &child in node.children.iter().rev() {
                stack.push(child);
            }
        }

        max_label_chars + 3
    }

    fn dispatch_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::tree::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> taffy::tree::LayoutOutput {
        let orthogonal_percent_basis = self.orthogonal_percent_basis_of(dom_node_id(node_id));
        let terminal_policy = self.doc.terminal_layout_policy;
        let select_cols = if terminal_policy.is_some_and(|p| p.is_active())
            && self.nodes[dom_node_id(node_id)]
                .element_data()
                .is_some_and(|el| el.name.local == local_name!("select"))
        {
            Some(self.measure_select_terminal_cols(dom_node_id(node_id)))
        } else {
            None
        };
        let node = &mut self.nodes[dom_node_id(node_id)];

        let font_styles = node.primary_styles().map(|style| {
            use style::values::computed::font::LineHeight;

            let font_size = style.slow_clone_font_size().used_size().px();
            let raw_line_height = match style.clone_line_height() {
                LineHeight::Normal => font_size * 1.2,
                LineHeight::Number(num) => font_size * num.0,
                LineHeight::Length(value) => value.0.px(),
            };
            let line_height = match terminal_policy {
                Some(policy) if policy.is_active() && raw_line_height > 0.0 => {
                    policy.cell_height_px
                }
                _ => raw_line_height,
            };

            (font_size, line_height)
        });
        let font_size = font_styles.map(|s| s.0);
        let resolved_line_height = font_styles.map(|s| s.1);

        match &mut node.data {
            NodeData::Text(data) => {
                // With the new "inline context" architecture all text nodes should be wrapped in an "inline layout context"
                // and should therefore never be measured individually.
                #[cfg(feature = "tracing")]
                tracing::error!(
                    node_id = ?dom_node_id(node_id),
                    data = ?data,
                    "Tried to lay out text node individually",
                );

                #[cfg(not(feature = "tracing"))]
                let _ = data;

                taffy::LayoutOutput::HIDDEN
                // unreachable!();

                // compute_leaf_layout(inputs, &node.style, |known_dimensions, available_space| {
                //     let context = TextContext {
                //         text_content: &data.content.trim(),
                //         writing_mode: WritingMode::Horizontal,
                //     };
                //     let font_metrics = FontMetrics {
                //         char_width: 8.0,
                //         char_height: 16.0,
                //     };
                //     text_measure_function(
                //         known_dimensions,
                //         available_space,
                //         &context,
                //         &font_metrics,
                //     )
                // })
            }
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                if *element_data.name.local == *"select"
                    && let Some(cols) = select_cols
                    && let Some(policy) = terminal_policy.filter(|p| p.is_active())
                {
                    let preferred_width = cols as f32 * policy.cell_width_px;
                    return compute_leaf_layout(
                        inputs,
                        &wrap_node_style(node, terminal_policy),
                        resolve_calc_value,
                        |_known_size, available_space| taffy::Size {
                            width: match available_space.width {
                                AvailableSpace::Definite(limit) => limit.min(preferred_width),
                                AvailableSpace::MinContent | AvailableSpace::MaxContent => {
                                    preferred_width
                                }
                            },
                            height: policy.cell_height_px,
                        },
                    );
                }

                // TODO: deduplicate with single-line text input
                if *element_data.name.local == *"textarea" {
                    let wrap_off = element_data
                        .attr(local_name!("wrap"))
                        .is_some_and(|value| value.eq_ignore_ascii_case("off"));
                    let rows = element_data
                        .attr(local_name!("rows"))
                        .and_then(|val| val.parse::<f32>().ok())
                        .unwrap_or(2.0);

                    let cols = element_data
                        .attr(local_name!("cols"))
                        .and_then(|val| val.parse::<f32>().ok());
                    let active_policy = terminal_policy.filter(|p| p.is_active());
                    let col_px = active_policy
                        .map(|p| p.cell_width_px)
                        .unwrap_or_else(|| font_size.unwrap_or(16.0) * 0.6);
                    let default_w = active_policy
                        .map(|_| 20.0 * col_px)
                        .unwrap_or(300.0);
                    let row_px = active_policy
                        .map(|p| p.cell_height_px)
                        .or(resolved_line_height)
                        .unwrap_or(16.0);

                    let output = compute_leaf_layout(
                        inputs,
                        &wrap_node_style(node, terminal_policy),
                        resolve_calc_value,
                        |_known_size, _available_space| taffy::Size {
                            width: cols.map(|cols| cols * col_px).unwrap_or(default_w),
                            height: row_px * rows,
                        },
                    );
                    if inputs.run_mode == RunMode::PerformLayout {
                        let pb = {
                            let style = wrap_node_style(node, terminal_policy);
                            style
                                .padding()
                                .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
                                + style
                                    .border()
                                    .resolve_or_zero(inputs.parent_size.width, resolve_calc_value)
                        };
                        let content_width = (output.size.width - pb.horizontal_axis_sum()).max(0.0);
                        let doc = &mut *self.doc;
                        let scale = doc.viewport.scale();
                        let node = &mut doc.nodes[dom_node_id(node_id)];
                        if let Some(input) = node
                            .data
                            .downcast_element_mut()
                            .and_then(|el| el.text_input_data_mut())
                        {
                            input
                                .editor
                                .set_width((!wrap_off).then_some(content_width * scale));
                            input.editor.refresh_layout(
                                &mut doc.font_ctx.lock().unwrap(),
                                &mut doc.layout_ctx,
                            );
                        }
                    }
                    return output;
                }

                if *element_data.name.local == *"input" {
                    let input_type = element_data
                        .attr(local_name!("type"))
                        .map(|v| v.trim().to_ascii_lowercase());
                    match input_type.as_deref() {
                        // if the input type is hidden, hide it
                        Some("hidden") => {
                            return taffy::LayoutOutput::HIDDEN;
                        }
                        Some("checkbox") | Some("radio") => {
                            let checkbox_style = wrap_node_style(node, terminal_policy);
                            let checkbox_size = checkbox_style.size();
                            return compute_leaf_layout(
                                inputs,
                                &checkbox_style,
                                resolve_calc_value,
                                |_known_size, _available_space| {
                                    let size = checkbox_size;
                                    let width = size.width.resolve_or_zero(
                                        inputs.parent_size.width,
                                        resolve_calc_value,
                                    );
                                    let height = size.height.resolve_or_zero(
                                        inputs.parent_size.height,
                                        resolve_calc_value,
                                    );
                                    if let Some(policy) = terminal_policy.filter(|p| p.is_active()) {
                                        let w = if size.width.is_auto() {
                                            3.0 * policy.cell_width_px
                                        } else {
                                            width
                                        };
                                        let h = if size.height.is_auto() {
                                            policy.cell_height_px
                                        } else {
                                            height
                                        };
                                        taffy::Size {
                                            width: w,
                                            height: h,
                                        }
                                    } else {
                                        let min_size = width.min(height);
                                        taffy::Size {
                                            width: min_size,
                                            height: min_size,
                                        }
                                    }
                                },
                            );
                        }
                        Some("submit" | "reset" | "button" | "image" | "file") => {}
                        _ => {
                            let active_policy = terminal_policy.filter(|p| p.is_active());
                            let preferred_w = element_data
                                .attr(local_name!("size"))
                                .and_then(|val| val.trim().parse::<f32>().ok())
                                .map(|cols| {
                                    let col_px = active_policy
                                        .map(|p| p.cell_width_px)
                                        .unwrap_or(8.0);
                                    cols * col_px
                                })
                                .unwrap_or_else(|| {
                                    active_policy
                                        .map(|p| 20.0 * p.cell_width_px)
                                        .unwrap_or(300.0)
                                });
                            return compute_leaf_layout(
                                inputs,
                                &wrap_node_style(node, terminal_policy),
                                resolve_calc_value,
                                |_known_size, _available_space| taffy::Size {
                                    width: match inputs.available_space.width {
                                        AvailableSpace::Definite(limit) => limit.min(preferred_w),
                                        AvailableSpace::MinContent => 0.0,
                                        AvailableSpace::MaxContent => preferred_w,
                                    },
                                    height: active_policy
                                        .map(|p| p.cell_height_px)
                                        .or(resolved_line_height)
                                        .unwrap_or(16.0),
                                },
                            );
                        }
                    }
                }

                if is_replaced_element(&element_data.name.local) {
                    // Width/height attributes are presentational hints mapped to the CSS
                    // width/height properties by
                    // `synthesize_presentational_hints_for_legacy_attributes`, so they
                    // are already part of the style. They are only read here for the
                    // elements whose attributes determine their *intrinsic* size
                    // (canvas, and custom widgets on canvas tags).
                    let attr_size = taffy::Size {
                        width: element_data
                            .attr(local_name!("width"))
                            .and_then(|val| val.parse::<f32>().ok()),
                        height: element_data
                            .attr(local_name!("height"))
                            .and_then(|val| val.parse::<f32>().ok()),
                    };

                    // Get the element's intrinsic dimensions and default object size
                    let (intrinsic_sizes, default_object_size) = match &element_data.special_data {
                        SpecialElementData::Image(image_data) => match &**image_data {
                            ImageData::Raster(image) => {
                                let (width, height) = (image.width as f32, image.height as f32);
                                (
                                    IntrinsicSizes {
                                        width: Some(width),
                                        height: Some(height),
                                        ratio: Some(width / height),
                                    },
                                    DEFAULT_OBJECT_SIZE,
                                )
                            }
                            #[cfg(feature = "svg")]
                            ImageData::Svg(svg) => {
                                let mut width = svg.intrinsic_width();
                                let mut height = svg.intrinsic_height();
                                // An SVG with no declared dimensions and no viewBox has no
                                // intrinsic dimensions per CSS, but usvg still resolves a
                                // concrete size; use it in place of the default object size.
                                if width.is_none()
                                    && height.is_none()
                                    && svg.viewbox_aspect_ratio().is_none()
                                {
                                    let size = svg.tree.size();
                                    width = Some(size.width());
                                    height = Some(size.height());
                                }
                                (
                                    IntrinsicSizes {
                                        width,
                                        height,
                                        ratio: Some(svg.aspect_ratio()),
                                    },
                                    DEFAULT_OBJECT_SIZE,
                                )
                            }
                            ImageData::None => (IntrinsicSizes::default(), taffy::Size::ZERO),
                        },
                        SpecialElementData::Canvas(_)
                        | SpecialElementData::SubDocument(_)
                        | SpecialElementData::None => {
                            tag_intrinsic_sizes(&element_data.name.local, attr_size)
                        }
                        #[cfg(feature = "custom-widget")]
                        SpecialElementData::CustomWidget(widget_data) => {
                            let (fallback, default_object_size) =
                                tag_intrinsic_sizes(&element_data.name.local, attr_size);
                            // A canvas's content attributes determine its intrinsic size,
                            // overriding the widget-reported one; the widget-reported size
                            // in turn overrides the tag's fallback.
                            let attr_intrinsic =
                                if *element_data.name.local == local_name!("canvas") {
                                    attr_size
                                } else {
                                    taffy::Size::NONE
                                };
                            let attr_ratio = match (attr_intrinsic.width, attr_intrinsic.height) {
                                (Some(w), Some(h)) => Some(w / h),
                                _ => None,
                            };
                            let widget_sizes = widget_data.widget.intrinsic_sizes();
                            (
                                IntrinsicSizes {
                                    width: attr_intrinsic
                                        .width
                                        .or(widget_sizes.width)
                                        .or(fallback.width),
                                    height: attr_intrinsic
                                        .height
                                        .or(widget_sizes.height)
                                        .or(fallback.height),
                                    ratio: attr_ratio.or(widget_sizes.ratio).or(fallback.ratio),
                                },
                                default_object_size,
                            )
                        }
                        _ => unreachable!(),
                    };

                    #[cfg(feature = "writing-mode")]
                    let (intrinsic_sizes, default_object_size) =
                        if node.writing_mode().is_vertical() {
                            // Intrinsic sizes are physical; the element's algorithm runs in its own writing mode
                            (
                                crate::layout::replaced::IntrinsicSizes {
                                    width: intrinsic_sizes.height,
                                    height: intrinsic_sizes.width,
                                    ratio: intrinsic_sizes.ratio.map(|ratio| 1.0 / ratio),
                                },
                                default_object_size.transpose(),
                            )
                        } else {
                            (intrinsic_sizes, default_object_size)
                        };

                    let replaced_context = ReplacedContext {
                        intrinsic_sizes,
                        default_object_size,
                    };

                    let is_img = *element_data.name.local == local_name!("img");
                    let mut style = wrap_node_style(node, terminal_policy);
                    style.set_percent_basis(orthogonal_percent_basis);
                    let mut output = compute_replaced_layout(
                        inputs,
                        &style,
                        resolve_calc_value,
                        &replaced_context,
                    );
                    if is_img
                        && inputs.known_dimensions.height.is_none()
                        && let Some(policy) = terminal_policy.filter(|p| p.is_active())
                    {
                        let normalized_h =
                            policy.normalize_replaced_image_height(output.size.height);
                        if normalized_h != output.size.height {
                            output.size.height = normalized_h;
                        }
                    }
                    return output;
                }

                if node.flags.is_table_root() {
                    // The space available to an absolutely positioned table never exceeds
                    // the size of its containing block (less the table's margins), even
                    // when negative insets would otherwise add to it
                    // (https://drafts.csswg.org/css-tables-3/#abspos).
                    let mut inputs = inputs;
                    if self.nodes[dom_node_id(node_id)].is_out_of_flow() {
                        let margin = self
                            .node_layout_style(dom_node_id(node_id))
                            .margin()
                            .resolve_or_zero(inputs.parent_size.width, resolve_calc_value);
                        let max_available_space = inputs
                            .parent_size
                            .maybe_sub(margin.sum_axes())
                            .maybe_max(taffy::Size::ZERO);
                        inputs.available_space =
                            inputs.available_space.maybe_min(max_available_space);
                    }

                    let SpecialElementData::TableRoot(context) = &self.nodes[dom_node_id(node_id)]
                        .data
                        .downcast_element()
                        .unwrap()
                        .special_data
                    else {
                        panic!("Node marked as table root but doesn't have TableContext");
                    };
                    let context = Arc::clone(context);

                    let override_style = if context.is_auto_table_layout
                        && !context.style.size.width.is_auto()
                        && inputs.known_dimensions.width.is_none()
                        && inputs.available_space.width != taffy::AvailableSpace::MinContent
                    {
                        let min_floor =
                            self.compute_table_min_content_width(node_id, &context, inputs);
                        let mut adjusted = context.style.clone();
                        let existing_min = adjusted
                            .min_size
                            .width
                            .maybe_resolve(inputs.parent_size.width, resolve_calc_value)
                            .unwrap_or(0.0);
                        adjusted.min_size.width =
                            taffy::LengthPercentageAuto::length(min_floor.max(existing_min));
                        Some(adjusted)
                    } else {
                        None
                    };

                    let mut table_wrapper = TableTreeWrapper {
                        doc: self,
                        ctx: Arc::clone(&context),
                        override_style,
                    };
                    let mut output = compute_grid_layout(&mut table_wrapper, node_id, inputs);

                    // Absolutely positioned children take no part in the table grid. Their
                    // static position is the top-left of the table's content box.
                    if inputs.run_mode == RunMode::PerformLayout && !context.oof_children.is_empty()
                    {
                        let style = &context.style;
                        let parent_width = inputs.parent_size.width;
                        let padding = style
                            .padding
                            .resolve_or_zero(parent_width, resolve_calc_value);
                        let border = style
                            .border
                            .resolve_or_zero(parent_width, resolve_calc_value);
                        let static_position = taffy::Point {
                            x: padding.left + border.left,
                            y: padding.top + border.top,
                        }
                        .map(|pos| AxisStaticPosition::from_edge(pos, AxisStaticEdge::Start));
                        let in_flow_count = context.cells.len();
                        for (idx, (child_id, position)) in context.oof_children.iter().enumerate() {
                            output.oof_candidates.push(OofCandidate {
                                node: taffy_node_id(*child_id),
                                order: (in_flow_count + idx) as u32,
                                position: *position,
                                static_position,
                            });
                        }
                    }

                    layout_table_captions(table_wrapper.doc, &context, inputs, &mut output);

                    // HACK: Cap scrollable overflow at node size to prevent scrolling
                    let overflow = output.scrollable_overflow_rect;
                    output.scrollable_overflow_rect = taffy::ScrollableOverflow::new(
                        taffy::Rect {
                            left: 0.0,
                            top: 0.0,
                            right: overflow.right().min(output.size.width),
                            bottom: overflow.bottom().min(output.size.height),
                        },
                        output.scrollable_overflow_rect.is_reversed(),
                    );

                    return output;
                }

                if node.flags.is_inline_root() {
                    return self.compute_inline_layout(dom_node_id(node_id), inputs, block_ctx);
                }

                // The default CSS file will set
                match node.taffy_display() {
                    Display::Block => {
                        self.compute_block_layout_with_table_float_floors(node_id, inputs, block_ctx)
                    }
                    Display::FlowRoot => {
                        self.compute_block_layout_with_table_float_floors(node_id, inputs, None)
                    }
                    Display::Flex => {
                        #[cfg(feature = "writing-mode")]
                        {
                            self.current_align_axis_is_inline = node.is_column_flex_container();
                        }
                        compute_flexbox_layout(self, node_id, inputs)
                    }
                    Display::Grid => compute_grid_layout(self, node_id, inputs),
                    Display::None => taffy::LayoutOutput::HIDDEN,
                }
            }
            NodeData::Document(_) => {
                self.compute_block_layout_with_table_float_floors(node_id, inputs, None)
            }

            _ => taffy::LayoutOutput::HIDDEN,
        }
    }
}

fn compute_table_captions_min_width(
    doc: &mut LayoutPassState<'_>,
    context: &TableContext,
    parent_size: taffy::Size<Option<f32>>,
) -> f32 {
    let min_content_input = taffy::LayoutInput {
        run_mode: RunMode::ComputeSize,
        sizing_mode: taffy::SizingMode::InherentSize,
        axis: taffy::RequestedAxis::Horizontal,
        known_dimensions: taffy::Size::NONE,
        known_dimensions_are_definite: taffy::Size {
            width: false,
            height: false,
        },
        parent_size,
        available_space: taffy::Size {
            width: taffy::AvailableSpace::MinContent,
            height: taffy::AvailableSpace::MaxContent,
        },
        vertical_margins_are_collapsible: taffy::Line::FALSE,
    };
    let mut caption_min_width = 0.0f32;
    for caption in &context.captions {
        let measured =
            doc.compute_child_layout(taffy_node_id(caption.node_id), min_content_input);
        let margin = caption
            .style
            .margin
            .resolve_or_zero(parent_size.width, resolve_calc_value);
        caption_min_width =
            caption_min_width.max(measured.size.width + margin.left + margin.right);
    }
    caption_min_width
}

/// Lay out captions as table-wrapper boxes after the table grid has established its used
/// width. Captions can raise an auto table's min-content floor, but their max-content size
/// does not become an extra grid track.
fn layout_table_captions(
    doc: &mut LayoutPassState<'_>,
    context: &TableContext,
    inputs: taffy::LayoutInput,
    output: &mut taffy::LayoutOutput,
) {
    if context.captions.is_empty() || inputs.run_mode == RunMode::PerformHiddenLayout {
        return;
    }

    let table_width_is_auto = context.style.size.width.is_auto();
    if table_width_is_auto {
        let caption_min_width =
            compute_table_captions_min_width(doc, context, inputs.parent_size);
        output.size.width = output.size.width.max(caption_min_width);
    }

    let used_width = output.size.width;
    let mut layouts = Vec::with_capacity(context.captions.len());
    for (index, caption) in context.captions.iter().enumerate() {
        let margin = caption
            .style
            .margin
            .resolve_or_zero(Some(used_width), resolve_calc_value);
        let available_width = (used_width - margin.left - margin.right).max(0.0);
        let caption_width_is_auto = caption.style.size.width.is_auto();
        let caption_input = taffy::LayoutInput {
            run_mode: inputs.run_mode,
            sizing_mode: taffy::SizingMode::InherentSize,
            axis: inputs.axis,
            known_dimensions: taffy::Size {
                width: caption_width_is_auto.then_some(available_width),
                height: None,
            },
            known_dimensions_are_definite: taffy::Size {
                width: caption_width_is_auto,
                height: false,
            },
            parent_size: taffy::Size {
                width: Some(used_width),
                height: inputs.parent_size.height,
            },
            available_space: taffy::Size {
                width: taffy::AvailableSpace::Definite(available_width),
                height: taffy::AvailableSpace::MaxContent,
            },
            vertical_margins_are_collapsible: taffy::Line::FALSE,
        };
        let caption_output =
            doc.compute_child_layout(taffy_node_id(caption.node_id), caption_input);
        layouts.push((index, caption_output, margin));
    }

    let top_height: f32 = layouts
        .iter()
        .filter(|(index, _, _)| context.captions[*index].is_top)
        .map(|(_, layout, margin)| layout.size.height + margin.top + margin.bottom)
        .sum();
    let bottom_height: f32 = layouts
        .iter()
        .filter(|(index, _, _)| !context.captions[*index].is_top)
        .map(|(_, layout, margin)| layout.size.height + margin.top + margin.bottom)
        .sum();

    if inputs.run_mode == RunMode::PerformLayout {
        let mut top_y = 0.0;
        let mut bottom_y = output.size.height + top_height;
        for (index, caption_output, margin) in layouts {
            let caption = &context.captions[index];
            let y = if caption.is_top {
                let y = top_y + margin.top;
                top_y += caption_output.size.height + margin.top + margin.bottom;
                y
            } else {
                let y = bottom_y + margin.top;
                bottom_y += caption_output.size.height + margin.top + margin.bottom;
                y
            };
            let style = &caption.style;
            let border = style
                .border
                .resolve_or_zero(Some(used_width), resolve_calc_value);
            let padding = style
                .padding
                .resolve_or_zero(Some(used_width), resolve_calc_value);
            let node = doc.node_from_id_mut(taffy_node_id(caption.node_id));
            let layout = node.unrounded_layout_mut();
            layout.location = taffy::Point { x: margin.left, y };
            layout.size = caption_output.size;
            layout.margin = margin;
            layout.border = border;
            layout.padding = padding;
            layout.scrollable_overflow_rect = caption_output.scrollable_overflow_rect;
        }

        if top_height > 0.0 {
            for cell in &context.cells {
                let layout = doc
                    .node_from_id_mut(taffy_node_id(cell.node_id))
                    .unrounded_layout_mut();
                layout.location.y += top_height;
            }
            output.oof_candidates.translate(taffy::Point {
                x: 0.0,
                y: top_height,
            });
        }
    }

    output.size.height += top_height + bottom_height;
}

impl TraversePartialTree for LayoutPassState<'_> {
    type ChildIter<'a>
        = RefCellChildIter<'a>
    where
        Self: 'a;

    fn child_ids(&self, node_id: NodeId) -> Self::ChildIter<'_> {
        let layout_children = self.node_from_id(node_id).layout_children.borrow(); //.unwrap().as_ref();
        RefCellChildIter::new(Ref::map(layout_children, |children| {
            children.as_ref().map(|c| c.as_slice()).unwrap_or(&[])
        }))
    }

    fn child_count(&self, node_id: NodeId) -> usize {
        self.node_from_id(node_id)
            .layout_children
            .borrow()
            .as_ref()
            .map(|c| c.len())
            .unwrap_or(0)
    }

    fn get_child_id(&self, node_id: NodeId, index: usize) -> NodeId {
        taffy_node_id(
            self.node_from_id(node_id)
                .layout_children
                .borrow()
                .as_ref()
                .unwrap()[index],
        )
    }
}
impl TraverseTree for LayoutPassState<'_> {}

impl LayoutPartialTree for LayoutPassState<'_> {
    type CoreContainerStyle<'a>
        = TerminalLayoutStyle<'a>
    where
        Self: 'a;

    type CustomIdent = Atom;

    fn get_core_container_style(&self, node_id: NodeId) -> Self::CoreContainerStyle<'_> {
        #[cfg(feature = "writing-mode")]
        {
            // Container styles are read by the node's own algorithm (or, for the containing block
            // of an out-of-flow box, by that box's algorithm) and are expressed in the node's writing mode.
            let dom_id = dom_node_id(node_id);
            let mut style = self.node_layout_style_in(dom_id, self.layout_wm_of(dom_id));
            style.set_percent_basis(self.orthogonal_percent_basis_of(dom_id));
            style
        }
        #[cfg(not(feature = "writing-mode"))]
        {
            self.node_layout_style(dom_node_id(node_id))
        }
    }

    fn set_unrounded_layout(&mut self, node_id: NodeId, layout: &Layout) {
        *self.node_from_id_mut(node_id).unrounded_layout_mut() = *layout;
    }

    fn resolve_calc_value(&self, calc: CalcHandle, parent_size: f32) -> f32 {
        resolve_calc_value(calc, parent_size)
    }

    #[inline(always)]
    fn compute_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::LayoutInput,
    ) -> taffy::LayoutOutput {
        compute_cached_layout(self, node_id, inputs, |tree, node_id, inputs| {
            tree.compute_child_layout_internal(node_id, inputs, None)
        })
    }
}

impl LayoutContainingBlock for LayoutPassState<'_> {
    type OofItemStyle<'a>
        = TerminalLayoutStyle<'a>
    where
        Self: 'a;

    fn get_oof_item_style(&self, node_id: NodeId) -> Self::OofItemStyle<'_> {
        self.child_layout_style(self.node_from_id(node_id))
    }

    fn clear_hoisted_children(&mut self, node_id: NodeId) {
        self.doc.clear_hoisted_children(self.node_from_id(node_id));
    }

    fn add_hoisted_children(&mut self, node_id: NodeId, hoisted: &[NodeId]) {
        let containing_block = dom_node_id(node_id);
        let node = self.node_from_id(node_id);
        node.hoisted_children
            .borrow_mut()
            .extend(hoisted.iter().copied().map(dom_node_id));
        for &hoisted_id in hoisted {
            self.node_from_id(hoisted_id)
                .oof_containing_block
                .set(Some(containing_block));
        }
    }

    fn get_detailed_layout_info(&self, node_id: NodeId) -> &DetailedLayoutInfo<Atom> {
        self.node_from_id(node_id)
            .element_data()
            .map(|element| &element.detailed_layout_info)
            .unwrap_or(&DetailedLayoutInfo::None)
    }
}

impl taffy::CacheTree for LayoutPassState<'_> {
    #[inline]
    fn cache_get(
        &self,
        node_id: NodeId,
        inputs: &taffy::LayoutInput,
    ) -> Option<taffy::LayoutOutput> {
        self.node_from_id(node_id)
            .try_layout_data()?
            .cache
            .get(inputs)
    }

    #[inline]
    fn cache_store(
        &mut self,
        node_id: NodeId,
        inputs: &taffy::LayoutInput,
        layout_output: taffy::LayoutOutput,
    ) {
        self.node_from_id_mut(node_id)
            .cache_mut()
            .store(inputs, layout_output);
    }

    #[inline]
    fn cache_clear(&mut self, node_id: NodeId) {
        self.node_from_id_mut(node_id).clear_layout_cache();
    }
}

impl taffy::LayoutBlockContainer for LayoutPassState<'_> {
    type BlockContainerStyle<'a>
        = TerminalLayoutStyle<'a>
    where
        Self: 'a;

    type BlockItemStyle<'a>
        = TerminalLayoutStyle<'a>
    where
        Self: 'a;

    fn get_block_container_style(&self, node_id: NodeId) -> Self::BlockContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_block_child_style(&self, child_node_id: NodeId) -> Self::BlockItemStyle<'_> {
        let dom_id = dom_node_id(child_node_id);
        let mut style = self.child_layout_style(&self.nodes[dom_id]);
        if let Some(&floor) = self.table_float_min_width_floors.get(&dom_id) {
            style.set_min_inline_size_override(Some(floor));
        }
        style
    }

    #[inline(always)]
    fn compute_block_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: taffy::LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> taffy::LayoutOutput {
        match block_ctx {
            Some(ctx) => self.compute_block_child_with_floats(node_id, inputs, ctx),
            None => compute_cached_layout(self, node_id, inputs, |tree, node_id, inputs| {
                tree.compute_child_layout_internal(node_id, inputs, None)
            }),
        }
    }
}

impl taffy::LayoutFlexboxContainer for LayoutPassState<'_> {
    type FlexboxContainerStyle<'a>
        = TerminalLayoutStyle<'a>
    where
        Self: 'a;

    type FlexboxItemStyle<'a>
        = TerminalLayoutStyle<'a>
    where
        Self: 'a;

    fn get_flexbox_container_style(&self, node_id: NodeId) -> Self::FlexboxContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_flexbox_child_style(&self, child_node_id: NodeId) -> Self::FlexboxItemStyle<'_> {
        self.child_layout_style(self.node_from_id(child_node_id))
    }
}

impl taffy::LayoutGridContainer for LayoutPassState<'_> {
    type GridContainerStyle<'a>
        = TerminalLayoutStyle<'a>
    where
        Self: 'a;

    type GridItemStyle<'a>
        = TerminalLayoutStyle<'a>
    where
        Self: 'a;

    fn get_grid_container_style(&self, node_id: NodeId) -> Self::GridContainerStyle<'_> {
        self.get_core_container_style(node_id)
    }

    fn get_grid_child_style(&self, child_node_id: NodeId) -> Self::GridItemStyle<'_> {
        self.child_layout_style(self.node_from_id(child_node_id))
    }

    fn set_detailed_grid_info(
        &mut self,
        node_id: NodeId,
        detailed_grid_info: taffy::DetailedGridInfo<Atom>,
    ) {
        let node = self.node_from_id_mut(node_id);
        if let Some(element) = node.element_data_mut() {
            element.detailed_layout_info = DetailedLayoutInfo::Grid(Box::new(detailed_grid_info));
        }
    }
}

impl RoundTree for LayoutPassState<'_> {
    fn get_unrounded_layout(&self, node_id: NodeId) -> Layout {
        *self.node_from_id(node_id).unrounded_layout()
    }

    fn set_final_layout(&mut self, node_id: NodeId, layout: &Layout) {
        *self.node_from_id_mut(node_id).final_layout_mut() = *layout;
        self.clamp_node_scroll_offset(dom_node_id(node_id));
    }

    fn is_out_of_flow(&self, node_id: NodeId) -> bool {
        self.node_from_id(node_id)
            .out_of_flow
            .load(core::sync::atomic::Ordering::Relaxed)
    }

    fn hoisted_child_count(&self, node_id: NodeId) -> usize {
        self.node_from_id(node_id).hoisted_children.borrow().len()
    }

    fn get_hoisted_child_id(&self, node_id: NodeId, index: usize) -> NodeId {
        taffy_node_id(self.node_from_id(node_id).hoisted_children.borrow()[index])
    }
}

pub(crate) struct TaffyDebugTree<'doc>(pub(crate) &'doc BaseDocument);

impl TaffyDebugTree<'_> {
    fn node_from_id(&self, node_id: NodeId) -> &Node {
        &self.0.nodes[dom_node_id(node_id)]
    }
}

impl TraversePartialTree for TaffyDebugTree<'_> {
    type ChildIter<'a>
        = RefCellChildIter<'a>
    where
        Self: 'a;

    fn child_ids(&self, node_id: NodeId) -> Self::ChildIter<'_> {
        let layout_children = self.node_from_id(node_id).layout_children.borrow();
        RefCellChildIter::new(Ref::map(layout_children, |children| {
            children.as_ref().map(|c| c.as_slice()).unwrap_or(&[])
        }))
    }

    fn child_count(&self, node_id: NodeId) -> usize {
        self.node_from_id(node_id)
            .layout_children
            .borrow()
            .as_ref()
            .map(|c| c.len())
            .unwrap_or(0)
    }

    fn get_child_id(&self, node_id: NodeId, index: usize) -> NodeId {
        taffy_node_id(
            self.node_from_id(node_id)
                .layout_children
                .borrow()
                .as_ref()
                .unwrap()[index],
        )
    }
}

impl TraverseTree for TaffyDebugTree<'_> {}

impl PrintTree for TaffyDebugTree<'_> {
    fn get_debug_label(&self, node_id: NodeId) -> &'static str {
        let node = &self.node_from_id(node_id);

        match node.data {
            NodeData::Document(_) => "DOCUMENT",
            // NodeData::Doctype { .. } => return "DOCTYPE",
            NodeData::Text { .. } => node.node_debug_str().leak(),
            NodeData::Comment { .. } => "COMMENT",
            NodeData::AnonymousBlock(_) => "ANONYMOUS BLOCK",
            NodeData::Element(_) => {
                let style = node.layout_style();
                let display = match node.taffy_display() {
                    Display::Flex => match taffy::FlexboxContainerStyle::flex_direction(&style) {
                        FlexDirection::Row | FlexDirection::RowReverse => "FLEX ROW",
                        FlexDirection::Column | FlexDirection::ColumnReverse => "FLEX COL",
                    },
                    Display::Grid => "GRID",
                    Display::Block => "BLOCK",
                    Display::FlowRoot => "FLOW ROOT",
                    Display::None => "NONE",
                };
                format!("{} ({})", node.node_debug_str(), display).leak()
            } // NodeData::ProcessingInstruction { .. } => return "PROCESSING INSTRUCTION",
        }
    }

    fn get_final_layout(&self, node_id: NodeId) -> Layout {
        *self.node_from_id(node_id).final_layout()
    }
}

// pub struct ChildIter<'a>(std::slice::Iter<'a, usize>);
// impl<'a> Iterator for ChildIter<'a> {
//     type Item = NodeId;
//     fn next(&mut self) -> Option<Self::Item> {
//         self.0.next().copied().map(NodeId::from)
//     }
// }

pub struct RefCellChildIter<'a> {
    items: Ref<'a, [crate::NodeId]>,
    idx: usize,
}
impl<'a> RefCellChildIter<'a> {
    fn new(items: Ref<'a, [crate::NodeId]>) -> RefCellChildIter<'a> {
        RefCellChildIter { items, idx: 0 }
    }
}

impl Iterator for RefCellChildIter<'_> {
    type Item = NodeId;
    fn next(&mut self) -> Option<Self::Item> {
        self.items.get(self.idx).map(|id| {
            self.idx += 1;
            taffy_node_id(*id)
        })
    }
}
