use super::ShortVoteRelayState;
use alloc::sync::Arc;

use tracing::trace;

use rsnano_core::ProtocolInfo;
use rsnano_messages::{Message, MessageSerializer};
use rsnano_network::{Channel, ChannelId, TrafficType};
use rsnano_network_protocol::MessageCallback;
use rsnano_output_tracker::{OutputListenerMt, OutputTrackerMt};
use rsnano_stats::{Direction, StatType, Stats};

/// Sends messages via a given channel to a peered node
#[derive(Clone)]
pub struct MessageSender {
    stats: Arc<Stats>,
    message_serializer: MessageSerializer,
    published_callback: Option<MessageCallback>,
    send_listener: Arc<OutputListenerMt<SendEvent>>,
    short_vote_relay: Option<Arc<ShortVoteRelayState>>,
}

impl MessageSender {
    pub fn new(stats: Arc<Stats>, protocol_info: ProtocolInfo) -> Self {
        let serializer = MessageSerializer::new(protocol_info);
        Self::with_serializer(serializer, stats)
    }

    pub fn new_with_buffer_size(
        stats: Arc<Stats>,
        protocol_info: ProtocolInfo,
        buffer_size: usize,
    ) -> Self {
        let serializer = MessageSerializer::new_with_buffer_size(protocol_info, buffer_size);
        Self::with_serializer(serializer, stats)
    }

    fn with_serializer(message_serializer: MessageSerializer, stats: Arc<Stats>) -> Self {
        Self {
            stats,
            message_serializer,
            published_callback: None,
            send_listener: Arc::new(OutputListenerMt::new()),
            short_vote_relay: None,
        }
    }

    pub fn set_short_vote_relay(&mut self, relay: Arc<ShortVoteRelayState>) {
        self.short_vote_relay = Some(relay);
    }

    pub fn set_published_callback(&mut self, callback: MessageCallback) {
        self.published_callback = Some(callback);
    }

    pub(crate) fn new_null() -> Self {
        Self::new(Arc::new(Stats::default()), Default::default())
    }

    pub fn try_send(
        &mut self,
        channel: &Channel,
        message: &Message,
        traffic_type: TrafficType,
    ) -> bool {
        // Safety shield: do not send non-handshake messages to channels in Undefined mode
        if channel.mode() != rsnano_network::ChannelMode::Realtime && !matches!(message, Message::NodeIdHandshake(_)) {
            trace!(peer=%channel.peer_addr(), message = ?message, "Prevented sending non-handshake message to non-realtime channel");
            return false;
        }

        // Additional safety shield: do not send non-handshake messages to newly established realtime channels
        // during the first 1.0 second to allow the peer to transition to Realtime mode on their side.
        if channel.mode() == rsnano_network::ChannelMode::Realtime && !matches!(message, Message::NodeIdHandshake(_)) {
            if channel.seconds_since_realtime() < 1.0 {
                trace!(peer=%channel.peer_addr(), message = ?message, "Prevented sending non-handshake message to newly upgraded realtime channel");
                return false;
            }
        }

        let short_msg = if channel.supports_short_vote_hashes() {
            if let (Message::ConfirmAck(ack), Some(relay)) = (message, &self.short_vote_relay) {
                if !ack.is_short_hash()
                    && !ack.is_short_hash_fallback_request()
                    && !ack.vote().hashes.is_empty()
                {
                    relay.recent_votes.record(ack);
                    relay.hashes.insert_slice(&ack.vote().hashes);
                    Some(Message::ConfirmAck(ack.to_short_hash()))
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let wire_message = short_msg.as_ref().unwrap_or(message);

        if self.send_listener.is_tracked() {
            self.send_listener.emit(SendEvent {
                channel_id: channel.channel_id(),
                message: wire_message.clone(),
                traffic_type,
            });
        }
        let buffer = self.message_serializer.serialize(wire_message);
        let sent = {
            try_send_serialized_message(channel, &self.stats, buffer, wire_message, traffic_type)
        };

        if sent && short_msg.is_some() {
            if let Some(relay) = &self.short_vote_relay {
                relay.record_sent_short();
            }
        }

        if let Some(callback) = &self.published_callback {
            callback(channel.channel_id(), message);
        }

        sent
    }

    pub fn get_serializer(&self) -> MessageSerializer {
        self.message_serializer.clone()
    }

    pub fn track(&self) -> Arc<OutputTrackerMt<SendEvent>> {
        self.send_listener.track()
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SendEvent {
    pub channel_id: ChannelId,
    pub message: Message,
    pub traffic_type: TrafficType,
}

pub(crate) fn try_send_serialized_message(
    channel: &Channel,
    stats: &Stats,
    buffer: &[u8],
    message: &Message,
    traffic_type: TrafficType,
) -> bool {
    let sent = channel.send(buffer, traffic_type);

    if sent {
        stats.inc_dir_aggregate(StatType::Message, message.into(), Direction::Out);
        trace!(peer=%channel.peer_addr(), message = ?message, "Message sent");
    } else {
        let detail_type = message.into();
        stats.inc_dir_aggregate(StatType::Drop, detail_type, Direction::Out);
        trace!(peer=%channel.peer_addr(), message = ?message, "Message dropped");
    }

    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_can_be_tracked() {
        let mut sender = MessageSender::new_null();
        let channel = Channel::new_test_instance();
        let message = Message::BulkPush;
        let traffic_type = TrafficType::BootstrapServer;

        let send_tracker = sender.track();
        sender.try_send(&channel, &message, traffic_type);

        assert_eq!(
            send_tracker.output(),
            [SendEvent {
                channel_id: channel.channel_id(),
                message,
                traffic_type
            }]
        )
    }

    #[test]
    fn short_hash_relay_only_for_negotiated_peers() {
        use rsnano_core::{BlockHash, PrivateKey, Vote};
        use rsnano_messages::ConfirmAck;

        let relay = Arc::new(ShortVoteRelayState::new());
        let mut sender = MessageSender::new_null();
        sender.set_short_vote_relay(relay.clone());

        let vote = Vote::new(
            &PrivateKey::from(99),
            rsnano_core::utils::UnixMillisTimestamp::new(50),
            1,
            alloc::vec![BlockHash::from(1001), BlockHash::from(2002)],
        );
        let full_ack = ConfirmAck::new_with_rebroadcasted_vote(vote.clone());
        let full_msg = Message::ConfirmAck(full_ack.clone());

        // Legacy peer (default: supports_short_vote_hashes == false) gets full ConfirmAck
        let legacy_channel = Channel::new_test_instance_with_id(1);
        let tracker = sender.track();
        sender.try_send(&legacy_channel, &full_msg, TrafficType::VoteRebroadcast);
        let events = tracker.output();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].message, full_msg);

        // Negotiated peer gets compact short-hash ConfirmAck and full vote is cached for fallback
        let short_channel = Channel::new_test_instance_with_id(2);
        short_channel.set_short_vote_hashes(true);
        sender.try_send(&short_channel, &full_msg, TrafficType::VoteRebroadcast);
        let events = tracker.output();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].message, Message::ConfirmAck(full_ack.to_short_hash()));
        assert_eq!(
            relay.recent_votes.lookup(&vote.voter, &vote.signature),
            Some(full_ack)
        );
    }
}
