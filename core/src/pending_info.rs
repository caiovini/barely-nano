use crate::{
    utils::{Deserialize, Stream, Serialize, BufferWriter},
    Account, Amount, Epoch,
};
use num::FromPrimitive;

/// Information on an uncollected send
/// This struct captures the data stored in a pending table entry
#[derive(PartialEq, Eq, Debug, Clone)]
pub struct PendingInfo {
    /// The account sending the funds
    pub source: Account,
    /// Amount receivable in this transaction
    pub amount: Amount,
    /// Epoch of sending block, this info is stored here to make it possible to prune the send block
    pub epoch: Epoch,
}

impl Default for PendingInfo {
    fn default() -> Self {
        Self {
            source: Default::default(),
            amount: Default::default(),
            epoch: Epoch::Epoch0,
        }
    }
}

impl PendingInfo {
    pub fn new(source: Account, amount: Amount, epoch: Epoch) -> Self {
        Self {
            source,
            amount,
            epoch,
        }
    }

    pub fn to_bytes(&self) -> [u8; 49] {
        let mut bytes = [0; 49];
        bytes[..32].copy_from_slice(self.source.as_bytes());
        bytes[32..48].copy_from_slice(&self.amount.to_be_bytes());
        bytes[48] = self.epoch as u8;
        bytes
    }

    const RAW_SCALE: u128 = 1_000_000_000_000_000_000_000_000; // 10^24 raw

    /// Variable-length compact encoding (`33..=49` bytes):
    /// - Legacy/full 16-byte unscaled amounts emit the canonical `49`-byte layout.
    /// - All other amounts emit `33..=48` bytes: `[hdr, source_32, amount_be_trimmed]`,
    ///   where `hdr = ((epoch as u8) << 5) | ((scaled as u8) << 4) | (amt_len as u8)` (`amt_len in 0..=15`).
    #[inline]
    pub fn serialize_compact(&self, out: &mut [u8; 49]) -> usize {
        let raw = self.amount.number();
        let (scaled, val) = if raw != 0 && raw % Self::RAW_SCALE == 0 {
            (true, raw / Self::RAW_SCALE)
        } else {
            (false, raw)
        };
        let amt_len = if val == 0 {
            0usize
        } else {
            16 - (val.leading_zeros() as usize / 8)
        };
        if amt_len >= 16 || (self.epoch as u8) > 7 {
            *out = self.to_bytes();
            return 49;
        }
        out[0] = ((self.epoch as u8) << 5) | ((scaled as u8) << 4) | (amt_len as u8);
        out[1..33].copy_from_slice(self.source.as_bytes());
        if amt_len > 0 {
            let be = val.to_be_bytes();
            out[33..33 + amt_len].copy_from_slice(&be[16 - amt_len..16]);
        }
        33 + amt_len
    }

    /// Decodes either the `33..=48`-byte compact layout or the canonical `49`-byte layout.
    #[inline]
    pub fn deserialize_compact(bytes: &[u8]) -> Option<Self> {
        if bytes.len() == 49 {
            let mut src = [0u8; 32];
            src.copy_from_slice(&bytes[0..32]);
            let mut amt = [0u8; 16];
            amt.copy_from_slice(&bytes[32..48]);
            let epoch = FromPrimitive::from_u8(bytes[48])?;
            return Some(Self {
                source: Account::from_bytes(src),
                amount: Amount::raw(u128::from_be_bytes(amt)),
                epoch,
            });
        }
        if !(33..=48).contains(&bytes.len()) {
            return None;
        }
        let hdr = bytes[0];
        let amt_len = (hdr & 0x0F) as usize;
        if 33 + amt_len != bytes.len() {
            return None;
        }
        let epoch = FromPrimitive::from_u8((hdr >> 5) & 0x07)?;
        let scaled = (hdr & 0x10) != 0;
        let mut src = [0u8; 32];
        src.copy_from_slice(&bytes[1..33]);
        let mut be = [0u8; 16];
        if amt_len > 0 {
            be[16 - amt_len..16].copy_from_slice(&bytes[33..33 + amt_len]);
        }
        let mut num = u128::from_be_bytes(be);
        if scaled {
            num = num.checked_mul(Self::RAW_SCALE)?;
        }
        Some(Self {
            source: Account::from_bytes(src),
            amount: Amount::raw(num),
            epoch,
        })
    }

    pub fn new_test_instance() -> Self {
        Self::new(Account::from(3), Amount::raw(4), Epoch::Epoch2)
    }
}

impl Serialize for PendingInfo {
    fn serialize(&self, stream: &mut dyn BufferWriter) {
        self.source.serialize(stream);
        self.amount.serialize(stream);
        stream.write_u8_safe(self.epoch as u8);
    }
}

impl Deserialize for PendingInfo {
    type Target = Self;

    fn deserialize(stream: &mut dyn Stream) -> anyhow::Result<Self::Target> {
        let source = Account::deserialize(stream)?;
        let amount = Amount::deserialize(stream)?;
        let epoch =
            FromPrimitive::from_u8(stream.read_u8()?).ok_or_else(|| anyhow!("invalid epoch"))?;
        Ok(Self {
            source,
            amount,
            epoch,
        })
    }
}
