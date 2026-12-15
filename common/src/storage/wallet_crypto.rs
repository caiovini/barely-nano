//! Platform-Bound & Password-Derived Wallet Key Encryption (`wallet_crypto`)
//!
//! Combines:
//! 1. **Platform Root Key:** Derived from a domain-separated platform identifier and the active
//!    network interface MAC address (or overridden via `set_hardware_wallet_key` in tests).
//! 2. **Iterated `Blake2b-256` Key Derivation (4,096 rounds):** Mixes the platform root key,
//!    a per-wallet 256-bit random salt, and the wallet password (`""` by default for unattended
//!    reboot auto-voting, or a custom passphrase set via `wallet_rekey`).
//! 3. **Domain-Separated `Blake2b-256` Stream Cipher + Authentication Tag:** Encrypts the wallet
//!    `seed` and every account `priv_key` before they touch persistent storage (`WALLET_SHARD`),
//!    and stores a 256-bit authentication tag (`check_tag`) instead of ever persisting the
//!    plaintext password on disk.

use rsnano_sha::blake2b::Blake2bHasher;
use spin::Mutex;

const KDF_ROUNDS: u32 = 4096;

static HW_WALLET_KEY: Mutex<Option<[u8; 32]>> = Mutex::new(None);

fn derive_platform_root_key() -> [u8; 32] {
    let mut hasher = Blake2bHasher::new(32);
    hasher.update(b"BARELY_NANO_GENERIC_PLATFORM_HW_KEY_V1");
    let net_cfg = crate::net::get_net_config();
    hasher.update(&net_cfg.mac);

    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest[..32]);
    out
}

/// Returns the cached 256-bit platform root key.
pub fn hardware_wallet_key() -> [u8; 32] {
    let mut guard = HW_WALLET_KEY.lock();
    if let Some(k) = *guard {
        return k;
    }
    let k = derive_platform_root_key();
    *guard = Some(k);
    k
}

/// Overrides the cached platform root key (used by unit tests to simulate moving storage
/// to a different node with a different hardware key).
pub fn set_hardware_wallet_key(key: [u8; 32]) {
    *HW_WALLET_KEY.lock() = Some(key);
}

/// Resets the cached platform root key back to the default derived key.
pub fn reset_hardware_wallet_key() {
    *HW_WALLET_KEY.lock() = None;
}

/// Derives the 256-bit wallet wrapping key from:
/// - The platform root key (`hardware_wallet_key()`),
/// - The wallet's 256-bit random `salt`, and
/// - The operator's `password` (`""` by default for unattended reboot auto-voting, or a custom
///   passphrase set via `wallet_rekey`).
pub fn derive_wrapping_key(salt: &[u8; 32], password: &str) -> [u8; 32] {
    let hw_key = hardware_wallet_key();

    let mut h = Blake2bHasher::new(32);
    h.update(b"BARELY_NANO_WALLET_KDF_V2");
    h.update(&hw_key);
    h.update(salt);
    h.update(&(password.len() as u32).to_le_bytes());
    h.update(password.as_bytes());
    let first = h.finalize();

    let mut key = [0u8; 32];
    key.copy_from_slice(&first[..32]);

    for round in 0..KDF_ROUNDS {
        let mut r = Blake2bHasher::new(32);
        r.update(&key);
        r.update(salt);
        r.update(&round.to_le_bytes());
        let d = r.finalize();
        key.copy_from_slice(&d[..32]);
    }
    key
}

/// Computes the 256-bit authentication tag verifying both the SoC eFuse key and the wallet password.
pub fn compute_check_tag(
    wrapping_key: &[u8; 32],
    salt: &[u8; 32],
    representative: &[u8; 32],
    encrypted_seed: &[u8; 32],
    has_password: bool,
) -> [u8; 32] {
    let mut h = Blake2bHasher::new(32);
    h.update(b"BARELY_NANO_WALLET_VERIFY_V2");
    h.update(wrapping_key);
    h.update(salt);
    h.update(representative);
    h.update(encrypted_seed);
    h.update(&[u8::from(has_password)]);
    let d = h.finalize();
    let mut tag = [0u8; 32];
    tag.copy_from_slice(&d[..32]);
    tag
}

/// Constant-time verification of the 256-bit wallet authentication tag.
#[inline]
pub fn verify_check_tag(expected: &[u8; 32], actual: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= expected[i] ^ actual[i];
    }
    diff == 0
}

/// Encrypts or decrypts the 32-byte wallet `seed` under `(wrapping_key, salt)`.
pub fn crypt_seed(wrapping_key: &[u8; 32], salt: &[u8; 32], seed_in: &[u8; 32]) -> [u8; 32] {
    let mut h = Blake2bHasher::new(32);
    h.update(b"BARELY_NANO_WALLET_SEED_PAD_V2");
    h.update(wrapping_key);
    h.update(salt);
    let pad = h.finalize();
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = seed_in[i] ^ pad[i];
    }
    out
}

/// Encrypts or decrypts a 32-byte account `priv_key` under `(wrapping_key, salt, pub_key)`.
pub fn crypt_priv_key(
    wrapping_key: &[u8; 32],
    salt: &[u8; 32],
    pub_key: &[u8; 32],
    priv_in: &[u8; 32],
) -> [u8; 32] {
    let mut h = Blake2bHasher::new(32);
    h.update(b"BARELY_NANO_WALLET_KEY_PAD_V2");
    h.update(wrapping_key);
    h.update(salt);
    h.update(pub_key);
    let pad = h.finalize();
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = priv_in[i] ^ pad[i];
    }
    out
}
