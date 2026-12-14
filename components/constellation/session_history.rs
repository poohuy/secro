/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cmp::PartialEq;
use std::fmt;
use std::rc::Rc;

use embedder_traits::ViewportDetails;
use log::debug;
use rustc_hash::FxHashSet;
use servo_base::id::{BrowsingContextId, PipelineId, WebViewId};
use servo_constellation_traits::{LoadData, SerializedHistoryState};
use servo_url::ServoUrl;

use crate::browsingcontext::NewBrowsingContextInfo;
use crate::pipeline::DocumentStorageKey;

/// A retained history value may outlive the document that produced it.
#[derive(Debug)]
pub struct StoredHistoryState {
    pub(crate) owner: Rc<()>,
    pub(crate) partition: Option<DocumentStorageKey>,
    pub value: Box<SerializedHistoryState>,
}

impl StoredHistoryState {
    pub(crate) fn restore_for(
        &self,
        owner: &Rc<()>,
        partition: Option<&DocumentStorageKey>,
    ) -> Option<Box<SerializedHistoryState>> {
        (Rc::ptr_eq(&self.owner, owner) ||
            self.partition
                .as_ref()
                .is_some_and(|key| Some(key) == partition))
        .then(|| {
            Box::new(SerializedHistoryState {
                id: self.value.id,
                data: self.value.data.clone_serializable_data(),
            })
        })
    }
}

/// Represents the joint session history
/// <https://html.spec.whatwg.org/multipage/#joint-session-history>
#[derive(Debug)]
pub struct JointSessionHistory {
    /// Diffs used to traverse to past entries. The next traversal pops from the end.
    pub past: Vec<SessionHistoryDiff>,

    /// Diffs used to traverse to future entries. The next traversal pops from the end.
    pub future: Vec<SessionHistoryDiff>,
}

impl JointSessionHistory {
    pub fn new() -> JointSessionHistory {
        JointSessionHistory {
            past: Vec::new(),
            future: Vec::new(),
        }
    }

    pub fn history_length(&self) -> usize {
        self.past.len() + 1 + self.future.len()
    }

    /// Project all joint entries onto the top-level address displayed by the embedder.
    pub fn top_level_urls(
        &self,
        view: WebViewId,
        current: ServoUrl,
        resolve: impl Fn(&NeedsToReload) -> Option<ServoUrl>,
    ) -> (Vec<ServoUrl>, usize) {
        let next_url = |previous: &mut ServoUrl, diff: &SessionHistoryDiff, forward: bool| {
            match diff {
                SessionHistoryDiff::BrowsingContext {
                    browsing_context_id,
                    old_reloader,
                    new_reloader,
                    ..
                } if *browsing_context_id == view => {
                    if let Some(url) = resolve(if forward { new_reloader } else { old_reloader }) {
                        *previous = url;
                    }
                },
                SessionHistoryDiff::Pipeline {
                    browsing_context_id,
                    old_url,
                    new_url,
                    ..
                } if *browsing_context_id == view => {
                    *previous = if forward { new_url } else { old_url }.clone();
                },
                _ => {},
            }
            Some(previous.clone())
        };
        let mut entries: Vec<_> = self
            .past
            .iter()
            .rev()
            .scan(current.clone(), |previous, diff| {
                next_url(previous, diff, false)
            })
            .collect();
        entries.reverse();
        let index = entries.len();
        entries.push(current.clone());
        entries.extend(
            self.future
                .iter()
                .rev()
                .scan(current, |previous, diff| next_url(previous, diff, true)),
        );
        (entries, index)
    }

    /// Append an entry and return live documents reachable only through discarded forward entries.
    pub fn push_diff(&mut self, diff: SessionHistoryDiff) -> FxHashSet<PipelineId> {
        debug!("pushing a past entry; removing future");
        self.past.push(diff);
        let mut discarded: FxHashSet<_> = self
            .future
            .drain(..)
            .filter_map(|entry| entry.alive_new_pipeline())
            .collect();
        if !discarded.is_empty() {
            for entry in &self.past {
                match entry {
                    SessionHistoryDiff::BrowsingContext {
                        old_reloader,
                        new_reloader,
                        ..
                    } => {
                        for id in [old_reloader, new_reloader]
                            .into_iter()
                            .filter_map(NeedsToReload::alive_pipeline_id)
                        {
                            discarded.remove(&id);
                        }
                    },
                    SessionHistoryDiff::Pipeline {
                        pipeline_reloader, ..
                    } => {
                        if let Some(id) = pipeline_reloader.alive_pipeline_id() {
                            discarded.remove(&id);
                        }
                    },
                }
            }
        }
        discarded
    }

    pub fn replace_reloader(&mut self, old_reloader: NeedsToReload, new_reloader: NeedsToReload) {
        for diff in self.past.iter_mut().chain(self.future.iter_mut()) {
            diff.replace_reloader(&old_reloader, &new_reloader);
        }
    }

    pub fn replace_history_state(
        &mut self,
        pipeline_id: PipelineId,
        state: Option<Rc<StoredHistoryState>>,
        url: ServoUrl,
    ) {
        if let Some(SessionHistoryDiff::Pipeline {
            new_state, new_url, ..
        }) = self.past.iter_mut().rev().find(|diff| match diff {
            SessionHistoryDiff::Pipeline {
                pipeline_reloader: NeedsToReload::No(id),
                ..
            } => pipeline_id == *id,
            _ => false,
        }) {
            *new_state = state.clone();
            *new_url = url.clone();
        }

        if let Some(SessionHistoryDiff::Pipeline {
            old_state, old_url, ..
        }) = self.future.iter_mut().rev().find(|diff| match diff {
            SessionHistoryDiff::Pipeline {
                pipeline_reloader: NeedsToReload::No(id),
                ..
            } => pipeline_id == *id,
            _ => false,
        }) {
            *old_state = state;
            *old_url = url;
        }
    }

    pub fn remove_entries_for_browsing_context(&mut self, context_id: BrowsingContextId) {
        debug!("{}: Removing entries for browsing context", context_id);
        self.past.retain(|diff| match diff {
            SessionHistoryDiff::BrowsingContext {
                browsing_context_id,
                ..
            } |
            SessionHistoryDiff::Pipeline {
                browsing_context_id,
                ..
            } => *browsing_context_id != context_id,
        });
        self.future.retain(|diff| match diff {
            SessionHistoryDiff::BrowsingContext {
                browsing_context_id,
                ..
            } |
            SessionHistoryDiff::Pipeline {
                browsing_context_id,
                ..
            } => *browsing_context_id != context_id,
        });
    }
}

/// Represents a pending change in a session history, that will be applied
/// once the new pipeline has loaded and completed initial layout / paint.
#[derive(Debug)]
pub struct SessionHistoryChange {
    /// The browsing context to change.
    pub browsing_context_id: BrowsingContextId,

    /// The top-level browsing context ancestor.
    pub webview_id: WebViewId,

    /// The pipeline for the document being loaded.
    pub new_pipeline_id: PipelineId,

    /// The old pipeline that the new pipeline should replace.
    pub replace: Option<NeedsToReload>,

    /// Holds data for not-yet constructed browsing contexts that are not
    /// easily available when they need to be constructed.
    pub new_browsing_context_info: Option<NewBrowsingContextInfo>,

    /// The size and hidpi scale factor of the viewport for the browsing context.
    pub viewport_details: ViewportDetails,
}

/// Represents a pipeline or discarded pipeline in a history entry.
// FIXME: https://github.com/servo/servo/issues/34591
#[expect(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum NeedsToReload {
    /// Represents a pipeline that has not been discarded
    No(PipelineId),
    /// Represents a pipeline that has been discarded and must be reloaded with the given `LoadData`
    /// if ever traversed to.
    Yes(PipelineId, LoadData, Option<Rc<StoredHistoryState>>),
}

impl fmt::Display for NeedsToReload {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            NeedsToReload::No(pipeline_id) => write!(fmt, "Alive({})", pipeline_id),
            NeedsToReload::Yes(pipeline_id, ..) => write!(fmt, "Dead({})", pipeline_id),
        }
    }
}

impl NeedsToReload {
    pub fn alive_pipeline_id(&self) -> Option<PipelineId> {
        match *self {
            NeedsToReload::No(pipeline_id) => Some(pipeline_id),
            NeedsToReload::Yes(..) => None,
        }
    }
}

// Custom `PartialEq` that only compares the `PipelineId`s of the same variants while ignoring `LoadData`
impl PartialEq for NeedsToReload {
    fn eq(&self, other: &NeedsToReload) -> bool {
        match *self {
            NeedsToReload::No(pipeline_id) => match *other {
                NeedsToReload::No(other_pipeline_id) => pipeline_id == other_pipeline_id,
                _ => false,
            },
            NeedsToReload::Yes(pipeline_id, ..) => match *other {
                NeedsToReload::Yes(other_pipeline_id, ..) => pipeline_id == other_pipeline_id,
                _ => false,
            },
        }
    }
}

/// Represents a the difference between two adjacent session history entries.
// FIXME: https://github.com/servo/servo/issues/34591
#[expect(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum SessionHistoryDiff {
    /// Represents a diff where the active pipeline of an entry changed.
    BrowsingContext {
        /// The browsing context whose pipeline changed
        browsing_context_id: BrowsingContextId,
        /// The previous pipeline (used when traversing into the past)
        old_reloader: NeedsToReload,
        /// The next pipeline (used when traversing into the future)
        new_reloader: NeedsToReload,
    },
    /// Represents a diff where the active state of a pipeline changed.
    Pipeline {
        /// Used to project only the top-level URL into browser history, including after eviction.
        browsing_context_id: BrowsingContextId,
        /// The pipeline whose history state changed.
        pipeline_reloader: NeedsToReload,
        /// The previous classic history state.
        old_state: Option<Rc<StoredHistoryState>>,
        /// The old url
        old_url: ServoUrl,
        /// The next classic history state.
        new_state: Option<Rc<StoredHistoryState>>,
        /// The new url
        new_url: ServoUrl,
    },
}

impl SessionHistoryDiff {
    /// Returns the old pipeline id if that pipeline is still alive, otherwise returns `None`
    pub fn alive_old_pipeline(&self) -> Option<PipelineId> {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref old_reloader, ..
            } => match *old_reloader {
                NeedsToReload::No(pipeline_id) => Some(pipeline_id),
                NeedsToReload::Yes(..) => None,
            },
            _ => None,
        }
    }

    /// Returns the new pipeline id if that pipeline is still alive, otherwise returns `None`
    pub fn alive_new_pipeline(&self) -> Option<PipelineId> {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref new_reloader, ..
            } => match *new_reloader {
                NeedsToReload::No(pipeline_id) => Some(pipeline_id),
                NeedsToReload::Yes(..) => None,
            },
            _ => None,
        }
    }

    /// Replaces all occurances of the replaced pipeline with a new pipeline
    pub fn replace_reloader(
        &mut self,
        replaced_reloader: &NeedsToReload,
        reloader: &NeedsToReload,
    ) {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref mut old_reloader,
                ref mut new_reloader,
                ..
            } => {
                if *old_reloader == *replaced_reloader {
                    *old_reloader = reloader.clone();
                }
                if *new_reloader == *replaced_reloader {
                    *new_reloader = reloader.clone();
                }
            },
            SessionHistoryDiff::Pipeline {
                ref mut pipeline_reloader,
                ..
            } => {
                if *pipeline_reloader == *replaced_reloader {
                    *pipeline_reloader = reloader.clone();
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use net_traits::pub_domains::Site;
    use servo_base::id::{
        HistoryStateId, Index, PipelineNamespaceId, TEST_PIPELINE_ID, TEST_WEBVIEW_ID,
    };
    use servo_constellation_traits::StructuredSerializedData;

    use super::*;

    fn diff(context: BrowsingContextId, old: &str, new: &str) -> SessionHistoryDiff {
        SessionHistoryDiff::Pipeline {
            pipeline_reloader: NeedsToReload::No(TEST_PIPELINE_ID),
            browsing_context_id: context,
            old_url: ServoUrl::parse(old).expect("valid test URL"),
            new_url: ServoUrl::parse(new).expect("valid test URL"),
            old_state: None,
            new_state: None,
        }
    }

    #[test]
    fn child_history_never_supplies_a_top_level_url_in_either_direction() {
        let top = BrowsingContextId::from(TEST_WEBVIEW_ID);
        let child = BrowsingContextId {
            namespace_id: PipelineNamespaceId(8),
            index: Index::new(9).expect("nonzero test index"),
        };
        let current = ServoUrl::parse("https://parent.test/b").expect("valid test URL");
        let mut history = JointSessionHistory::new();
        history.push_diff(diff(top, "https://parent.test/a", current.as_str()));
        history.push_diff(diff(
            child,
            "https://frame.test/old",
            "https://frame.test/new",
        ));
        history
            .future
            .push(diff(top, current.as_str(), "https://parent.test/c"));
        history.future.push(diff(
            child,
            "https://frame.test/new",
            "https://frame.test/next",
        ));
        let (urls, index) = history.top_level_urls(TEST_WEBVIEW_ID, current, |_| None);
        assert_eq!(index, 2);
        let urls: Vec<_> = urls.iter().map(ServoUrl::as_str).collect();
        assert_eq!(
            urls,
            [
                "https://parent.test/a",
                "https://parent.test/b",
                "https://parent.test/b",
                "https://parent.test/b",
                "https://parent.test/c"
            ]
        );
        history.remove_entries_for_browsing_context(child);
        assert_eq!(history.history_length(), 3);
    }

    #[test]
    fn pushing_after_traversal_retires_only_unreachable_live_documents() {
        let context = BrowsingContextId::from(TEST_WEBVIEW_ID);
        let current = TEST_PIPELINE_ID;
        let discarded = PipelineId {
            namespace_id: current.namespace_id,
            index: Index::new(41).expect("nonzero test index"),
        };
        let retained = PipelineId {
            namespace_id: current.namespace_id,
            index: Index::new(42).expect("nonzero test index"),
        };
        let navigate = |old, new| SessionHistoryDiff::BrowsingContext {
            browsing_context_id: context,
            old_reloader: NeedsToReload::No(old),
            new_reloader: NeedsToReload::No(new),
        };
        let mut history = JointSessionHistory::new();
        history.past.push(navigate(retained, current));
        history.future.push(navigate(discarded, retained));
        history.future.push(navigate(current, discarded));
        let retired = history.push_diff(diff(
            context,
            "https://page.test/",
            "https://page.test/#one",
        ));
        assert_eq!(retired.into_iter().collect::<Vec<_>>(), [discarded]);
        assert!(history.future.is_empty());
        assert_eq!(history.history_length(), 3);
    }

    #[test]
    fn replacing_current_state_updates_only_its_nearest_entries() {
        let top = BrowsingContextId::from(TEST_WEBVIEW_ID);
        let mut history = JointSessionHistory::new();
        let urls = [
            "https://page.test/a",
            "https://page.test/b",
            "https://page.test/c",
            "https://page.test/d",
            "https://page.test/e",
        ];
        history.push_diff(diff(top, urls[0], urls[1]));
        history.push_diff(diff(top, urls[1], urls[2]));
        history.future.push(diff(top, urls[3], urls[4]));
        history.future.push(diff(top, urls[2], urls[3]));
        let current = ServoUrl::parse("https://page.test/replaced").expect("valid test URL");
        history.replace_history_state(TEST_PIPELINE_ID, None, current.clone());
        let SessionHistoryDiff::Pipeline { new_url, .. } = &history.past[0] else {
            unreachable!()
        };
        assert_eq!(new_url.as_str(), urls[1]);
        let SessionHistoryDiff::Pipeline { new_url, .. } = &history.past[1] else {
            unreachable!()
        };
        assert_eq!(new_url, &current);
        let SessionHistoryDiff::Pipeline { old_url, .. } = &history.future[0] else {
            unreachable!()
        };
        assert_eq!(old_url.as_str(), urls[3]);
        let SessionHistoryDiff::Pipeline { old_url, .. } = &history.future[1] else {
            unreachable!()
        };
        assert_eq!(old_url, &current);
    }

    #[test]
    fn restoring_history_data_requires_the_document_or_its_confirmed_partition() {
        let owner = Rc::new(());
        let other = Rc::new(());
        let origin = ServoUrl::parse("https://page.test/")
            .expect("valid test URL")
            .origin();
        let key = DocumentStorageKey {
            is_private: false,
            top_level_site: Site::from_origin(&origin),
            origin,
            cross_site: false,
        };
        let state = StoredHistoryState {
            owner: owner.clone(),
            partition: Some(key.clone()),
            value: Box::new(SerializedHistoryState {
                id: HistoryStateId {
                    namespace_id: PipelineNamespaceId(2),
                    index: Index::new(1).expect("nonzero test index"),
                },
                data: StructuredSerializedData {
                    serialized: b"entry".to_vec().into(),
                    ..Default::default()
                },
            }),
        };
        assert_eq!(
            &*state
                .restore_for(&owner, None)
                .expect("authorized state restoration")
                .data
                .serialized,
            &b"entry"[..]
        );
        assert_eq!(
            state
                .restore_for(&other, Some(&key))
                .expect("authorized state restoration")
                .id,
            state.value.id
        );
        assert!(state.restore_for(&other, None).is_none());
        let mut different = key.clone();
        different.is_private = true;
        assert!(state.restore_for(&other, Some(&different)).is_none());
        different = key;
        different.cross_site = true;
        assert!(state.restore_for(&other, Some(&different)).is_none());
    }
}
