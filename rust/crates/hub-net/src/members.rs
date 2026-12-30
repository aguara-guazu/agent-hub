//! What `hub-net` asks about the channels of this hub. `hub-memory` implements it.

use std::sync::Arc;

use hub_contracts::interhub::InterhubPeerIdentity;

use crate::{NetFuture, SendGate};

#[derive(Clone, Debug, PartialEq)]
pub struct MemberRecord {
    pub identity: InterhubPeerIdentity,
    pub removed: bool,
}

/// Membership and permissions of the inter-hub channels.
///
/// `hub-net` keeps no answer. It asks `is_member` for every announcement, request, page,
/// replicated event and offer, `member` for the origin of every replicated event and
/// `channel_creator` for every project offer received. A frame sent behind `member_gate` asks
/// again before each of its chunks leaves the queue: project offers, join acceptances and the
/// frames of the sync engine that carry channel data (`ih_have` and pages) come with their gate.
///
/// It does not ask about what it checks itself: the identity of the peer (a `hello` signed over
/// the transport key), the shape and signature of a replicated event, and that an accepted
/// join carries a roster signed by the creator that lists both hubs.
///
/// The decisions that change the channel stay behind the other ports: `admit` checks that the
/// code is current and admits in one step, `commit_event` checks the authority of the origin
/// for the kind of event, and `complete` checks the local channel before writing it.
pub trait MemberPort: Send + Sync + 'static {
    fn local_hub_id(&self) -> NetFuture<'_, String>;
    /// The hub is in the channel and not removed, and the channel is an inter-hub one that
    /// still exists here.
    fn is_member<'a>(&'a self, channel_id: &'a str, hub_id: &'a str) -> NetFuture<'a, bool>;
    /// Channels where this hub is a member.
    fn member_channels(&self) -> NetFuture<'_, Vec<String>>;
    /// The identity on record for a hub, removed members included.
    fn member<'a>(
        &'a self,
        channel_id: &'a str,
        hub_id: &'a str,
    ) -> NetFuture<'a, Option<MemberRecord>>;
    /// The hub that created the channel, the only one that may offer its project.
    fn channel_creator<'a>(&'a self, channel_id: &'a str) -> NetFuture<'a, Option<String>>;
}

/// Gate for a queued frame of a channel: it is dropped if this hub or `hub_id` stopped being a
/// member.
pub fn member_gate<P: MemberPort>(port: Arc<P>, channel_id: &str, hub_id: &str) -> SendGate {
    let (channel_id, hub_id) = (channel_id.to_owned(), hub_id.to_owned());
    Arc::new(move || {
        let port = Arc::clone(&port);
        let (channel_id, hub_id) = (channel_id.clone(), hub_id.clone());
        Box::pin(async move {
            let local = port.local_hub_id().await?;
            Ok(port.is_member(&channel_id, &local).await?
                && port.is_member(&channel_id, &hub_id).await?)
        })
    })
}
