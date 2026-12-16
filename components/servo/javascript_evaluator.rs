/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use embedder_traits::{JSValue, JavaScriptEvaluationError, JavaScriptEvaluationId};
use log::warn;
use rustc_hash::FxHashMap;
use servo_base::id::WebViewId;
use servo_constellation_traits::EmbedderToConstellationMessage;

use crate::proxies::ConstellationProxy;

pub(crate) type EvaluationCallback = Box<dyn FnOnce(Result<JSValue, JavaScriptEvaluationError>)>;

struct PendingEvaluation {
    webview_id: WebViewId,
    callback: EvaluationCallback,
}

pub(crate) struct JavaScriptEvaluator {
    current_id: JavaScriptEvaluationId,
    constellation_proxy: ConstellationProxy,
    pending_evaluations: FxHashMap<JavaScriptEvaluationId, PendingEvaluation>,
}

impl JavaScriptEvaluator {
    pub(crate) fn new(constellation_proxy: ConstellationProxy) -> Self {
        Self {
            current_id: JavaScriptEvaluationId(0),
            constellation_proxy,
            pending_evaluations: Default::default(),
        }
    }

    fn generate_id(&mut self) -> JavaScriptEvaluationId {
        let next_id = JavaScriptEvaluationId(self.current_id.0 + 1);
        std::mem::replace(&mut self.current_id, next_id)
    }

    pub(crate) fn evaluate(
        &mut self,
        webview_id: WebViewId,
        script: String,
        callback: EvaluationCallback,
    ) {
        let evaluation_id = self.generate_id();
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::EvaluateJavaScript(
                webview_id,
                evaluation_id,
                script,
            ));
        self.pending_evaluations.insert(
            evaluation_id,
            PendingEvaluation {
                webview_id,
                callback,
            },
        );
    }

    /// Remove all pending evaluation callbacks without invoking them. The
    /// caller must drop the returned callbacks after releasing any outer
    /// `RefCell` borrow on this evaluator.
    pub(crate) fn take_pending(&mut self) -> Vec<EvaluationCallback> {
        std::mem::take(&mut self.pending_evaluations)
            .into_values()
            .map(|pending| pending.callback)
            .collect()
    }

    /// Remove pending evaluation callbacks belonging to `webview_id` without
    /// invoking them. The caller must drop the returned callbacks after
    /// releasing any outer `RefCell` borrow on this evaluator.
    pub(crate) fn take_for_webview(&mut self, webview_id: WebViewId) -> Vec<EvaluationCallback> {
        let ids: Vec<JavaScriptEvaluationId> = self
            .pending_evaluations
            .iter()
            .filter_map(|(id, pending)| (pending.webview_id == webview_id).then_some(*id))
            .collect();
        ids.into_iter()
            .filter_map(|id| self.pending_evaluations.remove(&id))
            .map(|pending| pending.callback)
            .collect()
    }

    /// Remove the callback for a completed evaluation without invoking it so
    /// the caller can invoke it after releasing the outer `RefCell` borrow.
    pub(crate) fn take_finished(
        &mut self,
        evaluation_id: JavaScriptEvaluationId,
    ) -> Option<EvaluationCallback> {
        let Some(pending) = self.pending_evaluations.remove(&evaluation_id) else {
            // A WebView or Servo teardown may have cancelled this evaluation
            // while a late result was already in flight.
            warn!("Received request to finish unknown JavaScript evaluation.");
            return None;
        };
        Some(pending.callback)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use embedder_traits::JavaScriptEvaluationId;
    use servo_base::id::{BrowsingContextId, WebViewId};

    use super::JavaScriptEvaluator;
    use crate::proxies::ConstellationProxy;

    #[test]
    fn cancelled_evaluations_do_not_invoke_callbacks() {
        let (proxy, _receiver) = ConstellationProxy::new();
        let mut evaluator = JavaScriptEvaluator::new(proxy);
        let webview_id = WebViewId::mock_for_testing(
            BrowsingContextId::from_string("BrowsingContext(1,1)").unwrap(),
        );

        let called = Rc::new(Cell::new(false));
        let callback_called = called.clone();
        evaluator.evaluate(
            webview_id,
            "1".to_owned(),
            Box::new(move |_| callback_called.set(true)),
        );
        let cancelled = evaluator.take_for_webview(webview_id);
        assert_eq!(cancelled.len(), 1);
        assert!(evaluator.pending_evaluations.is_empty());
        drop(cancelled);
        assert!(evaluator.take_finished(JavaScriptEvaluationId(0)).is_none());
        assert!(!called.get());

        let called = Rc::new(Cell::new(false));
        let callback_called = called.clone();
        evaluator.evaluate(
            webview_id,
            "2".to_owned(),
            Box::new(move |_| callback_called.set(true)),
        );
        let cancelled = evaluator.take_pending();
        assert_eq!(cancelled.len(), 1);
        assert!(evaluator.pending_evaluations.is_empty());
        drop(cancelled);
        assert!(evaluator.take_finished(JavaScriptEvaluationId(1)).is_none());
        assert!(!called.get());
    }
}
