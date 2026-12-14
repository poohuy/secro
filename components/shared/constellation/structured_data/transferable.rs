/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! This module contains implementations in script that are transferable as per
//! <https://html.spec.whatwg.org/multipage/#transferable-objects>. The implementations are here
//! instead of in script as they need to be passed through the Constellation.

use malloc_size_of_derive::MallocSizeOf;
use serde::{Deserialize, Serialize};
use servo_base::id::{MessagePortDataId, MessagePortId};
use strum::EnumIter;

use crate::PortToken;

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct TransformStreamData {
    pub readable: (MessagePortDataId, MessagePortImpl),
    pub writable: (MessagePortDataId, MessagePortImpl),
}

/// All the DOM interfaces that can be transferred.
#[derive(Clone, Copy, Debug, EnumIter)]
pub enum Transferrable {
    /// The `ImageBitmap` interface.
    ImageBitmap,
    /// The `MessagePort` interface.
    MessagePort,
    /// The `OffscreenCanvas` interface.
    OffscreenCanvas,
    /// The `ReadableStream` interface.
    ReadableStream,
    /// The `WritableStream` interface.
    WritableStream,
    /// The `TransformStream` interface.
    TransformStream,
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
enum MessagePortState {
    /// <https://html.spec.whatwg.org/multipage/#detached>
    Detached,
    /// <https://html.spec.whatwg.org/multipage/#port-message-queue>
    /// The message-queue of this port is enabled,
    /// the boolean represents awaiting completion of a transfer.
    Enabled(bool),
    /// <https://html.spec.whatwg.org/multipage/#port-message-queue>
    /// The message-queue of this port is disabled,
    /// the boolean represents awaiting completion of a transfer.
    Disabled(bool),
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
/// The data and logic backing the DOM managed MessagePort.
pub struct MessagePortImpl {
    /// The current state of the port.
    state: MessagePortState,

    /// <https://html.spec.whatwg.org/multipage/#entangle>
    entangled_port: Option<(MessagePortId, PortToken)>,
    pub delivery_token: PortToken,
    pub transfer_token: Option<PortToken>,

    /// The UUID of this port.
    message_port_id: MessagePortId,
}

impl MessagePortImpl {
    /// Create a new messageport impl.
    pub fn new(port_id: MessagePortId) -> MessagePortImpl {
        MessagePortImpl {
            state: MessagePortState::Disabled(false),
            entangled_port: None,
            delivery_token: PortToken::issue(),
            transfer_token: None,
            message_port_id: port_id,
        }
    }

    pub fn can_receive(&self) -> bool {
        self.transfer_token.is_some() &&
            matches!(
                self.state,
                MessagePortState::Enabled(true) | MessagePortState::Disabled(true)
            )
    }

    /// Get the Id.
    pub fn message_port_id(&self) -> &MessagePortId {
        &self.message_port_id
    }

    /// Maybe get the Id of the entangled port.
    pub fn entangled_port_id(&self) -> Option<MessagePortId> {
        self.entangled_port.map(|(id, _)| id)
    }

    /// <https://html.spec.whatwg.org/multipage/#disentangle>
    pub fn disentangle(&mut self) -> Option<MessagePortId> {
        self.entangled_port.take().map(|(id, _)| id)
    }

    /// <https://html.spec.whatwg.org/multipage/#entangle>
    pub fn entangled_address(&self) -> Option<(MessagePortId, PortToken)> {
        self.entangled_port
    }

    pub fn entangle(&mut self, other_id: MessagePortId, token: PortToken) {
        self.entangled_port = Some((other_id, token));
    }

    /// Is this port enabled?
    pub fn enabled(&self) -> bool {
        matches!(self.state, MessagePortState::Enabled(_))
    }

    /// Mark this port as having been shipped.
    /// <https://html.spec.whatwg.org/multipage/#has-been-shipped>
    pub fn set_has_been_shipped(&mut self) {
        // A transfer creates a new object with an initially disabled queue.
        self.state = MessagePortState::Disabled(true);
    }

    pub fn complete_transfer(&mut self) {
        match self.state {
            MessagePortState::Detached => {},
            MessagePortState::Enabled(_) => self.state = MessagePortState::Enabled(false),
            MessagePortState::Disabled(_) => self.state = MessagePortState::Disabled(false),
        }
    }

    /// Enable delivery once. If the port is still in transfer, the claim will enable the broker.
    pub fn start(&mut self) -> bool {
        let MessagePortState::Disabled(pending) = self.state else {
            return false;
        };
        self.state = MessagePortState::Enabled(pending);
        !pending
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-messageport-close>
    pub fn close(&mut self) {
        // Step 1
        self.state = MessagePortState::Detached;
    }
}

#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
/// A struct supporting the transfer of OffscreenCanvas, which loosely
/// corresponds to the dataHolder in
/// <https://html.spec.whatwg.org/multipage/#the-offscreencanvas-interface:offscreencanvas-16>
pub struct TransferableOffscreenCanvas {
    pub width: u64,
    pub height: u64,
}
