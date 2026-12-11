mod dom_ops;
mod handles;
pub mod scripts;
mod timers;

use crate::SharedDocument;
use blitz_dom::NodeId;
use blitz_traits::net::Url;
use deno_core::{Extension, JsRuntime, OpDecl, RuntimeOptions};
use std::borrow::Cow;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

static V8_TOKIO_RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();

fn shared_v8_tokio_runtime() -> anyhow::Result<&'static tokio::runtime::Runtime> {
    let runtime = V8_TOKIO_RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("blitz-v8-tasks")
            .build()
            .map_err(|err| err.to_string())
    });
    match runtime {
        Ok(rt) => Ok(rt),
        Err(err) => anyhow::bail!("initialize V8 Tokio runtime: {err}"),
    }
}

fn enter_v8_tokio_context() -> anyhow::Result<Option<tokio::runtime::EnterGuard<'static>>> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Ok(None);
    }
    Ok(Some(shared_v8_tokio_runtime()?.enter()))
}

use dom_ops::{ConsoleBuffer, DOM_OPS, is_submit_control};
use handles::{DomHandleRegistry, DomMutationTracker, register_node};
use scripts::{ScriptExecutionQueue, collect_executable_scripts};
use timers::{TIMER_OPS, TimerQueue};

const DOM_SHIM: &str = include_str!("shim.js");
const MAX_RECORDED_ERRORS: usize = 64;
const DOC_TARGET: i32 = -100;
const WIN_TARGET: i32 = -101;

pub struct PageRuntime {
    runtime: JsRuntime,
    document: SharedDocument,
    script_queue: Option<ScriptExecutionQueue>,
    errors: Vec<String>,
    has_tokio_context: bool,
}

impl PageRuntime {
    fn create_runtime(document: SharedDocument) -> anyhow::Result<(JsRuntime, bool)> {
        let _tokio_guard = enter_v8_tokio_context()?;
        let has_tokio_context = tokio::runtime::Handle::try_current().is_ok();
        let mut all_ops: Vec<OpDecl> = Vec::with_capacity(DOM_OPS.len() + TIMER_OPS.len());
        all_ops.extend_from_slice(DOM_OPS);
        all_ops.extend_from_slice(TIMER_OPS);
        let extension = Extension {
            name: "blitz_dom_bridge",
            ops: Cow::Owned(all_ops),
            ..Default::default()
        };
        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![extension],
            ..Default::default()
        });
        {
            let state = runtime.op_state();
            let mut state = state.borrow_mut();
            state.put(document);
            state.put(DomHandleRegistry::default());
            state.put(DomMutationTracker::default());
            state.put(TimerQueue::default());
            state.put(ConsoleBuffer::default());
        }
        runtime.execute_script("blitz-dom-shim.js", DOM_SHIM)?;
        Ok((runtime, has_tokio_context))
    }

    /// Creates a runtime for the bundled demo page and executes its single inline script.
    pub fn new(document: SharedDocument, page_script: String) -> anyhow::Result<Self> {
        let (mut runtime, has_tokio_context) = Self::create_runtime(document.clone())?;
        let _tokio_guard = enter_v8_tokio_context()?;
        runtime.execute_script("page.js", page_script)?;
        Ok(Self {
            runtime,
            document,
            script_queue: None,
            errors: Vec::new(),
            has_tokio_context,
        })
    }

    /// Creates a page runtime bound to `page_url`, collects executable `<script>` elements
    /// in document order, runs all immediately ready scripts (with per-script error isolation),
    /// and queues any external HTTP scripts for non-blocking execution via [`poll`](Self::poll).
    pub fn new_for_page(
        document: SharedDocument,
        page_url: &Url,
        resource_root: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let (mut runtime, has_tokio_context) = Self::create_runtime(document.clone())?;
        let _tokio_guard = enter_v8_tokio_context()?;
        Self::configure_location(&mut runtime, page_url)?;
        let collected = {
            let doc = document.borrow();
            collect_executable_scripts(&doc, page_url)
        };
        let queue = ScriptExecutionQueue::new(collected, resource_root);
        let mut page_runtime = Self {
            runtime,
            document,
            script_queue: Some(queue),
            errors: Vec::new(),
            has_tokio_context,
        };
        page_runtime.pump_scripts();
        Ok(page_runtime)
    }

    fn configure_location(runtime: &mut JsRuntime, url: &Url) -> anyhow::Result<()> {
        let origin = url.origin().ascii_serialization();
        let host = match (url.host_str(), url.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_owned(),
            _ => String::new(),
        };
        let hostname = url.host_str().unwrap_or("");
        let port = url.port().map(|p| p.to_string()).unwrap_or_default();
        let search = url.query().map(|q| format!("?{q}")).unwrap_or_default();
        let hash = url.fragment().map(|f| format!("#{f}")).unwrap_or_default();
        let script = format!(
            "globalThis.document[Symbol.for(\"__blitz_tui_browser_internal_set_location\")]({{\
                href:{},origin:{},protocol:{},host:{},hostname:{},port:{},pathname:{},search:{},hash:{}\
            }});",
            js_string_literal(url.as_str()),
            js_string_literal(&origin),
            js_string_literal(&format!("{}:", url.scheme())),
            js_string_literal(&host),
            js_string_literal(hostname),
            js_string_literal(&port),
            js_string_literal(url.path()),
            js_string_literal(&search),
            js_string_literal(&hash),
        );
        runtime.execute_script("host-set-location.js", script)?;
        Ok(())
    }

    fn record_error(&mut self, context: &str, message: String) {
        if self.errors.len() < MAX_RECORDED_ERRORS {
            self.errors.push(format!("{context}: {message}"));
        }
    }

    /// Executes a script while isolating runtime/syntax exceptions so a failing third-party
    /// script never crashes or blocks subsequent scripts or rendering.
    pub fn execute_script_isolated(&mut self, name: &str, source: String) -> Result<(), String> {
        self.execute_isolated_inner(name, source)
    }

    fn execute_isolated_inner(&mut self, name: &str, source: String) -> Result<(), String> {
        let result = self.runtime.execute_script("page-script.js", source);
        match result {
            Ok(_) => Ok(()),
            Err(error) => {
                let message = error.to_string();
                self.record_error(name, message.clone());
                Err(message)
            }
        }
    }

    /// Runs any scripts whose source is ready and fires `DOMContentLoaded` + `load` once all
    /// queued scripts have completed. Returns `true` if any script or lifecycle listener ran.
    pub fn pump_scripts(&mut self) -> bool {
        let Some(queue) = self.script_queue.as_mut() else {
            return false;
        };
        let (ready, load_errors, fire_dcl) = queue.drain_ready();
        let mut ran = false;
        for (name, err) in load_errors {
            self.record_error(&name, err);
        }
        for (name, code) in ready {
            ran = true;
            let _ = self.execute_isolated_inner(&name, code);
        }
        if fire_dcl {
            ran = true;
            self.dispatch_lifecycle_events();
            self.script_queue = None;
        }
        ran
    }

    fn dispatch_lifecycle_events(&mut self) {
        let _ = self.runtime.execute_script(
            "host-ready-state.js",
            "globalThis.document[Symbol.for(\"__blitz_tui_browser_internal_set_ready_state\")](\"interactive\");",
        );
        let _ = self.dispatch_raw_target(DOC_TARGET, "DOMContentLoaded", true, false, -1);
        let _ = self.runtime.execute_script(
            "host-ready-state.js",
            "globalThis.document[Symbol.for(\"__blitz_tui_browser_internal_set_ready_state\")](\"complete\");",
        );
        let _ = self.dispatch_raw_target(WIN_TARGET, "load", false, false, -1);
    }

    /// Fires due `setTimeout` / `setInterval` callbacks. Returns `true` if any callback ran.
    pub fn poll_timers(&mut self) -> bool {
        let due = {
            let state = self.runtime.op_state();
            let mut state = state.borrow_mut();
            state.borrow_mut::<TimerQueue>().take_due(Instant::now())
        };
        if due.is_empty() {
            return false;
        }
        for (id, still_repeating) in due {
            let script = format!(
                "globalThis.document[Symbol.for(\"__blitz_tui_browser_internal_fire_timer\")]({id}, {still_repeating});"
            );
            if let Err(err) = self.runtime.execute_script("host-timer-fire.js", script) {
                self.record_error(&format!("timer#{id}"), err.to_string());
            }
        }
        true
    }

    /// Pumps pending external scripts and due timers, returning `true` if the DOM was mutated.
    pub fn poll(&mut self) -> bool {
        let _tokio_guard = enter_v8_tokio_context().ok().flatten();
        self.pump_scripts();
        self.poll_timers();
        self.runtime.v8_isolate().perform_microtask_checkpoint();
        self.take_dom_dirty()
    }

    pub fn has_pending_scripts(&self) -> bool {
        self.script_queue
            .as_ref()
            .is_some_and(ScriptExecutionQueue::is_pending)
    }

    pub fn next_timer_deadline(&self) -> Option<Instant> {
        let state = self.runtime.op_state();
        let state = state.borrow();
        state.borrow::<TimerQueue>().next_deadline()
    }

    pub fn take_dom_dirty(&mut self) -> bool {
        let state = self.runtime.op_state();
        let mut state = state.borrow_mut();
        state.borrow_mut::<DomMutationTracker>().take_dirty()
    }

    pub fn recorded_errors(&self) -> &[String] {
        &self.errors
    }

    /// Returns true if this V8 isolate was created with an active Tokio runtime handle
    /// so delayed V8 platform tasks can be scheduled without aborting.
    pub fn has_tokio_runtime_context(&self) -> bool {
        self.has_tokio_context
    }

    pub fn run_handler(&mut self, handler_source: &str) -> anyhow::Result<()> {
        self.runtime
            .execute_script("button-click.js", handler_source.to_owned())?;
        Ok(())
    }

    /// Dispatches a form submit from its form or submit button/input and returns whether it was canceled.
    pub fn dispatch_submit(&mut self, submitter_or_form_id: NodeId) -> anyhow::Result<bool> {
        let (target_id, submitter_id) = {
            let document = self.document.borrow();
            let node = document
                .get_node(submitter_or_form_id)
                .filter(|node| node.is_element())
                .ok_or_else(|| {
                    anyhow::anyhow!("submit target is not a live element in this document")
                })?;
            let tag = node
                .element_data()
                .expect("checked element")
                .name
                .local
                .to_string();
            if tag == "form" {
                (submitter_or_form_id, None)
            } else {
                if !is_submit_control(&document, submitter_or_form_id) {
                    anyhow::bail!("submit target is not a form or submit control");
                }
                let mut ancestor = node.parent;
                let mut form = None;
                while let Some(id) = ancestor {
                    let Some(ancestor_node) = document.get_node(id) else {
                        break;
                    };
                    if ancestor_node
                        .element_data()
                        .is_some_and(|element| element.name.local == blitz_dom::local_name!(form))
                    {
                        form = Some(id);
                        break;
                    }
                    ancestor = ancestor_node.parent;
                }
                let form =
                    form.ok_or_else(|| anyhow::anyhow!("submit control has no ancestor form"))?;
                (form, Some(submitter_or_form_id))
            }
        };
        self.dispatch_event_with_submitter(target_id, "submit", true, true, submitter_id)
    }

    /// Dispatches an event at a live element and returns whether a listener canceled it.
    pub fn dispatch_event(
        &mut self,
        target_id: NodeId,
        event_type: &str,
        bubbles: bool,
        cancelable: bool,
    ) -> anyhow::Result<bool> {
        self.dispatch_event_with_submitter(target_id, event_type, bubbles, cancelable, None)
    }

    /// Dispatches a click event at `target_id` (including any inline `onclick` attribute) and
    /// returns whether `preventDefault()` was called. Errors are isolated cleanly.
    pub fn dispatch_click_isolated(&mut self, target_id: NodeId) -> bool {
        let inline_onclick = {
            let document = self.document.borrow();
            document
                .get_node(target_id)
                .and_then(|node| node.element_data())
                .and_then(|el| el.attr(blitz_dom::local_name!("onclick")))
                .map(str::to_owned)
        };
        if let Some(handler) = inline_onclick {
            let _ = self.execute_isolated_inner("onclick", handler);
        }
        match self.dispatch_event(target_id, "click", true, true) {
            Ok(canceled) => canceled,
            Err(err) => {
                self.record_error("click", err.to_string());
                false
            }
        }
    }

    fn dispatch_event_with_submitter(
        &mut self,
        target_id: NodeId,
        event_type: &str,
        bubbles: bool,
        cancelable: bool,
        submitter_id: Option<NodeId>,
    ) -> anyhow::Result<bool> {
        if !self
            .document
            .borrow()
            .get_node(target_id)
            .is_some_and(|node| node.is_element())
        {
            anyhow::bail!("event target is not a live element in this document");
        }
        let handle = {
            let state = self.runtime.op_state();
            let mut state = state.borrow_mut();
            register_node(&mut state, target_id)
        };
        if handle < 0 {
            anyhow::bail!("could not allocate an event target handle");
        }
        let submitter_handle = if let Some(submitter_id) = submitter_id {
            let state = self.runtime.op_state();
            let mut state = state.borrow_mut();
            register_node(&mut state, submitter_id)
        } else {
            -1
        };
        if submitter_handle < -1 {
            anyhow::bail!("could not allocate a submitter handle");
        }
        self.dispatch_raw_target(handle, event_type, bubbles, cancelable, submitter_handle)
    }

    fn dispatch_raw_target(
        &mut self,
        target_handle: i32,
        event_type: &str,
        bubbles: bool,
        cancelable: bool,
        submitter_handle: i32,
    ) -> anyhow::Result<bool> {
        let script = format!(
            "globalThis.document[Symbol.for(\"__blitz_tui_browser_internal_dispatch_event\")]({target_handle}, {}, {bubbles}, {cancelable}, {submitter_handle});",
            js_string_literal(event_type),
        );
        let result = self
            .runtime
            .execute_script("host-dom-event-dispatch.js", script)?;
        let runtime = &mut self.runtime;
        deno_core::scope!(scope, runtime);
        let result = deno_core::v8::Local::<deno_core::v8::Value>::new(scope, &result);
        Ok(result.is_true())
    }
    pub fn dispatch_input_and_change_isolated(
        &mut self,
        node_id: NodeId,
        emit_input: bool,
        emit_change: bool,
    ) -> bool {
        let _tokio_guard = enter_v8_tokio_context().ok().flatten();
        let mut any_error = false;
        if emit_input {
            if let Err(err) = self.dispatch_event(node_id, "input", true, false) {
                self.record_error("input", err.to_string());
                any_error = true;
            }
        }
        if emit_change {
            if let Err(err) = self.dispatch_event(node_id, "change", true, false) {
                self.record_error("change", err.to_string());
                any_error = true;
            }
        }
        !any_error
    }

    pub fn dispatch_reset_isolated(&mut self, form_id: NodeId) -> bool {
        let _tokio_guard = enter_v8_tokio_context().ok().flatten();
        match self.dispatch_event(form_id, "reset", true, true) {
            Ok(canceled) => canceled,
            Err(err) => {
                self.record_error("reset", err.to_string());
                false
            }
        }
    }
}

fn js_string_literal(value: &str) -> String {
    let mut escaped = String::from("\"");
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\u{2028}' => escaped.push_str("\\u2028"),
            '\u{2029}' => escaped.push_str("\\u2029"),
            ch if ch.is_control() => escaped.push_str(&format!("\\u{:04x}", ch as u32)),
            ch => escaped.push(ch),
        }
    }
    escaped.push('"');
    escaped
}

#[cfg(test)]
mod tests;
