use rsnano_network::ChannelId;

pub(super) struct PeerScore {
    pub channel_id: ChannelId,
    /// Number of requests to a peer that haven't been replied to yet
    pub running_queries: usize,
    pub request_count_total: usize,
    pub response_count_total: usize,
    pub score: i32,
    /// Exponentially weighted moving average of the bootstrap reply latency in milliseconds.
    pub ewma_rtt_ms: u32,
    /// Peer advertises a pruned ledger (`TelemetryMaker::NfPrunedNode`) or lags far behind us,
    /// so it is unlikely to serve historical blocks. Only used for request routing.
    pub deprioritized: bool,
}

impl PeerScore {
    pub const INITIAL_SCORE: i32 = 1000;
    /// Neutral starting latency so unmeasured peers are tried before known-slow peers.
    pub const INITIAL_RTT_MS: u32 = 250;
    pub const MAX_RTT_MS: u32 = 5_000;

    pub fn new(channel_id: ChannelId) -> Self {
        Self {
            channel_id,
            running_queries: 1,
            request_count_total: 1,
            response_count_total: 0,
            score: Self::INITIAL_SCORE,
            ewma_rtt_ms: Self::INITIAL_RTT_MS,
            deprioritized: false,
        }
    }

    /// Entry created from telemetry before any request was sent to the peer.
    pub fn new_idle(channel_id: ChannelId) -> Self {
        Self {
            running_queries: 0,
            request_count_total: 0,
            ..Self::new(channel_id)
        }
    }

    pub fn record_rtt(&mut self, sample_ms: u32) {
        let sample = sample_ms.min(Self::MAX_RTT_MS);
        self.ewma_rtt_ms = ((self.ewma_rtt_ms as u64 * 7 + sample as u64) / 8) as u32;
    }

    pub fn record_timeout(&mut self) {
        self.ewma_rtt_ms = self.ewma_rtt_ms.saturating_mul(2).clamp(2_000, Self::MAX_RTT_MS);
    }

    pub fn decay(&mut self) {
        if self.score < Self::INITIAL_SCORE {
            self.score = core::cmp::min(Self::INITIAL_SCORE, self.score.saturating_add(5));
        }
    }
}
