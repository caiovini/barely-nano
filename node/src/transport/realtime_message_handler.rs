use alloc::sync::Arc;
use core::net::SocketAddrV6;
use rsnano_network_protocol::LatestKeepalives;
use rsnano_core::utils::FairRwLock as RwLock;
use spin::Mutex;

use rsnano_core::{ProtocolInfo, VoteSource};
use rsnano_messages::{ConfirmAck, Message, NetworkFilter};
use rsnano_network::{Channel, Network, TrafficType};
use rsnano_stats::{DetailType, Direction, StatType, Stats};
use rsnano_work::WorkThresholds;

use super::{MessageSender, ShortVoteRelayState};
use crate::{
    block_processing::{BlockContext, BlockProcessorQueue, BlockSource},
    bootstrap::{BootstrapServer, Bootstrapper},
    consensus::{AggregatorRequest, RequestAggregator, VoteProcessorQueue},
    telemetry::Telemetry,
    wallets::Wallets,
};

/// Handle realtime messages (as opposed to bootstrap messages)
pub struct RealtimeMessageHandler {
    stats: Arc<Stats>,
    network_filter: Arc<NetworkFilter>,
    network: Arc<RwLock<Network>>,
    block_processor_queue: Arc<BlockProcessorQueue>,
    wallets: Arc<Wallets>,
    request_aggregator: Arc<RequestAggregator>,
    vote_processor_queue: Arc<VoteProcessorQueue>,
    telemetry: Arc<Telemetry>,
    bootstrap_server: Arc<BootstrapServer>,
    bootstrapper: Arc<Bootstrapper>,
    work_thresholds: WorkThresholds,
    latest_keepalives: Arc<Mutex<LatestKeepalives>>,
    short_vote_relay: Arc<ShortVoteRelayState>,
    fallback_sender: Mutex<MessageSender>,
}

impl RealtimeMessageHandler {
    pub(crate) fn new(
        stats: Arc<Stats>,
        network: Arc<RwLock<Network>>,
        network_filter: Arc<NetworkFilter>,
        block_processor_queue: Arc<BlockProcessorQueue>,
        wallets: Arc<Wallets>,
        request_aggregator: Arc<RequestAggregator>,
        vote_processor_queue: Arc<VoteProcessorQueue>,
        telemetry: Arc<Telemetry>,
        bootstrap_server: Arc<BootstrapServer>,
        bootstrapper: Arc<Bootstrapper>,
        work_thresholds: WorkThresholds,
        latest_keepalives: Arc<Mutex<LatestKeepalives>>,
        short_vote_relay: Arc<ShortVoteRelayState>,
        protocol_info: ProtocolInfo,
    ) -> Self {
        let fallback_sender = MessageSender::new(stats.clone(), protocol_info);
        Self {
            stats,
            network,
            network_filter,
            block_processor_queue,
            wallets,
            request_aggregator,
            vote_processor_queue,
            telemetry,
            bootstrap_server,
            bootstrapper,
            work_thresholds,
            latest_keepalives,
            short_vote_relay,
            fallback_sender: Mutex::new(fallback_sender),
        }
    }

    pub fn process_publish_batch(
        &self,
        publishes: alloc::vec::Vec<(rsnano_messages::Publish, rsnano_network::ChannelId)>,
    ) {
        let n = publishes.len();
        if n == 0 {
            return;
        }
        self.stats.add_dir(
            StatType::Message,
            DetailType::Publish,
            Direction::In,
            n as u64,
        );

        if self.bootstrapper.is_bootstrapping() {
            // We ignore live blocks during bootstrap, so that those live blocks won't
            // fill up the bootstrap queue
            for (publish, _) in publishes {
                self.network_filter.clear(publish.digest);
            }
            self.stats
                .add_dir(StatType::Drop, DetailType::Publish, Direction::In, n as u64);
            return;
        }

        let mut valid_flags = alloc::vec![false; n];
        let mut i = 0;
        while i + 4 <= n {
            let blocks = [
                &publishes[i].0.block,
                &publishes[i + 1].0.block,
                &publishes[i + 2].0.block,
                &publishes[i + 3].0.block,
            ];
            let res = self.work_thresholds.validate_entry_blocks_4(blocks);
            valid_flags[i] = res[0];
            valid_flags[i + 1] = res[1];
            valid_flags[i + 2] = res[2];
            valid_flags[i + 3] = res[3];
            i += 4;
        }
        while i < n {
            valid_flags[i] = self
                .work_thresholds
                .validate_entry_block(&publishes[i].0.block);
            i += 1;
        }

        let mut to_push = alloc::vec::Vec::with_capacity(n);
        let mut accepted_hashes = alloc::vec::Vec::with_capacity(n);
        let mut rejected_digests = alloc::vec::Vec::new();
        let mut insufficient_work = 0u64;

        for ((publish, channel_id), pow_ok) in publishes.into_iter().zip(valid_flags.into_iter()) {
            if !pow_ok {
                insufficient_work += 1;
                rejected_digests.push(publish.digest);
                continue;
            }
            let source = if publish.is_originator {
                BlockSource::LiveOriginator
            } else {
                BlockSource::Live
            };
            accepted_hashes.push(publish.block.hash());
            to_push.push((
                BlockContext::new(publish.block, source, channel_id),
                publish.digest,
            ));
        }

        if !accepted_hashes.is_empty() {
            self.short_vote_relay.hashes.insert_slice(&accepted_hashes);
        }

        if insufficient_work > 0 {
            self.stats.add(
                StatType::BlockProcessor,
                DetailType::InsufficientWork,
                insufficient_work,
            );
        }

        if !to_push.is_empty() {
            self.block_processor_queue
                .push_batch_with_digests(to_push, &mut rejected_digests);
        }

        if !rejected_digests.is_empty() {
            let dropped = rejected_digests.len() as u64;
            for digest in rejected_digests {
                self.network_filter.clear(digest);
            }
            self.stats
                .add_dir(StatType::Drop, DetailType::Publish, Direction::In, dropped);
        }
    }

    pub fn process(&self, message: Message, channel: &Arc<Channel>) {
        self.stats.inc_dir(
            StatType::Message,
            message.message_type().into(),
            Direction::In,
        );

        match message {
            Message::Keepalive(keepalive) => {
                // Discovery: Remember the peers for future reachout
                self.latest_keepalives
                    .lock()
                    .insert(channel.channel_id(), keepalive.clone());

                // Check for special node port data
                let peer0 = keepalive.peers[0];
                // The first entry is used to inform us of the peering address of the sending node
                if peer0.ip().is_unspecified() && peer0.port() != 0 {
                    let peering_addr =
                        SocketAddrV6::new(*channel.peer_addr().ip(), peer0.port(), 0, 0);

                    // Remember this for future forwarding to other peers
                    self.network
                        .read()
                        .set_peering_addr(channel.channel_id(), peering_addr);
                }
            }
            Message::Publish(publish) => {
                let mut ok = true;

                if !self.work_thresholds.validate_entry_block(&publish.block) {
                    self.stats
                        .inc(StatType::BlockProcessor, DetailType::InsufficientWork);
                    ok = false;
                }

                if ok {
                    let source = if publish.is_originator {
                        BlockSource::LiveOriginator
                    } else {
                        BlockSource::Live
                    };

                    if self.bootstrapper.is_bootstrapping() {
                        // We ignore live blocks during bootstrap, so that those live blocks won't
                        // fill up the bootstrap queue
                        ok = false;
                    } else {
                        self.short_vote_relay.hashes.insert(publish.block.hash());
                        ok = self.block_processor_queue.push(BlockContext::new(
                            publish.block,
                            source,
                            channel.channel_id(),
                        ));
                    }
                }

                if !ok {
                    self.network_filter.clear(publish.digest);
                    self.stats
                        .inc_dir(StatType::Drop, DetailType::Publish, Direction::In);
                }
            }
            Message::ConfirmReq(req) => {
                // Don't load nodes with disabled voting
                // TODO: This check should be cached somewhere
                if self.wallets.voting_enabled() {
                    let aggregator_req = AggregatorRequest {
                        channel: channel.clone(),
                        roots_hashes: req.roots_hashes,
                    };
                    self.request_aggregator.request(aggregator_req);
                }
            }
            Message::ConfirmAck(ack) => {
                // Handle peer request for full 32-byte-hash Ed25519 ConfirmAck fallback
                if ack.is_short_hash_fallback_request() {
                    if let Some(full_ack) = self
                        .short_vote_relay
                        .recent_votes
                        .lookup(&ack.vote().voter, &ack.vote().signature)
                    {
                        let full_msg = Message::ConfirmAck(full_ack);
                        if self.fallback_sender.lock().try_send(
                            channel,
                            &full_msg,
                            TrafficType::Vote,
                        ) {
                            self.short_vote_relay.record_fallback_sent();
                        }
                    }
                    return;
                }

                // Ignore zero account votes
                if ack.vote().voter.is_zero() {
                    self.stats.inc_dir(
                        StatType::Drop,
                        DetailType::ConfirmAckZeroAccount,
                        Direction::In,
                    );
                }

                let is_rebroadcasted = ack.is_rebroadcasted();

                let vote = if let Some(prefixes) = ack.short_hashes() {
                    match self.short_vote_relay.hashes.resolve_all(prefixes) {
                        Some(full_hashes) => {
                            self.short_vote_relay.record_recv_short_hit();
                            ack.resolve_short_hashes(full_hashes)
                        }
                        None => {
                            // One or more 8-byte prefixes are unknown locally: clear duplicate
                            // filter and request the full 32-byte-hash Ed25519 ConfirmAck.
                            self.short_vote_relay.record_recv_short_miss();
                            self.network_filter.clear(ack.digest);
                            let fallback_req = Message::ConfirmAck(
                                ConfirmAck::new_short_hash_fallback_request(
                                    ack.vote(),
                                    is_rebroadcasted,
                                ),
                            );
                            let _ = self.fallback_sender.lock().try_send(
                                channel,
                                &fallback_req,
                                TrafficType::Vote,
                            );
                            return;
                        }
                    }
                } else {
                    self.short_vote_relay
                        .hashes
                        .insert_slice(&ack.vote().hashes);
                    ack.vote().clone()
                };

                let source = match is_rebroadcasted {
                    true => VoteSource::Rebroadcast,
                    false => VoteSource::Live,
                };

                let added = self.vote_processor_queue.enqueue(
                    Arc::new(vote),
                    Some(channel.clone()),
                    source,
                    None,
                );

                if !added {
                    // The message couldn't be handled. We have to remove it from the duplicate
                    // filter, so that it can be retransmitted and handled later
                    self.network_filter.clear(ack.digest);
                    self.stats
                        .inc_dir(StatType::Drop, DetailType::ConfirmAck, Direction::In);
                }
            }
            Message::NodeIdHandshake(_) => {
                self.stats.inc_dir(
                    StatType::Message,
                    DetailType::NodeIdHandshake,
                    Direction::In,
                );
            }
            Message::TelemetryReq => {
                // Ignore telemetry requests as telemetry is being periodically broadcasted since V25+
            }
            Message::TelemetryAck(ack) => {
                if self.telemetry.process(&ack, channel) {
                    if let Some(data) = &ack.0 {
                        self.bootstrapper.observe_peer_telemetry(
                            channel.channel_id(),
                            data.maker,
                            data.block_count,
                        );
                    }
                }
            }
            Message::AscPullReq(req) => {
                self.bootstrap_server.enqueue(req, channel.clone());
            }
            Message::AscPullAck(ack) => {
                self.bootstrapper.process(ack, channel.channel_id());
            }
            Message::FrontierReq(_)
            | Message::BulkPush
            | Message::BulkPull(_)
            | Message::BulkPullAccount(_) => {
                // obsolete messages
            }
        }
    }
}
