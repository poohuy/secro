/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use content_security_policy::Destination;
use embedder_traits::{GenericEmbedderProxy, WebResourceRequest, WebResourceResponseMsg};
use net_traits::http_status::HttpStatus;
use net_traits::request::Request;
use net_traits::response::{Response, ResponseBody};
use net_traits::{NetworkError, ResourceFetchTimingContainer};

use crate::embedder::{MAX_INTERCEPTED_BODY, NetToEmbedderMsg, ResourceResponseSender};

#[derive(Clone)]
pub struct RequestInterceptor {
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
}

impl RequestInterceptor {
    pub fn new(embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>) -> RequestInterceptor {
        RequestInterceptor { embedder_proxy }
    }

    pub(crate) async fn intercept_request(
        &self,
        request: &Request,
        timing_info: &ResourceFetchTimingContainer,
    ) -> Option<Response> {
        let (sender, mut receiver) = ResourceResponseSender::channel();
        let is_for_main_frame = matches!(request.destination, Destination::Document);
        let web_resource_request = WebResourceRequest {
            method: request.method.clone(),
            url: request.current_url(),
            headers: request.headers.clone(),
            destination: request.destination,
            referrer_url: request.referrer.to_url().cloned(),
            is_for_main_frame,
            is_redirect: request.redirect_count > 0,
        };

        self.embedder_proxy
            .send(NetToEmbedderMsg::WebResourceRequested(
                request.target_webview_id,
                web_resource_request,
                sender,
            ));

        let mut response = None;
        let mut body = Vec::new();
        while let Some(message) = receiver.recv().await {
            match message {
                WebResourceResponseMsg::Start(head) if response.is_none() => {
                    let mut result = Response::new(head.url.into(), timing_info.inner().clone());
                    result.headers = head.headers;
                    result.status = HttpStatus::new(head.status_code, head.status_message);
                    response = Some(result);
                },
                WebResourceResponseMsg::SendBodyData(chunk) if response.is_some() => {
                    let needed = body.len().saturating_add(chunk.len());
                    if needed > MAX_INTERCEPTED_BODY ||
                        (needed > body.capacity() &&
                            body.try_reserve_exact(
                                needed
                                    .max(body.capacity().saturating_mul(2))
                                    .min(MAX_INTERCEPTED_BODY) -
                                    body.len(),
                            )
                            .is_err())
                    {
                        return Some(Response::network_error(NetworkError::LoadCancelled));
                    }
                    body.extend_from_slice(&chunk);
                },
                WebResourceResponseMsg::FinishLoad => {
                    let Some(result) = response else {
                        return Some(Response::network_error(NetworkError::LoadCancelled));
                    };
                    *result.body.lock() = ResponseBody::Done(body);
                    return Some(result);
                },
                WebResourceResponseMsg::DoNotIntercept if response.is_none() => return None,
                _ => return Some(Response::network_error(NetworkError::LoadCancelled)),
            }
        }
        // An unused responder may close normally. A started response must finish explicitly.
        response.map(|_| Response::network_error(NetworkError::LoadCancelled))
    }
}
