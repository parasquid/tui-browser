use crate::SharedDocument;
use blitz_dom::NodeId;
use deno_core::OpState;
use std::collections::HashMap;

/// Tracks whether JavaScript has mutated the live DOM since the last resolve/paint pass.
#[derive(Default)]
pub(crate) struct DomMutationTracker {
    dirty: bool,
}

impl DomMutationTracker {
    pub(crate) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub(crate) fn take_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.dirty, false)
    }
}

/// Maps live Blitz [`NodeId`]s to monotonic `i32` handles for V8 element wrappers.
///
/// Uses `O(1)` lookup with lazy stale-node eviction so repeated queries return identical
/// JS wrapper identities without scanning the whole handle table on every lookup.
#[derive(Default)]
pub(crate) struct DomHandleRegistry {
    next_handle: i32,
    nodes_by_handle: HashMap<i32, NodeId>,
    handles_by_node: HashMap<NodeId, i32>,
}

impl DomHandleRegistry {
    pub(crate) fn handle_for(&mut self, id: NodeId) -> Option<i32> {
        if let Some(&handle) = self.handles_by_node.get(&id) {
            return Some(handle);
        }
        let handle = if self.next_handle == 0 {
            1
        } else {
            self.next_handle.checked_add(1)?
        };
        if handle <= 0 {
            return None;
        }
        self.next_handle = handle;
        self.nodes_by_handle.insert(handle, id);
        self.handles_by_node.insert(id, handle);
        Some(handle)
    }

    pub(crate) fn node_for(&self, handle: i32) -> Option<NodeId> {
        (handle > 0)
            .then(|| self.nodes_by_handle.get(&handle).copied())
            .flatten()
    }

    pub(crate) fn remove_handle(&mut self, handle: i32) {
        if let Some(node_id) = self.nodes_by_handle.remove(&handle)
            && self.handles_by_node.get(&node_id) == Some(&handle)
        {
            self.handles_by_node.remove(&node_id);
        }
    }

    pub(crate) fn remove_node(&mut self, id: NodeId) {
        if let Some(handle) = self.handles_by_node.remove(&id) {
            self.nodes_by_handle.remove(&handle);
        }
    }
}

pub(crate) fn mark_dom_dirty(state: &mut OpState) {
    state.borrow_mut::<DomMutationTracker>().mark_dirty();
}

pub(crate) fn register_node(state: &mut OpState, id: NodeId) -> i32 {
    let exists = state
        .borrow::<SharedDocument>()
        .borrow()
        .get_node(id)
        .is_some();
    let registry = state.borrow_mut::<DomHandleRegistry>();
    if !exists {
        registry.remove_node(id);
        return -1;
    }
    registry.handle_for(id).unwrap_or(-3)
}

pub(crate) fn live_node_for(state: &mut OpState, handle: i32) -> Option<NodeId> {
    let node_id = state.borrow::<DomHandleRegistry>().node_for(handle)?;
    let exists = state
        .borrow::<SharedDocument>()
        .borrow()
        .get_node(node_id)
        .is_some();
    if exists {
        Some(node_id)
    } else {
        state.borrow_mut::<DomHandleRegistry>().remove_handle(handle);
        None
    }
}
