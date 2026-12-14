/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use log::warn;
use rustc_hash::FxHashMap;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{BroadcastChannelRouterId, PipelineId};
use servo_constellation_traits::BroadcastChannelMsg;
use servo_url::ImmutableOrigin;

use crate::messageport::{MAX_ROUTERS, MAX_ROUTERS_PER_PIPELINE, RouterOwner};
use crate::pipeline::DocumentStorageKey;

const MAX_NAME_BYTES: usize = 1024;
const MAX_NAMES_PER_PIPELINE: usize = 256;
const MAX_BYTES_PER_PIPELINE: usize = 64 * 1024;
const MAX_BROADCAST_BYTES: usize = 64 * 1024 * 1024;
const MAX_FANOUT_BYTES: usize = 256 * 1024 * 1024;
const MAX_NAMES: usize = 8192;
const MAX_NAME_BYTES_TOTAL: usize = 1024 * 1024;

struct Router {
    registrations: usize,
    name_bytes: usize,
    owner: RouterOwner,
    partition: DocumentStorageKey,
    sender: GenericCallback<BroadcastChannelMsg>,
}

#[derive(Default)]
pub(crate) struct BroadcastChannels {
    routers: FxHashMap<BroadcastChannelRouterId, Router>,
    channels: HashMap<DocumentStorageKey, HashMap<String, Vec<BroadcastChannelRouterId>>>,
}

impl BroadcastChannels {
    #[servo_tracing::instrument(skip_all)]
    pub fn new_broadcast_channel_router(
        &mut self,
        router_id: BroadcastChannelRouterId,
        owner: RouterOwner,
        partition: DocumentStorageKey,
        sender: GenericCallback<BroadcastChannelMsg>,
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
        if let Entry::Vacant(entry) = self.routers.entry(router_id) {
            entry.insert(Router {
                registrations: 0,
                name_bytes: 0,
                owner,
                partition,
                sender,
            });
        } else {
            warn!("Multiple attempts to add BroadcastChannel router.");
        }
    }

    fn owned_router(
        &self,
        id: BroadcastChannelRouterId,
        owner: &RouterOwner,
        origin: &ImmutableOrigin,
    ) -> Option<&Router> {
        self.routers
            .get(&id)
            .filter(|router| router.owner.matches(owner) && &router.partition.origin == origin)
    }

    pub(crate) fn close_document(&mut self, pipeline: PipelineId) {
        let removed: Vec<_> = self
            .routers
            .iter()
            .filter_map(|(id, router)| {
                (router.owner.document_bound && router.owner.pipeline == pipeline).then_some((
                    *id,
                    router.owner.clone(),
                    router.partition.origin.clone(),
                ))
            })
            .collect();
        for (id, owner, origin) in removed {
            self.remove_broadcast_channel_router(id, &owner, &origin);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    pub fn remove_broadcast_channel_router(
        &mut self,
        id: BroadcastChannelRouterId,
        owner: &RouterOwner,
        origin: &ImmutableOrigin,
    ) {
        if let Entry::Occupied(entry) = self.routers.entry(id) &&
            entry.get().owner.matches(owner) &&
            &entry.get().partition.origin == origin
        {
            let router = entry.remove();
            if let Entry::Occupied(mut group) = self.channels.entry(router.partition) {
                group.get_mut().retain(|_, routers| {
                    routers.retain(|candidate| *candidate != id);
                    !routers.is_empty()
                });
                if group.get().is_empty() {
                    group.remove();
                }
            }
        }
    }

    #[servo_tracing::instrument(skip_all)]
    pub fn new_broadcast_channel_name_in_router(
        &mut self,
        id: BroadcastChannelRouterId,
        owner: &RouterOwner,
        channel_name: String,
        origin: &ImmutableOrigin,
    ) {
        let Some(router) = self.owned_router(id, owner, origin) else {
            return;
        };
        let bytes = channel_name.len();
        if bytes > MAX_NAME_BYTES ||
            self.channels
                .get(&router.partition)
                .and_then(|channels| channels.get(&channel_name))
                .is_some_and(|routers| routers.contains(&id))
        {
            return;
        }
        let partition = router.partition.clone();
        let (mut count, mut total_bytes, mut owner_count, mut owner_bytes) = (0, 0, 0, 0);
        for router in self.routers.values() {
            count += router.registrations;
            total_bytes += router.name_bytes;
            if router.owner.pipeline == owner.pipeline {
                owner_count += router.registrations;
                owner_bytes += router.name_bytes;
            }
        }
        if count >= MAX_NAMES ||
            owner_count >= MAX_NAMES_PER_PIPELINE ||
            bytes > MAX_NAME_BYTES_TOTAL.saturating_sub(total_bytes) ||
            bytes > MAX_BYTES_PER_PIPELINE.saturating_sub(owner_bytes)
        {
            return;
        }
        let router = self.routers.get_mut(&id).expect("validated router");
        router.registrations += 1;
        router.name_bytes += bytes;
        self.channels
            .entry(partition)
            .or_default()
            .entry(channel_name)
            .or_default()
            .push(id);
    }

    #[servo_tracing::instrument(skip_all)]
    pub fn remove_broadcast_channel_name_in_router(
        &mut self,
        id: BroadcastChannelRouterId,
        owner: &RouterOwner,
        channel_name: String,
        origin: &ImmutableOrigin,
    ) {
        let Some(router) = self.owned_router(id, owner, origin) else {
            return;
        };
        let partition = router.partition.clone();
        if let Entry::Occupied(mut group) = self.channels.entry(partition) {
            if let Entry::Occupied(mut name) = group.get_mut().entry(channel_name) {
                if let Some(index) = name.get().iter().position(|candidate| *candidate == id) {
                    name.get_mut().swap_remove(index);
                    let router = self.routers.get_mut(&id).expect("validated router");
                    router.registrations -= 1;
                    router.name_bytes -= name.key().len();
                }
                if name.get().is_empty() {
                    name.remove();
                }
            }
            if group.get().is_empty() {
                group.remove();
            }
        }
    }

    #[servo_tracing::instrument(skip_all)]
    pub fn schedule_broadcast(
        &self,
        id: BroadcastChannelRouterId,
        owner: &RouterOwner,
        mut message: BroadcastChannelMsg,
    ) {
        let Some(source) = self.owned_router(id, owner, &message.origin) else {
            return;
        };
        let Some(routers) = self
            .channels
            .get(&source.partition)
            .and_then(|channels| channels.get(&message.channel_name))
        else {
            return;
        };
        if !routers.contains(&id) || routers.len() < 2 {
            return;
        }
        let size = message
            .data
            .queued_bytes()
            .saturating_add(message.channel_name.len())
            .saturating_add(size_of::<BroadcastChannelMsg>());
        if size > MAX_BROADCAST_BYTES || size.saturating_mul(routers.len() - 1) > MAX_FANOUT_BYTES {
            return;
        }
        for other in routers.iter().filter(|other| **other != id) {
            // The sending global already delivered the message to its local channels.
            if let Some(recipient) = self.routers.get(other) &&
                recipient.sender.send(message.clone()).is_err()
            {
                warn!("Failed to broadcast message to router: {other:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crossbeam_channel::{Receiver, unbounded};
    use servo_base::id::{Index, PipelineNamespaceId};
    use servo_url::ServoUrl;

    use super::*;

    struct Endpoint {
        id: BroadcastChannelRouterId,
        owner: RouterOwner,
        origin: ImmutableOrigin,
        received: Receiver<BroadcastChannelMsg>,
    }

    impl Endpoint {
        fn new(registry: &mut BroadcastChannels, index: u32, host: &str, private: bool) -> Self {
            Self::embedded(registry, index, host, private, host, false)
        }

        fn embedded(
            registry: &mut BroadcastChannels,
            index: u32,
            host: &str,
            private: bool,
            top: &str,
            cross_site: bool,
        ) -> Self {
            let id = BroadcastChannelRouterId {
                namespace_id: PipelineNamespaceId(1),
                index: Index::new(index).expect("test index"),
            };
            let owner = PipelineId {
                namespace_id: PipelineNamespaceId(1),
                index: Index::new(index).expect("test index"),
            };
            let owner = RouterOwner {
                endpoint: std::sync::Arc::new(()),
                pipeline: owner,
                document_bound: true,
            };
            let origin = ServoUrl::parse(host).expect("test URL").origin();
            let (tx, received) = unbounded();
            let callback = GenericCallback::new(move |message| {
                tx.send(message.expect("broadcast")).expect("test receiver");
            })
            .expect("create callback");
            let key = DocumentStorageKey {
                origin: origin.clone(),
                is_private: private,
                top_level_site: net_traits::pub_domains::Site::from_origin(
                    &ServoUrl::parse(top).expect("valid test URL").origin(),
                ),
                cross_site,
            };
            registry.new_broadcast_channel_router(id, owner.clone(), key, callback);
            registry.new_broadcast_channel_name_in_router(id, &owner, "updates".into(), &origin);
            Self {
                id,
                owner,
                origin,
                received,
            }
        }

        fn message(&self) -> BroadcastChannelMsg {
            BroadcastChannelMsg {
                origin: self.origin.clone(),
                channel_name: "updates".into(),
                data: Default::default(),
            }
        }
    }

    #[test]
    fn names_share_an_owner_budget_and_removal_returns_capacity() {
        let mut registry = BroadcastChannels::default();
        let a = Endpoint::new(&mut registry, 1, "https://a.test", false);
        let b = Endpoint::new(&mut registry, 2, "https://b.test", false);
        for index in 0..MAX_NAMES_PER_PIPELINE + 2 {
            registry.new_broadcast_channel_name_in_router(
                a.id,
                &a.owner,
                index.to_string(),
                &a.origin,
            );
        }
        assert_eq!(
            registry.routers[&a.id].registrations,
            MAX_NAMES_PER_PIPELINE
        );
        assert_eq!(registry.routers[&b.id].registrations, 1);
        registry.remove_broadcast_channel_name_in_router(a.id, &a.owner, "0".into(), &a.origin);
        registry.new_broadcast_channel_name_in_router(
            a.id,
            &a.owner,
            "x".repeat(MAX_NAME_BYTES + 1),
            &a.origin,
        );
        assert_eq!(
            registry.routers[&a.id].registrations,
            MAX_NAMES_PER_PIPELINE - 1
        );
        for _ in 0..2 {
            registry.new_broadcast_channel_name_in_router(
                a.id,
                &a.owner,
                "replacement".into(),
                &a.origin,
            );
        }
        assert_eq!(
            registry.routers[&a.id].registrations,
            MAX_NAMES_PER_PIPELINE
        );
        registry.close_document(a.owner.pipeline);
        assert_eq!(registry.channels.len(), 1);
        assert_eq!(registry.routers[&b.id].name_bytes, "updates".len());
    }

    #[test]
    fn broadcasts_require_the_same_embedding_site_and_ancestry() {
        let mut registry = BroadcastChannels::default();
        let host = "https://widget.example";
        let a = Endpoint::embedded(&mut registry, 1, host, false, "https://example.org", true);
        let b = Endpoint::embedded(
            &mut registry,
            2,
            host,
            false,
            "https://news.example.org",
            true,
        );
        let c = Endpoint::embedded(&mut registry, 3, host, false, "https://example.net", true);
        let d = Endpoint::embedded(&mut registry, 4, host, false, "https://example.org", false);
        registry.schedule_broadcast(a.id, &a.owner, a.message());
        assert!(b.received.try_recv().is_ok());
        assert!(c.received.try_recv().is_err());
        assert!(d.received.try_recv().is_err());
        registry.close_document(b.owner.pipeline);
        registry.schedule_broadcast(a.id, &a.owner, a.message());
        assert!(b.received.try_recv().is_err());
        assert!(!registry.routers.contains_key(&b.id));
    }

    #[test]
    fn worker_router_has_its_own_endpoint_and_outlives_the_creator_document() {
        let mut registry = BroadcastChannels::default();
        let creator = Endpoint::new(&mut registry, 1, "https://shop.example", false);
        let peer = Endpoint::new(&mut registry, 2, "https://shop.example", false);
        let id = BroadcastChannelRouterId {
            namespace_id: PipelineNamespaceId(1),
            index: Index::new(3).expect("nonzero test index"),
        };
        let owner = RouterOwner {
            endpoint: std::sync::Arc::new(()),
            pipeline: creator.owner.pipeline,
            document_bound: false,
        };
        registry.new_broadcast_channel_router(
            id,
            owner.clone(),
            registry.routers[&creator.id].partition.clone(),
            GenericCallback::new(|_| {}).expect("create test callback"),
        );
        registry.new_broadcast_channel_name_in_router(
            id,
            &owner,
            "updates".into(),
            &creator.origin,
        );
        registry.remove_broadcast_channel_router(id, &creator.owner, &creator.origin);
        registry.schedule_broadcast(id, &creator.owner, creator.message());
        assert!(peer.received.is_empty());
        registry.close_document(creator.owner.pipeline);
        registry.schedule_broadcast(id, &owner, creator.message());
        assert!(peer.received.try_recv().is_ok());
        registry.remove_broadcast_channel_router(id, &owner, &creator.origin);
        assert!(!registry.routers.contains_key(&id));
    }

    #[test]
    fn same_mode_profiles_do_not_share_broadcast_routes() {
        let mut first = BroadcastChannels::default();
        let mut second = BroadcastChannels::default();
        let url = "https://shop.example";
        let source = Endpoint::new(&mut first, 1, url, false);
        let first_peer = Endpoint::new(&mut first, 2, url, false);
        let second_source = Endpoint::new(&mut second, 1, url, false);
        let second_peer = Endpoint::new(&mut second, 2, url, false);
        first.schedule_broadcast(source.id, &source.owner, source.message());
        assert!(first_peer.received.try_recv().is_ok());
        assert!(second_peer.received.is_empty());
        first.close_document(source.owner.pipeline);
        second.schedule_broadcast(
            second_source.id,
            &second_source.owner,
            second_source.message(),
        );
        assert!(second_peer.received.try_recv().is_ok());
        assert!(first_peer.received.is_empty());
    }

    #[test]
    fn broadcasts_stay_within_the_origin_and_browsing_mode() {
        let mut registry = BroadcastChannels::default();
        let url = "https://example.test/";
        let public = Endpoint::new(&mut registry, 1, url, false);
        let private = Endpoint::new(&mut registry, 2, url, true);
        let public_peer = Endpoint::new(&mut registry, 3, url, false);
        let private_peer = Endpoint::new(&mut registry, 4, url, true);
        let other_origin = Endpoint::new(&mut registry, 5, "https://other.test/", false);
        for (source, recipient) in [(&public, &public_peer), (&private, &private_peer)] {
            registry.schedule_broadcast(source.id, &source.owner, source.message());
            assert_eq!(
                recipient
                    .received
                    .try_recv()
                    .expect("peer receives broadcast")
                    .origin,
                source.origin
            );
            for endpoint in [
                &public,
                &private,
                &public_peer,
                &private_peer,
                &other_origin,
            ] {
                assert!(endpoint.received.is_empty());
            }
        }
    }

    #[test]
    fn broadcast_router_preserves_ownership_and_membership() {
        let mut registry = BroadcastChannels::default();
        let url = "https://example.test/";
        let a = Endpoint::new(&mut registry, 1, url, false);
        let b = Endpoint::new(&mut registry, 2, url, false);
        let (tx, duplicate) = unbounded();
        registry.new_broadcast_channel_router(
            b.id,
            a.owner.clone(),
            registry.routers[&a.id].partition.clone(),
            GenericCallback::new(move |message| {
                tx.send(message.expect("broadcast"))
                    .expect("duplicate receiver");
            })
            .expect("create callback"),
        );
        registry.remove_broadcast_channel_router(b.id, &a.owner, &a.origin);
        registry.remove_broadcast_channel_name_in_router(
            b.id,
            &a.owner,
            "updates".into(),
            &a.origin,
        );
        registry.new_broadcast_channel_name_in_router(b.id, &b.owner, "updates".into(), &b.origin);
        registry.schedule_broadcast(b.id, &a.owner, a.message());
        assert!(a.received.is_empty());
        registry.schedule_broadcast(a.id, &a.owner, a.message());
        assert!(b.received.try_recv().is_ok());
        assert!(b.received.is_empty());
        assert!(duplicate.is_empty());
        registry.remove_broadcast_channel_name_in_router(
            a.id,
            &a.owner,
            "updates".into(),
            &a.origin,
        );
        registry.new_broadcast_channel_name_in_router(a.id, &b.owner, "updates".into(), &a.origin);
        registry.schedule_broadcast(a.id, &a.owner, a.message());
        assert!(b.received.is_empty());
        registry.remove_broadcast_channel_router(b.id, &b.owner, &b.origin);
        registry.remove_broadcast_channel_router(a.id, &a.owner, &a.origin);
        assert!(registry.channels.is_empty());
        assert!(registry.routers.is_empty());
    }
}
