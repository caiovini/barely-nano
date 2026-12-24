use super::{ConfirmReq, MessageVariant};
use alloc::vec::Vec;
use bitvec::prelude::BitArray;
use core::fmt::{Debug, Display};
use rsnano_core::{
    utils::{BufferWriter, Serialize, Stream},
    BlockHash, Vote,
};
/*
 * Binary Format:
 * [message_header] Common message header
 * [variable] Vote
 * - Serialized/deserialized by the `nano::vote` class.
 * - When `SHORT_HASH_FLAG` (`0x0002`) is set (only negotiated with peers advertising
 *   `NodeIdHandshake::SHORT_VOTE_FLAG`), payload is:
 *   `[32B voter][64B Ed25519 signature][8B timestamp][N x 8B block hash prefix]`
 *   preserving the original Ed25519 signature over the full 32-byte hashes.
 * - When `SHORT_HASH_FALLBACK_FLAG` (`0x0008`) is also set (with count = 0), the
 *   message requests the peer to resend the full 32-byte-hash `ConfirmAck` for
 *   `(voter, signature)`.
 *
 * Header extensions:
 * - [0xf000] Count (for V1 protocol)
 * - [0x0f00] Block type
 *   - Not used anymore (V25.1+), but still present and set to `not_a_block = 0x1` for backwards compatibility
 * - [0xf000 (high), 0x00f0 (low)] Count V2 masks (for V2 protocol)
 * - [0x0001] Confirm V2 flag
 * - [0x0002] Short-hash Ed25519 relaying flag (negotiated opt-in)
 * - [0x0004] Rebroadcasted flag
 * - [0x0008] Short-hash full-vote fallback request flag (negotiated opt-in)
 */
#[derive(Clone, Debug)]
pub struct ConfirmAck {
    vote: Vote,
    short_hashes: Option<Vec<[u8; Self::SHORT_HASH_LEN]>>,
    is_rebroadcasted: bool,
    is_short_hash_fallback_req: bool,
    /// Messages deserialized from network should have their digest set
    pub digest: u128,
}

impl ConfirmAck {
    pub const HASHES_MAX: usize = 255;
    pub const SHORT_HASH_LEN: usize = 8;
    pub const SHORT_HASH_FLAG: usize = 1;
    pub const REBROADCASTED_FLAG: usize = 2;
    pub const SHORT_HASH_FALLBACK_FLAG: usize = 3;

    #[inline]
    pub fn short_hash_prefix(hash: &BlockHash) -> [u8; Self::SHORT_HASH_LEN] {
        let mut prefix = [0u8; Self::SHORT_HASH_LEN];
        prefix.copy_from_slice(&hash.as_bytes()[..Self::SHORT_HASH_LEN]);
        prefix
    }

    pub fn new_with_own_vote(vote: Vote) -> Self {
        assert!(vote.hashes.len() <= Self::HASHES_MAX);
        Self {
            vote,
            short_hashes: None,
            is_rebroadcasted: false,
            is_short_hash_fallback_req: false,
            digest: 0,
        }
    }

    pub fn new_with_rebroadcasted_vote(vote: Vote) -> Self {
        assert!(vote.hashes.len() <= Self::HASHES_MAX);
        Self {
            vote,
            short_hashes: None,
            is_rebroadcasted: true,
            is_short_hash_fallback_req: false,
            digest: 0,
        }
    }

    /// Creates a short-hash Ed25519 `ConfirmAck` from a full `Vote`, replacing each 32-byte
    /// hash with its 8-byte prefix while preserving the original Ed25519 signature.
    pub fn new_short_hash(vote: &Vote, is_rebroadcasted: bool) -> Self {
        assert!(vote.hashes.len() <= Self::HASHES_MAX);
        let short_hashes = vote
            .hashes
            .iter()
            .map(Self::short_hash_prefix)
            .collect();
        Self {
            vote: vote.with_hashes(Vec::new()),
            short_hashes: Some(short_hashes),
            is_rebroadcasted,
            is_short_hash_fallback_req: false,
            digest: 0,
        }
    }

    /// Creates a compact fallback request asking the sender of a short-hash `ConfirmAck` to
    /// resend the full 32-byte-hash Ed25519 `ConfirmAck` for `(voter, signature)`.
    pub fn new_short_hash_fallback_request(vote: &Vote, is_rebroadcasted: bool) -> Self {
        Self {
            vote: vote.with_hashes(Vec::new()),
            short_hashes: Some(Vec::new()),
            is_rebroadcasted,
            is_short_hash_fallback_req: true,
            digest: 0,
        }
    }

    pub fn to_short_hash(&self) -> Self {
        if self.short_hashes.is_some() {
            return self.clone();
        }
        Self::new_short_hash(&self.vote, self.is_rebroadcasted)
    }

    pub fn vote(&self) -> &Vote {
        &self.vote
    }

    pub fn is_short_hash(&self) -> bool {
        self.short_hashes.is_some() && !self.is_short_hash_fallback_req
    }

    pub fn short_hashes(&self) -> Option<&[[u8; Self::SHORT_HASH_LEN]]> {
        self.short_hashes.as_deref()
    }

    pub fn is_short_hash_fallback_request(&self) -> bool {
        self.is_short_hash_fallback_req
    }

    pub fn resolve_short_hashes(&self, full_hashes: Vec<BlockHash>) -> Vote {
        self.vote.with_hashes(full_hashes)
    }

    pub fn is_rebroadcasted(&self) -> bool {
        self.is_rebroadcasted
    }

    pub fn serialized_size(extensions: BitArray<u16>) -> usize {
        let count = ConfirmReq::count(extensions) as usize;
        if extensions[Self::SHORT_HASH_FLAG] {
            Vote::header_serialized_size() + (count * Self::SHORT_HASH_LEN)
        } else {
            Vote::serialized_size(count)
        }
    }

    pub fn deserialize(
        stream: &mut impl Stream,
        extensions: BitArray<u16>,
        digest: u128,
    ) -> Option<Self> {
        let is_rebroadcasted = extensions[Self::REBROADCASTED_FLAG];
        if extensions[Self::SHORT_HASH_FLAG] {
            let count = ConfirmReq::count(extensions) as usize;
            let is_fallback_req = extensions[Self::SHORT_HASH_FALLBACK_FLAG];
            let mut vote = Vote::null();
            vote.deserialize_header(stream).ok()?;
            let mut short_hashes = Vec::with_capacity(count);
            for _ in 0..count {
                let mut prefix = [0u8; Self::SHORT_HASH_LEN];
                stream.read_bytes(&mut prefix, Self::SHORT_HASH_LEN).ok()?;
                short_hashes.push(prefix);
            }
            Some(Self {
                vote,
                short_hashes: Some(short_hashes),
                is_rebroadcasted,
                is_short_hash_fallback_req: is_fallback_req,
                digest,
            })
        } else {
            let mut vote = Vote::null();
            vote.deserialize(stream).ok()?;

            let mut ack = if is_rebroadcasted {
                ConfirmAck::new_with_rebroadcasted_vote(vote)
            } else {
                ConfirmAck::new_with_own_vote(vote)
            };
            ack.digest = digest;

            Some(ack)
        }
    }

    pub fn new_test_instance() -> Self {
        Self::new_with_own_vote(Vote::new_test_instance())
    }
}

impl Serialize for ConfirmAck {
    fn serialize(&self, writer: &mut dyn BufferWriter) {
        if let Some(short_hashes) = &self.short_hashes {
            self.vote.serialize_header(writer);
            for prefix in short_hashes {
                writer.write_bytes_safe(prefix);
            }
        } else {
            self.vote.serialize(writer);
        }
    }
}

impl MessageVariant for ConfirmAck {
    fn header_extensions(&self, _payload_len: u16) -> BitArray<u16> {
        let mut extensions = BitArray::default();
        if let Some(short_hashes) = &self.short_hashes {
            extensions |= ConfirmReq::count_bits(short_hashes.len() as u8);
            extensions.set(Self::SHORT_HASH_FLAG, true);
            extensions.set(Self::SHORT_HASH_FALLBACK_FLAG, self.is_short_hash_fallback_req);
        } else {
            extensions |= ConfirmReq::count_bits(self.vote.hashes.len() as u8);
        }
        extensions.set(Self::REBROADCASTED_FLAG, self.is_rebroadcasted);
        extensions
    }
}

impl PartialEq for ConfirmAck {
    fn eq(&self, other: &Self) -> bool {
        self.vote == other.vote
            && self.short_hashes == other.short_hashes
            && self.is_rebroadcasted == other.is_rebroadcasted
            && self.is_short_hash_fallback_req == other.is_short_hash_fallback_req
    }
}

impl Eq for ConfirmAck {}

impl Display for ConfirmAck {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(&self.vote, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{assert_deserializable, Message};
    use rsnano_core::{
        utils::{MemoryStream, UnixMillisTimestamp},
        BlockHash, PrivateKey,
    };
    use alloc::vec::Vec;
    use alloc::vec;

    #[test]
    fn serialize_v1() {
        let keys = PrivateKey::new();
        let hashes = vec![BlockHash::from(1)];
        let vote = Vote::new(&keys, UnixMillisTimestamp::ZERO, 0, hashes);
        let confirm = Message::ConfirmAck(ConfirmAck::new_with_own_vote(vote));

        assert_deserializable(&confirm);
    }

    #[test]
    fn serialize_v2() {
        let keys = PrivateKey::new();
        let mut hashes = Vec::new();
        for i in 0..ConfirmAck::HASHES_MAX {
            hashes.push(BlockHash::from(i as u64))
        }
        let vote = Vote::new(&keys, UnixMillisTimestamp::ZERO, 0, hashes);
        let confirm = Message::ConfirmAck(ConfirmAck::new_with_own_vote(vote));

        assert_deserializable(&confirm);
    }

    #[test]
    #[should_panic]
    fn panics_when_vote_contains_too_many_hashes() {
        let keys = PrivateKey::new();
        let hashes = vec![BlockHash::from(1); 256];
        let vote = Vote::new(&keys, UnixMillisTimestamp::ZERO, 0, hashes);
        Message::ConfirmAck(ConfirmAck::new_with_own_vote(vote));
    }

    #[test]
    fn rebroadcasted_vote() {
        let ack = ConfirmAck::new_with_rebroadcasted_vote(Vote::new_test_instance());
        assert_eq!(ack.is_rebroadcasted(), true);
    }

    #[test]
    fn extensions_without_rebroadcasted_flag() {
        let ack = ConfirmAck::new_with_own_vote(Vote::new_test_instance());
        let extensions = ack.header_extensions(0);
        assert_eq!(extensions[ConfirmAck::REBROADCASTED_FLAG], false);
    }

    #[test]
    fn extensions_with_rebroadcasted_flag() {
        let ack = ConfirmAck::new_with_rebroadcasted_vote(Vote::new_test_instance());
        let extensions = ack.header_extensions(0);
        assert_eq!(extensions[ConfirmAck::REBROADCASTED_FLAG], true);
    }

    #[test]
    fn deserialize_set_rebroadcasted_flag() {
        let mut stream = MemoryStream::new();
        let vote = Vote::new_test_instance();
        vote.serialize(&mut stream);

        let mut extensions = BitArray::<u16>::new(0);
        extensions.set(ConfirmAck::REBROADCASTED_FLAG, true);

        let ack = ConfirmAck::deserialize(&mut stream, extensions, 0).unwrap();

        assert_eq!(ack.is_rebroadcasted(), true);
    }

    #[test]
    fn deserialize_unset_rebroadcasted_flag() {
        let mut stream = MemoryStream::new();
        let vote = Vote::new_test_instance();
        vote.serialize(&mut stream);

        let mut extensions = BitArray::<u16>::new(0);
        extensions.set(ConfirmAck::REBROADCASTED_FLAG, false);

        let ack = ConfirmAck::deserialize(&mut stream, extensions, 0).unwrap();

        assert_eq!(ack.is_rebroadcasted(), false);
    }

    #[test]
    fn serialize_short_hash_v3_and_verify_ed25519() {
        let mut hashes = Vec::new();
        for i in 0..ConfirmAck::HASHES_MAX {
            hashes.push(BlockHash::from(i as u64 + 1));
        }
        let vote = Vote::new(&PrivateKey::from(42), UnixMillisTimestamp::new(100), 1, hashes.clone());
        assert!(vote.validate().is_ok());

        let short_ack = ConfirmAck::new_short_hash(&vote, true);
        let extensions = short_ack.header_extensions(0);
        assert!(extensions[ConfirmAck::SHORT_HASH_FLAG]);
        assert!(extensions[ConfirmAck::REBROADCASTED_FLAG]);
        assert!(!extensions[ConfirmAck::SHORT_HASH_FALLBACK_FLAG]);
        assert_eq!(
            ConfirmAck::serialized_size(extensions),
            Vote::header_serialized_size() + ConfirmAck::HASHES_MAX * ConfirmAck::SHORT_HASH_LEN
        );

        let msg = Message::ConfirmAck(short_ack.clone());
        assert_deserializable(&msg);

        // Resolving prefixes back to full 32-byte hashes preserves exact Ed25519 signature validity
        let resolved = short_ack.resolve_short_hashes(hashes);
        assert_eq!(resolved, vote);
        assert!(resolved.validate().is_ok());
    }

    #[test]
    fn serialize_short_hash_fallback_request() {
        let vote = Vote::new_test_instance();
        let req = ConfirmAck::new_short_hash_fallback_request(&vote, true);
        let extensions = req.header_extensions(0);
        assert!(extensions[ConfirmAck::SHORT_HASH_FLAG]);
        assert!(extensions[ConfirmAck::SHORT_HASH_FALLBACK_FLAG]);
        assert!(extensions[ConfirmAck::REBROADCASTED_FLAG]);
        assert_eq!(
            ConfirmAck::serialized_size(extensions),
            Vote::header_serialized_size()
        );
        assert_deserializable(&Message::ConfirmAck(req));
    }
}
