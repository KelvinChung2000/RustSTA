// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Annotated arc delays of a [`TimingSession`], keyed by [`SessionNodeKey`] (`STA-REQ-0905`,
//! `STA-REQ-0906`).

use std::collections::BTreeMap;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use rusteda_core::job::Diag;

use super::cone::{IncrementalStats, SessionNodeKey};
use super::edit::{DirtyTracker, SessionError};
use super::session::TimingSession;
use crate::engine::delay::annotate::DelayAnnotations;
use crate::engine::types::NodeId;

/// The annotations of a session by corner name.
pub(super) type SessionAnnotations = BTreeMap<String, DelayAnnotations<SessionNodeKey>>;

/// The annotations of an analysis by corner name.
pub(super) type NodeAnnotations = BTreeMap<String, Arc<DelayAnnotations<NodeId>>>;

/// `annotations` keyed by the nodes of the netlist whose keys `key_index` indexes; `T0093` for a
/// key that names no node of it (`STA-REQ-0905`).
pub(super) fn node_annotations(
    annotations: &SessionAnnotations,
    key_index: &FxHashMap<SessionNodeKey, NodeId>,
) -> Result<NodeAnnotations, Diag> {
    annotations
        .iter()
        .map(|(corner, a)| {
            let by_node = a.map_keys(|key| node_of(key_index, corner, key))?;
            Ok((corner.clone(), Arc::new(by_node)))
        })
        .collect()
}

pub(super) fn node_of(
    key_index: &FxHashMap<SessionNodeKey, NodeId>,
    corner: &str,
    key: SessionNodeKey,
) -> Result<NodeId, Diag> {
    key_index.get(&key).copied().ok_or_else(|| {
        Diag::error(
            "T0093",
            format!(
                "corner '{corner}': delay annotation key {key:?} names no node of the netlist \
                 (STA-REQ-0905)"
            ),
        )
    })
}

/// `annotations` keyed by the session keys `node_keys` of their nodes.
pub(super) fn session_annotations(
    annotations: &NodeAnnotations,
    node_keys: &[SessionNodeKey],
) -> SessionAnnotations {
    annotations
        .iter()
        .map(|(corner, a)| {
            let by_key = a
                .map_keys(|node| Ok::<_, std::convert::Infallible>(node_keys[node.index()]))
                .unwrap_or_else(|never| match never {});
            (corner.clone(), by_key)
        })
        .collect()
}

impl TimingSession {
    /// Replaces the annotated arc delays of `corner` with `annotations` (an empty set removes
    /// them) and re-times the session (`STA-REQ-0906`). On an error the previous annotations and
    /// analysis stay.
    pub fn set_delay_annotations(
        &mut self,
        corner: &str,
        annotations: DelayAnnotations<SessionNodeKey>,
    ) -> Result<IncrementalStats, SessionError> {
        let previous = if annotations.is_empty() {
            self.annotations.remove(corner)
        } else {
            self.annotations.insert(corner.to_owned(), annotations)
        };
        self.recompute(&DirtyTracker::default()).inspect_err(|_| {
            match previous {
                Some(p) => self.annotations.insert(corner.to_owned(), p),
                None => self.annotations.remove(corner),
            };
        })
    }

    /// The annotated arc delays of `corner`, if it has any.
    #[must_use]
    pub fn delay_annotations(&self, corner: &str) -> Option<&DelayAnnotations<SessionNodeKey>> {
        self.annotations.get(corner)
    }
}
