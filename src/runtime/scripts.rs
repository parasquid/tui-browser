use crate::reader::{fetch_http_script_async, load_local_script};
use blitz_dom::BaseDocument;
use blitz_traits::net::Url;
use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};

const MAX_EXTERNAL_SCRIPTS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptDescriptor {
    pub source_name: String,
    pub inline_code: Option<String>,
    pub src_url: Option<Url>,
    pub is_defer: bool,
    pub is_async: bool,
}

/// Returns true when a `<script>` element's `type` attribute designates executable classic JavaScript.
pub fn is_executable_js_type(type_attr: Option<&str>) -> bool {
    let Some(raw) = type_attr else {
        return true;
    };
    let mime = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    mime.is_empty()
        || matches!(
            mime.as_str(),
            "text/javascript"
                | "application/javascript"
                | "application/ecmascript"
                | "text/ecmascript"
                | "application/x-javascript"
                | "text/ecmascript1.0"
                | "text/javascript1.0"
                | "text/javascript1.1"
                | "text/javascript1.2"
                | "text/javascript1.3"
                | "text/javascript1.4"
                | "text/javascript1.5"
        )
}

/// Collects executable `<script>` descriptors in HTML document order, placing `defer` scripts
/// after normal scripts so execution order matches browser lifecycle expectations.
pub fn collect_executable_scripts(document: &BaseDocument, base_url: &Url) -> Vec<ScriptDescriptor> {
    let Some(root_id) = document.try_root_element().map(|node| node.id) else {
        return Vec::new();
    };
    let mut normal = Vec::new();
    let mut deferred = Vec::new();
    let mut stack = vec![root_id];
    let mut inline_counter = 0usize;

    while let Some(node_id) = stack.pop() {
        let Some(node) = document.get_node(node_id) else {
            continue;
        };
        if let Some(el) = node.element_data()
            && el.name.local == blitz_dom::local_name!("script")
        {
            if !is_executable_js_type(el.attr(blitz_dom::local_name!("type"))) {
                continue;
            }
            let is_defer = el.has_attr(blitz_dom::local_name!("defer"));
            let is_async = el.has_attr(blitz_dom::local_name!("async"));
            if let Some(src) = el
                .attr(blitz_dom::local_name!("src"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Ok(resolved) = base_url.join(src) {
                    let descriptor = ScriptDescriptor {
                        source_name: resolved.as_str().to_owned(),
                        inline_code: None,
                        src_url: Some(resolved),
                        is_defer,
                        is_async,
                    };
                    if is_defer && !is_async {
                        deferred.push(descriptor);
                    } else {
                        normal.push(descriptor);
                    }
                }
            } else {
                let code = node.text_content();
                if !code.trim().is_empty() {
                    inline_counter += 1;
                    let descriptor = ScriptDescriptor {
                        source_name: format!("inline-script-{inline_counter}.js"),
                        inline_code: Some(code),
                        src_url: None,
                        is_defer: false,
                        is_async: false,
                    };
                    normal.push(descriptor);
                }
            }
            continue;
        }
        for &child_id in node.children.iter().rev() {
            stack.push(child_id);
        }
    }

    normal.extend(deferred);
    normal
}

/// Ordered script execution queue supporting both synchronous local scripts and non-blocking
/// background HTTP script fetches.
pub(crate) struct ScriptExecutionQueue {
    scripts: Vec<ScriptDescriptor>,
    next_index: usize,
    fetched: HashMap<usize, Result<String, String>>,
    rx: Option<Receiver<(usize, Result<String, String>)>>,
    dispatched_dcl: bool,
}

impl ScriptExecutionQueue {
    pub(crate) fn new(scripts: Vec<ScriptDescriptor>, resource_root: Option<&Path>) -> Self {
        let mut fetched = HashMap::new();
        let mut rx_opt = None;

        if let Some(root) = resource_root {
            for (idx, script) in scripts.iter().enumerate() {
                if let Some(url) = &script.src_url {
                    fetched.insert(idx, load_local_script(url, root));
                }
            }
        } else {
            let mut external_count = 0usize;
            let (tx, rx) = mpsc::channel();
            let mut spawned_any = false;
            for (idx, script) in scripts.iter().enumerate() {
                if let Some(url) = &script.src_url {
                    if external_count >= MAX_EXTERNAL_SCRIPTS {
                        fetched.insert(idx, Err("external script limit reached".into()));
                        continue;
                    }
                    external_count += 1;
                    spawned_any = true;
                    let tx_clone = tx.clone();
                    fetch_http_script_async(url.clone(), move |result| {
                        let _ = tx_clone.send((idx, result));
                    });
                }
            }
            if spawned_any {
                rx_opt = Some(rx);
            }
        }

        Self {
            scripts,
            next_index: 0,
            fetched,
            rx: rx_opt,
            dispatched_dcl: false,
        }
    }

    /// Drains all scripts that are ready to run in exact document order.
    ///
    /// Returns `(ready_scripts, failed_loads, should_fire_dom_content_loaded)`.
    pub(crate) fn drain_ready(&mut self) -> (Vec<(String, String)>, Vec<(String, String)>, bool) {
        if let Some(rx) = &self.rx {
            while let Ok((idx, result)) = rx.try_recv() {
                self.fetched.insert(idx, result);
            }
        }

        let mut ready = Vec::new();
        let mut errors = Vec::new();
        while self.next_index < self.scripts.len() {
            let script = &self.scripts[self.next_index];
            if let Some(code) = &script.inline_code {
                ready.push((script.source_name.clone(), code.clone()));
                self.next_index += 1;
            } else if let Some(result) = self.fetched.remove(&self.next_index) {
                match result {
                    Ok(code) => ready.push((script.source_name.clone(), code)),
                    Err(err) => errors.push((script.source_name.clone(), err)),
                }
                self.next_index += 1;
            } else {
                // Still waiting for this external HTTP script to arrive.
                break;
            }
        }

        let all_done = self.next_index >= self.scripts.len();
        if all_done {
            self.rx = None;
        }
        let fire_dcl = all_done && !self.dispatched_dcl;
        if fire_dcl {
            self.dispatched_dcl = true;
        }
        (ready, errors, fire_dcl)
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.next_index < self.scripts.len()
    }
}
