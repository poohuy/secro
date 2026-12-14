/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The websocket handler has three main responsibilities:
//! 1) initiate the initial HTTP connection and process the response
//! 2) ensure any DOM requests for sending/closing are propagated to the network
//! 3) transmit any incoming messages/closing to the DOM
//!
//! In order to accomplish this, the handler uses a long-running loop that selects
//! over events from the network and events from the DOM, using async/await to avoid
//! the need for a dedicated thread per websocket.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_tungstenite::WebSocketStream;
use async_tungstenite::tokio::{ConnectStream, client_async_tls_with_connector_and_config};
use futures::stream::StreamExt;
use headers::{
    Authorization, Connection, HeaderMapExt, SecWebsocketKey, SecWebsocketVersion, Upgrade,
};
use http::HeaderMap;
use http::header::{self, HeaderValue};
use log::{debug, trace, warn};
use net_traits::request::{Origin, Request, RequestBuilder, RequestMode};
use net_traits::{MessageData, WebSocketDomAction, WebSocketNetworkEvent};
use profile_traits::generic_callback::GenericCallback as ProfileGenericCallback;
use servo_base::generic_channel::CallbackSetter;
use tokio::select;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio_rustls::TlsConnector;
use tungstenite::Message;
use tungstenite::error::{Error, ProtocolError, UrlError};
use tungstenite::handshake::client::Response;
use tungstenite::protocol::CloseFrame;

use crate::async_runtime::spawn_task;
use crate::connector::TlsConfig;
use crate::http_loader::apply_response_credentials_and_hsts;

/// Create a Request object for the initial HTTP request.
/// This request contains `Origin`, `Sec-WebSocket-Protocol`, `Authorization`,
/// and related handshake headers. HTTP Fetch selects cookies before sending the request.
/// Returns an error if any header values are invalid or tungstenite cannot create
/// the desired request.
pub fn create_handshake_request(
    mut request: RequestBuilder,
) -> Result<net_traits::request::Request, Error> {
    let RequestMode::WebSocket {
        protocols,
        original_url,
    } = &request.mode
    else {
        return Err(Error::Url(UrlError::UnsupportedUrlScheme));
    };
    if request.method != http::Method::GET || request.body.is_some() {
        return Err(Error::Protocol(ProtocolError::WrongHttpMethod));
    }
    if &*request.url != original_url || original_url.fragment().is_some() {
        return Err(Error::Url(UrlError::UnsupportedUrlScheme));
    }
    net_traits::request::validate_websocket_protocols(protocols).map_err(|_| {
        Error::Protocol(ProtocolError::InvalidHeader(Box::new(
            header::SEC_WEBSOCKET_PROTOCOL,
        )))
    })?;
    let scheme = match request.url.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return Err(Error::Url(UrlError::UnsupportedUrlScheme)),
    };
    request
        .url
        .as_mut_url()
        .set_scheme(scheme)
        .map_err(|_| Error::Url(UrlError::UnsupportedUrlScheme))?;
    request.redirect_mode = net_traits::request::RedirectMode::Error;
    request.cache_mode = net_traits::request::CacheMode::NoStore;
    request.credentials_mode = net_traits::request::CredentialsMode::Include;
    request.service_workers_mode = net_traits::request::ServiceWorkersMode::None;
    let origin = match &request.origin {
        Origin::Origin(origin) => Some(origin),
        Origin::Client => request.client.as_ref().and_then(|client| {
            if let Origin::Origin(origin) = &client.origin {
                Some(origin)
            } else {
                None
            }
        }),
    };
    let mut headers = HeaderMap::new();
    headers.typed_insert(
        origin
            .map(crate::http_loader::serialize_origin)
            .unwrap_or(headers::Origin::NULL),
    );
    headers.insert(
        header::HOST,
        HeaderValue::from_str(
            &request.url.as_url()[url::Position::BeforeHost..url::Position::AfterPort],
        )?,
    );

    // https://websockets.spec.whatwg.org/#concept-websocket-establish
    // 3. Append (`Upgrade`, `websocket`) to request’s header list.
    headers.typed_insert(Upgrade::websocket());

    // 4. Append (`Connection`, `Upgrade`) to request’s header list.
    headers.typed_insert(Connection::upgrade());

    // 5. Let keyValue be a nonce consisting of a randomly selected 16-byte value that has been
    // forgiving-base64-encoded and isomorphic encoded.
    let mut nonce: [u8; 16] = [0; 16];
    rand::fill(&mut nonce);
    let sec_websocket_key_header: SecWebsocketKey = nonce.into();

    // 6. Append (`Sec-WebSocket-Key`, keyValue) to request’s header list.
    headers.typed_insert(sec_websocket_key_header);

    // 7. Append (`Sec-WebSocket-Version`, `13`) to request’s header list.
    headers.typed_insert(SecWebsocketVersion::V13);

    // 8. For each protocol in protocols, combine (`Sec-WebSocket-Protocol`, protocol) in request’s
    // header list.
    if !protocols.is_empty() {
        let protocols = protocols.join(",");
        headers.insert("Sec-WebSocket-Protocol", HeaderValue::from_str(&protocols)?);
    }

    if request.url.password().is_some() || request.url.username() != "" {
        headers.typed_insert(Authorization::basic(
            request.url.username(),
            request.url.password().unwrap_or(""),
        ));
    }
    Ok(request.headers(headers).build())
}

/// Validate the protocol selected by the server before committing handshake state.
fn selected_protocol(response: &Response, protocols: &[String]) -> Result<Option<String>, Error> {
    let selected = response.headers().get_all(header::SEC_WEBSOCKET_PROTOCOL);
    let mut values = selected.iter();
    match (values.next(), values.next()) {
        (None, None) if protocols.is_empty() => Ok(None),
        (Some(value), None)
            if value
                .to_str()
                .is_ok_and(|value| protocols.iter().any(|offered| offered == value)) =>
        {
            Ok(Some(value.to_str()?.to_owned()))
        },
        _ => Err(Error::Protocol(ProtocolError::InvalidHeader(Box::new(
            header::SEC_WEBSOCKET_PROTOCOL,
        )))),
    }
}

#[derive(Debug)]
enum DomMsg {
    Abort,
    Send(Message),
    Close(Option<(u16, String)>),
}

/// Initialize a listener for DOM actions. These are routed from the IPC channel
/// to a tokio channel that the main WS client task uses to receive them.
fn setup_dom_listener(
    dom_action_receiver: CallbackSetter<WebSocketDomAction>,
    initiated_close: Arc<AtomicBool>,
) -> UnboundedReceiver<DomMsg> {
    let (sender, receiver) = unbounded_channel();

    dom_action_receiver.set_callback(move |message| {
        let dom_action = message.expect("Ws dom_action message to deserialize");
        match dom_action {
            WebSocketDomAction::Abort => {
                initiated_close.store(true, Ordering::SeqCst);
                let _ = sender.send(DomMsg::Abort);
            },
            WebSocketDomAction::SendMessage(MessageData::Text(data)) => {
                if sender
                    .send(DomMsg::Send(Message::Text(data.into())))
                    .is_err()
                {
                    warn!("Could not forward WebSocket message to the network task");
                }
            },
            WebSocketDomAction::SendMessage(MessageData::Binary(data)) => {
                if sender
                    .send(DomMsg::Send(Message::Binary(data.into())))
                    .is_err()
                {
                    warn!("Could not forward WebSocket message to the network task");
                }
            },
            WebSocketDomAction::Close(code, reason) => {
                if initiated_close.fetch_or(true, Ordering::SeqCst) {
                    return;
                }
                let frame = code.map(move |c| (c, reason.unwrap_or_default()));
                if sender.send(DomMsg::Close(frame)).is_err() {
                    warn!("Could not forward WebSocket close to the network task");
                }
            },
        }
    });

    receiver
}

/// Listen for WS events from the DOM and the network until one side
/// closes the connection or an error occurs. Since this is an async
/// function that uses the select operation, it will run as a task
/// on the WS tokio runtime.
async fn run_ws_loop(
    mut dom_receiver: UnboundedReceiver<DomMsg>,
    resource_event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
    mut stream: WebSocketStream<ConnectStream>,
) {
    loop {
        select! {
            dom_msg = dom_receiver.recv() => {
                let dom_msg = match dom_msg {
                    Some(msg) => msg,
                    None => break,
                };
                match dom_msg {
                    DomMsg::Abort => break,
                    DomMsg::Send(m) => {
                        if stream.send(m).await.is_err() {
                            warn!("Could not send WebSocket message");
                        }
                    },
                    DomMsg::Close(frame) => {
                        if stream.close(frame.map(|(code, reason)| {
                            CloseFrame {
                                code: code.into(),
                                reason: reason.into(),
                            }
                        })).await.is_err() {
                            warn!("Could not close WebSocket");
                        }
                    },
                }
            }
            ws_msg = stream.next() => {
                let msg = match ws_msg {
                    Some(Ok(msg)) => msg,
                    Some(Err(_)) => {
                        warn!("Error in WebSocket communication");
                        let _ = resource_event_sender.send(WebSocketNetworkEvent::Fail);
                        break;
                    },
                    None => {
                        warn!("Error in WebSocket communication");
                        let _ = resource_event_sender.send(WebSocketNetworkEvent::Fail);
                        break;
                    }
                };
                match msg {
                    Message::Text(s) => {
                        let message = MessageData::Text(s.as_str().to_owned());
                        if resource_event_sender
                            .send(WebSocketNetworkEvent::MessageReceived(message))
                            .is_err()
                        {
                            warn!("Could not forward WebSocket message to the document");
                            break;
                        }
                    }

                    Message::Binary(v) => {
                        let message = MessageData::Binary(v.to_vec());
                        if resource_event_sender
                            .send(WebSocketNetworkEvent::MessageReceived(message))
                            .is_err()
                        {
                            warn!("Could not forward WebSocket message to the document");
                            break;
                        }
                    }

                    Message::Ping(_) | Message::Pong(_) => {}

                    Message::Close(frame) => {
                        let (reason, code) = match frame {
                            Some(frame) => (frame.reason, Some(frame.code.into())),
                            None => ("".into(), None),
                        };
                        debug!("WebSocket connection closing with status {code:?}");
                        let _ = resource_event_sender.send(WebSocketNetworkEvent::Close(
                            code,
                            reason.to_string(),
                        ));
                        break;
                    }

                    Message::Frame(_) => {
                        warn!("Unexpected websocket frame message");
                    }
                }
            }
        }
    }
}

fn wire_request(client: &Request) -> Result<http::Request<()>, Error> {
    let mut url = client.current_url();
    let scheme = match url.scheme() {
        "http" | "ws" => "ws",
        "https" | "wss" => "wss",
        _ => return Err(Error::Url(UrlError::UnsupportedUrlScheme)),
    };
    let url = url.as_mut_url();
    url.set_scheme(scheme)
        .map_err(|_| Error::Url(UrlError::UnsupportedUrlScheme))?;
    url.set_username("")
        .map_err(|_| Error::Url(UrlError::NoHostName))?;
    url.set_password(None)
        .map_err(|_| Error::Url(UrlError::NoHostName))?;
    let mut request = http::Request::builder().uri(url.as_str()).body(())?;
    *request.headers_mut() = client.headers.clone();
    request.headers_mut().insert(
        header::HOST,
        HeaderValue::from_str(&url[url::Position::BeforeHost..url::Position::AfterPort])?,
    );
    Ok(request)
}

/// Initiate a new async WS connection. Returns an error if the connection fails
/// for any reason, or if the response isn't valid. Otherwise, the endless WS
/// listening loop will be started.
pub(crate) async fn start_websocket(
    context: &crate::fetch::methods::FetchContext,
    route: Option<crate::local_network::NetworkRoute>,
    resource_event_sender: ProfileGenericCallback<WebSocketNetworkEvent>,
    client: &net_traits::request::Request,
    tls_config: TlsConfig,
    dom_action_receiver: CallbackSetter<WebSocketDomAction>,
    strict_tls: bool,
) -> Result<Response, Error> {
    let http_state = &context.state;
    let mut connector = http_state.connection_pools.connector().with_route(route);
    let net_traits::request::RequestMode::WebSocket { protocols, .. } = &client.mode else {
        return Err(Error::Io(std::io::Error::other(
            "expected WebSocket request",
        )));
    };
    trace!("Starting WebSocket connection");

    let initiated_close = Arc::new(AtomicBool::new(false));
    let mut dom_receiver = setup_dom_listener(dom_action_receiver, initiated_close.clone());

    let url = client.current_url();

    // Race the entire connection attempt (including DNS, TCP and TLS) against
    // cancellation, so a stalled handshake cannot retain the DOM callback.
    let connection = async {
        let socket = connector.connect_websocket(&url).await?;
        let connector = TlsConnector::from(Arc::new(tls_config));

        client_async_tls_with_connector_and_config(
            wire_request(client)?,
            socket,
            Some(connector),
            None,
        )
        .await
    };
    let (stream, response) = select! {
        biased;
        // No messages can be sent while CONNECTING, so the first DOM action
        // must be Abort or Close. Dropping `connection` releases the pending socket.
        _ = dom_receiver.recv() => return Err(Error::ConnectionClosed),
        result = connection => result?,
    };

    let protocol_in_use = selected_protocol(&response, protocols)?;
    apply_response_credentials_and_hsts(context, client, response.headers(), true, strict_tls);

    if !initiated_close.load(Ordering::SeqCst) {
        if resource_event_sender
            .send(WebSocketNetworkEvent::ConnectionEstablished { protocol_in_use })
            .is_err()
        {
            return Ok(response);
        }

        trace!("Starting WebSocket message loop");
        spawn_task(run_ws_loop(dom_receiver, resource_event_sender, stream));
    } else {
        trace!("Client closed WebSocket before the message loop started");
    }
    Ok(response)
}
