use crate::SharedDocument;
use blitz_dom::NodeId;
use deno_core::{Extension, JsRuntime, OpDecl, OpState, RuntimeOptions, op2};
use std::borrow::Cow;
use std::rc::Rc;

const DOM_SHIM: &str = r#"
globalThis.document = {
  querySelector(selector) {
    const id = Deno.core.ops.op_dom_query(String(selector));
    if (id < 0) return null;
    return {
      get textContent() { return Deno.core.ops.op_dom_text_content(id); },
      set textContent(value) { Deno.core.ops.op_dom_set_text(id, String(value)); }
    };
  }
};
"#;

const DOM_OPS: &[OpDecl] = &[op_dom_query(), op_dom_text_content(), op_dom_set_text()];

#[op2(fast)]
#[smi]
fn op_dom_query(state: &mut OpState, #[string] selector: String) -> i32 {
    let document = state.borrow::<SharedDocument>().borrow();
    document
        .query_selector(&selector)
        .ok()
        .flatten()
        .map(|id| id.as_u64() as i32)
        .unwrap_or(-1)
}

#[op2]
#[string]
fn op_dom_text_content(state: &mut OpState, #[smi] raw_id: i32) -> String {
    let Some(id) = node_id(raw_id) else {
        return String::new();
    };
    let document = state.borrow::<SharedDocument>().borrow();
    document
        .get_node(id)
        .map(|node| node.text_content())
        .unwrap_or_default()
}

#[op2(fast)]
fn op_dom_set_text(state: &mut OpState, #[smi] raw_id: i32, #[string] value: String) {
    let Some(id) = node_id(raw_id) else {
        return;
    };
    let shared = Rc::clone(state.borrow::<SharedDocument>());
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

fn node_id(raw_id: i32) -> Option<NodeId> {
    (raw_id >= 0).then(|| NodeId::from_u64(raw_id as u64))
}

pub struct PageRuntime {
    runtime: JsRuntime,
}

impl PageRuntime {
    pub fn new(document: SharedDocument, page_script: String) -> anyhow::Result<Self> {
        let extension = Extension {
            name: "blitz_dom_bridge",
            ops: Cow::Borrowed(DOM_OPS),
            ..Default::default()
        };
        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![extension],
            ..Default::default()
        });
        runtime.op_state().borrow_mut().put(document);
        runtime.execute_script("blitz-dom-shim.js", DOM_SHIM)?;
        runtime.execute_script("page.js", page_script)?;
        Ok(Self { runtime })
    }

    pub fn run_handler(&mut self, handler_source: &str) -> anyhow::Result<()> {
        self.runtime
            .execute_script("button-click.js", handler_source.to_owned())?;
        Ok(())
    }
}
