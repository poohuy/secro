/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;
use std::sync::Arc;

use rustc_hash::FxHashMap;
use servo_base::generic_channel::{GenericCallback, GenericOneshotSender};
use servo_base::id::{MessagePortId, MessagePortRouterId, PipelineId};
use servo_constellation_traits::{
    MessagePortImpl, MessagePortMsg, PortMessageTask, PortPost, PortToken, PortTransferInfo,
    StructuredSerializedData,
};

pub(crate) const MAX_ROUTERS_PER_PIPELINE: usize = 32;
pub(crate) const MAX_ROUTERS: usize = 1024;
const MAX_PORTS_PER_PIPELINE: usize = 1024;
const MAX_PORTS: usize = 16384;
const MAX_QUEUED_BYTES: usize = 512 * 1024 * 1024;
const MAX_PENDING_POSTS: usize = 1024;
const MAX_QUEUED_MESSAGES: usize = 1024;
const MAX_PORT_BYTES: usize = 64 * 1024 * 1024;
const MAX_PIPELINE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug)]
struct QueuedMessage {
    task: PortMessageTask,
    bytes: usize,
}

#[derive(Debug)]
/// The state used by MessagePortInfo to represent the various states the port can be in.
enum TransferState {
    /// The port is currently managed by a given global,
    /// identified by its router id.
    Managed(MessagePortRouterId),
    /// The port is currently in-transfer,
    /// and incoming tasks should be buffered until it becomes managed again.
    TransferInProgress,
}

#[derive(Debug)]
/// Info related to a message-port tracked by the constellation.
struct MessagePortInfo {
    delivery_token: PortToken,
    queue: VecDeque<QueuedMessage>,
    queued_bytes: usize,
    budget_owner: PipelineId,
    overloaded: bool,
    ever_entangled: bool,
    enabled: bool,
    close_after_queue: bool,
    transfer_token: Option<PortToken>,
    /// The current state of the messageport.
    state: TransferState,

    /// The id of the entangled port, if any.
    entangled_with: Option<MessagePortId>,
}

#[derive(Clone)]
pub(crate) struct RouterOwner {
    pub(crate) endpoint: Arc<()>,
    pub(crate) pipeline: PipelineId,
    pub(crate) document_bound: bool,
}

impl RouterOwner {
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.pipeline == other.pipeline && Arc::ptr_eq(&self.endpoint, &other.endpoint)
    }
}

struct PortRouter {
    owner: RouterOwner,
    // Only posts already being serialized at the moment of a transfer need a one-use entry.
    pending_posts: FxHashMap<PortToken, (MessagePortId, MessagePortId, PortToken)>,
    callback: GenericCallback<MessagePortMsg>,
}

impl PortRouter {
    fn belongs_to(&self, owner: &RouterOwner) -> bool {
        self.owner.matches(owner)
    }
}

#[derive(Default)]
pub(crate) struct MessagePorts {
    ports: FxHashMap<MessagePortId, MessagePortInfo>,
    routers: FxHashMap<MessagePortRouterId, PortRouter>,
    queued_by_pipeline: FxHashMap<PipelineId, usize>,
    ports_by_pipeline: FxHashMap<PipelineId, usize>,
    queued_bytes: usize,
}

impl MessagePorts {
    pub(crate) fn add_router(
        &mut self,
        owner: RouterOwner,
        id: MessagePortRouterId,
        callback: GenericCallback<MessagePortMsg>,
    ) {
        if self.routers.len() >= MAX_ROUTERS ||
            self.routers
                .values()
                .filter(|r| r.owner.pipeline == owner.pipeline)
                .count() >=
                MAX_ROUTERS_PER_PIPELINE
        {
            return;
        }
        self.routers.entry(id).or_insert(PortRouter {
            owner,
            callback,
            pending_posts: Default::default(),
        });
    }

    pub(crate) fn add(
        &mut self,
        owner: &RouterOwner,
        router: MessagePortRouterId,
        id: MessagePortId,
        delivery_token: PortToken,
    ) {
        let Some(r) = self.routers.get(&router).filter(|r| r.belongs_to(owner)) else {
            return;
        };
        if self.ports.contains_key(&id) {
            return;
        }
        if self.ports.len() >= MAX_PORTS ||
            self.ports_by_pipeline
                .get(&owner.pipeline)
                .copied()
                .unwrap_or(0) >=
                MAX_PORTS_PER_PIPELINE
        {
            let _ = r.callback.send(MessagePortMsg::CompleteDisentanglement(id));
            return;
        }
        *self.ports_by_pipeline.entry(owner.pipeline).or_default() += 1;
        self.ports.insert(
            id,
            MessagePortInfo {
                delivery_token,
                queue: VecDeque::new(),
                queued_bytes: 0,
                budget_owner: owner.pipeline,
                overloaded: false,
                ever_entangled: false,
                enabled: false,
                close_after_queue: false,
                transfer_token: None,
                state: TransferState::Managed(router),
                entangled_with: None,
            },
        );
    }

    pub(crate) fn remove_router(&mut self, owner: &RouterOwner, id: MessagePortRouterId) {
        if self.routers.get(&id).is_some_and(|r| r.belongs_to(owner)) {
            self.drop_router(id);
        }
    }

    pub(crate) fn close_document(&mut self, pipeline: PipelineId) {
        let routers: Vec<_> = self
            .routers
            .iter()
            .filter_map(|(id, r)| {
                (r.owner.document_bound && r.owner.pipeline == pipeline).then_some(*id)
            })
            .collect();
        for id in routers {
            self.drop_router(id);
        }
    }

    pub(crate) fn claim(
        &mut self,
        owner: &RouterOwner,
        router: MessagePortRouterId,
        claims: Vec<(MessagePortId, PortToken)>,
        reply: GenericOneshotSender<FxHashMap<MessagePortId, PortTransferInfo>>,
    ) {
        let mut deliveries = FxHashMap::default();
        if self
            .routers
            .get(&router)
            .is_some_and(|r| r.belongs_to(owner))
        {
            for (id, token) in claims {
                let Some(info) = self.ports.get_mut(&id) else {
                    continue;
                };
                if info.transfer_token != Some(token) {
                    continue;
                }
                let TransferState::TransferInProgress = info.state else {
                    continue;
                };
                if info.budget_owner != owner.pipeline {
                    let ports = self
                        .ports_by_pipeline
                        .get(&owner.pipeline)
                        .copied()
                        .unwrap_or(0);
                    let queued = self
                        .queued_by_pipeline
                        .get(&owner.pipeline)
                        .copied()
                        .unwrap_or(0);
                    if ports >= MAX_PORTS_PER_PIPELINE ||
                        info.queued_bytes > MAX_PIPELINE_BYTES.saturating_sub(queued)
                    {
                        self.disconnect(id);
                        continue;
                    }
                    Self::release_usage(&mut self.ports_by_pipeline, info.budget_owner, 1);
                    *self.ports_by_pipeline.entry(owner.pipeline).or_default() += 1;
                    if info.queued_bytes > 0 {
                        Self::release_usage(
                            &mut self.queued_by_pipeline,
                            info.budget_owner,
                            info.queued_bytes,
                        );
                        *self.queued_by_pipeline.entry(owner.pipeline).or_default() +=
                            info.queued_bytes;
                    }
                    info.budget_owner = owner.pipeline;
                }
                deliveries.insert(
                    id,
                    PortTransferInfo {
                        claim: token,
                        disentangled: info.entangled_with.is_none(),
                    },
                );
                info.state = TransferState::Managed(router);
                info.transfer_token = None;
            }
        }
        let claimed: Vec<_> = deliveries.keys().copied().collect();
        if reply.send(deliveries).is_err() {
            for id in claimed {
                self.disconnect(id);
            }
        }
    }

    pub(crate) fn is_transferred(&self, id: MessagePortId, token: Option<PortToken>) -> bool {
        token.is_some() &&
            self.ports.get(&id).is_some_and(|port| {
                port.transfer_token == token &&
                    matches!(port.state, TransferState::TransferInProgress)
            })
    }

    pub(crate) fn reserve_worker_port(
        &mut self,
        port: &mut MessagePortImpl,
        outside: MessagePortId,
    ) -> bool {
        let id = *port.message_port_id();
        if !port.can_receive() || !self.is_transferred(id, port.transfer_token) {
            return false;
        }
        let Some(peer) = self.ports.get(&outside) else {
            return false;
        };
        if peer.entangled_with != Some(id) ||
            port.entangled_address() != Some((outside, peer.delivery_token))
        {
            return false;
        }
        let Some(info) = self.ports.get_mut(&id) else {
            return false;
        };
        if info.entangled_with != Some(outside) || port.delivery_token != info.delivery_token {
            return false;
        }
        let token = Some(PortToken::issue());
        info.transfer_token = token;
        port.transfer_token = token;
        true
    }

    pub(crate) fn discard_transfer(&mut self, id: MessagePortId, token: Option<PortToken>) {
        if self.is_transferred(id, token) {
            self.disconnect(id);
        }
    }

    pub(crate) fn disentangle(
        &mut self,
        owner: &RouterOwner,
        first: MessagePortId,
        peer: Option<MessagePortId>,
        token: Option<PortToken>,
    ) {
        if (self.manages_port(owner, first) || self.is_transferred(first, token)) &&
            self.ports
                .get(&first)
                .is_some_and(|port| peer.is_none() || port.entangled_with == peer)
        {
            self.disconnect(first);
        }
    }

    pub(crate) fn post(
        &mut self,
        owner: &RouterOwner,
        router: MessagePortRouterId,
        post: PortPost,
        data: Option<StructuredSerializedData>,
    ) {
        let sender = self
            .routers
            .get_mut(&router)
            .filter(|r| r.belongs_to(owner));
        let authorized = sender.is_some_and(|r| {
            r.pending_posts.remove(&post.operation) ==
                Some((post.source, post.target, post.destination)) ||
                self.ports.get(&post.source).is_some_and(|source| {
                    source.entangled_with == Some(post.target) &&
                        match source.state {
                            TransferState::Managed(id) => id == router,
                            TransferState::TransferInProgress => {
                                post.transfer.is_some() && post.transfer == source.transfer_token
                            },
                        }
                })
        });
        let Some(data) = data else { return };
        if !authorized {
            self.discard_transfers(data.port_transfers());
            return;
        }
        self.route(
            post.target,
            PortMessageTask {
                destination: post.destination,
                data,
            },
        );
    }

    pub(crate) fn discard_transfers(
        &mut self,
        transfers: impl IntoIterator<Item = (MessagePortId, PortToken)>,
    ) {
        for (id, token) in transfers {
            self.discard_transfer(id, Some(token));
        }
    }

    fn route(&mut self, id: MessagePortId, mut task: PortMessageTask) {
        let Some(info) = self
            .ports
            .get_mut(&id)
            .filter(|p| !p.overloaded && p.delivery_token == task.destination)
        else {
            self.discard_transfers(task.data.port_transfers());
            return;
        };
        let bytes = task
            .data
            .queued_bytes()
            .saturating_add(size_of::<QueuedMessage>());
        let used = self
            .queued_by_pipeline
            .get(&info.budget_owner)
            .copied()
            .unwrap_or(0);
        if info.queue.len() >= MAX_QUEUED_MESSAGES ||
            bytes > MAX_PORT_BYTES.saturating_sub(info.queued_bytes) ||
            bytes > MAX_QUEUED_BYTES.saturating_sub(self.queued_bytes) ||
            bytes > MAX_PIPELINE_BYTES.saturating_sub(used)
        {
            // Preserve already accepted messages in both directions. No further posts
            // are admitted to this pair, even with an outstanding serialization ticket.
            let peer = info.entangled_with;
            info.overloaded = true;
            self.close_peer(id);
            if let Some(peer) = peer &&
                let Some(other) = self.ports.get_mut(&peer)
            {
                other.overloaded = true;
                self.close_peer(peer);
            }
            self.discard_transfers(task.data.port_transfers());
            return;
        }
        self.queued_by_pipeline
            .insert(info.budget_owner, used + bytes);
        self.queued_bytes += bytes;
        info.queued_bytes += bytes;
        info.queue.push_back(QueuedMessage { task, bytes });
        if info.enabled &&
            let TransferState::Managed(router) = info.state &&
            let Some(r) = self.routers.get(&router)
        {
            let _ = r.callback.send(MessagePortMsg::TaskAvailable(id));
        }
    }

    fn release_usage(usage: &mut FxHashMap<PipelineId, usize>, pipeline: PipelineId, bytes: usize) {
        if let Some(used) = usage.get_mut(&pipeline) {
            *used -= bytes;
            if *used == 0 {
                usage.remove(&pipeline);
            }
        }
    }

    pub(crate) fn enable(
        &mut self,
        owner: &RouterOwner,
        router: MessagePortRouterId,
        id: MessagePortId,
    ) {
        let Some(r) = self.routers.get(&router).filter(|r| r.belongs_to(owner)) else {
            return;
        };
        let Some(port) = self.ports.get_mut(&id) else {
            return;
        };
        if port.enabled || !matches!(port.state, TransferState::Managed(m) if m == router) {
            return;
        }
        port.enabled = true;
        for _ in &port.queue {
            let _ = r.callback.send(MessagePortMsg::TaskAvailable(id));
        }
        if port.queue.is_empty() && std::mem::take(&mut port.close_after_queue) {
            let _ = r.callback.send(MessagePortMsg::CompleteDisentanglement(id));
        }
    }

    pub(crate) fn take_task(
        &mut self,
        owner: &RouterOwner,
        router: MessagePortRouterId,
        id: MessagePortId,
        reply: GenericOneshotSender<Option<PortMessageTask>>,
    ) {
        let Some(r) = self.routers.get(&router).filter(|r| r.belongs_to(owner)) else {
            let _ = reply.send(None);
            return;
        };
        let Some(port) = self
            .ports
            .get_mut(&id)
            .filter(|p| p.enabled && matches!(p.state, TransferState::Managed(m) if m == router))
        else {
            let _ = reply.send(None);
            return;
        };
        let task = port.queue.pop_front().map(|message| {
            self.queued_bytes -= message.bytes;
            port.queued_bytes -= message.bytes;
            Self::release_usage(
                &mut self.queued_by_pipeline,
                port.budget_owner,
                message.bytes,
            );
            message.task
        });
        let held: Vec<_> = task
            .iter()
            .flat_map(|task| task.data.port_transfers())
            .collect();
        if reply.send(task).is_err() {
            self.disconnect(id);
            self.discard_transfers(held);
        } else if port.queue.is_empty() && std::mem::take(&mut port.close_after_queue) {
            let _ = r.callback.send(MessagePortMsg::CompleteDisentanglement(id));
        }
    }

    pub(crate) fn ship_from_router(
        &mut self,
        owner: &RouterOwner,
        router: MessagePortRouterId,
        id: MessagePortId,
        previous: Option<PortToken>,
        ongoing: Vec<PortToken>,
    ) -> Option<PortToken> {
        let r = self.routers.get(&router).filter(|r| r.belongs_to(owner))?;
        let source = self.ports.get(&id)?;
        if matches!(source.state, TransferState::Managed(m) if m != router) ||
            ongoing.len() > MAX_PENDING_POSTS.saturating_sub(r.pending_posts.len())
        {
            return None;
        }
        let destination = source
            .entangled_with
            .and_then(|peer| self.ports.get(&peer).map(|p| (id, peer, p.delivery_token)));
        let token = self.ship(owner, id, previous)?;
        if let Some(destination) = destination &&
            let Some(r) = self.routers.get_mut(&router)
        {
            for op in ongoing {
                r.pending_posts.entry(op).or_insert(destination);
            }
        }
        Some(token)
    }

    fn manages_port(&self, owner: &RouterOwner, id: MessagePortId) -> bool {
        let Some(info) = self.ports.get(&id) else {
            return false;
        };
        let TransferState::Managed(router) = info.state else {
            return false;
        };
        self.routers
            .get(&router)
            .is_some_and(|r| r.belongs_to(owner))
    }

    pub(crate) fn ship(
        &mut self,
        owner: &RouterOwner,
        id: MessagePortId,
        previous: Option<PortToken>,
    ) -> Option<PortToken> {
        let managed = self.manages_port(owner, id);
        let info = self.ports.get_mut(&id)?;
        match info.state {
            TransferState::Managed(_) if managed => info.state = TransferState::TransferInProgress,
            TransferState::TransferInProgress
                if previous.is_some() && previous == info.transfer_token => {},
            _ => return None,
        }
        info.enabled = false;
        Some(*info.transfer_token.insert(PortToken::issue()))
    }

    fn drop_router(&mut self, router: MessagePortRouterId) {
        self.routers.remove(&router);
        let owned: Vec<_> = self
            .ports
            .iter()
            .filter_map(|(id, info)| {
                let TransferState::Managed(active) = info.state else {
                    return None;
                };
                (active == router).then_some(*id)
            })
            .collect();
        for id in owned {
            self.disconnect(id);
        }
    }

    pub(crate) fn entangle(
        &mut self,
        owner: &RouterOwner,
        first: MessagePortId,
        second: MessagePortId,
    ) {
        if first == second || !self.manages_port(owner, first) || !self.manages_port(owner, second)
        {
            return;
        }
        let [a, b] = self.ports.get_disjoint_mut([&first, &second]);
        if let (Some(a), Some(b)) = (a, b) &&
            !a.ever_entangled &&
            !b.ever_entangled
        {
            a.ever_entangled = true;
            b.ever_entangled = true;
            a.entangled_with = Some(second);
            b.entangled_with = Some(first);
        }
    }

    fn close_peer(&mut self, id: MessagePortId) {
        let Some(info) = self.ports.get_mut(&id) else {
            return;
        };
        info.entangled_with = None;
        info.close_after_queue = true;
        if info.queue.is_empty() &&
            let TransferState::Managed(router) = info.state &&
            let Some(r) = self.routers.get(&router)
        {
            info.close_after_queue = false;
            let _ = r.callback.send(MessagePortMsg::CompleteDisentanglement(id));
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn disconnect(&mut self, id: MessagePortId) {
        let mut discard = vec![id];
        while let Some(id) = discard.pop() {
            let Some(port) = self.ports.remove(&id) else {
                continue;
            };
            Self::release_usage(&mut self.ports_by_pipeline, port.budget_owner, 1);
            self.queued_bytes -= port.queued_bytes;
            Self::release_usage(
                &mut self.queued_by_pipeline,
                port.budget_owner,
                port.queued_bytes,
            );
            if let Some(peer) = port.entangled_with &&
                self.ports
                    .get(&peer)
                    .is_some_and(|p| p.entangled_with == Some(id))
            {
                self.close_peer(peer);
            }
            for message in port.queue {
                discard.extend(
                    message
                        .task
                        .data
                        .port_transfers()
                        .filter_map(|(id, token)| {
                            self.is_transferred(id, Some(token)).then_some(id)
                        }),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use servo_base::id::{
        PIPELINE_NAMESPACE, PipelineNamespace, PipelineNamespaceId, TEST_PIPELINE_ID,
    };
    use servo_constellation_traits::StructuredSerializedData;

    use super::*;

    fn router(
        ports: &mut MessagePorts,
        document_bound: bool,
    ) -> (
        RouterOwner,
        MessagePortRouterId,
        crossbeam_channel::Receiver<MessagePortMsg>,
    ) {
        if PIPELINE_NAMESPACE.get().is_none() {
            PipelineNamespace::install(PipelineNamespaceId(1));
        }
        let owner = RouterOwner {
            endpoint: Arc::new(()),
            pipeline: TEST_PIPELINE_ID,
            document_bound,
        };
        let id = MessagePortRouterId::allocate();
        let (sender, receiver) = crossbeam_channel::unbounded();
        let callback = GenericCallback::new(move |msg| {
            if let Ok(msg) = msg {
                let _ = sender.send(msg);
            }
        })
        .expect("create test callback");
        ports.add_router(owner.clone(), id, callback);
        (owner, id, receiver)
    }

    fn task(destination: PortToken, value: u8) -> PortMessageTask {
        PortMessageTask {
            destination,
            data: StructuredSerializedData {
                serialized: vec![value].into(),
                ..Default::default()
            },
        }
    }

    fn claim(
        ports: &mut MessagePorts,
        owner: &RouterOwner,
        router: MessagePortRouterId,
        claims: Vec<(MessagePortId, PortToken)>,
    ) -> FxHashMap<MessagePortId, PortTransferInfo> {
        let (reply, result) = servo_base::generic_channel::oneshot().expect("create reply channel");
        ports.claim(owner, router, claims, reply);
        result.recv().expect("receive port transfer reply")
    }

    fn take(
        ports: &mut MessagePorts,
        owner: &RouterOwner,
        router: MessagePortRouterId,
        id: MessagePortId,
    ) -> Option<u8> {
        let (reply, result) = servo_base::generic_channel::oneshot().expect("create reply channel");
        ports.take_task(owner, router, id, reply);
        result
            .recv()
            .expect("receive port transfer reply")
            .map(|task| task.data.serialized[0])
    }

    #[test]
    fn live_port_quota_and_queued_bytes_follow_the_owner() {
        let mut ports = MessagePorts::default();
        let (a, ra, _) = router(&mut ports, true);
        let (_, rb, _) = router(&mut ports, false);
        let b = RouterOwner {
            pipeline: PipelineId::new(),
            endpoint: Arc::new(()),
            document_bound: true,
        };
        ports.routers.get_mut(&rb).expect("registered router").owner = b.clone();
        let address = PortToken::issue();
        let first = MessagePortId::allocate();
        ports.add(&a, ra, first, address);
        ports.route(first, task(address, 5));
        for _ in 1..MAX_PORTS_PER_PIPELINE {
            ports.add(&a, ra, MessagePortId::allocate(), PortToken::issue());
        }
        let extra = MessagePortId::allocate();
        ports.add(&a, ra, extra, PortToken::issue());
        assert!(!ports.ports.contains_key(&extra));
        let token = ports
            .ship(&a, first, None)
            .expect("owned port may be shipped");
        assert!(claim(&mut ports, &b, rb, vec![(first, token)]).contains_key(&first));
        assert_eq!(ports.queued_by_pipeline.get(&a.pipeline), None);
        assert_eq!(ports.queued_by_pipeline[&b.pipeline], ports.queued_bytes);
        ports.add(&a, ra, extra, PortToken::issue());
        assert!(ports.ports.contains_key(&extra));
        ports.remove_router(&a, ra);
        ports.remove_router(&b, rb);
        assert!(ports.ports_by_pipeline.is_empty());
        assert!(ports.queued_by_pipeline.is_empty());
        assert_eq!(ports.queued_bytes, 0);
    }

    #[test]
    fn delivery_requires_the_owner_and_consumes_the_transfer_credential_once() {
        let mut ports = MessagePorts::default();
        let (a, ra, _) = router(&mut ports, true);
        let (b, rb, _) = router(&mut ports, false);
        let id = MessagePortId::allocate();
        let address = PortToken::issue();
        ports.add(&a, ra, id, address);
        ports.remove_router(&b, ra);
        assert!(ports.ship(&b, id, None).is_none());
        let token = ports
            .ship(&a, id, None)
            .expect("transfer token from the current owner");
        ports.route(id, task(PortToken::issue(), 5));
        ports.route(id, task(address, 11));
        assert!(claim(&mut ports, &a, rb, vec![(id, token)]).is_empty());
        assert!(claim(&mut ports, &b, rb, vec![(id, PortToken::issue())]).is_empty());
        let mut deliveries = claim(&mut ports, &b, rb, vec![(id, token), (id, token)]);
        let batch = deliveries
            .remove(&id)
            .expect("delivery for the claimed port");
        assert_eq!(batch.claim, token);
        assert_eq!(take(&mut ports, &b, rb, id), None);
        ports.enable(&b, rb, id);
        assert_eq!(take(&mut ports, &b, rb, id), Some(11));
        assert_eq!(take(&mut ports, &b, rb, id), None);
        assert!(claim(&mut ports, &a, ra, vec![(id, token)]).is_empty());
        assert!(ports.ship(&a, id, Some(token)).is_none());
        ports.close_document(TEST_PIPELINE_ID);
        assert!(ports.manages_port(&b, id));
    }

    #[test]
    fn transfer_revokes_new_posts_but_preserves_a_post_started_during_serialization() {
        let mut ports = MessagePorts::default();
        let (old, first, _old_wake) = router(&mut ports, true);
        let (new, second, _new_wake) = router(&mut ports, false);
        let sender = MessagePortId::allocate();
        let target = MessagePortId::allocate();
        let destination = PortToken::issue();
        ports.add(&old, first, sender, PortToken::issue());
        ports.add(&old, first, target, destination);
        ports.entangle(&old, sender, target);
        let started = PortPost {
            source: sender,
            target,
            destination,
            transfer: None,
            operation: PortToken::issue(),
        };
        let token = ports
            .ship_from_router(&old, first, sender, None, vec![started.operation])
            .expect("transfer token from the current router");
        claim(&mut ports, &new, second, vec![(sender, token)]);
        let payload = |value| Some(task(destination, value).data);
        let fresh = PortPost {
            operation: PortToken::issue(),
            ..started
        };
        ports.post(&old, first, fresh, payload(1));
        ports.post(
            &old,
            first,
            PortPost {
                transfer: Some(token),
                ..fresh
            },
            payload(2),
        );
        ports.post(&new, first, started, payload(3));
        ports.post(&old, first, started, payload(4));
        ports.post(&old, first, started, payload(5));
        ports.post(&new, second, fresh, payload(6));
        assert_eq!(
            ports.ports[&target]
                .queue
                .iter()
                .map(|t| t.task.data.serialized[0])
                .collect::<Vec<_>>(),
            [4, 6]
        );
        let transfer = ports
            .ship_from_router(&old, first, target, None, vec![])
            .expect("transfer token from the current router");
        let (reply, response) =
            servo_base::generic_channel::oneshot().expect("create reply channel");
        ports.take_task(&old, first, target, reply);
        assert!(
            response
                .recv()
                .expect("receive port transfer reply")
                .is_none()
        );
        let batch = claim(&mut ports, &new, second, vec![(target, transfer)]);
        assert_eq!(batch[&target].claim, transfer);
        ports.enable(&old, first, target);
        assert_eq!(take(&mut ports, &new, second, target), None);
        ports.enable(&new, second, target);
        assert_eq!(take(&mut ports, &new, second, target), Some(4));
        assert_eq!(take(&mut ports, &new, second, target), Some(6));
    }

    #[test]
    fn forwarding_a_pending_port_rotates_its_credential_and_preserves_order() {
        let mut ports = MessagePorts::default();
        let (a, ra, _) = router(&mut ports, true);
        let (b, _, _) = router(&mut ports, true);
        let (c, rc, _) = router(&mut ports, false);
        let id = MessagePortId::allocate();
        let address = PortToken::issue();
        ports.add(&a, ra, id, address);
        let old = ports
            .ship(&a, id, None)
            .expect("transfer token from the current owner");
        ports.route(id, task(address, 1));
        let next = ports
            .ship(&b, id, Some(old))
            .expect("transfer token from the current owner");
        assert!(ports.ship(&a, id, Some(old)).is_none());
        ports.route(id, task(address, 2));
        ports.close_document(TEST_PIPELINE_ID);
        let mut delivered = claim(&mut ports, &c, rc, vec![(id, next)]);
        let info = delivered
            .remove(&id)
            .expect("delivery for the claimed port");
        assert_eq!(info.claim, next);
        ports.enable(&c, rc, id);
        assert_eq!(take(&mut ports, &c, rc, id), Some(1));
        assert_eq!(take(&mut ports, &c, rc, id), Some(2));
        assert_eq!(take(&mut ports, &c, rc, id), None);
    }

    #[test]
    fn ready_ports_preserve_order_and_close_follows_the_last_queued_message() {
        let mut ports = MessagePorts::default();
        let (owner, router, events) = router(&mut ports, true);
        let peer = MessagePortId::allocate();
        let first = MessagePortId::allocate();
        let second = MessagePortId::allocate();
        let address = PortToken::issue();
        for id in [peer, first, second] {
            ports.add(&owner, router, id, address);
            ports.enable(&owner, router, id);
        }
        ports.entangle(&owner, peer, first);
        for (id, value) in [(first, 1), (first, 2), (second, 3)] {
            ports.route(id, task(address, value));
        }
        ports.disentangle(&owner, peer, Some(first), None);
        for (id, value) in [(first, 1), (first, 2), (second, 3)] {
            assert!(
                matches!(events.try_recv().ok(), Some(MessagePortMsg::TaskAvailable(port)) if port == id)
            );
            assert_eq!(take(&mut ports, &owner, router, id), Some(value));
        }
        assert!(
            matches!(events.try_recv().ok(), Some(MessagePortMsg::CompleteDisentanglement(port)) if port == first)
        );
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn queue_overflow_preserves_accepted_messages_and_releases_charges_and_transferred_ports() {
        let mut ports = MessagePorts::default();
        let (owner, router, _events) = router(&mut ports, true);
        let sender = MessagePortId::allocate();
        let target = MessagePortId::allocate();
        let moved = MessagePortId::allocate();
        let address = PortToken::issue();
        for id in [sender, target, moved] {
            ports.add(&owner, router, id, address);
        }
        ports.entangle(&owner, sender, target);
        for _ in 0..MAX_QUEUED_MESSAGES {
            ports.route(target, task(address, 7));
        }
        let mut port = MessagePortImpl::new(moved);
        port.set_has_been_shipped();
        port.transfer_token = ports.ship(&owner, moved, None);
        let mut overflow = task(address, 8);
        overflow
            .data
            .ports
            .get_or_insert_with(Default::default)
            .insert(servo_base::id::MessagePortDataId::new(), port);
        ports.route(target, overflow);
        assert!(ports.ports[&target].overloaded && ports.ports[&sender].overloaded);
        assert!(!ports.ports.contains_key(&moved));
        assert_eq!(ports.ports[&target].queue.len(), MAX_QUEUED_MESSAGES);
        assert!(ports.queued_by_pipeline[&owner.pipeline] > 0);
        ports.enable(&owner, router, target);
        for _ in 0..MAX_QUEUED_MESSAGES {
            assert_eq!(take(&mut ports, &owner, router, target), Some(7));
        }
        assert_eq!(take(&mut ports, &owner, router, target), None);
        assert!(ports.queued_by_pipeline.is_empty());
    }

    #[test]
    fn closing_a_queue_releases_its_blob_and_abandons_only_unclaimed_transfer_tokens() {
        use servo_base::id::{BlobId, MessagePortDataId};
        use servo_constellation_traits::BlobImpl;
        let mut ports = MessagePorts::default();
        let (owner, router, _events) = router(&mut ports, true);
        let id = MessagePortId::allocate();
        let moved = MessagePortId::allocate();
        let address = PortToken::issue();
        for id in [id, moved] {
            ports.add(&owner, router, id, address);
        }
        let mut port = MessagePortImpl::new(moved);
        port.set_has_been_shipped();
        port.transfer_token = ports.ship(&owner, moved, None);
        let mut message = task(address, 1);
        message
            .data
            .blobs
            .get_or_insert_with(Default::default)
            .insert(
                BlobId::new(),
                BlobImpl::new_from_bytes(vec![0; 8192], String::new()),
            );
        message
            .data
            .ports
            .get_or_insert_with(Default::default)
            .insert(MessagePortDataId::new(), port);
        ports.route(id, message);
        assert!(ports.queued_by_pipeline[&owner.pipeline] >= 8192);
        ports.disconnect(id);
        assert!(!ports.ports.contains_key(&moved));
        assert!(ports.queued_by_pipeline.is_empty());
    }

    #[test]
    fn abandoned_reply_releases_only_ports_in_that_claim() {
        let mut ports = MessagePorts::default();
        let (a, ra, _) = router(&mut ports, true);
        let (b, rb, _) = router(&mut ports, false);
        let id = MessagePortId::allocate();
        let existing = MessagePortId::allocate();
        ports.add(&a, ra, id, PortToken::issue());
        ports.add(&b, rb, existing, PortToken::issue());
        let token = ports
            .ship(&a, id, None)
            .expect("transfer token from the current owner");
        let (reply, result) = servo_base::generic_channel::oneshot().expect("create reply channel");
        drop(result);
        ports.claim(&b, rb, vec![(id, token)], reply);
        assert!(!ports.ports.contains_key(&id));
        assert!(ports.manages_port(&b, existing));
    }

    #[test]
    fn worker_connect_requires_the_paired_port_and_consumes_the_transfer_credential() {
        let mut ports = MessagePorts::default();
        let (owner, r, _receiver) = router(&mut ports, true);
        let outside = MessagePortId::allocate();
        let inside = MessagePortId::allocate();
        let other = MessagePortId::allocate();
        let peer_address = PortToken::issue();
        let mut implementation = MessagePortImpl::new(inside);
        ports.add(&owner, r, outside, peer_address);
        ports.add(&owner, r, inside, implementation.delivery_token);
        ports.entangle(&owner, inside, inside);
        ports.entangle(&owner, inside, outside);
        ports.disentangle(&owner, inside, Some(other), None);
        implementation.entangle(outside, peer_address);
        implementation.set_has_been_shipped();
        let previous = ports
            .ship(&owner, inside, None)
            .expect("transfer token from the current owner");
        implementation.transfer_token = Some(previous);
        assert!(!ports.reserve_worker_port(&mut implementation, other));
        assert!(ports.reserve_worker_port(&mut implementation, outside));
        let next = implementation
            .transfer_token
            .expect("rotated transfer token");
        assert_ne!(next, previous);
        ports.discard_transfer(inside, Some(previous));
        assert!(ports.is_transferred(inside, Some(next)));
        ports.discard_transfer(inside, Some(next));
        assert!(!ports.ports.contains_key(&inside));
        assert!(ports.ports[&outside].entangled_with.is_none());
    }
}
