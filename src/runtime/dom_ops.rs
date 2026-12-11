use crate::SharedDocument;
use crate::runtime::handles::{live_node_for, mark_dom_dirty, register_node};
use blitz_dom::{Attribute, LocalName, NodeId, QualName, ns};
use deno_core::{OpDecl, OpState, op2};
use std::collections::VecDeque;
use std::rc::Rc;

const MAX_CONSOLE_ENTRIES: usize = 128;

/// Bounded in-memory console log buffer so page `console.*` calls never corrupt the raw TUI.
#[derive(Default)]
pub(crate) struct ConsoleBuffer {
    entries: VecDeque<String>,
}

impl ConsoleBuffer {
    pub(crate) fn push(&mut self, level: &str, message: &str) {
        if self.entries.len() >= MAX_CONSOLE_ENTRIES {
            self.entries.pop_front();
        }
        self.entries.push_back(format!("[{level}] {message}"));
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> Vec<String> {
        self.entries.iter().cloned().collect()
    }
}

pub(crate) fn is_valid_html_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_alphabetic())
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | ':'))
}

pub(crate) fn is_form_element(document: &blitz_html::HtmlDocument, id: NodeId) -> bool {
    document
        .get_node(id)
        .and_then(|node| node.element_data())
        .is_some_and(|element| element.name.local == blitz_dom::local_name!(form))
}

pub(crate) fn is_submit_control(document: &blitz_html::HtmlDocument, id: NodeId) -> bool {
    let Some(element) = document.get_node(id).and_then(|node| node.element_data()) else {
        return false;
    };
    match element.name.local.as_ref() {
        "button" => element
            .attr(blitz_dom::local_name!(type))
            .is_none_or(|value| value.eq_ignore_ascii_case("submit")),
        "input" => element
            .attr(blitz_dom::local_name!(type))
            .is_some_and(|value| {
                value.eq_ignore_ascii_case("submit") || value.eq_ignore_ascii_case("image")
            }),
        _ => false,
    }
}

pub(crate) fn has_ancestor_form(
    document: &blitz_html::HtmlDocument,
    id: NodeId,
    form_id: NodeId,
) -> bool {
    let mut ancestor = document.get_node(id).and_then(|node| node.parent);
    while let Some(current) = ancestor {
        if current == form_id {
            return true;
        }
        ancestor = document.get_node(current).and_then(|node| node.parent);
    }
    false
}

#[op2(fast)]
fn op_console_log(state: &mut OpState, #[string] level: String, #[string] message: String) {
    state.borrow_mut::<ConsoleBuffer>().push(&level, &message);
}

#[op2(fast)]
#[smi]
fn op_dom_root_element(state: &mut OpState, #[smi] which: i32) -> i32 {
    let node_id = {
        let document = state.borrow::<SharedDocument>().borrow();
        match which {
            0 => document.try_root_element().map(|node| node.id),
            1 => document.find_head_node().map(|node| node.id),
            2 => document.find_body_node().map(|node| node.id),
            _ => None,
        }
    };
    node_id.map_or(-1, |id| register_node(state, id))
}

#[op2(fast)]
#[smi]
fn op_dom_query(state: &mut OpState, #[smi] scope_handle: i32, #[string] selector: String) -> i32 {
    let scope_node = if scope_handle > 0 {
        let Some(id) = live_node_for(state, scope_handle) else {
            return -1;
        };
        Some(id)
    } else {
        None
    };
    let node_id = {
        let document = state.borrow::<SharedDocument>().borrow();
        if let Some(root) = scope_node {
            document
                .query_selector_all_in(root, &selector)
                .ok()
                .and_then(|nodes| nodes.into_iter().next())
        } else {
            document.query_selector(&selector).ok().flatten()
        }
    };
    node_id.map_or(-1, |id| register_node(state, id))
}

#[op2]
#[serde]
fn op_dom_query_all(
    state: &mut OpState,
    #[smi] scope_handle: i32,
    #[string] selector: String,
) -> Vec<i32> {
    let scope_node = if scope_handle > 0 {
        let Some(id) = live_node_for(state, scope_handle) else {
            return Vec::new();
        };
        Some(id)
    } else {
        None
    };
    let node_ids: Vec<NodeId> = {
        let document = state.borrow::<SharedDocument>().borrow();
        if let Some(root) = scope_node {
            document
                .query_selector_all_in(root, &selector)
                .map(|nodes| nodes.into_iter().collect())
                .unwrap_or_default()
        } else {
            document
                .query_selector_all(&selector)
                .map(|nodes| nodes.into_iter().collect())
                .unwrap_or_default()
        }
    };
    node_ids
        .into_iter()
        .map(|id| register_node(state, id))
        .filter(|&handle| handle > 0)
        .collect()
}

#[op2(fast)]
#[smi]
fn op_dom_get_element_by_id(state: &mut OpState, #[string] id: String) -> i32 {
    let node_id = state
        .borrow::<SharedDocument>()
        .borrow()
        .get_element_by_id(&id);
    node_id.map_or(-1, |id| register_node(state, id))
}

#[op2(fast)]
#[smi]
fn op_dom_create_element(state: &mut OpState, #[string] name: String) -> i32 {
    if !is_valid_html_name(&name) {
        return -2;
    }
    let name = name.to_ascii_lowercase();
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    let id = {
        let mut document = shared.borrow_mut();
        let mut mutator = document.mutate();
        mutator.create_element(
            QualName::new(None, ns!(html), LocalName::from(name)),
            Vec::<Attribute>::new(),
        )
    };
    mark_dom_dirty(state);
    register_node(state, id)
}

#[op2]
#[string]
fn op_dom_tag_name(state: &mut OpState, #[smi] raw_id: i32) -> String {
    let Some(id) = live_node_for(state, raw_id) else {
        return String::new();
    };
    let document = state.borrow::<SharedDocument>().borrow();
    document
        .get_node(id)
        .and_then(|node| node.element_data())
        .map(|el| el.name.local.to_string().to_ascii_uppercase())
        .unwrap_or_default()
}

#[op2]
#[string]
fn op_dom_get_attr(state: &mut OpState, #[smi] raw_id: i32, #[string] name: String) -> Option<String> {
    let id = live_node_for(state, raw_id)?;
    let attr_name = LocalName::from(name.to_ascii_lowercase());
    let document = state.borrow::<SharedDocument>().borrow();
    document
        .get_node(id)
        .and_then(|node| node.element_data())
        .and_then(|el| el.attr(attr_name))
        .map(str::to_owned)
}

#[op2(fast)]
fn op_dom_has_attr(state: &mut OpState, #[smi] raw_id: i32, #[string] name: String) -> bool {
    let Some(id) = live_node_for(state, raw_id) else {
        return false;
    };
    let attr_name = LocalName::from(name.to_ascii_lowercase());
    let document = state.borrow::<SharedDocument>().borrow();
    document
        .get_node(id)
        .and_then(|node| node.element_data())
        .is_some_and(|el| el.has_attr(attr_name))
}

#[op2(fast)]
#[smi]
fn op_dom_set_attr(
    state: &mut OpState,
    #[smi] raw_id: i32,
    #[string] name: String,
    #[string] value: String,
) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    if !is_valid_html_name(&name) {
        return 2;
    }
    let attr_name = LocalName::from(name.to_ascii_lowercase());
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        if !document.get_node(id).is_some_and(|node| node.is_element()) {
            return 1;
        }
        document
            .mutate()
            .set_attribute(id, QualName::new(None, ns!(), attr_name), &value);
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_remove_attr(state: &mut OpState, #[smi] raw_id: i32, #[string] name: String) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let attr_name = LocalName::from(name.to_ascii_lowercase());
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        if !document.get_node(id).is_some_and(|node| node.is_element()) {
            return 1;
        }
        document
            .mutate()
            .clear_attribute(id, QualName::new(None, ns!(), attr_name));
    }
    mark_dom_dirty(state);
    0
}

#[op2]
#[string]
fn op_dom_text_content(state: &mut OpState, #[smi] raw_id: i32) -> String {
    let Some(id) = live_node_for(state, raw_id) else {
        return String::new();
    };
    let document = state.borrow::<SharedDocument>().borrow();
    document
        .get_node(id)
        .map(|node| node.text_content())
        .unwrap_or_default()
}

#[op2(fast)]
#[smi]
fn op_dom_set_text(state: &mut OpState, #[smi] raw_id: i32, #[string] value: String) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        let is_text = document
            .get_node(id)
            .is_some_and(|node| node.is_text_node());
        let mut mutator = document.mutate();
        if is_text {
            mutator.set_node_text(id, &value);
        } else {
            mutator.remove_and_drop_all_children(id);
            let text = mutator.create_text_node(&value);
            mutator.append_children(id, &[text]);
        }
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_append_node(
    state: &mut OpState,
    #[smi] parent_handle: i32,
    #[smi] child_handle: i32,
) -> i32 {
    let (Some(parent), Some(child)) = (
        live_node_for(state, parent_handle),
        live_node_for(state, child_handle),
    ) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        let Some(parent_node) = document.get_node(parent) else {
            return 1;
        };
        let Some(child_node) = document.get_node(child) else {
            return 1;
        };
        if !parent_node.is_element() || !child_node.is_element() {
            return 3;
        }
        let mut ancestor = Some(parent);
        while let Some(id) = ancestor {
            if id == child {
                return 2;
            }
            ancestor = document.get_node(id).and_then(|node| node.parent);
        }
        document.mutate().append_children(parent, &[child]);
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_append_text(
    state: &mut OpState,
    #[smi] parent_handle: i32,
    #[string] value: String,
) -> i32 {
    let Some(parent) = live_node_for(state, parent_handle) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        if !document
            .get_node(parent)
            .is_some_and(|node| node.is_element())
        {
            return 3;
        }
        let mut mutator = document.mutate();
        let text = mutator.create_text_node(&value);
        mutator.append_children(parent, &[text]);
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_remove_node(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        if document.get_node(id).and_then(|node| node.parent).is_some() {
            document.mutate().remove_node(id);
        }
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_parent(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return -1;
    };
    let parent = {
        let document = state.borrow::<SharedDocument>().borrow();
        let mut current = document.get_node(id).and_then(|node| node.parent);
        let mut element_parent = None;
        while let Some(parent_id) = current {
            let Some(node) = document.get_node(parent_id) else {
                break;
            };
            if node.is_element() {
                element_parent = Some(parent_id);
                break;
            }
            current = node.parent;
        }
        element_parent
    };
    parent.map_or(-1, |id| register_node(state, id))
}

#[op2]
#[serde]
fn op_dom_children(state: &mut OpState, #[smi] raw_id: i32) -> Vec<i32> {
    let Some(id) = live_node_for(state, raw_id) else {
        return Vec::new();
    };
    let child_ids: Vec<NodeId> = {
        let document = state.borrow::<SharedDocument>().borrow();
        document
            .get_node(id)
            .map(|node| {
                node.children
                    .iter()
                    .copied()
                    .filter(|child_id| {
                        document
                            .get_node(*child_id)
                            .is_some_and(|child| child.is_element())
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    child_ids
        .into_iter()
        .map(|cid| register_node(state, cid))
        .filter(|&handle| handle > 0)
        .collect()
}

#[op2]
#[string]
fn op_dom_get_title(state: &mut OpState) -> String {
    let document = state.borrow::<SharedDocument>().borrow();
    document
        .query_selector("title")
        .ok()
        .flatten()
        .and_then(|id| document.get_node(id))
        .map(|node| node.text_content())
        .unwrap_or_default()
}

#[op2(fast)]
fn op_dom_set_title(state: &mut OpState, #[string] value: String) {
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        if let Some(title_id) = document.query_selector("title").ok().flatten() {
            let mut mutator = document.mutate();
            mutator.remove_and_drop_all_children(title_id);
            let text = mutator.create_text_node(&value);
            mutator.append_children(title_id, &[text]);
        } else if let Some(head_id) = document.find_head_node().map(|node| node.id) {
            let mut mutator = document.mutate();
            let title_id = mutator.create_element(
                QualName::new(None, ns!(html), LocalName::from("title")),
                Vec::<Attribute>::new(),
            );
            let text = mutator.create_text_node(&value);
            mutator.append_children(title_id, &[text]);
            mutator.append_children(head_id, &[title_id]);
        }
    }
    mark_dom_dirty(state);
}

#[op2]
#[string]
fn op_dom_get_value(state: &mut OpState, #[smi] raw_id: i32) -> String {
    let Some(id) = live_node_for(state, raw_id) else {
        return String::new();
    };
    let document = state.borrow::<SharedDocument>().borrow();
    let Some(element) = document.get_node(id).and_then(|node| node.element_data()) else {
        return String::new();
    };
    if let Some(text_input) = element.text_input_data() {
        return text_input.editor.raw_text().to_owned();
    }
    match element.name.local.as_ref() {
        "select" => crate::forms::select_value(&document, id),
        "textarea" => crate::forms::text_control_value(&document, id),
        "input" => element
            .attr(blitz_dom::local_name!(value))
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if matches!(
                    element.attr(blitz_dom::local_name!(type)),
                    Some("checkbox" | "radio")
                ) {
                    "on".to_owned()
                } else {
                    String::new()
                }
            }),
        "button" => element
            .attr(blitz_dom::local_name!(value))
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

#[op2(fast)]
#[smi]
fn op_dom_set_value(state: &mut OpState, #[smi] raw_id: i32, #[string] value: String) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    let status = {
        let mut document = shared.borrow_mut();
        let Some(element) = document.get_node(id).and_then(|node| node.element_data()) else {
            return 2;
        };
        let tag = element.name.local.to_string();
        let has_text_editor = element.text_input_data().is_some();
        match tag.as_str() {
            "select" => {
                crate::forms::set_select_value(&mut document, id, &value);
                0
            }
            "input" | "textarea" if has_text_editor => {
                crate::forms::set_text_control_value(&mut document, id, &value);
                0
            }
            "textarea" => {
                crate::forms::set_text_control_value(&mut document, id, &value);
                0
            }
            "input" | "button" => {
                document.mutate().set_attribute(
                    id,
                    QualName::new(None, ns!(), LocalName::from("value")),
                    &value,
                );
                0
            }
            _ => 2,
        }
    };
    if status == 0 {
        mark_dom_dirty(state);
    }
    status
}

#[op2(fast)]
#[smi]
fn op_dom_get_disabled(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return -1;
    };
    let document = state.borrow::<SharedDocument>().borrow();
    document
        .get_node(id)
        .and_then(|node| node.element_data())
        .map_or(0, |element| {
            i32::from(
                element.can_be_disabled() && element.has_attr(blitz_dom::local_name!(disabled)),
            )
        })
}

#[op2(fast)]
#[smi]
fn op_dom_set_disabled(state: &mut OpState, #[smi] raw_id: i32, disabled: bool) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        let Some(element) = document.get_node(id).and_then(|node| node.element_data()) else {
            return 2;
        };
        if !element.can_be_disabled() {
            return 2;
        }
        let has_disabled = element.has_attr(blitz_dom::local_name!(disabled));
        if disabled && !has_disabled {
            document.mutate().set_attribute(
                id,
                QualName::new(None, ns!(), LocalName::from("disabled")),
                "",
            );
        } else if !disabled && has_disabled {
            document
                .mutate()
                .clear_attribute(id, QualName::new(None, ns!(), LocalName::from("disabled")));
        }
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_focus(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        let can_focus = document.get_node(id).is_some_and(|node| {
            node.is_focussable()
                && !node
                    .element_data()
                    .is_some_and(|element| element.has_attr(blitz_dom::local_name!(disabled)))
        });
        if can_focus {
            document.set_focus_to(id);
        }
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_active_element(state: &mut OpState) -> i32 {
    let id = {
        let document = state.borrow::<SharedDocument>().borrow();
        document
            .get_focussed_node_id()
            .filter(|id| {
                document
                    .get_node(*id)
                    .is_some_and(|node| node.is_focussed())
            })
            .or_else(|| document.find_body_node().map(|node| node.id))
            .or_else(|| document.get_focussed_node_id())
    };
    id.map_or(-1, |id| register_node(state, id))
}

#[op2(fast)]
#[smi]
fn op_dom_validate_request_submit(
    state: &mut OpState,
    #[smi] form_handle: i32,
    #[smi] submitter_handle: i32,
) -> i32 {
    let Some(form_id) = live_node_for(state, form_handle) else {
        return 1;
    };
    let submitter_id = if submitter_handle == -1 {
        None
    } else if submitter_handle < 0 {
        return 3;
    } else {
        let Some(id) = live_node_for(state, submitter_handle) else {
            return 1;
        };
        Some(id)
    };
    let document = state.borrow::<SharedDocument>().borrow();
    if !is_form_element(&document, form_id) {
        return 2;
    }
    if let Some(submitter_id) = submitter_id {
        if !is_submit_control(&document, submitter_id) {
            return 3;
        }
        if !has_ancestor_form(&document, submitter_id, form_id) {
            return 4;
        }
    }
    0
}

#[op2(fast)]
#[smi]
fn op_dom_get_checked(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 0;
    };
    let document = state.borrow::<SharedDocument>().borrow();
    i32::from(crate::forms::checkbox_checked(&document, id))
}

#[op2(fast)]
#[smi]
fn op_dom_set_checked(state: &mut OpState, #[smi] raw_id: i32, #[smi] checked: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        match crate::forms::classify_control(&document, id) {
            Some(crate::forms::ControlKind::Radio) if checked != 0 => {
                crate::forms::select_radio(&mut document, id);
            }
            Some(crate::forms::ControlKind::Checkbox | crate::forms::ControlKind::Radio) => {
                let is_checked = checked != 0;
                if document
                    .get_node(id)
                    .and_then(|n| n.element_data())
                    .and_then(|e| e.checkbox_input_checked())
                    .is_some()
                {
                    document.set_checkbox_checked(id, is_checked);
                } else if is_checked {
                    document.mutate().set_attribute(
                        id,
                        QualName::new(None, ns!(), blitz_dom::local_name!(checked)),
                        "",
                    );
                } else {
                    document.mutate().clear_attribute(
                        id,
                        QualName::new(None, ns!(), blitz_dom::local_name!(checked)),
                    );
                }
            }
            _ => return 2,
        }
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_get_selected_index(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return -1;
    };
    let document = state.borrow::<SharedDocument>().borrow();
    crate::forms::select_selected_index(&document, id)
        .map(|idx| idx as i32)
        .unwrap_or(-1)
}

#[op2(fast)]
#[smi]
fn op_dom_set_selected_index(state: &mut OpState, #[smi] raw_id: i32, #[smi] index: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    if index < 0 {
        return 0;
    }
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    let changed = {
        let mut document = shared.borrow_mut();
        crate::forms::set_select_index(&mut document, id, index as usize)
    };
    if changed {
        mark_dom_dirty(state);
    }
    0
}

#[op2(fast)]
#[smi]
fn op_dom_get_readonly(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 0;
    };
    let document = state.borrow::<SharedDocument>().borrow();
    i32::from(
        document
            .get_node(id)
            .and_then(|n| n.element_data())
            .is_some_and(|e| e.has_attr(blitz_dom::local_name!("readonly"))),
    )
}

#[op2(fast)]
#[smi]
fn op_dom_set_readonly(state: &mut OpState, #[smi] raw_id: i32, #[smi] readonly: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        let attr = QualName::new(None, ns!(), blitz_dom::local_name!("readonly"));
        if readonly != 0 {
            document.mutate().set_attribute(id, attr, "");
        } else {
            document.mutate().clear_attribute(id, attr);
        }
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_blur(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        if document.get_focussed_node_id() == Some(id) {
            document.clear_focus();
        }
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_form_reset(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    let did_reset = {
        let mut document = shared.borrow_mut();
        crate::forms::reset_form(&mut document, id)
    };
    if did_reset {
        mark_dom_dirty(state);
        0
    } else {
        2
    }
}

#[op2(fast)]
#[smi]
fn op_dom_dialog_show(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        crate::forms::show_dialog(&mut document, id);
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_dialog_close(state: &mut OpState, #[smi] raw_id: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 1;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    {
        let mut document = shared.borrow_mut();
        crate::forms::close_dialog(&mut document, id);
    }
    mark_dom_dirty(state);
    0
}

#[op2(fast)]
#[smi]
fn op_dom_popover_action(state: &mut OpState, #[smi] raw_id: i32, #[smi] action: i32) -> i32 {
    let Some(id) = live_node_for(state, raw_id) else {
        return 0;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
    let open = {
        let mut document = shared.borrow_mut();
        match action {
            0 => {
                crate::forms::set_popover_open(&mut document, id, true);
                true
            }
            1 => {
                crate::forms::set_popover_open(&mut document, id, false);
                false
            }
            _ => crate::forms::toggle_popover(&mut document, id),
        }
    };
    mark_dom_dirty(state);
    i32::from(open)
}

pub(crate) const DOM_OPS: &[OpDecl] = &[
    op_console_log(),
    op_dom_root_element(),
    op_dom_query(),
    op_dom_query_all(),
    op_dom_get_element_by_id(),
    op_dom_create_element(),
    op_dom_tag_name(),
    op_dom_get_attr(),
    op_dom_has_attr(),
    op_dom_set_attr(),
    op_dom_remove_attr(),
    op_dom_text_content(),
    op_dom_set_text(),
    op_dom_append_node(),
    op_dom_append_text(),
    op_dom_remove_node(),
    op_dom_parent(),
    op_dom_children(),
    op_dom_get_title(),
    op_dom_set_title(),
    op_dom_get_value(),
    op_dom_set_value(),
    op_dom_get_disabled(),
    op_dom_set_disabled(),
    op_dom_focus(),
    op_dom_active_element(),
    op_dom_validate_request_submit(),
    op_dom_get_checked(),
    op_dom_set_checked(),
    op_dom_get_selected_index(),
    op_dom_set_selected_index(),
    op_dom_get_readonly(),
    op_dom_set_readonly(),
    op_dom_blur(),
    op_dom_form_reset(),
    op_dom_dialog_show(),
    op_dom_dialog_close(),
    op_dom_popover_action(),
];
