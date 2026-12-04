use alloc::vec::Vec;
use super::{peer_score::PeerScore, peer_score_container::PeerScoreContainer};
use rsnano_core::utils::ContainerInfo;
use rsnano_network::ChannelId;

/// Container for tracking and scoring peers with respect to bootstrapping
pub(crate) struct PeerScoring {
    scoring: PeerScoreContainer,
    channel_limit: usize,
}

impl PeerScoring {
    pub fn new() -> Self {
        Self {
            scoring: PeerScoreContainer::default(),
            channel_limit: 16,
        }
    }

    pub fn set_channel_limit(&mut self, limit: usize) {
        self.channel_limit = limit;
    }

    pub fn punish(&mut self, channel_id: ChannelId, penalty: i32) {
        self.scoring.modify(channel_id, |i| {
            i.score = (i.score - penalty).max(0);
        });
    }

    pub fn reward(&mut self, channel_id: ChannelId, reward: i32) {
        self.scoring.modify(channel_id, |i| {
            i.score = core::cmp::min(PeerScore::INITIAL_SCORE, i.score.saturating_add(reward));
        });
    }

    pub fn received_message(&mut self, channel_id: ChannelId, rtt_ms: u32) {
        self.scoring.modify(channel_id, |i| {
            if i.running_queries > 0 {
                i.running_queries -= 1;
                i.response_count_total += 1;
            }
            i.record_rtt(rtt_ms);
            i.score = core::cmp::min(PeerScore::INITIAL_SCORE, i.score.saturating_add(5));
        });
    }

    /// Slows down the latency estimate of a peer whose query timed out.
    pub fn record_timeout(&mut self, channel_id: ChannelId) {
        self.scoring.modify(channel_id, |i| i.record_timeout());
    }

    /// Records routing hints from a signature-verified telemetry message.
    pub fn observe_telemetry(&mut self, channel_id: ChannelId, deprioritized: bool) {
        let found = self.scoring.modify(channel_id, |i| i.deprioritized = deprioritized);
        if !found {
            let mut entry = PeerScore::new_idle(channel_id);
            entry.deprioritized = deprioritized;
            self.scoring.insert(entry);
        }
    }

    #[allow(dead_code)]
    pub fn request_finished(&mut self, channel_id: ChannelId) {
        self.scoring.modify(channel_id, |i| {
            if i.running_queries > 0 {
                i.running_queries -= 1;
            }
        });
    }

    pub fn channel(&mut self, mut candidates: Vec<ChannelId>) -> Option<ChannelId> {
        use rand::seq::SliceRandom;
        let mut rng = rsnano_nullable_random::NullableRng::rng();
        candidates.shuffle(&mut rng);

        // Rank peers so bootstrap queries go to responsive, archival peers first:
        // 1. punished peers (score 0) last, 2. pruned / lagging peers next-to-last,
        // 3. lowest estimated latency, penalised by in-flight load to spread requests.
        candidates.sort_by_key(|&id| match self.scoring.get(id) {
            Some(s) => (
                s.score == 0,
                s.deprioritized,
                s.ewma_rtt_ms as usize + s.running_queries * 15,
            ),
            None => (false, false, PeerScore::INITIAL_RTT_MS as usize),
        });

        let limit = self.channel_limit;
        for channel_id in candidates {
            let eff_limit = match self.scoring.get(channel_id).map(|s| s.score) {
                Some(0) => 2.min(limit),
                Some(s) if s < 500 => limit.min(8),
                _ => limit,
            };
            if Self::try_send_message(&mut self.scoring, channel_id, eff_limit) {
                return Some(channel_id);
            }
        }
        None
    }

    fn try_send_message(
        scoring: &mut PeerScoreContainer,
        channel_id: ChannelId,
        channel_limit: usize,
    ) -> bool {
        let mut success = true;
        let modified = scoring.modify(channel_id, |i| {
            if i.running_queries < channel_limit {
                i.running_queries += 1;
                i.request_count_total += 1;
            } else {
                success = false;
            }
        });
        if !modified {
            scoring.insert(PeerScore::new(channel_id));
        }
        success
    }

    pub fn len(&self) -> usize {
        self.scoring.len()
    }

    /// Diagnostics: (tracked channels, total in-flight queries, channels at the in-flight limit).
    pub fn summary(&self) -> (usize, usize, usize) {
        let mut total = 0;
        let mut at_limit = 0;
        let mut n = 0;
        for i in self.scoring.iter() {
            n += 1;
            total += i.running_queries as usize;
            if i.running_queries as usize >= self.channel_limit {
                at_limit += 1;
            }
        }
        (n, total, at_limit)
    }

    pub fn decay(&mut self) {
        self.scoring.modify_all(|i| i.decay());
    }

    pub fn clean_up_dead_channels(&mut self, dead_channel_ids: &[ChannelId]) {
        for channel_id in dead_channel_ids {
            self.scoring.remove(*channel_id);
        }
    }

    pub fn container_info(&self) -> ContainerInfo {
        [("scores", self.len(), 0)].into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_low_latency_archival_peers_and_backs_off_after_timeouts() {
        let mut scoring = PeerScoring::new();
        let fast = ChannelId::from(1);
        let slow = ChannelId::from(2);
        let pruned = ChannelId::from(3);
        scoring.observe_telemetry(fast, false);
        scoring.observe_telemetry(slow, false);
        scoring.observe_telemetry(pruned, true);
        for _ in 0..16 {
            scoring.received_message(fast, 20);
            scoring.received_message(slow, 2_000);
        }

        assert_eq!(scoring.channel(alloc::vec![slow, pruned, fast]), Some(fast));

        // Repeated timeouts push the fast peer's estimate above the slow peer's.
        scoring.record_timeout(fast);
        scoring.record_timeout(fast);
        assert_eq!(scoring.channel(alloc::vec![slow, pruned, fast]), Some(slow));
    }

    #[test]
    fn pruned_peer_still_used_when_it_is_the_only_candidate() {
        let mut scoring = PeerScoring::new();
        let pruned = ChannelId::from(7);
        scoring.observe_telemetry(pruned, true);
        assert_eq!(scoring.channel(alloc::vec![pruned]), Some(pruned));
    }
}
