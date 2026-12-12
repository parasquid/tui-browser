use blitz_dom::traversal::TreeTraverser;
use blitz_dom::{BaseDocument, QualName, local_name, ns};
use blitz_traits::net::Url;
use blitz_traits::node_id::NodeId;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::HashMap;

pub const POPOVER_OPEN_ATTR: &str = "data-blitz-popover-open";
pub const OPTION_SELECTED_ATTR: &str = "data-blitz-selected";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    Submit,
    Reset,
    Button,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlKind {
    TextInput {
        multiline: bool,
        password: bool,
        readonly: bool,
    },
    Checkbox,
    Radio,
    Select,
    Button(ButtonKind),
    Label,
    Summary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectOption {
    pub node_id: NodeId,
    pub value: String,
    pub label: String,
    pub disabled: bool,
    pub selected: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormMethod {
    Get,
    Post,
    Dialog,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormEnctype {
    FormUrlEncoded,
    TextPlain,
    MultipartFormData,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormSubmission {
    pub action: Url,
    pub method: FormMethod,
    pub enctype: FormEnctype,
    pub body: Option<Vec<u8>>,
}

impl FormSubmission {
    pub fn content_type_header(&self) -> String {
        match self.enctype {
            FormEnctype::FormUrlEncoded => {
                "application/x-www-form-urlencoded; charset=utf-8".into()
            }
            FormEnctype::TextPlain => "text/plain; charset=utf-8".into(),
            FormEnctype::MultipartFormData => {
                format!("multipart/form-data; boundary={MULTIPART_BOUNDARY}")
            }
        }
    }
}

const MULTIPART_BOUNDARY: &str = "----blitz-tui-boundary-7f3a9d21";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidationFailure {
    pub control_id: NodeId,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextEditOutcome {
    Unchanged,
    Edited,
    SubmitRequested,
    ReadOnlyBlocked,
    BlurRequested,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectPopupState {
    pub select_id: NodeId,
    pub highlighted_index: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FormRenderOverlay {
    pub focused_text: Option<(NodeId, usize, bool)>,
    pub open_select: Option<(NodeId, usize)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OverlayTrigger {
    overlay_id: NodeId,
    trigger_id: Option<NodeId>,
    is_dialog: bool,
}

#[derive(Default, Debug)]
pub struct FormInteractionState {
    focused_text: Option<NodeId>,
    dirty_text: HashMap<NodeId, bool>,
    select_popup: Option<SelectPopupState>,
    overlay_stack: Vec<OverlayTrigger>,
}

impl FormInteractionState {
    pub fn reset(&mut self) {
        self.focused_text = None;
        self.dirty_text.clear();
        self.select_popup = None;
        self.overlay_stack.clear();
    }

    pub fn focused_text(&self) -> Option<NodeId> {
        self.focused_text
    }

    pub fn set_focused_text(&mut self, id: Option<NodeId>) {
        self.focused_text = id;
    }

    pub fn is_text_dirty(&self, id: NodeId) -> bool {
        self.dirty_text.get(&id).copied().unwrap_or(false)
    }

    pub fn mark_text_dirty(&mut self, id: NodeId) {
        self.dirty_text.insert(id, true);
    }

    pub fn take_text_dirty(&mut self, id: NodeId) -> bool {
        self.dirty_text.remove(&id).unwrap_or(false)
    }

    pub fn open_select_id(&self) -> Option<NodeId> {
        self.select_popup.map(|popup| popup.select_id)
    }

    pub fn select_popup(&self) -> Option<SelectPopupState> {
        self.select_popup
    }

    pub fn open_select(&mut self, doc: &BaseDocument, select_id: NodeId) {
        let initial = select_selected_index(doc, select_id).unwrap_or(0);
        self.select_popup = Some(SelectPopupState {
            select_id,
            highlighted_index: initial,
        });
    }

    pub fn close_select(&mut self) -> Option<NodeId> {
        self.select_popup.take().map(|p| p.select_id)
    }

    /// Move the active `<select>` popup highlight by `delta`, wrapping around non-disabled options.
    pub fn step_select(&mut self, doc: &BaseDocument, delta: isize) -> bool {
        let Some(popup) = self.select_popup.as_mut() else {
            return false;
        };
        let options = select_options(doc, popup.select_id);
        let Some(next_idx) = next_enabled_option_index(&options, Some(popup.highlighted_index), delta)
        else {
            return false;
        };
        let changed = popup.highlighted_index != next_idx;
        popup.highlighted_index = next_idx;
        changed
    }

    pub fn push_overlay_trigger(
        &mut self,
        overlay_id: NodeId,
        trigger_id: Option<NodeId>,
        is_dialog: bool,
    ) {
        self.overlay_stack
            .retain(|entry| entry.overlay_id != overlay_id);
        self.overlay_stack.push(OverlayTrigger {
            overlay_id,
            trigger_id,
            is_dialog,
        });
    }

    pub fn remove_overlay(&mut self, overlay_id: NodeId) -> Option<Option<NodeId>> {
        let pos = self
            .overlay_stack
            .iter()
            .rposition(|entry| entry.overlay_id == overlay_id)?;
        Some(self.overlay_stack.remove(pos).trigger_id)
    }

    /// Return the topmost currently open `<dialog>` or `[popover]` overlay, along with its recorded trigger.
    pub fn top_open_overlay(&self, doc: &BaseDocument) -> Option<(NodeId, Option<NodeId>, bool)> {
        for entry in self.overlay_stack.iter().rev() {
            let is_open = if entry.is_dialog {
                is_dialog_open(doc, entry.overlay_id)
            } else {
                is_popover_open(doc, entry.overlay_id)
            };
            if is_open {
                return Some((entry.overlay_id, entry.trigger_id, entry.is_dialog));
            }
        }
        // Fallback: if a dialog/popover was opened via HTML `open` attr or JS without trigger tracking,
        // pick the last open overlay in document tree order.
        let mut fallback = None;
        for id in TreeTraverser::new(doc) {
            let Some(el) = doc.get_node(id).and_then(|n| n.element_data()) else {
                continue;
            };
            if el.name.local == local_name!("dialog") && is_dialog_open(doc, id) {
                fallback = Some((id, None, true));
            } else if el.has_attr(local_name!("popover")) && is_popover_open(doc, id) {
                fallback = Some((id, None, false));
            }
        }
        fallback
    }

    /// Build the transient rendering state for the focused text caret and open `<select>` popup.
    pub fn render_overlay(&self, doc: &BaseDocument) -> FormRenderOverlay {
        let focused_text = self
            .focused_text
            .filter(|id| doc.get_focussed_node_id() == Some(*id))
            .and_then(|id| match classify_control(doc, id) {
                Some(ControlKind::TextInput { readonly, .. }) => {
                    Some((id, text_cursor_byte_index(doc, id), readonly))
                }
                _ => None,
            });
        let open_select = self
            .select_popup
            .filter(|p| classify_control(doc, p.select_id) == Some(ControlKind::Select))
            .map(|p| (p.select_id, p.highlighted_index));
        FormRenderOverlay {
            focused_text,
            open_select,
        }
    }
}

fn attr_qual(name: &str) -> QualName {
    QualName::new(None, ns!(), blitz_dom::LocalName::from(name))
}

fn collect_descendants(doc: &BaseDocument, root: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack = doc
        .get_node(root)
        .map(|n| n.children.iter().copied().rev().collect::<Vec<_>>())
        .unwrap_or_default();
    while let Some(id) = stack.pop() {
        out.push(id);
        if let Some(node) = doc.get_node(id) {
            for &child in node.children.iter().rev() {
                stack.push(child);
            }
        }
    }
    out
}

fn normalize_input_type(raw: Option<&str>) -> Option<String> {
    raw.map(|v| v.trim().to_ascii_lowercase())
}

fn is_non_text_input_type(ty: &str) -> bool {
    matches!(
        ty,
        "hidden" | "checkbox" | "radio" | "submit" | "reset" | "button" | "image" | "file"
    )
}

fn is_labelable(doc: &BaseDocument, node_id: NodeId) -> bool {
    let Some(el) = doc.get_node(node_id).and_then(|n| n.element_data()) else {
        return false;
    };
    match el.name.local.as_ref() {
        "textarea" | "select" | "button" => true,
        "input" => normalize_input_type(el.attr(local_name!("type"))).as_deref() != Some("hidden"),
        _ => false,
    }
}

fn is_form_submittable_control(doc: &BaseDocument, node_id: NodeId) -> bool {
    let Some(el) = doc.get_node(node_id).and_then(|n| n.element_data()) else {
        return false;
    };
    matches!(
        el.name.local.as_ref(),
        "input" | "textarea" | "select" | "button"
    )
}

fn is_in_datalist(doc: &BaseDocument, mut node_id: NodeId) -> bool {
    while let Some(parent_id) = doc.get_node(node_id).and_then(|n| n.parent) {
        if doc
            .get_node(parent_id)
            .and_then(|n| n.element_data())
            .is_some_and(|e| e.name.local == local_name!("datalist"))
        {
            return true;
        }
        node_id = parent_id;
    }
    false
}

/// Classify a DOM node if it represents an interactive form control or label/summary trigger.
pub fn classify_control(doc: &BaseDocument, node_id: NodeId) -> Option<ControlKind> {
    let el = doc.get_node(node_id)?.element_data()?;
    match el.name.local.as_ref() {
        "textarea" => Some(ControlKind::TextInput {
            multiline: true,
            password: false,
            readonly: el.has_attr(local_name!("readonly")),
        }),
        "input" => {
            let readonly = el.has_attr(local_name!("readonly"));
            match normalize_input_type(el.attr(local_name!("type"))).as_deref() {
                Some("hidden") | Some("file") => None,
                Some("checkbox") => Some(ControlKind::Checkbox),
                Some("radio") => Some(ControlKind::Radio),
                Some("submit") => Some(ControlKind::Button(ButtonKind::Submit)),
                Some("reset") => Some(ControlKind::Button(ButtonKind::Reset)),
                Some("button") | Some("image") => Some(ControlKind::Button(ButtonKind::Button)),
                Some("password") => Some(ControlKind::TextInput {
                    multiline: false,
                    password: true,
                    readonly,
                }),
                _ => Some(ControlKind::TextInput {
                    multiline: false,
                    password: false,
                    readonly,
                }),
            }
        }
        "select" => Some(ControlKind::Select),
        "button" => {
            let kind = match normalize_input_type(el.attr(local_name!("type"))).as_deref() {
                Some("reset") => ButtonKind::Reset,
                Some("button") => ButtonKind::Button,
                _ => ButtonKind::Submit,
            };
            Some(ControlKind::Button(kind))
        }
        "label" => Some(ControlKind::Label),
        "summary" => Some(ControlKind::Summary),
        _ => None,
    }
}

/// Return whether a control is disabled directly or via a disabled `<fieldset>` ancestor
/// (respecting the first `<legend>` child exception).
pub fn is_control_disabled(doc: &BaseDocument, node_id: NodeId) -> bool {
    let Some(el) = doc.get_node(node_id).and_then(|n| n.element_data()) else {
        return false;
    };
    if el.has_attr(local_name!("disabled")) {
        return true;
    }
    let mut child = node_id;
    while let Some(parent_id) = doc.get_node(child).and_then(|n| n.parent) {
        if let Some(parent_node) = doc.get_node(parent_id)
            && let Some(parent_el) = parent_node.element_data()
            && parent_el.name.local == local_name!("fieldset")
            && parent_el.has_attr(local_name!("disabled"))
        {
            let first_legend = parent_node.children.iter().copied().find(|cid| {
                doc.get_node(*cid)
                    .and_then(|n| n.element_data())
                    .is_some_and(|e| e.name.local == local_name!("legend"))
            });
            if first_legend != Some(child) {
                return true;
            }
        }
        child = parent_id;
    }
    false
}

/// Resolve the owning `<form>` element for a control via `form="..."` or nearest `<form>` ancestor.
pub fn form_owner_for(doc: &BaseDocument, control_id: NodeId) -> Option<NodeId> {
    let el = doc.get_node(control_id)?.element_data()?;
    if let Some(form_attr) = el.attr(local_name!("form")) {
        if form_attr.is_empty() {
            return None;
        }
        return doc.get_element_by_id(form_attr).filter(|&fid| {
            doc.get_node(fid)
                .and_then(|n| n.element_data())
                .is_some_and(|e| e.name.local == local_name!("form"))
        });
    }
    let mut curr = doc.get_node(control_id).and_then(|n| n.parent);
    while let Some(id) = curr {
        if doc
            .get_node(id)
            .and_then(|n| n.element_data())
            .is_some_and(|e| e.name.local == local_name!("form"))
        {
            return Some(id);
        }
        curr = doc.get_node(id).and_then(|n| n.parent);
    }
    None
}

/// Resolve the target form control associated with a `<label>` via `for` or first labelable descendant.
pub fn label_target_for(doc: &BaseDocument, label_id: NodeId) -> Option<NodeId> {
    let el = doc.get_node(label_id)?.element_data()?;
    if el.name.local != local_name!("label") {
        return None;
    }
    if let Some(for_attr) = el.attr(local_name!("for")) {
        if for_attr.is_empty() {
            return None;
        }
        return doc
            .get_element_by_id(for_attr)
            .filter(|&target| is_labelable(doc, target));
    }
    collect_descendants(doc, label_id)
        .into_iter()
        .find(|&id| is_labelable(doc, id))
}

fn owned_form_controls(doc: &BaseDocument, form_id: NodeId) -> Vec<NodeId> {
    TreeTraverser::new(doc)
        .filter(|&id| {
            is_form_submittable_control(doc, id)
                && !is_in_datalist(doc, id)
                && form_owner_for(doc, id) == Some(form_id)
        })
        .collect()
}

/// Read the current text value of an `<input>` or `<textarea>` (falling back to DOM attribute/children).
pub fn text_control_value(doc: &BaseDocument, node_id: NodeId) -> String {
    let Some(node) = doc.get_node(node_id) else {
        return String::new();
    };
    let Some(el) = node.element_data() else {
        return String::new();
    };
    if let Some(ti) = el.text_input_data() {
        return ti.editor.raw_text().to_string();
    }
    if el.name.local == local_name!("textarea") {
        node.text_content()
    } else {
        el.attr(local_name!("value")).unwrap_or_default().to_string()
    }
}

/// Recompute a text control's internal scroll offset after its layout changes.
///
/// This preserves the editor selection while keeping its caret visible.
pub fn clamp_text_scroll_for_node(doc: &mut BaseDocument, node_id: NodeId) {
    let Some(node) = doc.get_node(node_id) else {
        return;
    };
    let layout = node.final_layout();
    if layout.size.width <= 0.0 || layout.size.height <= 0.0 {
        return;
    }
    let content_w = (layout.size.width
        - layout.padding.left
        - layout.padding.right
        - layout.border.left
        - layout.border.right)
        .max(1.0);
    let content_h = (layout.size.height
        - layout.padding.top
        - layout.padding.bottom
        - layout.border.top
        - layout.border.bottom)
        .max(1.0);
    if let Some(ti) = doc
        .get_node_mut(node_id)
        .and_then(|n| n.element_data_mut())
        .and_then(|e| e.text_input_data_mut())
    {
        ti.clamp_scroll_offset(content_w, content_h);
    }
}

/// Update the live text value of an `<input>` or `<textarea>`, preserving HTML default attributes when backed by an editor.
pub fn set_text_control_value(doc: &mut BaseDocument, node_id: NodeId, value: &str) {
    let (is_element, has_editor, is_textarea) = match doc.get_node(node_id) {
        Some(node) => match node.element_data() {
            Some(el) => (
                true,
                el.text_input_data().is_some(),
                el.name.local == local_name!("textarea"),
            ),
            None => (false, false, false),
        },
        None => (false, false, false),
    };
    if !is_element {
        return;
    }
    if has_editor {
        let end = value.len();
        doc.with_text_input(node_id, |mut driver| {
            driver.editor.set_text(value);
            driver.refresh_layout();
            driver.move_to_byte(end);
        });
        clamp_text_scroll_for_node(doc, node_id);
        if let Some(node) = doc.get_node_mut(node_id) {
            node.mark_ancestors_dirty();
        }
        return;
    }
    if is_textarea {
        let mut mutator = doc.mutate();
        mutator.remove_and_drop_all_children(node_id);
        let text_node = mutator.create_text_node(value);
        mutator.append_children(node_id, &[text_node]);
    } else {
        doc.mutate()
            .set_attribute(node_id, attr_qual("value"), value);
    }
}

/// Return the rendered text and whether it came from the control's placeholder.
pub fn text_control_display_value(
    doc: &BaseDocument,
    node_id: NodeId,
    password: bool,
) -> (String, bool) {
    let raw = text_control_value(doc, node_id);
    if !raw.is_empty() {
        let display = if password {
            "•".repeat(raw.chars().count())
        } else {
            raw
        };
        return (display, false);
    }
    let placeholder = doc
        .get_node(node_id)
        .and_then(|n| n.element_data())
        .and_then(|e| e.attr(local_name!("placeholder")))
        .unwrap_or_default()
        .to_string();
    let is_placeholder = !placeholder.is_empty();
    (placeholder, is_placeholder)
}

/// Return the current caret UTF-8 byte index within a text control.
pub fn text_cursor_byte_index(doc: &BaseDocument, node_id: NodeId) -> usize {
    if let Some(ti) = doc
        .get_node(node_id)
        .and_then(|n| n.element_data())
        .and_then(|e| e.text_input_data())
    {
        return ti
            .editor
            .raw_selection()
            .focus()
            .index()
            .min(ti.editor.raw_text().len());
    }
    text_control_value(doc, node_id).len()
}

fn floor_char_boundary(s: &str, idx: usize) -> usize {
    let mut clamped = idx.min(s.len());
    while clamped > 0 && !s.is_char_boundary(clamped) {
        clamped -= 1;
    }
    clamped
}

/// Move the caret of a text control to a valid UTF-8 byte offset.
pub fn set_text_cursor_byte_index(doc: &mut BaseDocument, node_id: NodeId, byte_index: usize) {
    let text = text_control_value(doc, node_id);
    let clamped = floor_char_boundary(&text, byte_index);
    doc.with_text_input(node_id, |mut driver| {
        driver.refresh_layout();
        driver.move_to_byte(clamped);
    });
    clamp_text_scroll_for_node(doc, node_id);
}

fn ensure_text_editor_initialized(doc: &mut BaseDocument, node_id: NodeId) -> bool {
    let Some(node) = doc.get_node(node_id) else {
        return false;
    };
    let Some(el) = node.element_data() else {
        return false;
    };
    if el.text_input_data().is_some() {
        return true;
    }
    false
}

/// Apply a keyboard event to a focused `<input>` or `<textarea>` control.
pub fn apply_text_key(
    doc: &mut BaseDocument,
    node_id: NodeId,
    key: KeyEvent,
    multiline: bool,
    readonly: bool,
) -> TextEditOutcome {
    match key.code {
        KeyCode::Esc => return TextEditOutcome::BlurRequested,
        KeyCode::Enter if !multiline => return TextEditOutcome::SubmitRequested,
        _ => {}
    }

    if !ensure_text_editor_initialized(doc, node_id) {
        return TextEditOutcome::Unchanged;
    }

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);

    // Navigation & selection work in both writable and readonly controls.
    let mut handled_nav = false;
    match key.code {
        KeyCode::Left => {
            handled_nav = true;
            doc.with_text_input(node_id, |mut driver| {
                driver.refresh_layout();
                if ctrl {
                    if shift {
                        driver.select_word_left();
                    } else {
                        driver.move_word_left();
                    }
                } else if shift {
                    driver.select_left();
                } else {
                    driver.move_left();
                }
            });
        }
        KeyCode::Right => {
            handled_nav = true;
            doc.with_text_input(node_id, |mut driver| {
                driver.refresh_layout();
                if ctrl {
                    if shift {
                        driver.select_word_right();
                    } else {
                        driver.move_word_right();
                    }
                } else if shift {
                    driver.select_right();
                } else {
                    driver.move_right();
                }
            });
        }
        KeyCode::Up => {
            handled_nav = true;
            doc.with_text_input(node_id, |mut driver| {
                driver.refresh_layout();
                if shift {
                    driver.select_up();
                } else {
                    driver.move_up();
                }
            });
        }
        KeyCode::Down => {
            handled_nav = true;
            doc.with_text_input(node_id, |mut driver| {
                driver.refresh_layout();
                if shift {
                    driver.select_down();
                } else {
                    driver.move_down();
                }
            });
        }
        KeyCode::Home => {
            handled_nav = true;
            doc.with_text_input(node_id, |mut driver| {
                driver.refresh_layout();
                if ctrl {
                    if shift {
                        driver.select_to_text_start();
                    } else {
                        driver.move_to_text_start();
                    }
                } else if shift {
                    driver.select_to_line_start();
                } else {
                    driver.move_to_line_start();
                }
            });
        }
        KeyCode::End => {
            handled_nav = true;
            doc.with_text_input(node_id, |mut driver| {
                driver.refresh_layout();
                if ctrl {
                    if shift {
                        driver.select_to_text_end();
                    } else {
                        driver.move_to_text_end();
                    }
                } else if shift {
                    driver.select_to_line_end();
                } else {
                    driver.move_to_line_end();
                }
            });
        }
        KeyCode::Char('a') | KeyCode::Char('A') if ctrl && !alt => {
            handled_nav = true;
            doc.with_text_input(node_id, |mut driver| {
                driver.refresh_layout();
                driver.select_all();
            });
        }
        KeyCode::Char('e') | KeyCode::Char('E') if ctrl && !alt => {
            handled_nav = true;
            doc.with_text_input(node_id, |mut driver| {
                driver.refresh_layout();
                driver.move_to_line_end();
            });
        }
        _ => {}
    }
    if handled_nav {
        clamp_text_scroll_for_node(doc, node_id);
        return TextEditOutcome::Unchanged;
    }

    let is_mutation = matches!(
        key.code,
        KeyCode::Backspace | KeyCode::Delete | KeyCode::Enter
    ) || matches!(key.code, KeyCode::Char(_) if !ctrl && !alt)
        || (ctrl && !alt && matches!(key.code, KeyCode::Char('w' | 'W' | 'u' | 'U' | 'k' | 'K')));

    if !is_mutation {
        return TextEditOutcome::Unchanged;
    }
    if readonly {
        return TextEditOutcome::ReadOnlyBlocked;
    }

    let before = text_control_value(doc, node_id);
    let max_chars = doc
        .get_node(node_id)
        .and_then(|n| n.element_data())
        .and_then(|e| e.attr(local_name!("maxlength")))
        .and_then(|v| v.trim().parse::<usize>().ok());

fn try_insert_within_maxlength<T: parley::Brush>(
    driver: &mut parley::PlainEditorDriver<'_, T>,
    max_chars: Option<usize>,
    s: &str,
) -> bool {
    if let Some(limit) = max_chars {
        let total_chars = driver.editor.raw_text().chars().count();
        let selected_chars = driver
            .editor
            .selected_text()
            .map(|sel| sel.chars().count())
            .unwrap_or(0);
        if total_chars.saturating_sub(selected_chars) + s.chars().count() > limit {
            return false;
        }
    }
    driver.insert_or_replace_selection(s);
    driver.refresh_layout();
    true
}
    let mut blocked_by_maxlength = false;
    doc.with_text_input(node_id, |mut driver| {
        driver.refresh_layout();
        match key.code {
            KeyCode::Enter if multiline => {
                if !try_insert_within_maxlength(&mut driver, max_chars, "\n") {
                    blocked_by_maxlength = true;
                }
            }
            KeyCode::Char(ch) if !ctrl && !alt => {
                let mut buf = [0u8; 4];
                let s = ch.encode_utf8(&mut buf);
                if !try_insert_within_maxlength(&mut driver, max_chars, s) {
                    blocked_by_maxlength = true;
                }
            }
            KeyCode::Backspace => {
                if ctrl {
                    driver.backdelete_word();
                } else {
                    driver.backdelete();
                }
                driver.refresh_layout();
            }
            KeyCode::Delete => {
                if ctrl {
                    driver.delete_word();
                } else {
                    driver.delete();
                }
                driver.refresh_layout();
            }
            KeyCode::Char('w') | KeyCode::Char('W') if ctrl => {
                driver.backdelete_word();
                driver.refresh_layout();
            }
            KeyCode::Char('u') | KeyCode::Char('U') if ctrl => {
                if driver.editor.raw_selection().is_collapsed() {
                    driver.select_to_line_start();
                }
                driver.delete_selection();
                driver.refresh_layout();
            }
            KeyCode::Char('k') | KeyCode::Char('K') if ctrl => {
                if driver.editor.raw_selection().is_collapsed() {
                    driver.select_to_line_end();
                }
                driver.delete_selection();
                driver.refresh_layout();
            }
            _ => {}
        }
    });

    if blocked_by_maxlength {
        return TextEditOutcome::Unchanged;
    }

    clamp_text_scroll_for_node(doc, node_id);
    let after = text_control_value(doc, node_id);
    if after != before {
        if let Some(node) = doc.get_node_mut(node_id) {
            node.mark_ancestors_dirty();
        }
        TextEditOutcome::Edited
    } else {
        TextEditOutcome::Unchanged
    }
}

/// Return whether a checkbox or radio input is currently checked.
pub fn checkbox_checked(doc: &BaseDocument, node_id: NodeId) -> bool {
    let Some(el) = doc.get_node(node_id).and_then(|n| n.element_data()) else {
        return false;
    };
    el.checkbox_input_checked()
        .unwrap_or_else(|| el.has_attr(local_name!("checked")))
}

/// Toggle a checkbox's checked state and return its new state.
pub fn toggle_checkbox(doc: &mut BaseDocument, checkbox_id: NodeId) -> bool {
    let next = !checkbox_checked(doc, checkbox_id);
    doc.set_checkbox_checked(checkbox_id, next);
    next
}

/// Select a radio button, clearing all other radios sharing its `name` and `<form>` owner.
pub fn select_radio(doc: &mut BaseDocument, radio_id: NodeId) {
    let Some(el) = doc.get_node(radio_id).and_then(|n| n.element_data()) else {
        return;
    };
    if el.name.local != local_name!("input")
        || normalize_input_type(el.attr(local_name!("type"))).as_deref() != Some("radio")
    {
        return;
    }
    let radio_name = el.attr(local_name!("name")).map(str::to_string);
    let owner = form_owner_for(doc, radio_id);
    if let Some(name) = radio_name.filter(|n| !n.is_empty()) {
        let siblings: Vec<NodeId> = TreeTraverser::new(doc)
            .filter(|&id| {
                id != radio_id
                    && doc
                        .get_node(id)
                        .and_then(|n| n.element_data())
                        .is_some_and(|e| {
                            e.name.local == local_name!("input")
                                && normalize_input_type(e.attr(local_name!("type"))).as_deref()
                                    == Some("radio")
                                && e.attr(local_name!("name")) == Some(name.as_str())
                        })
                    && form_owner_for(doc, id) == owner
            })
            .collect();
        for other_id in siblings {
            doc.set_checkbox_checked(other_id, false);
        }
    }
    doc.set_checkbox_checked(radio_id, true);
}

fn option_in_disabled_optgroup(doc: &BaseDocument, option_id: NodeId, select_id: NodeId) -> bool {
    let mut curr = doc.get_node(option_id).and_then(|n| n.parent);
    while let Some(id) = curr {
        if id == select_id {
            break;
        }
        if let Some(el) = doc.get_node(id).and_then(|n| n.element_data())
            && el.name.local == local_name!("optgroup")
            && el.has_attr(local_name!("disabled"))
        {
            return true;
        }
        curr = doc.get_node(id).and_then(|n| n.parent);
    }
    false
}

/// Collect all `<option>` entries under a `<select>` in tree order with disabled/selected metadata.
pub fn select_options(doc: &BaseDocument, select_id: NodeId) -> Vec<SelectOption> {
    let Some(sel_el) = doc.get_node(select_id).and_then(|n| n.element_data()) else {
        return Vec::new();
    };
    if sel_el.name.local != local_name!("select") {
        return Vec::new();
    }

    let mut raw_options = Vec::new();
    let mut has_runtime_selection = false;
    let mut selected_runtime_pos = None;
    let mut selected_html_pos = None;

    for id in collect_descendants(doc, select_id) {
        let Some(node) = doc.get_node(id) else {
            continue;
        };
        let Some(el) = node.element_data() else {
            continue;
        };
        if el.name.local != local_name!("option") {
            continue;
        }
        let disabled =
            el.has_attr(local_name!("disabled")) || option_in_disabled_optgroup(doc, id, select_id);
        let text_label = node
            .text_content()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let label = el
            .attr(local_name!("label"))
            .map(str::to_string)
            .unwrap_or_else(|| text_label.clone());
        let value = el
            .attr(local_name!("value"))
            .map(str::to_string)
            .unwrap_or_else(|| text_label.clone());
        let pos = raw_options.len();
        if let Some(runtime_flag) = el.attr(blitz_dom::LocalName::from(OPTION_SELECTED_ATTR)) {
            has_runtime_selection = true;
            if runtime_flag == "true" {
                selected_runtime_pos = Some(pos);
            }
        } else if el.has_attr(local_name!("selected")) {
            selected_html_pos = Some(pos);
        }
        raw_options.push(SelectOption {
            node_id: id,
            value,
            label,
            disabled,
            selected: false,
        });
    }

    if raw_options.is_empty() {
        return raw_options;
    }

    let active_pos = if has_runtime_selection {
        selected_runtime_pos
    } else {
        selected_html_pos
    }
    .or_else(|| raw_options.iter().position(|opt| !opt.disabled))
    .or(Some(0));

    if let Some(pos) = active_pos
        && let Some(opt) = raw_options.get_mut(pos)
    {
        opt.selected = true;
    }

    raw_options
}

/// Return the currently selected option index for a `<select>`.
pub fn select_selected_index(doc: &BaseDocument, select_id: NodeId) -> Option<usize> {
    select_options(doc, select_id)
        .iter()
        .position(|opt| opt.selected)
}

/// Return the current selected option value for a `<select>`.
pub fn select_value(doc: &BaseDocument, select_id: NodeId) -> String {
    let options = select_options(doc, select_id);
    options
        .iter()
        .find(|opt| opt.selected)
        .map(|opt| opt.value.clone())
        .unwrap_or_default()
}

/// Return the current selected option label for rendering a `<select>`.
pub fn select_display_label(doc: &BaseDocument, select_id: NodeId) -> String {
    let options = select_options(doc, select_id);
    options
        .iter()
        .find(|opt| opt.selected)
        .map(|opt| opt.label.clone())
        .unwrap_or_default()
}

/// Set the selected option index on a `<select>`, ignoring disabled or out-of-range options.
pub fn set_select_index(doc: &mut BaseDocument, select_id: NodeId, index: usize) -> bool {
    let options = select_options(doc, select_id);
    let Some(target) = options.get(index) else {
        return false;
    };
    if target.disabled {
        return false;
    }
    let selected_attr = attr_qual(OPTION_SELECTED_ATTR);
    for (idx, opt) in options.iter().enumerate() {
        let is_selected = idx == index;
        doc.mutate().set_attribute(
            opt.node_id,
            selected_attr.clone(),
            if is_selected { "true" } else { "false" },
        );
        doc.set_option_selected(opt.node_id, is_selected);
    }
    if let Some(node) = doc.get_node_mut(select_id) {
        node.mark_ancestors_dirty();
    }
    true
}

/// Select the first non-disabled `<option>` in `<select>` whose value matches `value`.
pub fn set_select_value(doc: &mut BaseDocument, select_id: NodeId, value: &str) -> bool {
    let options = select_options(doc, select_id);
    let Some(idx) = options
        .iter()
        .position(|opt| !opt.disabled && opt.value == value)
    else {
        return false;
    };
    set_select_index(doc, select_id, idx)
}

fn next_enabled_option_index(
    options: &[SelectOption],
    current: Option<usize>,
    delta: isize,
) -> Option<usize> {
    if options.is_empty() || !options.iter().any(|opt| !opt.disabled) {
        return None;
    }
    let len = options.len() as isize;
    if delta == 0 {
        if let Some(idx) = current
            && options.get(idx).is_some_and(|o| !o.disabled)
        {
            return Some(idx);
        }
        return options.iter().position(|o| !o.disabled);
    }
    let step = if delta > 0 { 1 } else { -1 };
    let steps = delta.unsigned_abs();
    let mut idx = current
        .unwrap_or_else(|| if step > 0 { options.len() - 1 } else { 0 })
        as isize;
    for _ in 0..steps {
        for _ in 0..options.len() {
            idx = (idx + step).rem_euclid(len);
            if !options[idx as usize].disabled {
                break;
            }
        }
    }
    Some(idx as usize)
}

/// Advance or rewind the active `<option>` of a `<select>`, skipping disabled entries.
pub fn cycle_select_option(doc: &mut BaseDocument, select_id: NodeId, delta: isize) -> bool {
    let options = select_options(doc, select_id);
    let current = options.iter().position(|opt| opt.selected);
    let Some(next_idx) = next_enabled_option_index(&options, current, delta) else {
        return false;
    };
    set_select_index(doc, select_id, next_idx)
}

fn is_node_hidden_for_focus(doc: &BaseDocument, node_id: NodeId) -> bool {
    let mut curr = Some(node_id);
    let mut prev_child = None;
    while let Some(id) = curr {
        let Some(node) = doc.get_node(id) else {
            return true;
        };
        if let Some(el) = node.element_data() {
            let display = doc.resolved_style_value(id, "display");
            let visibility = doc.resolved_style_value(id, "visibility");
            if display.eq_ignore_ascii_case("none")
                || visibility.eq_ignore_ascii_case("hidden")
                || visibility.eq_ignore_ascii_case("collapse")
            {
                return true;
            }
            if el.name.local == local_name!("dialog") && !is_dialog_open(doc, id) {
                return true;
            }
            if el.has_attr(local_name!("popover")) && !is_popover_open(doc, id) {
                return true;
            }
            if el.name.local == local_name!("details") && !el.has_attr(local_name!("open")) {
                let first_summary = node.children.iter().copied().find(|cid| {
                    doc.get_node(*cid)
                        .and_then(|n| n.element_data())
                        .is_some_and(|e| e.name.local == local_name!("summary"))
                });
                if prev_child.is_some() && first_summary != prev_child {
                    return true;
                }
            }
        }
        prev_child = Some(id);
        curr = node.parent;
    }
    false
}

fn is_element_focusable_target(doc: &BaseDocument, node_id: NodeId) -> bool {
    let Some(el) = doc.get_node(node_id).and_then(|n| n.element_data()) else {
        return false;
    };
    if is_control_disabled(doc, node_id) || is_node_hidden_for_focus(doc, node_id) {
        return false;
    }
    if let Some(ti) = el.attr(local_name!("tabindex"))
        && let Ok(parsed) = ti.trim().parse::<i32>()
    {
        if parsed < 0 {
            return false;
        }
        return true;
    }
    match el.name.local.as_ref() {
        "a" => el.has_attr(local_name!("href")),
        "button" | "select" | "textarea" | "summary" => true,
        "video" => el.has_attr(local_name!("controls")),
        "input" => normalize_input_type(el.attr(local_name!("type"))).as_deref() != Some("hidden"),
        _ => false,
    }
}

/// Move keyboard focus to the next or previous visible, enabled focusable element.
pub fn step_focus(doc: &mut BaseDocument, forward: bool) -> Option<NodeId> {
    let candidates: Vec<NodeId> = TreeTraverser::new(doc)
        .filter(|&id| is_element_focusable_target(doc, id))
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let current = doc.get_focussed_node_id();
    let target = match current.and_then(|id| candidates.iter().position(|&c| c == id)) {
        Some(pos) => {
            if forward {
                candidates[(pos + 1) % candidates.len()]
            } else {
                candidates[(pos + candidates.len() - 1) % candidates.len()]
            }
        }
        None => {
            if forward {
                candidates[0]
            } else {
                candidates[candidates.len() - 1]
            }
        }
    };
    doc.set_focus_to(target);
    Some(target)
}

fn is_valid_email(value: &str) -> bool {
    if value.is_empty() || value.contains(char::is_whitespace) {
        return false;
    }
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && domain.contains('.')
}

/// Validate all enabled, constrained controls owned by `form_id`.
pub fn validate_form(
    doc: &BaseDocument,
    form_id: NodeId,
    submitter_id: Option<NodeId>,
) -> Result<(), ValidationFailure> {
    let form_el = doc
        .get_node(form_id)
        .and_then(|n| n.element_data())
        .ok_or(ValidationFailure {
            control_id: form_id,
            message: "Form element not found".into(),
        })?;
    if form_el.has_attr(local_name!("novalidate")) {
        return Ok(());
    }
    if let Some(sub_id) = submitter_id
        && doc
            .get_node(sub_id)
            .and_then(|n| n.element_data())
            .is_some_and(|e| e.has_attr(local_name!("formnovalidate")))
    {
        return Ok(());
    }

    let controls = owned_form_controls(doc, form_id);
    for control_id in controls {
        if is_control_disabled(doc, control_id) {
            continue;
        }
        let Some(el) = doc.get_node(control_id).and_then(|n| n.element_data()) else {
            continue;
        };
        let tag: &str = el.name.local.as_ref();
        let required = el.has_attr(local_name!("required"));
        let readonly = el.has_attr(local_name!("readonly"));
        let input_type = normalize_input_type(el.attr(local_name!("type")));

        if tag == "input" && input_type.as_deref() == Some("hidden") {
            continue;
        }
        if tag == "button" {
            continue;
        }
        if tag == "select" {
            if required && select_value(doc, control_id).is_empty() {
                return Err(ValidationFailure {
                    control_id,
                    message: "Please select an item in the list".into(),
                });
            }
            continue;
        }
        if tag == "input" && input_type.as_deref() == Some("checkbox") {
            if required && !checkbox_checked(doc, control_id) {
                return Err(ValidationFailure {
                    control_id,
                    message: "Please check this box if you want to proceed".into(),
                });
            }
            continue;
        }
        if tag == "input" && input_type.as_deref() == Some("radio") {
            if required {
                let group_name = el.attr(local_name!("name")).unwrap_or_default();
                let any_checked = TreeTraverser::new(doc).any(|id| {
                    doc.get_node(id)
                        .and_then(|n| n.element_data())
                        .is_some_and(|other| {
                            other.name.local == local_name!("input")
                                && normalize_input_type(other.attr(local_name!("type"))).as_deref()
                                    == Some("radio")
                                && other.attr(local_name!("name")) == Some(group_name)
                        })
                        && form_owner_for(doc, id) == Some(form_id)
                        && !is_control_disabled(doc, id)
                        && checkbox_checked(doc, id)
                });
                if !any_checked {
                    return Err(ValidationFailure {
                        control_id,
                        message: "Please select one of these options".into(),
                    });
                }
            }
            continue;
        }

        if matches!(
            input_type.as_deref(),
            Some("submit" | "reset" | "button" | "image")
        ) {
            continue;
        }
        let val = text_control_value(doc, control_id);
        if required && !readonly && val.is_empty() {
            return Err(ValidationFailure {
                control_id,
                message: "Please fill out this field".into(),
            });
        }
        if val.is_empty() {
            continue;
        }
        if !readonly
            && let Some(min_len) = el
                .attr(local_name!("minlength"))
                .and_then(|v| v.trim().parse::<usize>().ok())
            && val.chars().count() < min_len
        {
            return Err(ValidationFailure {
                control_id,
                message: format!("Please lengthen this text to at least {min_len} characters"),
            });
        }
        if !readonly
            && let Some(max_len) = el
                .attr(local_name!("maxlength"))
                .and_then(|v| v.trim().parse::<usize>().ok())
            && val.chars().count() > max_len
        {
            return Err(ValidationFailure {
                control_id,
                message: format!("Please shorten this text to at most {max_len} characters"),
            });
        }
        if tag == "input" {
            match input_type.as_deref() {
                Some("email") if !is_valid_email(&val) => {
                    return Err(ValidationFailure {
                        control_id,
                        message: "Please enter an email address".into(),
                    });
                }
                Some("url") if Url::parse(val.trim()).is_err() => {
                    return Err(ValidationFailure {
                        control_id,
                        message: "Please enter a URL".into(),
                    });
                }
                Some("number") => {
                    let Ok(num) = val.trim().parse::<f64>() else {
                        return Err(ValidationFailure {
                            control_id,
                            message: "Please enter a number".into(),
                        });
                    };
                    if let Some(min) = el
                        .attr(local_name!("min"))
                        .and_then(|v| v.trim().parse::<f64>().ok())
                        && num < min
                    {
                        return Err(ValidationFailure {
                            control_id,
                            message: format!("Value must be greater than or equal to {min}"),
                        });
                    }
                    if let Some(max) = el
                        .attr(local_name!("max"))
                        .and_then(|v| v.trim().parse::<f64>().ok())
                        && num > max
                    {
                        return Err(ValidationFailure {
                            control_id,
                            message: format!("Value must be less than or equal to {max}"),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}

fn normalize_crlf(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            out.push_str("\r\n");
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
        } else if c == '\n' {
            out.push_str("\r\n");
        } else {
            out.push(c);
        }
    }
    out
}

fn serialize_urlencoded(entries: &[(String, String)]) -> Vec<u8> {
    let mut url = Url::parse("https://placeholder.invalid").expect("valid placeholder url");
    {
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        for (k, v) in entries {
            pairs.append_pair(k, v);
        }
    }
    url.query().unwrap_or_default().as_bytes().to_vec()
}

/// Construct a serialized GET, POST, or dialog submission payload for `form_id`.
pub fn build_form_submission(
    doc: &BaseDocument,
    form_id: NodeId,
    submitter_id: Option<NodeId>,
) -> anyhow::Result<FormSubmission> {
    let form_el = doc
        .get_node(form_id)
        .and_then(|n| n.element_data())
        .ok_or_else(|| anyhow::anyhow!("form element not found"))?;
    let submitter_el = submitter_id
        .and_then(|id| doc.get_node(id))
        .and_then(|n| n.element_data());

    let raw_method = submitter_el
        .and_then(|e| e.attr(local_name!("formmethod")))
        .or_else(|| form_el.attr(local_name!("method")))
        .map(|v| v.trim().to_ascii_lowercase());
    let method = match raw_method.as_deref() {
        Some("post") => FormMethod::Post,
        Some("dialog") => FormMethod::Dialog,
        _ => FormMethod::Get,
    };

    let raw_enctype = submitter_el
        .and_then(|e| e.attr(local_name!("formenctype")))
        .or_else(|| form_el.attr(local_name!("enctype")))
        .map(|v| v.trim().to_ascii_lowercase());
    let enctype = match raw_enctype.as_deref() {
        Some("text/plain") => FormEnctype::TextPlain,
        Some("multipart/form-data") => FormEnctype::MultipartFormData,
        _ => FormEnctype::FormUrlEncoded,
    };

    let raw_action = submitter_el
        .and_then(|e| e.attr(local_name!("formaction")))
        .or_else(|| form_el.attr(local_name!("action")))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut action = match raw_action {
        Some(href) => doc.base_url().join(href).or_else(|_| Url::parse(href))?,
        None => doc.url().clone(),
    };

    let mut entries: Vec<(String, String)> = Vec::new();
    for control_id in owned_form_controls(doc, form_id) {
        if is_control_disabled(doc, control_id) {
            continue;
        }
        let Some(el) = doc.get_node(control_id).and_then(|n| n.element_data()) else {
            continue;
        };
        let Some(name) = el.attr(local_name!("name")).filter(|n| !n.is_empty()) else {
            continue;
        };
        let tag: &str = el.name.local.as_ref();
        if tag == "button" {
            if Some(control_id) == submitter_id
                && matches!(
                    normalize_input_type(el.attr(local_name!("type"))).as_deref(),
                    None | Some("submit")
                )
            {
                entries.push((
                    name.to_string(),
                    normalize_crlf(el.attr(local_name!("value")).unwrap_or_default()),
                ));
            }
            continue;
        }
        if tag == "select" {
            if let Some(idx) = select_selected_index(doc, control_id) {
                let options = select_options(doc, control_id);
                if let Some(opt) = options.get(idx)
                    && !opt.disabled
                {
                    entries.push((name.to_string(), normalize_crlf(&opt.value)));
                }
            }
            continue;
        }
        if tag == "textarea" {
            entries.push((
                name.to_string(),
                normalize_crlf(&text_control_value(doc, control_id)),
            ));
            continue;
        }
        if tag == "input" {
            match normalize_input_type(el.attr(local_name!("type"))).as_deref() {
                Some("submit") => {
                    if Some(control_id) == submitter_id {
                        entries.push((
                            name.to_string(),
                            normalize_crlf(el.attr(local_name!("value")).unwrap_or_default()),
                        ));
                    }
                }
                Some("reset" | "button" | "image" | "file") => {}
                Some("checkbox" | "radio") => {
                    if checkbox_checked(doc, control_id) {
                        let val = el.attr(local_name!("value")).unwrap_or("on");
                        entries.push((name.to_string(), normalize_crlf(val)));
                    }
                }
                Some("hidden") => {
                    entries.push((
                        name.to_string(),
                        normalize_crlf(el.attr(local_name!("value")).unwrap_or_default()),
                    ));
                }
                _ => {
                    entries.push((
                        name.to_string(),
                        normalize_crlf(&text_control_value(doc, control_id)),
                    ));
                }
            }
        }
    }

    let body = match method {
        FormMethod::Dialog => None,
        FormMethod::Get => {
            action.set_query(None);
            if !entries.is_empty() {
                let mut pairs = action.query_pairs_mut();
                for (k, v) in &entries {
                    pairs.append_pair(k, v);
                }
            }
            None
        }
        FormMethod::Post => {
            let bytes = match enctype {
                FormEnctype::FormUrlEncoded => serialize_urlencoded(&entries),
                FormEnctype::TextPlain => {
                    let mut out = String::new();
                    for (k, v) in &entries {
                        out.push_str(k);
                        out.push('=');
                        out.push_str(v);
                        out.push_str("\r\n");
                    }
                    out.into_bytes()
                }
                FormEnctype::MultipartFormData => {
                    let mut out = Vec::new();
                    for (k, v) in &entries {
                        out.extend_from_slice(
                            format!(
                                "--{MULTIPART_BOUNDARY}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
                                k.replace('"', "%22"),
                                v
                            )
                            .as_bytes(),
                        );
                    }
                    out.extend_from_slice(format!("--{MULTIPART_BOUNDARY}--\r\n").as_bytes());
                    out
                }
            };
            Some(bytes)
        }
    };

    Ok(FormSubmission {
        action,
        method,
        enctype,
        body,
    })
}

/// Reset all controls owned by `form_id` back to their HTML default values/selections.
pub fn reset_form(doc: &mut BaseDocument, form_id: NodeId) -> bool {
    let is_form = doc
        .get_node(form_id)
        .and_then(|n| n.element_data())
        .is_some_and(|e| e.name.local == local_name!("form"));
    if !is_form {
        return false;
    }

    let controls = owned_form_controls(doc, form_id);
    let selected_attr = attr_qual(OPTION_SELECTED_ATTR);

    for control_id in controls {
        let Some((tag, input_type, default_attr_val, default_checked, textarea_default)) =
            doc.get_node(control_id).and_then(|n| {
                n.element_data().map(|el| {
                    (
                        el.name.local.to_string(),
                        normalize_input_type(el.attr(local_name!("type"))),
                        el.attr(local_name!("value"))
                            .unwrap_or_default()
                            .to_string(),
                        el.has_attr(local_name!("checked")),
                        if el.name.local == local_name!("textarea") {
                            n.text_content()
                        } else {
                            String::new()
                        },
                    )
                })
            })
        else {
            continue;
        };

        match tag.as_str() {
            "textarea" => set_text_control_value(doc, control_id, &textarea_default),
            "input" => match input_type.as_deref() {
                Some("checkbox" | "radio") => {
                    doc.set_checkbox_checked(control_id, default_checked);
                }
                Some(ty) if is_non_text_input_type(ty) => {}
                _ => set_text_control_value(doc, control_id, &default_attr_val),
            },
            "select" => {
                let options = select_options(doc, control_id);
                for opt in &options {
                    doc.mutate()
                        .clear_attribute(opt.node_id, selected_attr.clone());
                }
                let restored = select_options(doc, control_id);
                let target_idx = restored.iter().position(|o| o.selected);
                for (idx, opt) in restored.iter().enumerate() {
                    doc.set_option_selected(opt.node_id, target_idx == Some(idx));
                }
                if let Some(node) = doc.get_node_mut(control_id) {
                    node.mark_ancestors_dirty();
                }
            }
            _ => {}
        }
    }

    true
}

fn is_dialog_open(doc: &BaseDocument, dialog_id: NodeId) -> bool {
    doc.get_node(dialog_id)
        .and_then(|n| n.element_data())
        .is_some_and(|e| e.name.local == local_name!("dialog") && e.has_attr(local_name!("open")))
}

/// Open a `<dialog>` element by setting its `open` attribute.
pub fn show_dialog(doc: &mut BaseDocument, dialog_id: NodeId) {
    let is_dialog = doc
        .get_node(dialog_id)
        .and_then(|n| n.element_data())
        .is_some_and(|e| e.name.local == local_name!("dialog"));
    if is_dialog {
        doc.mutate()
            .set_attribute(dialog_id, attr_qual("open"), "");
    }
}

/// Close a `<dialog>` element by clearing its `open` attribute.
pub fn close_dialog(doc: &mut BaseDocument, dialog_id: NodeId) {
    let is_dialog = doc
        .get_node(dialog_id)
        .and_then(|n| n.element_data())
        .is_some_and(|e| e.name.local == local_name!("dialog"));
    if is_dialog {
        doc.mutate()
            .clear_attribute(dialog_id, attr_qual("open"));
    }
}

/// Return whether a `[popover]` element is currently marked open.
pub fn is_popover_open(doc: &BaseDocument, popover_id: NodeId) -> bool {
    doc.get_node(popover_id)
        .and_then(|n| n.element_data())
        .is_some_and(|e| e.has_attr(blitz_dom::LocalName::from(POPOVER_OPEN_ATTR)))
}

/// Explicitly open or close a `[popover]` element.
pub fn set_popover_open(doc: &mut BaseDocument, popover_id: NodeId, open: bool) {
    let is_element = doc.get_node(popover_id).is_some_and(|n| n.is_element());
    if !is_element {
        return;
    }
    let attr = attr_qual(POPOVER_OPEN_ATTR);
    if open {
        doc.mutate().set_attribute(popover_id, attr, "");
    } else {
        doc.mutate().clear_attribute(popover_id, attr);
    }
}

/// Toggle a `[popover]` element and return its new open state.
pub fn toggle_popover(doc: &mut BaseDocument, popover_id: NodeId) -> bool {
    let next = !is_popover_open(doc, popover_id);
    set_popover_open(doc, popover_id, next);
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use blitz_dom::DocumentConfig;
    use blitz_html::HtmlDocument;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn parse_doc(html: &str) -> HtmlDocument {
        let mut doc = HtmlDocument::from_html(
            html,
            crate::configure_page_document(DocumentConfig {
                base_url: Some("https://example.test/search/page".into()),
                viewport: Some(crate::viewport_for_terminal(100, 30)),
                ..DocumentConfig::default()
            }),
        );
        crate::configure_terminal_text_layout(&mut doc);
        doc.resolve(0.0);
        doc
    }

    fn q(doc: &BaseDocument, sel: &str) -> NodeId {
        doc.query_selector(sel).unwrap().unwrap()
    }

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn classifies_controls_and_fieldset_disabled_legend_exception() {
        let doc = parse_doc(
            r#"<!doctype html><html><body>
            <form id="f">
              <input id="txt" type="text">
              <input id="pw" type="password">
              <input id="ro" type="text" readonly value="locked">
              <textarea id="ta">hello</textarea>
              <input id="cb" type="checkbox">
              <input id="rad" type="radio" name="g">
              <select id="sel"><option>A</option></select>
              <button id="sub">Go</button>
              <button id="rst" type="reset">Clear</button>
              <button id="btn" type="button">Opt</button>
              <label id="lbl" for="txt">Name</label>
              <input id="hid" type="hidden" name="secret" value="x">
              <fieldset disabled>
                <legend><input id="in-legend" type="text"></legend>
                <input id="in-fs" type="text">
              </fieldset>
            </form>
            <details><summary id="sum">More</summary></details>
        </body></html>"#,
        );

        assert_eq!(
            classify_control(&doc, q(&doc, "#txt")),
            Some(ControlKind::TextInput {
                multiline: false,
                password: false,
                readonly: false
            })
        );
        assert_eq!(
            classify_control(&doc, q(&doc, "#pw")),
            Some(ControlKind::TextInput {
                multiline: false,
                password: true,
                readonly: false
            })
        );
        assert_eq!(
            classify_control(&doc, q(&doc, "#ro")),
            Some(ControlKind::TextInput {
                multiline: false,
                password: false,
                readonly: true
            })
        );
        assert_eq!(
            classify_control(&doc, q(&doc, "#ta")),
            Some(ControlKind::TextInput {
                multiline: true,
                password: false,
                readonly: false
            })
        );
        assert_eq!(classify_control(&doc, q(&doc, "#cb")), Some(ControlKind::Checkbox));
        assert_eq!(classify_control(&doc, q(&doc, "#rad")), Some(ControlKind::Radio));
        assert_eq!(classify_control(&doc, q(&doc, "#sel")), Some(ControlKind::Select));
        assert_eq!(
            classify_control(&doc, q(&doc, "#sub")),
            Some(ControlKind::Button(ButtonKind::Submit))
        );
        assert_eq!(
            classify_control(&doc, q(&doc, "#rst")),
            Some(ControlKind::Button(ButtonKind::Reset))
        );
        assert_eq!(
            classify_control(&doc, q(&doc, "#btn")),
            Some(ControlKind::Button(ButtonKind::Button))
        );
        assert_eq!(classify_control(&doc, q(&doc, "#lbl")), Some(ControlKind::Label));
        assert_eq!(classify_control(&doc, q(&doc, "#hid")), None);
        assert_eq!(classify_control(&doc, q(&doc, "#sum")), Some(ControlKind::Summary));

        assert!(!is_control_disabled(&doc, q(&doc, "#txt")));
        assert!(!is_control_disabled(&doc, q(&doc, "#in-legend")));
        assert!(is_control_disabled(&doc, q(&doc, "#in-fs")));
    }

    #[test]
    fn text_and_textarea_editing_cursor_shortcuts_and_readonly_work() {
        let mut doc = parse_doc(
            r#"<!doctype html><html><body>
            <input id="q" type="search" value="hi">
            <input id="ro" type="text" readonly value="read">
            <textarea id="ta">one</textarea>
        </body></html>"#,
        );
        let q = doc.query_selector("#q").unwrap().unwrap();
        let ro = doc.query_selector("#ro").unwrap().unwrap();
        let ta = doc.query_selector("#ta").unwrap().unwrap();

        set_text_cursor_byte_index(&mut doc, q, 2);
        for ch in [' ', 'q', 'b', 'f', 'r'] {
            assert_eq!(
                apply_text_key(&mut doc, q, key(KeyCode::Char(ch), KeyModifiers::NONE), false, false),
                TextEditOutcome::Edited
            );
        }
        assert_eq!(text_control_value(&doc, q), "hi qbfr");

        // Left, Backspace, Home, Insert, Enter -> SubmitRequested
        assert_eq!(
            apply_text_key(&mut doc, q, key(KeyCode::Left, KeyModifiers::NONE), false, false),
            TextEditOutcome::Unchanged
        );
        assert_eq!(
            apply_text_key(&mut doc, q, key(KeyCode::Backspace, KeyModifiers::NONE), false, false),
            TextEditOutcome::Edited
        );
        assert_eq!(text_control_value(&doc, q), "hi qbr");
        assert_eq!(
            apply_text_key(&mut doc, q, key(KeyCode::Home, KeyModifiers::NONE), false, false),
            TextEditOutcome::Unchanged
        );
        assert_eq!(text_cursor_byte_index(&doc, q), 0);
        assert_eq!(
            apply_text_key(&mut doc, q, key(KeyCode::Enter, KeyModifiers::NONE), false, false),
            TextEditOutcome::SubmitRequested
        );
        assert_eq!(
            apply_text_key(&mut doc, q, key(KeyCode::Esc, KeyModifiers::NONE), false, false),
            TextEditOutcome::BlurRequested
        );

        // Read-only input moves caret but refuses mutation
        set_text_cursor_byte_index(&mut doc, ro, 4);
        assert_eq!(
            apply_text_key(&mut doc, ro, key(KeyCode::Left, KeyModifiers::NONE), false, true),
            TextEditOutcome::Unchanged
        );
        assert_eq!(text_cursor_byte_index(&doc, ro), 3);
        assert_eq!(
            apply_text_key(&mut doc, ro, key(KeyCode::Char('X'), KeyModifiers::NONE), false, true),
            TextEditOutcome::ReadOnlyBlocked
        );
        assert_eq!(text_control_value(&doc, ro), "read");

        // Multiline textarea inserts newline on Enter
        set_text_cursor_byte_index(&mut doc, ta, 3);
        assert_eq!(
            apply_text_key(&mut doc, ta, key(KeyCode::Enter, KeyModifiers::NONE), true, false),
            TextEditOutcome::Edited
        );
        assert_eq!(
            apply_text_key(&mut doc, ta, key(KeyCode::Char('2'), KeyModifiers::NONE), true, false),
            TextEditOutcome::Edited
        );
        assert_eq!(text_control_value(&doc, ta), "one\n2");
    }

    #[test]
    fn checkbox_radio_scoping_select_options_and_label_targets_work() {
        let mut doc = parse_doc(
            r#"<!doctype html><html><body>
            <form id="f1">
              <input id="r1a" type="radio" name="choice" value="a" checked>
              <input id="r1b" type="radio" name="choice" value="b">
              <input id="cb1" type="checkbox" name="choice" value="x">
              <label id="lbl-for" for="sel">Country</label>
              <select id="sel" name="country">
                <option value="ph">Philippines</option>
                <option value="sg" disabled>Singapore</option>
                <option value="jp" selected>Japan</option>
              </select>
              <label id="lbl-wrap"><span>Accept</span> <input id="agree" type="checkbox"></label>
            </form>
            <form id="f2">
              <input id="r2a" type="radio" name="choice" value="other" checked>
            </form>
        </body></html>"#,
        );
        let r1a = q(&doc, "#r1a");
        let r1b = q(&doc, "#r1b");
        let r2a = q(&doc, "#r2a");
        let cb1 = q(&doc, "#cb1");
        let lbl_for = q(&doc, "#lbl-for");
        let lbl_wrap = q(&doc, "#lbl-wrap");
        let sel = q(&doc, "#sel");
        let agree = q(&doc, "#agree");

        assert!(checkbox_checked(&doc, r1a));
        assert!(!checkbox_checked(&doc, r1b));
        select_radio(&mut doc, r1b);
        assert!(!checkbox_checked(&doc, r1a));
        assert!(checkbox_checked(&doc, r1b));
        assert!(
            checkbox_checked(&doc, r2a),
            "other form's same-name radio must stay untouched"
        );
        assert!(!checkbox_checked(&doc, cb1));

        assert_eq!(label_target_for(&doc, lbl_for), Some(sel));
        assert_eq!(label_target_for(&doc, lbl_wrap), Some(agree));

        assert!(toggle_checkbox(&mut doc, agree));
        assert!(checkbox_checked(&doc, agree));

        assert_eq!(select_value(&doc, sel), "jp");
        assert!(cycle_select_option(&mut doc, sel, 1));
        assert_eq!(select_value(&doc, sel), "ph");
        assert!(cycle_select_option(&mut doc, sel, 1));
        // Must skip disabled "sg" and wrap/advance to "jp"
        assert_eq!(select_value(&doc, sel), "jp");
    }

    #[test]
    fn validation_serialization_reset_and_overlay_stack_work() {
        let mut doc = parse_doc(
            r#"<!doctype html><html><body>
            <form id="get-form" action="/find" method="get">
              <input id="search" type="search" name="search" value="hello world" required>
              <input id="email" type="email" name="mail" value="bad-email">
              <textarea id="notes" name="msg">a
b</textarea>
              <input id="remember" type="checkbox" name="rem" checked>
              <input id="opt_disabled" type="text" name="ignored" value="nope" disabled>
              <button id="go" type="submit" name="btn" value="1">Search</button>
              <button id="skipval" type="submit" formnovalidate>Skip</button>
              <button id="rst" type="reset">Reset</button>
            </form>
            <form id="post-form" action="/submit" method="post">
              <input id="user" type="text" name="user" value="ada">
              <select id="role" name="role"><option value="dev" selected>Dev</option><option value="ops">Ops</option></select>
              <button id="send" type="submit">Send</button>
            </form>
            <dialog id="dlg"><button id="inside">Close</button></dialog>
            <div id="pop" popover>Menu</div>
        </body></html>"#,
        );
        let get_form = q(&doc, "#get-form");
        let post_form = q(&doc, "#post-form");
        let search = q(&doc, "#search");
        let email = q(&doc, "#email");
        let remember = q(&doc, "#remember");
        let go = q(&doc, "#go");
        let skipval = q(&doc, "#skipval");
        let send = q(&doc, "#send");
        let role = q(&doc, "#role");
        let dlg = q(&doc, "#dlg");
        let pop = q(&doc, "#pop");

        // Validation catches bad email unless formnovalidate
        let fail = validate_form(&doc, get_form, Some(go)).unwrap_err();
        assert_eq!(fail.control_id, email);
        assert!(validate_form(&doc, get_form, Some(skipval)).is_ok());

        set_text_control_value(&mut doc, email, "ada@example.org");
        assert!(validate_form(&doc, get_form, Some(go)).is_ok());

        let get_sub = build_form_submission(&doc, get_form, Some(go)).unwrap();
        assert_eq!(get_sub.method, FormMethod::Get);
        assert_eq!(
            get_sub.action.as_str(),
            "https://example.test/find?search=hello+world&mail=ada%40example.org&msg=a%0D%0Ab&rem=on&btn=1"
        );
        assert!(get_sub.body.is_none());

        set_select_index(&mut doc, role, 1);
        let post_sub = build_form_submission(&doc, post_form, Some(send)).unwrap();
        assert_eq!(post_sub.method, FormMethod::Post);
        assert_eq!(post_sub.action.as_str(), "https://example.test/submit");
        assert_eq!(
            String::from_utf8(post_sub.body.unwrap()).unwrap(),
            "user=ada&role=ops"
        );

        // Reset restores modified values
        set_text_control_value(&mut doc, search, "changed");
        toggle_checkbox(&mut doc, remember);
        assert!(reset_form(&mut doc, get_form));
        assert_eq!(text_control_value(&doc, search), "hello world");
        assert!(checkbox_checked(&doc, remember));

        // Dialog & popover focus/open helpers
        show_dialog(&mut doc, dlg);
        assert!(doc.get_node(dlg).unwrap().attr(blitz_dom::local_name!("open")).is_some());
        close_dialog(&mut doc, dlg);
        assert!(doc.get_node(dlg).unwrap().attr(blitz_dom::local_name!("open")).is_none());

        assert!(!is_popover_open(&doc, pop));
        assert!(toggle_popover(&mut doc, pop));
        assert!(is_popover_open(&doc, pop));
        assert!(!toggle_popover(&mut doc, pop));
        assert!(!is_popover_open(&doc, pop));
    }

    #[test]
    fn terminal_layout_sizes_form_controls_and_ua_hides_closed_overlays() {
        let mut doc = parse_doc(
            r#"<!doctype html><html><body>
            <input id="cb" type="checkbox">
            <input id="cb-zero" type="checkbox" style="width: 0; height: 0; margin: 0; padding: 0; border: 0">
            <input id="rad" type="radio" name="g">
            <input id="num" type="number" value="42">
            <input id="unk" type="foobar" value="hi">
            <textarea id="ta" cols="10" rows="3">abc</textarea>
            <select id="sel"><option>A</option><option>Philippines</option></select>
            <dialog id="dlg">Hidden dialog</dialog>
            <div id="pop" popover>Hidden popover</div>
        </body></html>"#,
        );

        let cb = crate::element_rect(&doc, "#cb").unwrap();
        assert!(cb.width >= (3 * crate::CHAR_WIDTH_PX) as f32, "cb={cb:?}");
        assert!(cb.height >= crate::LINE_HEIGHT_PX as f32, "cb={cb:?}");

        let cb_zero = crate::element_rect(&doc, "#cb-zero").unwrap();
        assert_eq!(cb_zero.width, 0.0, "explicit zero checkbox width must stay 0");
        assert_eq!(cb_zero.height, 0.0, "explicit zero checkbox height must stay 0");

        let rad = crate::element_rect(&doc, "#rad").unwrap();
        assert!(rad.width >= (3 * crate::CHAR_WIDTH_PX) as f32, "rad={rad:?}");
        assert!(rad.height >= crate::LINE_HEIGHT_PX as f32, "rad={rad:?}");

        let num = crate::element_rect(&doc, "#num").unwrap();
        let unk = crate::element_rect(&doc, "#unk").unwrap();
        assert!(num.width > 0.0 && num.height >= crate::LINE_HEIGHT_PX as f32, "num={num:?}");
        assert!(unk.width > 0.0 && unk.height >= crate::LINE_HEIGHT_PX as f32, "unk={unk:?}");
        assert!(
            doc.get_node(q(&doc, "#unk"))
                .unwrap()
                .element_data()
                .unwrap()
                .text_input_data()
                .is_some(),
            "unknown input type must initialize TextInput editor"
        );

        let ta = crate::element_rect(&doc, "#ta").unwrap();
        assert!(ta.width >= (10 * crate::CHAR_WIDTH_PX) as f32, "ta={ta:?}");
        assert!(ta.height >= (3 * crate::LINE_HEIGHT_PX) as f32, "ta={ta:?}");

        let sel = crate::element_rect(&doc, "#sel").unwrap();
        assert!(
            sel.width >= ("Philippines".len() * crate::CHAR_WIDTH_PX as usize + 3 * crate::CHAR_WIDTH_PX as usize) as f32,
            "sel={sel:?}"
        );
        assert!(sel.height >= crate::LINE_HEIGHT_PX as f32, "sel={sel:?}");

        assert_eq!(doc.resolved_style_value(q(&doc, "#dlg"), "display"), "none");
        assert_eq!(doc.resolved_style_value(q(&doc, "#pop"), "display"), "none");

        let dlg_id = q(&doc, "#dlg");
        let pop_id = q(&doc, "#pop");
        show_dialog(&mut doc, dlg_id);
        set_popover_open(&mut doc, pop_id, true);
        doc.resolve(0.0);
        assert_ne!(doc.resolved_style_value(dlg_id, "display"), "none");
        assert_ne!(doc.resolved_style_value(pop_id, "display"), "none");
        assert!(crate::element_rect(&doc, "#dlg").unwrap().height > 0.0);
        assert!(crate::element_rect(&doc, "#pop").unwrap().height > 0.0);
    }
}
