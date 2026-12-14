/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::io;

use cookie::Cookie;
use embedder_traits::{
    AuthenticationResponse, EmbedderControlId, WebResourceRequest, WebResourceResponseMsg,
};
use net_traits::CookieOperationId;
use parking_lot::Mutex;
use servo_base::id::WebViewId;
use servo_url::ServoUrl;
use tokio::sync::mpsc;
use tokio::sync::oneshot::Sender as TokioOneshotSender;

pub(crate) const MAX_INTERCEPTED_BODY: usize = 32 * 1024 * 1024;

struct ResponseProgress {
    started: bool,
    bytes: usize,
    terminal: Option<mpsc::OwnedPermit<WebResourceResponseMsg>>,
}

/// A bounded response stream. A dedicated slot allows cancellation or completion even
/// when all data slots are occupied.
pub struct ResourceResponseSender {
    sender: mpsc::Sender<WebResourceResponseMsg>,
    progress: Mutex<ResponseProgress>,
    max_body: usize,
}

impl ResourceResponseSender {
    pub fn channel() -> (Self, mpsc::Receiver<WebResourceResponseMsg>) {
        Self::with_limits(32, MAX_INTERCEPTED_BODY)
    }

    fn with_limits(
        events: usize,
        max_body: usize,
    ) -> (Self, mpsc::Receiver<WebResourceResponseMsg>) {
        let (sender, receiver) = mpsc::channel(events + 1);
        let terminal = sender
            .clone()
            .try_reserve_owned()
            .expect("new channel has a terminal slot");
        (
            Self {
                sender,
                progress: Mutex::new(ResponseProgress {
                    started: false,
                    bytes: 0,
                    terminal: Some(terminal),
                }),
                max_body,
            },
            receiver,
        )
    }

    pub fn is_closed(&self) -> bool {
        self.sender.is_closed() || self.progress.lock().terminal.is_none()
    }

    fn fail(progress: &mut ResponseProgress, kind: io::ErrorKind) -> io::Error {
        if let Some(permit) = progress.terminal.take() {
            permit.send(WebResourceResponseMsg::CancelLoad);
        }
        kind.into()
    }

    fn enqueue(
        &self,
        data_slot: mpsc::Permit<'_, WebResourceResponseMsg>,
        mut msg: WebResourceResponseMsg,
        progress: &mut ResponseProgress,
    ) -> io::Result<()> {
        if progress.terminal.is_none() || self.sender.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        match &mut msg {
            WebResourceResponseMsg::Start(head) if !progress.started => {
                let metadata = head.headers.iter().fold(
                    head.status_message
                        .capacity()
                        .saturating_add(head.url.as_str().len()),
                    |n, (k, v)| n.saturating_add(k.as_str().len()).saturating_add(v.len()),
                );
                if head.headers.len() > 256 || metadata > 128 * 1024 {
                    return Err(Self::fail(progress, io::ErrorKind::InvalidData));
                }
                progress.started = true;
            },
            WebResourceResponseMsg::SendBodyData(chunk) if progress.started => {
                if chunk.len() > self.max_body - progress.bytes {
                    return Err(Self::fail(progress, io::ErrorKind::InvalidData));
                }
                // An embedder can pass a tiny slice in a vector with a large spare capacity.
                if chunk.capacity() > chunk.len() {
                    *chunk = std::mem::take(chunk).into_boxed_slice().into_vec();
                }
                progress.bytes += chunk.len();
            },
            _ => return Err(Self::fail(progress, io::ErrorKind::InvalidData)),
        }
        data_slot.send(msg);
        Ok(())
    }

    pub fn send(&self, msg: WebResourceResponseMsg) -> io::Result<()> {
        let mut progress = self.progress.lock();
        if self.sender.is_closed() || progress.terminal.is_none() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if matches!(
            msg,
            WebResourceResponseMsg::FinishLoad |
                WebResourceResponseMsg::CancelLoad |
                WebResourceResponseMsg::DoNotIntercept
        ) {
            if (matches!(msg, WebResourceResponseMsg::FinishLoad) && !progress.started) ||
                (matches!(msg, WebResourceResponseMsg::DoNotIntercept) && progress.started)
            {
                return Err(Self::fail(&mut progress, io::ErrorKind::InvalidData));
            }
            progress
                .terminal
                .take()
                .expect("checked terminal slot")
                .send(msg);
            return Ok(());
        }
        let slot = self.sender.try_reserve().map_err(|error| {
            let kind = if matches!(error, mpsc::error::TrySendError::Full(_)) {
                io::ErrorKind::WouldBlock
            } else {
                io::ErrorKind::BrokenPipe
            };
            Self::fail(&mut progress, kind)
        })?;
        self.enqueue(slot, msg, &mut progress)
    }

    /// Wait for queue capacity without blocking an embedder or network thread.
    pub async fn send_body_data_when_ready(&mut self, chunk: Vec<u8>) -> io::Result<()> {
        if self.is_closed() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if chunk.len() > self.max_body - self.progress.get_mut().bytes {
            return Err(Self::fail(
                self.progress.get_mut(),
                io::ErrorKind::InvalidData,
            ));
        }
        let slot = self
            .sender
            .reserve()
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        self.enqueue(
            slot,
            WebResourceResponseMsg::SendBodyData(chunk),
            &mut self.progress.lock(),
        )
    }
}

impl Drop for ResourceResponseSender {
    fn drop(&mut self) {
        let state = self.progress.get_mut();
        if let Some(permit) = state.terminal.take() {
            permit.send(if state.started {
                WebResourceResponseMsg::CancelLoad
            } else {
                WebResourceResponseMsg::DoNotIntercept
            });
        }
    }
}

/// Messages sent from the network threads to the embedder.
pub enum NetToEmbedderMsg {
    LocalNetworkAccess(
        net_traits::request::LocalNetworkAccess,
        TokioOneshotSender<bool>,
    ),
    /// Open file dialog to select files. Set boolean flag to true allows to select multiple files.
    SelectFiles(
        EmbedderControlId,
        embedder_traits::FileSelectionToken,
        servo_url::ImmutableOrigin,
        TokioOneshotSender<Option<embedder_traits::ApprovedFileSelection>>,
    ),
    WebResourceRequested(
        Option<WebViewId>,
        WebResourceRequest,
        ResourceResponseSender,
    ),
    /// Request authentication for a load or navigation from the embedder.
    RequestAuthentication(
        WebViewId,
        ServoUrl,
        bool, /* for proxy */
        TokioOneshotSender<Option<AuthenticationResponse>>,
    ),
    /// Response to an asynchronous request from SiteDataManager with cookies result.
    EmbedderCookieOperationResponseWithCookies(CookieOperationId, Vec<Cookie<'static>>),
    /// Response to an asynchronous request from SiteDataManager.
    EmbedderCookieOperationResponse(CookieOperationId),
    EmbedderCookiesCleared(CookieOperationId, Result<(), net_traits::SiteDataError>),
    /// No further replies are required to finish this embedder operation.
    CookieOperationFailed(CookieOperationId, net_traits::SiteDataError),
}

#[cfg(test)]
mod stream_tests {
    use embedder_traits::WebResourceResponse;
    use url::Url;

    use super::*;

    fn start(sender: &ResourceResponseSender) {
        let response = WebResourceResponse::new(Url::parse("https://resource.test/").unwrap());
        sender
            .send(WebResourceResponseMsg::Start(response))
            .unwrap();
    }

    #[test]
    fn quota_failure_preserves_terminal_slot_and_cannot_finish_a_partial_response() {
        for (slots, budget, expected) in [
            (1, 8, io::ErrorKind::WouldBlock),
            (4, 3, io::ErrorKind::InvalidData),
        ] {
            let (sender, mut events) = ResourceResponseSender::with_limits(slots, budget);
            start(&sender);
            assert!(matches!(
                events.try_recv(),
                Ok(WebResourceResponseMsg::Start(_))
            ));
            sender
                .send(WebResourceResponseMsg::SendBodyData(vec![1, 2]))
                .unwrap();
            let error = sender
                .send(WebResourceResponseMsg::SendBodyData(vec![3, 4]))
                .unwrap_err();
            assert_eq!(error.kind(), expected);
            assert!(sender.send(WebResourceResponseMsg::FinishLoad).is_err());
            assert!(matches!(
                events.try_recv(),
                Ok(WebResourceResponseMsg::SendBodyData(_))
            ));
            assert!(matches!(
                events.try_recv(),
                Ok(WebResourceResponseMsg::CancelLoad)
            ));
            drop(sender);
            assert!(events.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn async_chunks_wait_for_capacity_and_wake_when_the_consumer_closes() {
        let (mut sender, mut events) = ResourceResponseSender::with_limits(1, 8);
        start(&sender);
        let mut pending = Box::pin(sender.send_body_data_when_ready(vec![1, 2]));
        assert!(
            pending
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        assert!(matches!(
            events.recv().await,
            Some(WebResourceResponseMsg::Start(_))
        ));
        pending.await.unwrap();
        let mut next = Box::pin(sender.send_body_data_when_ready(vec![3, 4]));
        assert!(
            next.as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        drop(events);
        assert_eq!(next.await.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    }
}
