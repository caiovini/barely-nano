//! Proof-of-concept `no_std` BLS12-381 implementation with RISC-V 64-bit (`M` + `Zbb` + `Zbs` + RVV 1.0 `V`)
//! optimizations.
//!
//! Implements the Minimal-Pubkey-Size BLS12-381 signature scheme (`PK ∈ G1` = 48 B compressed,
//! `Sig ∈ G2` = 96 B compressed):
//! - Base field `Fp` (381-bit prime, 6 × `u64` limbs in Montgomery representation)
//! - Scalar field `Scalar` (255-bit prime subgroup order `r`)
//! - Extension tower `Fp2 = Fp[u]/(u^2 + 1)`, `Fp6 = Fp2[v]/(v^3 - (1+u))`, `Fp12 = Fp6[w]/(w^2 - v)`
//! - Elliptic curve groups `G1: y^2 = x^3 + 4` and `G2: y^2 = x^3 + 4(1 + u)`
//! - Optimal Ate pairing (multi-Miller loop + Hayashida-Hayasaka-Teruya final exponentiation)
//! - Domain-separated `hash_to_g2` (Blake2b-256 + G2 cofactor clearing)
//! - Key generation, signing, verification, signature/pubkey aggregation, and fast aggregate verification.
//!
//! This module is standalone and not yet wired into Nano node consensus.

use crate::blake2b::hash as hash_256;

// ============================================================================
// Constants (BLS12-381)
// ============================================================================

/// Base field modulus `p` (381-bit prime, little-endian 6 × u64).
const FP_MODULUS: [u64; 6] = [
    0xb9fe_ffff_ffff_aaab,
    0x1eab_fffe_b153_ffff,
    0x6730_d2a0_f6b0_f624,
    0x6477_4b84_f385_12bf,
    0x4b1b_a7b6_434b_acd7,
    0x1a01_11ea_397f_e69a,
];

/// `-p^{-1} mod 2^64` for CIOS Montgomery reduction.
const FP_INV: u64 = 0x89f3_fffc_fffc_fffd;

/// `R = 2^384 mod p` (Montgomery representation of `1`).
const FP_R: [u64; 6] = [
    0x7609_0000_0002_fffd,
    0xebf4_000b_c40c_0002,
    0x5f48_9857_53c7_58ba,
    0x77ce_5853_7052_5745,
    0x5c07_1a97_a256_ec6d,
    0x15f6_5ec3_fa80_e493,
];

/// `R^2 = 2^768 mod p` (for converting into Montgomery form).
const FP_R2: [u64; 6] = [
    0xf4df_1f34_1c34_1746,
    0x0a76_e6a6_09d1_04f1,
    0x8de5_476c_4c95_b6d5,
    0x67eb_88a9_939d_83c0,
    0x9a79_3e85_b519_952d,
    0x1198_8fe5_92ca_e3aa,
];

/// `p - 2` (for Fermat inversion `a^(p-2)`).
const FP_P_MINUS_2: [u64; 6] = [
    0xb9fe_ffff_ffff_aaa9,
    0x1eab_fffe_b153_ffff,
    0x6730_d2a0_f6b0_f624,
    0x6477_4b84_f385_12bf,
    0x4b1b_a7b6_434b_acd7,
    0x1a01_11ea_397f_e69a,
];

/// `(p + 1) / 4` (for square root in `Fp`, since `p ≡ 3 (mod 4)`).
const FP_P_PLUS_1_DIV_4: [u64; 6] = [
    0xee7f_bfff_ffff_eaab,
    0x07aa_ffff_ac54_ffff,
    0xd9cc_34a8_3dac_3d89,
    0xd91d_d2e1_3ce1_44af,
    0x92c6_e9ed_90d2_eb35,
    0x0680_447a_8e5f_f9a6,
];

/// Subgroup order `r` (255-bit prime, little-endian 4 × u64).
const SCALAR_MODULUS: [u64; 4] = [
    0xffff_ffff_0000_0001,
    0x53bd_a402_fffe_5bfe,
    0x3339_d808_09a1_d805,
    0x73ed_a753_299d_7d48,
];

/// Absolute value of the BLS12-381 curve parameter `x = -0xd201000000010000`.
const BLS_X_ABS: u64 = 0xd201_0000_0001_0000;

/// G2 cofactor `h2 = (x^8 - 4x^7 + 5x^6 - 4x^4 + 6x^3 - 4x^2 - 4x + 13) / 9` (507 bits).
const G2_COFACTOR: [u64; 8] = [
    0xcf1c_38e3_1c72_38e5,
    0x1616_ec6e_786f_0c70,
    0x2153_7e29_3a66_91ae,
    0xa628_f1cb_4d9e_82ef,
    0xa68a_205b_2e5a_7ddf,
    0xcd91_de45_4708_5aba,
    0x091d_5079_2876_a202,
    0x05d5_43a9_5414_e7f1,
];

/// Standard BLS12-381 `G1` generator (Montgomery form).
const G1_GEN_X: Fp = Fp([
    0x5cb3_8790_fd53_0c16,
    0x7817_fc67_9976_fff5,
    0x154f_95c7_143b_a1c1,
    0xf0ae_6acd_f3d0_e747,
    0xedce_6ecc_21db_f440,
    0x1201_7741_9e0b_fb75,
]);
const G1_GEN_Y: Fp = Fp([
    0xbaac_93d5_0ce7_2271,
    0x8c22_631a_7918_fd8e,
    0xdd59_5f13_5707_25ce,
    0x51ac_5829_5040_5194,
    0x0e1c_8c3f_ad00_59c0,
    0x0bbc_3efc_5008_a26a,
]);

/// Standard BLS12-381 `G2` generator (Montgomery form).
const G2_GEN_X: Fp2 = Fp2 {
    c0: Fp([
        0xf5f2_8fa2_0294_0a10,
        0xb3f5_fb26_87b4_961a,
        0xa1a8_93b5_3e2a_e580,
        0x9894_999d_1a3c_aee9,
        0x6f67_b763_1863_366b,
        0x0581_9192_4350_bcd7,
    ]),
    c1: Fp([
        0xa5a9_c075_9e23_f606,
        0xaaa0_c59d_bccd_60c3,
        0x3bb1_7e18_e286_7806,
        0x1b1a_b6cc_8541_b367,
        0xc2b6_ed0e_f215_8547,
        0x1192_2a09_7360_edf3,
    ]),
};
const G2_GEN_Y: Fp2 = Fp2 {
    c0: Fp([
        0x4c73_0af8_6049_4c4a,
        0x597c_fa1f_5e36_9c5a,
        0xe7e6_856c_aa0a_635a,
        0xbbef_b5e9_6e0d_495f,
        0x07d3_a975_f0ef_25a2,
        0x0083_fd8e_7e80_dae5,
    ]),
    c1: Fp([
        0xadc0_fc92_df64_b05d,
        0x18aa_270a_2b14_61dc,
        0x86ad_ac6a_3be4_eba0,
        0x7949_5c4e_c93d_a33a,
        0xe717_5850_a43c_caed,
        0x0b2b_c2a1_63de_1bf2,
    ]),
};

/// Frobenius coefficients `(1 + u)^(k * (p - 1) / 6)` in Montgomery form (`k = 1..=5`).
const FROB_C1: Fp2 = Fp2 {
    c0: Fp([
        0x0708_9552_b319_d465,
        0xc669_5f92_b50a_8313,
        0x97e8_3ccc_d117_228f,
        0xa35b_aeca_b2dc_29ee,
        0x1ce3_93ea_5daa_ce4d,
        0x08f2_220f_b0fb_66eb,
    ]),
    c1: Fp([
        0xb2f6_6aad_4ce5_d646,
        0x5842_a06b_fc49_7cec,
        0xcf48_95d4_2599_d394,
        0xc11b_9cba_40a8_e8d0,
        0x2e38_13cb_e5a0_de89,
        0x110e_efda_8884_7faf,
    ]),
};
const FROB_C2: Fp2 = Fp2 {
    c0: Fp::ZERO,
    c1: Fp([
        0xcd03_c9e4_8671_f071,
        0x5dab_2246_1fcd_a5d2,
        0x5870_42af_d385_1b95,
        0x8eb6_0ebe_01ba_cb9e,
        0x03f9_7d6e_83d0_50d2,
        0x18f0_2065_5463_8741,
    ]),
};
const FROB_C3: Fp2 = Fp2 {
    c0: Fp([
        0x7bcf_a7a2_5aa3_0fda,
        0xdc17_dec1_2a92_7e7c,
        0x2f08_8dd8_6b4e_bef1,
        0xd1ca_2087_da74_d4a7,
        0x2da2_5966_96ce_bc1d,
        0x0e2b_7eed_bbfd_87d2,
    ]),
    c1: Fp([
        0x7bcf_a7a2_5aa3_0fda,
        0xdc17_dec1_2a92_7e7c,
        0x2f08_8dd8_6b4e_bef1,
        0xd1ca_2087_da74_d4a7,
        0x2da2_5966_96ce_bc1d,
        0x0e2b_7eed_bbfd_87d2,
    ]),
};
const FROB_C4: Fp2 = Fp2 {
    c0: Fp([
        0x890d_c9e4_8675_45c3,
        0x2af3_2253_3285_a5d5,
        0x5088_0866_309b_7e2c,
        0xa20d_1b8c_7e88_1024,
        0x14e4_f04f_e2db_9068,
        0x14e5_6d3f_1564_853a,
    ]),
    c1: Fp::ZERO,
};
const FROB_C5: Fp2 = Fp2 {
    c0: Fp([
        0x82d8_3cf5_0dbc_e43f,
        0xa281_3e53_df9d_018f,
        0xc6f0_caa5_3c65_e181,
        0x7525_cf52_8d50_fe95,
        0x4a85_ed50_f479_8a6b,
        0x171d_a0fd_6cf8_eebd,
    ]),
    c1: Fp([
        0x3726_c30a_f242_c66c,
        0x7c2a_c1aa_d1b6_fe70,
        0xa040_07fb_ba4b_14a2,
        0xef51_7c32_6634_1429,
        0x0095_ba65_4ed2_226b,
        0x02e3_70ec_cc86_f7dd,
    ]),
};

/// Domain separation tag for Nano BLS vote proof-of-concept hashing to `G2`.
pub const BLS_VOTE_DST: &[u8] = b"NANO_BLS_SIG_BLS12381G2_BLAKE2B_POC_V1";

// ============================================================================
// Low-Level RISC-V / Portable 64-bit Arithmetic Primitives
// ============================================================================

/// Computes `acc + a * b + carry_in = (lo, hi)`.
///
/// On `riscv64` with `feature = "simd"`, uses explicit `mul` + `mulhu` + carry-chain
/// `add`/`sltu` instructions to avoid 128-bit software helper overhead.
#[inline(always)]
fn mac(acc: u64, a: u64, b: u64, carry: u64) -> (u64, u64) {
    #[cfg(all(target_arch = "riscv64", feature = "simd"))]
    {
        let lo: u64;
        let hi: u64;
        // SAFETY: Pure register-only RV64IM arithmetic instructions (`mul`, `mulhu`, `add`,
        // `sltu`) with no memory accesses, no stack usage, and all inputs/outputs declared.
        unsafe {
            core::arch::asm!(
                "mul {plo}, {a}, {b}",
                "mulhu {phi}, {a}, {b}",
                "add {s1}, {plo}, {acc}",
                "sltu {c1}, {s1}, {plo}",
                "add {lo}, {s1}, {carry}",
                "sltu {c2}, {lo}, {s1}",
                "add {phi}, {phi}, {c1}",
                "add {hi}, {phi}, {c2}",
                a = in(reg) a,
                b = in(reg) b,
                acc = in(reg) acc,
                carry = in(reg) carry,
                plo = lateout(reg) _,
                phi = lateout(reg) _,
                s1 = lateout(reg) _,
                c1 = lateout(reg) _,
                c2 = lateout(reg) _,
                lo = lateout(reg) lo,
                hi = lateout(reg) hi,
                options(pure, nomem, nostack),
            );
        }
        (lo, hi)
    }

    #[cfg(not(all(target_arch = "riscv64", feature = "simd")))]
    {
        let wide = (acc as u128) + (a as u128) * (b as u128) + (carry as u128);
        (wide as u64, (wide >> 64) as u64)
    }
}

#[inline(always)]
fn adc(a: u64, b: u64, carry: u64) -> (u64, u64) {
    let wide = (a as u128) + (b as u128) + (carry as u128);
    (wide as u64, (wide >> 64) as u64)
}

#[inline(always)]
fn sbb(a: u64, b: u64, borrow: u64) -> (u64, u64) {
    let wide = (a as u128).wrapping_sub((b as u128) + (borrow as u128));
    (wide as u64, (wide >> 127) as u64)
}

// ============================================================================
// Base Field Fp (381-bit Montgomery)
// ============================================================================

/// Element of the BLS12-381 base field `Fp` stored in Montgomery form (`a * R mod p`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C, align(16))]
pub struct Fp(pub [u64; 6]);

impl Fp {
    pub const ZERO: Self = Self([0; 6]);
    pub const ONE: Self = Self(FP_R);

    #[inline]
    pub fn is_zero(&self) -> bool {
        (self.0[0] | self.0[1] | self.0[2] | self.0[3] | self.0[4] | self.0[5]) == 0
    }

    /// Constant-time select: returns `a` if `choice == 1`, `b` if `choice == 0`.
    /// Uses RVV 1.0 (`vsetivli e64, m2`, `vle64.v`, `vxor.vv`, `vand.vx`, `vse64.v`) on `riscv64`.
    #[inline]
    pub fn ct_select(choice: u64, a: &Self, b: &Self) -> Self {
        let mask = 0u64.wrapping_sub(choice & 1);
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        {
            let mut out = [0u64; 6];
            // SAFETY: `a.0`, `b.0`, and `out` are valid stack arrays of 6 × `u64` (48 bytes).
            // `vsetivli zero, 6, e64, m2` sets VL=6 (fits in `m2` on any VLEN >= 256).
            unsafe {
                core::arch::asm!(
                    "vsetivli zero, 6, e64, m2, ta, ma",
                    "vle64.v v2, ({a_ptr})",
                    "vle64.v v4, ({b_ptr})",
                    "vxor.vv v6, v2, v4",
                    "vand.vx v6, v6, {mask}",
                    "vxor.vv v4, v4, v6",
                    "vse64.v v4, ({out_ptr})",
                    a_ptr = in(reg) a.0.as_ptr(),
                    b_ptr = in(reg) b.0.as_ptr(),
                    out_ptr = in(reg) out.as_mut_ptr(),
                    mask = in(reg) mask,
                    out("v2") _,
                    out("v3") _,
                    out("v4") _,
                    out("v5") _,
                    out("v6") _,
                    out("v7") _,
                    options(nostack),
                );
            }
            Self(out)
        }
        #[cfg(not(all(target_arch = "riscv64", feature = "simd")))]
        {
            let mut out = [0u64; 6];
            for i in 0..6 {
                out[i] = b.0[i] ^ ((a.0[i] ^ b.0[i]) & mask);
            }
            Self(out)
        }
    }

    /// Converts a raw non-Montgomery integer into Montgomery form.
    #[inline]
    pub fn from_raw(limbs: [u64; 6]) -> Self {
        Self(limbs).mul(&Self(FP_R2))
    }

    #[inline]
    pub fn from_u64(v: u64) -> Self {
        Self::from_raw([v, 0, 0, 0, 0, 0])
    }

    /// Converts out of Montgomery form into canonical `[0, p - 1]` limbs.
    #[inline]
    pub fn to_raw(&self) -> [u64; 6] {
        Self::mont_reduce(&[
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5], 0, 0, 0, 0, 0, 0,
        ])
        .0
    }

    /// Encodes `self` as 48 big-endian bytes (canonical BLS12-381 representation).
    /// On `riscv64` with `+zbb`, `to_be_bytes` compiles to single-cycle `rev8`.
    pub fn to_bytes_be(&self) -> [u8; 48] {
        let raw = self.to_raw();
        let mut out = [0u8; 48];
        for i in 0..6 {
            out[i * 8..(i + 1) * 8].copy_from_slice(&raw[5 - i].to_be_bytes());
        }
        out
    }

    /// Decodes 48 big-endian bytes, returning `None` if `>= p`.
    pub fn from_bytes_be(bytes: &[u8; 48]) -> Option<Self> {
        let mut raw = [0u64; 6];
        for i in 0..6 {
            let mut buf = [0u8; 8];
            buf.copy_from_slice(&bytes[i * 8..(i + 1) * 8]);
            raw[5 - i] = u64::from_be_bytes(buf);
        }
        // Check raw < FP_MODULUS
        let (_, b0) = sbb(raw[0], FP_MODULUS[0], 0);
        let (_, b1) = sbb(raw[1], FP_MODULUS[1], b0);
        let (_, b2) = sbb(raw[2], FP_MODULUS[2], b1);
        let (_, b3) = sbb(raw[3], FP_MODULUS[3], b2);
        let (_, b4) = sbb(raw[4], FP_MODULUS[4], b3);
        let (_, borrow) = sbb(raw[5], FP_MODULUS[5], b4);
        if borrow == 0 {
            return None;
        }
        Some(Self::from_raw(raw))
    }

    #[inline(always)]
    fn sub_modulus(self) -> Self {
        let (d0, b0) = sbb(self.0[0], FP_MODULUS[0], 0);
        let (d1, b1) = sbb(self.0[1], FP_MODULUS[1], b0);
        let (d2, b2) = sbb(self.0[2], FP_MODULUS[2], b1);
        let (d3, b3) = sbb(self.0[3], FP_MODULUS[3], b2);
        let (d4, b4) = sbb(self.0[4], FP_MODULUS[4], b3);
        let (d5, borrow) = sbb(self.0[5], FP_MODULUS[5], b4);
        // If borrow == 1 then self < p (keep self), else keep self - p.
        let mask = 0u64.wrapping_sub(borrow);
        Self([
            d0 ^ ((self.0[0] ^ d0) & mask),
            d1 ^ ((self.0[1] ^ d1) & mask),
            d2 ^ ((self.0[2] ^ d2) & mask),
            d3 ^ ((self.0[3] ^ d3) & mask),
            d4 ^ ((self.0[4] ^ d4) & mask),
            d5 ^ ((self.0[5] ^ d5) & mask),
        ])
    }

    #[inline(always)]
    pub fn add(&self, rhs: &Self) -> Self {
        let (d0, c0) = adc(self.0[0], rhs.0[0], 0);
        let (d1, c1) = adc(self.0[1], rhs.0[1], c0);
        let (d2, c2) = adc(self.0[2], rhs.0[2], c1);
        let (d3, c3) = adc(self.0[3], rhs.0[3], c2);
        let (d4, c4) = adc(self.0[4], rhs.0[4], c3);
        let (d5, _) = adc(self.0[5], rhs.0[5], c4);
        Self([d0, d1, d2, d3, d4, d5]).sub_modulus()
    }

    #[inline(always)]
    pub fn double(&self) -> Self {
        self.add(self)
    }

    #[inline(always)]
    pub fn sub(&self, rhs: &Self) -> Self {
        let (d0, b0) = sbb(self.0[0], rhs.0[0], 0);
        let (d1, b1) = sbb(self.0[1], rhs.0[1], b0);
        let (d2, b2) = sbb(self.0[2], rhs.0[2], b1);
        let (d3, b3) = sbb(self.0[3], rhs.0[3], b2);
        let (d4, b4) = sbb(self.0[4], rhs.0[4], b3);
        let (d5, borrow) = sbb(self.0[5], rhs.0[5], b4);

        let mask = 0u64.wrapping_sub(borrow);
        let (r0, c0) = adc(d0, FP_MODULUS[0] & mask, 0);
        let (r1, c1) = adc(d1, FP_MODULUS[1] & mask, c0);
        let (r2, c2) = adc(d2, FP_MODULUS[2] & mask, c1);
        let (r3, c3) = adc(d3, FP_MODULUS[3] & mask, c2);
        let (r4, c4) = adc(d4, FP_MODULUS[4] & mask, c3);
        let (r5, _) = adc(d5, FP_MODULUS[5] & mask, c4);
        Self([r0, r1, r2, r3, r4, r5])
    }

    #[inline(always)]
    pub fn neg(&self) -> Self {
        if self.is_zero() {
            Self::ZERO
        } else {
            let (d0, b0) = sbb(FP_MODULUS[0], self.0[0], 0);
            let (d1, b1) = sbb(FP_MODULUS[1], self.0[1], b0);
            let (d2, b2) = sbb(FP_MODULUS[2], self.0[2], b1);
            let (d3, b3) = sbb(FP_MODULUS[3], self.0[3], b2);
            let (d4, b4) = sbb(FP_MODULUS[4], self.0[4], b3);
            let (d5, _) = sbb(FP_MODULUS[5], self.0[5], b4);
            Self([d0, d1, d2, d3, d4, d5])
        }
    }

    /// Montgomery reduction of a 12-limb (`768`-bit) product `t < p * R`.
    #[inline]
    fn mont_reduce(t: &[u64; 12]) -> Self {
        let mut r = *t;
        for i in 0..6 {
            let k = r[i].wrapping_mul(FP_INV);
            let (_, c) = mac(r[i], k, FP_MODULUS[0], 0);
            let (v1, c) = mac(r[i + 1], k, FP_MODULUS[1], c);
            let (v2, c) = mac(r[i + 2], k, FP_MODULUS[2], c);
            let (v3, c) = mac(r[i + 3], k, FP_MODULUS[3], c);
            let (v4, c) = mac(r[i + 4], k, FP_MODULUS[4], c);
            let (v5, c) = mac(r[i + 5], k, FP_MODULUS[5], c);
            r[i + 1] = v1;
            r[i + 2] = v2;
            r[i + 3] = v3;
            r[i + 4] = v4;
            r[i + 5] = v5;

            let mut carry = c;
            let mut j = i + 6;
            while carry != 0 && j < 12 {
                let (sum, next_c) = adc(r[j], carry, 0);
                r[j] = sum;
                carry = next_c;
                j += 1;
            }
        }
        Self([r[6], r[7], r[8], r[9], r[10], r[11]]).sub_modulus()
    }

    /// 6-limb CIOS Montgomery multiplication (`self * rhs * R^{-1} mod p`).
    #[inline]
    pub fn mul(&self, rhs: &Self) -> Self {
        let mut t = [0u64; 12];
        for i in 0..6 {
            let ai = self.0[i];
            let (v0, c) = mac(t[i], ai, rhs.0[0], 0);
            let (v1, c) = mac(t[i + 1], ai, rhs.0[1], c);
            let (v2, c) = mac(t[i + 2], ai, rhs.0[2], c);
            let (v3, c) = mac(t[i + 3], ai, rhs.0[3], c);
            let (v4, c) = mac(t[i + 4], ai, rhs.0[4], c);
            let (v5, c) = mac(t[i + 5], ai, rhs.0[5], c);
            t[i] = v0;
            t[i + 1] = v1;
            t[i + 2] = v2;
            t[i + 3] = v3;
            t[i + 4] = v4;
            t[i + 5] = v5;
            t[i + 6] = c;
        }
        Self::mont_reduce(&t)
    }

    #[inline]
    pub fn square(&self) -> Self {
        self.mul(self)
    }

    pub fn pow_vartime(&self, exp: &[u64; 6]) -> Self {
        let mut res = Self::ONE;
        let mut started = false;
        for &limb in exp.iter().rev() {
            for bit in (0..64).rev() {
                if started {
                    res = res.square();
                }
                if ((limb >> bit) & 1) == 1 {
                    res = res.mul(self);
                    started = true;
                }
            }
        }
        res
    }

    pub fn invert(&self) -> Option<Self> {
        if self.is_zero() {
            None
        } else {
            Some(self.pow_vartime(&FP_P_MINUS_2))
        }
    }

    /// Square root in `Fp` (`a^((p + 1) / 4)` since `p ≡ 3 (mod 4)`).
    pub fn sqrt(&self) -> Option<Self> {
        let candidate = self.pow_vartime(&FP_P_PLUS_1_DIV_4);
        if candidate.square() == *self {
            Some(candidate)
        } else {
            None
        }
    }

    /// Returns `true` if `self` is lexicographically larger than `-self` (for Zcash/IETF point compression).
    pub fn lexicographically_largest(&self) -> bool {
        let neg = self.neg();
        let a = self.to_raw();
        let b = neg.to_raw();
        for i in (0..6).rev() {
            if a[i] != b[i] {
                return a[i] > b[i];
            }
        }
        false
    }
}

// ============================================================================
// Scalar Field Fr (255-bit prime subgroup order)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scalar(pub [u64; 4]);

impl Scalar {
    pub const ZERO: Self = Self([0; 4]);
    pub const ONE: Self = Self([1, 0, 0, 0]);

    pub fn from_u64(v: u64) -> Self {
        Self([v, 0, 0, 0])
    }

    pub fn is_zero(&self) -> bool {
        (self.0[0] | self.0[1] | self.0[2] | self.0[3]) == 0
    }

    /// Reduces a 32-byte little-endian seed modulo `r`.
    pub fn from_bytes_mod_order(bytes: &[u8; 32]) -> Self {
        let mut limbs = [0u64; 4];
        for i in 0..4 {
            let mut b = [0u8; 8];
            b.copy_from_slice(&bytes[i * 8..(i + 1) * 8]);
            limbs[i] = u64::from_le_bytes(b);
        }
        // Clear top bit so limbs < 2^255 < 2*r, then conditionally subtract r.
        limbs[3] &= 0x7fff_ffff_ffff_ffff;
        let (d0, b0) = sbb(limbs[0], SCALAR_MODULUS[0], 0);
        let (d1, b1) = sbb(limbs[1], SCALAR_MODULUS[1], b0);
        let (d2, b2) = sbb(limbs[2], SCALAR_MODULUS[2], b1);
        let (d3, borrow) = sbb(limbs[3], SCALAR_MODULUS[3], b2);
        if borrow == 0 {
            Self([d0, d1, d2, d3])
        } else {
            Self(limbs)
        }
    }

    pub fn to_bytes_le(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        for i in 0..4 {
            out[i * 8..(i + 1) * 8].copy_from_slice(&self.0[i].to_le_bytes());
        }
        out
    }
}

// ============================================================================
// Extension Field Fp2 = Fp[u] / (u^2 + 1)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fp2 {
    pub c0: Fp,
    pub c1: Fp,
}

impl Fp2 {
    pub const ZERO: Self = Self {
        c0: Fp::ZERO,
        c1: Fp::ZERO,
    };
    pub const ONE: Self = Self {
        c0: Fp::ONE,
        c1: Fp::ZERO,
    };

    #[inline]
    pub fn is_zero(&self) -> bool {
        self.c0.is_zero() && self.c1.is_zero()
    }

    #[inline]
    pub fn add(&self, rhs: &Self) -> Self {
        Self {
            c0: self.c0.add(&rhs.c0),
            c1: self.c1.add(&rhs.c1),
        }
    }

    #[inline]
    pub fn sub(&self, rhs: &Self) -> Self {
        Self {
            c0: self.c0.sub(&rhs.c0),
            c1: self.c1.sub(&rhs.c1),
        }
    }

    #[inline]
    pub fn neg(&self) -> Self {
        Self {
            c0: self.c0.neg(),
            c1: self.c1.neg(),
        }
    }

    #[inline]
    pub fn double(&self) -> Self {
        Self {
            c0: self.c0.double(),
            c1: self.c1.double(),
        }
    }

    #[inline]
    pub fn conjugate(&self) -> Self {
        Self {
            c0: self.c0,
            c1: self.c1.neg(),
        }
    }

    /// Karatsuba multiplication in `Fp2` (3 `Fp::mul`).
    #[inline]
    pub fn mul(&self, rhs: &Self) -> Self {
        let aa = self.c0.mul(&rhs.c0);
        let bb = self.c1.mul(&rhs.c1);
        let c1 = self
            .c0
            .add(&self.c1)
            .mul(&rhs.c0.add(&rhs.c1))
            .sub(&aa)
            .sub(&bb);
        Self {
            c0: aa.sub(&bb),
            c1,
        }
    }

    /// Complex squaring in `Fp2` (2 `Fp::mul`).
    #[inline]
    pub fn square(&self) -> Self {
        let ab = self.c0.mul(&self.c1);
        let c0 = self.c0.add(&self.c1).mul(&self.c0.sub(&self.c1));
        Self { c0, c1: ab.double() }
    }

    /// Multiply by quadratic non-residue `ξ = 1 + u`.
    #[inline]
    pub fn mul_by_nonresidue(&self) -> Self {
        Self {
            c0: self.c0.sub(&self.c1),
            c1: self.c0.add(&self.c1),
        }
    }

    pub fn invert(&self) -> Option<Self> {
        let norm = self.c0.square().add(&self.c1.square());
        let inv = norm.invert()?;
        Some(Self {
            c0: self.c0.mul(&inv),
            c1: self.c1.neg().mul(&inv),
        })
    }

    /// Square root in `Fp2`.
    pub fn sqrt(&self) -> Option<Self> {
        if self.c1.is_zero() {
            if let Some(r0) = self.c0.sqrt() {
                return Some(Self {
                    c0: r0,
                    c1: Fp::ZERO,
                });
            }
            let r1 = self.c0.neg().sqrt()?;
            return Some(Self {
                c0: Fp::ZERO,
                c1: r1,
            });
        }
        let norm = self.c0.square().add(&self.c1.square());
        let alpha = norm.sqrt()?;
        let two_inv = Fp::from_u64(2).invert()?;
        let mut delta = self.c0.add(&alpha).mul(&two_inv);
        let x0 = match delta.sqrt() {
            Some(v) => v,
            None => {
                delta = self.c0.sub(&alpha).mul(&two_inv);
                delta.sqrt()?
            }
        };
        let x1 = self.c1.mul(&x0.double().invert()?);
        let res = Self { c0: x0, c1: x1 };
        if res.square() == *self {
            Some(res)
        } else {
            None
        }
    }

    pub fn lexicographically_largest(&self) -> bool {
        if !self.c1.is_zero() {
            self.c1.lexicographically_largest()
        } else {
            self.c0.lexicographically_largest()
        }
    }
}

// ============================================================================
// Extension Field Fp6 = Fp2[v] / (v^3 - (1 + u))
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fp6 {
    pub c0: Fp2,
    pub c1: Fp2,
    pub c2: Fp2,
}

impl Fp6 {
    pub const ZERO: Self = Self {
        c0: Fp2::ZERO,
        c1: Fp2::ZERO,
        c2: Fp2::ZERO,
    };
    pub const ONE: Self = Self {
        c0: Fp2::ONE,
        c1: Fp2::ZERO,
        c2: Fp2::ZERO,
    };

    #[inline]
    pub fn add(&self, rhs: &Self) -> Self {
        Self {
            c0: self.c0.add(&rhs.c0),
            c1: self.c1.add(&rhs.c1),
            c2: self.c2.add(&rhs.c2),
        }
    }

    #[inline]
    pub fn sub(&self, rhs: &Self) -> Self {
        Self {
            c0: self.c0.sub(&rhs.c0),
            c1: self.c1.sub(&rhs.c1),
            c2: self.c2.sub(&rhs.c2),
        }
    }

    #[inline]
    pub fn neg(&self) -> Self {
        Self {
            c0: self.c0.neg(),
            c1: self.c1.neg(),
            c2: self.c2.neg(),
        }
    }

    /// Multiply by `v` (where `v^3 = ξ = 1 + u`).
    #[inline]
    pub fn mul_by_nonresidue(&self) -> Self {
        Self {
            c0: self.c2.mul_by_nonresidue(),
            c1: self.c0,
            c2: self.c1,
        }
    }

    #[inline]
    pub fn mul(&self, rhs: &Self) -> Self {
        let a_a = self.c0.mul(&rhs.c0);
        let b_b = self.c1.mul(&rhs.c1);
        let c_c = self.c2.mul(&rhs.c2);

        let t1 = self
            .c1
            .add(&self.c2)
            .mul(&rhs.c1.add(&rhs.c2))
            .sub(&b_b)
            .sub(&c_c)
            .mul_by_nonresidue()
            .add(&a_a);

        let t2 = self
            .c0
            .add(&self.c1)
            .mul(&rhs.c0.add(&rhs.c1))
            .sub(&a_a)
            .sub(&b_b)
            .add(&c_c.mul_by_nonresidue());

        let t3 = self
            .c0
            .add(&self.c2)
            .mul(&rhs.c0.add(&rhs.c2))
            .sub(&a_a)
            .add(&b_b)
            .sub(&c_c);

        Self {
            c0: t1,
            c1: t2,
            c2: t3,
        }
    }

    #[inline]
    pub fn square(&self) -> Self {
        let s0 = self.c0.square();
        let ab = self.c0.mul(&self.c1);
        let s1 = ab.double();
        let s2 = self.c0.sub(&self.c1).add(&self.c2).square();
        let bc = self.c1.mul(&self.c2);
        let s3 = bc.double();
        let s4 = self.c2.square();

        Self {
            c0: s3.mul_by_nonresidue().add(&s0),
            c1: s4.mul_by_nonresidue().add(&s1),
            c2: s1.add(&s2).add(&s3).sub(&s0).sub(&s4),
        }
    }

    /// Sparse multiply by `(b0 + b1 * v)`.
    #[inline]
    pub fn mul_by_01(&self, b0: &Fp2, b1: &Fp2) -> Self {
        let a_a = self.c0.mul(b0);
        let b_b = self.c1.mul(b1);
        let t1 = self.c2.mul(b1).mul_by_nonresidue().add(&a_a);
        let t2 = self
            .c0
            .add(&self.c1)
            .mul(&b0.add(b1))
            .sub(&a_a)
            .sub(&b_b);
        let t3 = self.c2.mul(b0).add(&b_b);
        Self {
            c0: t1,
            c1: t2,
            c2: t3,
        }
    }

    /// Sparse multiply by `b1 * v`.
    #[inline]
    pub fn mul_by_1(&self, b1: &Fp2) -> Self {
        Self {
            c0: self.c2.mul(b1).mul_by_nonresidue(),
            c1: self.c0.mul(b1),
            c2: self.c1.mul(b1),
        }
    }

    pub fn invert(&self) -> Option<Self> {
        let c0 = self
            .c0
            .square()
            .sub(&self.c1.mul(&self.c2).mul_by_nonresidue());
        let c1 = self
            .c2
            .square()
            .mul_by_nonresidue()
            .sub(&self.c0.mul(&self.c1));
        let c2 = self.c1.square().sub(&self.c0.mul(&self.c2));

        let t = self
            .c0
            .mul(&c0)
            .add(&self.c2.mul(&c1).add(&self.c1.mul(&c2)).mul_by_nonresidue());
        let inv = t.invert()?;
        Some(Self {
            c0: c0.mul(&inv),
            c1: c1.mul(&inv),
            c2: c2.mul(&inv),
        })
    }
}

// ============================================================================
// Extension Field Fp12 = Fp6[w] / (w^2 - v)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fp12 {
    pub c0: Fp6,
    pub c1: Fp6,
}

impl Fp12 {
    pub const ONE: Self = Self {
        c0: Fp6::ONE,
        c1: Fp6::ZERO,
    };

    #[inline]
    pub fn conjugate(&self) -> Self {
        Self {
            c0: self.c0,
            c1: self.c1.neg(),
        }
    }

    #[inline]
    pub fn mul(&self, rhs: &Self) -> Self {
        let aa = self.c0.mul(&rhs.c0);
        let bb = self.c1.mul(&rhs.c1);
        let c1 = self
            .c0
            .add(&self.c1)
            .mul(&rhs.c0.add(&rhs.c1))
            .sub(&aa)
            .sub(&bb);
        Self {
            c0: bb.mul_by_nonresidue().add(&aa),
            c1,
        }
    }

    #[inline]
    pub fn square(&self) -> Self {
        let ab = self.c0.mul(&self.c1);
        let c0c1 = self.c0.add(&self.c1);
        let c0 = self
            .c1
            .mul_by_nonresidue()
            .add(&self.c0)
            .mul(&c0c1)
            .sub(&ab)
            .sub(&ab.mul_by_nonresidue());
        Self {
            c0,
            c1: ab.add(&ab),
        }
    }

    /// Sparse multiplication by a Miller-loop line evaluation `(c0 + c1*v) + (c4*v)*w`.
    #[inline]
    pub fn mul_by_014(&self, c0: &Fp2, c1: &Fp2, c4: &Fp2) -> Self {
        let aa = self.c0.mul_by_01(c0, c1);
        let bb = self.c1.mul_by_1(c4);
        let o = c1.add(c4);
        let c1_new = self.c0.add(&self.c1).mul_by_01(c0, &o).sub(&aa).sub(&bb);
        Self {
            c0: bb.mul_by_nonresidue().add(&aa),
            c1: c1_new,
        }
    }

    pub fn invert(&self) -> Option<Self> {
        let t = self
            .c0
            .square()
            .sub(&self.c1.square().mul_by_nonresidue());
        let inv = t.invert()?;
        Some(Self {
            c0: self.c0.mul(&inv),
            c1: self.c1.neg().mul(&inv),
        })
    }

    /// Frobenius endomorphism `f^p` in `Fp12`.
    pub fn frobenius_p1(&self) -> Self {
        Self {
            c0: Fp6 {
                c0: self.c0.c0.conjugate(),
                c1: self.c0.c1.conjugate().mul(&FROB_C2),
                c2: self.c0.c2.conjugate().mul(&FROB_C4),
            },
            c1: Fp6 {
                c0: self.c1.c0.conjugate().mul(&FROB_C1),
                c1: self.c1.c1.conjugate().mul(&FROB_C3),
                c2: self.c1.c2.conjugate().mul(&FROB_C5),
            },
        }
    }

    pub fn frobenius_p2(&self) -> Self {
        self.frobenius_p1().frobenius_p1()
    }

    /// Raises `self` to `x = -0xd201000000010000` assuming `self` is in the cyclotomic subgroup
    /// (so `self^{-1} = self.conjugate()`).
    fn exp_by_x(&self) -> Self {
        let mut res = Self::ONE;
        for bit in (0..64).rev() {
            res = res.square();
            if ((BLS_X_ABS >> bit) & 1) == 1 {
                res = res.mul(self);
            }
        }
        // Negate exponent because x < 0
        res.conjugate()
    }

    /// Final exponentiation `f^((p^12 - 1) / r)` (up to cofactor 3, preserving bilinearity).
    pub fn final_exponentiation(&self) -> Self {
        // Easy part: f1 = f^(p^6 - 1)
        let f_inv = match self.invert() {
            Some(inv) => inv,
            None => return Self::ONE,
        };
        let f1 = self.conjugate().mul(&f_inv);
        // f = f1^(p^2 + 1)
        let f = f1.frobenius_p2().mul(&f1);

        // Hard part: e = (x - 1)^2 * (x + p) * (x^2 + p^2 - 1) + 3 = 3 * (p^4 - p^2 + 1) / r
        let t0 = f.square(); // f^2
        let t1 = f.exp_by_x(); // f^x
        let t2 = t1.mul(&f.conjugate()); // f^(x - 1)
        let t3 = t2.exp_by_x(); // f^(x*(x - 1))
        let t4 = t3.mul(&t2.conjugate()); // f^((x - 1)^2)
        let t5 = t4.exp_by_x().mul(&t4.frobenius_p1()); // f^((x - 1)^2 * (x + p))
        let t6 = t5
            .exp_by_x()
            .exp_by_x()
            .mul(&t5.frobenius_p2())
            .mul(&t5.conjugate()); // f^((x - 1)^2 * (x + p) * (x^2 + p^2 - 1))
        t6.mul(&t0).mul(&f)
    }
}

// ============================================================================
// Curve Group G1: y^2 = x^3 + 4 over Fp
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct G1Affine {
    pub x: Fp,
    pub y: Fp,
    pub infinity: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct G1Projective {
    pub x: Fp,
    pub y: Fp,
    pub z: Fp,
}

impl G1Affine {
    pub const IDENTITY: Self = Self {
        x: Fp::ZERO,
        y: Fp::ONE,
        infinity: true,
    };

    pub const GENERATOR: Self = Self {
        x: G1_GEN_X,
        y: G1_GEN_Y,
        infinity: false,
    };

    pub fn is_on_curve(&self) -> bool {
        if self.infinity {
            return true;
        }
        let b = Fp::from_u64(4);
        self.y.square() == self.x.square().mul(&self.x).add(&b)
    }

    pub fn to_projective(&self) -> G1Projective {
        if self.infinity {
            G1Projective::IDENTITY
        } else {
            G1Projective {
                x: self.x,
                y: self.y,
                z: Fp::ONE,
            }
        }
    }

    pub fn neg(&self) -> Self {
        if self.infinity {
            *self
        } else {
            Self {
                x: self.x,
                y: self.y.neg(),
                infinity: false,
            }
        }
    }

    /// 48-byte Zcash/IETF compressed serialization.
    pub fn to_compressed(&self) -> [u8; 48] {
        if self.infinity {
            let mut out = [0u8; 48];
            out[0] = 0xc0; // compressed | infinity
            return out;
        }
        let mut out = self.x.to_bytes_be();
        out[0] |= 0x80; // compressed flag
        if self.y.lexicographically_largest() {
            out[0] |= 0x20;
        }
        out
    }

    /// Decodes a 48-byte compressed `G1` point and verifies it lies on the curve.
    pub fn from_compressed(bytes: &[u8; 48]) -> Option<Self> {
        let compressed = (bytes[0] & 0x80) != 0;
        let infinity = (bytes[0] & 0x40) != 0;
        let sort_flag = (bytes[0] & 0x20) != 0;
        if !compressed {
            return None;
        }
        if infinity {
            if sort_flag || (bytes[0] & 0x1f) != 0 || bytes[1..].iter().any(|&b| b != 0) {
                return None;
            }
            return Some(Self::IDENTITY);
        }
        let mut x_bytes = *bytes;
        x_bytes[0] &= 0x1f;
        let x = Fp::from_bytes_be(&x_bytes)?;
        let rhs = x.square().mul(&x).add(&Fp::from_u64(4));
        let mut y = rhs.sqrt()?;
        if y.lexicographically_largest() != sort_flag {
            y = y.neg();
        }
        Some(Self {
            x,
            y,
            infinity: false,
        })
    }
}

impl G1Projective {
    pub const IDENTITY: Self = Self {
        x: Fp::ZERO,
        y: Fp::ONE,
        z: Fp::ZERO,
    };

    pub const GENERATOR: Self = Self {
        x: G1_GEN_X,
        y: G1_GEN_Y,
        z: Fp::ONE,
    };

    #[inline]
    pub fn is_identity(&self) -> bool {
        self.z.is_zero()
    }

    pub fn to_affine(&self) -> G1Affine {
        if self.is_identity() {
            return G1Affine::IDENTITY;
        }
        let z_inv = self.z.invert().unwrap();
        let z_inv2 = z_inv.square();
        let z_inv3 = z_inv2.mul(&z_inv);
        G1Affine {
            x: self.x.mul(&z_inv2),
            y: self.y.mul(&z_inv3),
            infinity: false,
        }
    }

    /// Jacobian doubling for `a = 0` (`y^2 = x^3 + 4`).
    pub fn double(&self) -> Self {
        if self.is_identity() || self.y.is_zero() {
            return Self::IDENTITY;
        }
        let a = self.x.square();
        let b = self.y.square();
        let c = b.square();
        let d = self.x.add(&b).square().sub(&a).sub(&c).double();
        let e = a.double().add(&a); // 3 * X^2
        let f = e.square();
        let x3 = f.sub(&d.double());
        let eight_c = c.double().double().double();
        let y3 = e.mul(&d.sub(&x3)).sub(&eight_c);
        let z3 = self.y.mul(&self.z).double();
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    /// Jacobian addition.
    pub fn add(&self, rhs: &Self) -> Self {
        if self.is_identity() {
            return *rhs;
        }
        if rhs.is_identity() {
            return *self;
        }
        let z1z1 = self.z.square();
        let z2z2 = rhs.z.square();
        let u1 = self.x.mul(&z2z2);
        let u2 = rhs.x.mul(&z1z1);
        let s1 = self.y.mul(&rhs.z).mul(&z2z2);
        let s2 = rhs.y.mul(&self.z).mul(&z1z1);
        if u1 == u2 {
            if s1 == s2 {
                return self.double();
            } else {
                return Self::IDENTITY;
            }
        }
        let h = u2.sub(&u1);
        let i = h.double().square();
        let j = h.mul(&i);
        let r = s2.sub(&s1).double();
        let v = u1.mul(&i);
        let x3 = r.square().sub(&j).sub(&v.double());
        let y3 = r.mul(&v.sub(&x3)).sub(&s1.mul(&j).double());
        let z3 = self.z.add(&rhs.z).square().sub(&z1z1).sub(&z2z2).mul(&h);
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    pub fn mul_scalar(&self, scalar: &Scalar) -> Self {
        let mut acc = Self::IDENTITY;
        for &limb in scalar.0.iter().rev() {
            for bit in (0..64).rev() {
                acc = acc.double();
                if ((limb >> bit) & 1) == 1 {
                    acc = acc.add(self);
                }
            }
        }
        acc
    }
}

// ============================================================================
// Curve Group G2: y^2 = x^3 + 4(1 + u) over Fp2
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct G2Affine {
    pub x: Fp2,
    pub y: Fp2,
    pub infinity: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct G2Projective {
    pub x: Fp2,
    pub y: Fp2,
    pub z: Fp2,
}

impl G2Affine {
    pub const IDENTITY: Self = Self {
        x: Fp2::ZERO,
        y: Fp2::ONE,
        infinity: true,
    };

    pub const GENERATOR: Self = Self {
        x: G2_GEN_X,
        y: G2_GEN_Y,
        infinity: false,
    };

    #[inline]
    pub fn b_coeff() -> Fp2 {
        let four = Fp::from_u64(4);
        Fp2 { c0: four, c1: four }
    }

    pub fn is_on_curve(&self) -> bool {
        if self.infinity {
            return true;
        }
        self.y.square() == self.x.square().mul(&self.x).add(&Self::b_coeff())
    }

    pub fn to_projective(&self) -> G2Projective {
        if self.infinity {
            G2Projective::IDENTITY
        } else {
            G2Projective {
                x: self.x,
                y: self.y,
                z: Fp2::ONE,
            }
        }
    }

    /// 96-byte Zcash/IETF compressed serialization.
    pub fn to_compressed(&self) -> [u8; 96] {
        if self.infinity {
            let mut out = [0u8; 96];
            out[0] = 0xc0;
            return out;
        }
        let mut out = [0u8; 96];
        out[0..48].copy_from_slice(&self.x.c1.to_bytes_be());
        out[48..96].copy_from_slice(&self.x.c0.to_bytes_be());
        out[0] |= 0x80;
        if self.y.lexicographically_largest() {
            out[0] |= 0x20;
        }
        out
    }

    /// Decodes a 96-byte compressed `G2` point and verifies it lies on `E'(Fp2)`.
    pub fn from_compressed(bytes: &[u8; 96]) -> Option<Self> {
        let compressed = (bytes[0] & 0x80) != 0;
        let infinity = (bytes[0] & 0x40) != 0;
        let sort_flag = (bytes[0] & 0x20) != 0;
        if !compressed {
            return None;
        }
        if infinity {
            if sort_flag || (bytes[0] & 0x1f) != 0 || bytes[1..].iter().any(|&b| b != 0) {
                return None;
            }
            return Some(Self::IDENTITY);
        }
        let mut c1_bytes = [0u8; 48];
        let mut c0_bytes = [0u8; 48];
        c1_bytes.copy_from_slice(&bytes[0..48]);
        c0_bytes.copy_from_slice(&bytes[48..96]);
        c1_bytes[0] &= 0x1f;
        let x = Fp2 {
            c0: Fp::from_bytes_be(&c0_bytes)?,
            c1: Fp::from_bytes_be(&c1_bytes)?,
        };
        let rhs = x.square().mul(&x).add(&Self::b_coeff());
        let mut y = rhs.sqrt()?;
        if y.lexicographically_largest() != sort_flag {
            y = y.neg();
        }
        Some(Self {
            x,
            y,
            infinity: false,
        })
    }
}

impl G2Projective {
    pub const IDENTITY: Self = Self {
        x: Fp2::ZERO,
        y: Fp2::ONE,
        z: Fp2::ZERO,
    };

    pub const GENERATOR: Self = Self {
        x: G2_GEN_X,
        y: G2_GEN_Y,
        z: Fp2::ONE,
    };

    #[inline]
    pub fn is_identity(&self) -> bool {
        self.z.is_zero()
    }

    pub fn to_affine(&self) -> G2Affine {
        if self.is_identity() {
            return G2Affine::IDENTITY;
        }
        let z_inv = self.z.invert().unwrap();
        let z_inv2 = z_inv.square();
        let z_inv3 = z_inv2.mul(&z_inv);
        G2Affine {
            x: self.x.mul(&z_inv2),
            y: self.y.mul(&z_inv3),
            infinity: false,
        }
    }

    pub fn double(&self) -> Self {
        if self.is_identity() || self.y.is_zero() {
            return Self::IDENTITY;
        }
        let a = self.x.square();
        let b = self.y.square();
        let c = b.square();
        let d = self.x.add(&b).square().sub(&a).sub(&c).double();
        let e = a.double().add(&a);
        let f = e.square();
        let x3 = f.sub(&d.double());
        let eight_c = c.double().double().double();
        let y3 = e.mul(&d.sub(&x3)).sub(&eight_c);
        let z3 = self.y.mul(&self.z).double();
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    pub fn add(&self, rhs: &Self) -> Self {
        if self.is_identity() {
            return *rhs;
        }
        if rhs.is_identity() {
            return *self;
        }
        let z1z1 = self.z.square();
        let z2z2 = rhs.z.square();
        let u1 = self.x.mul(&z2z2);
        let u2 = rhs.x.mul(&z1z1);
        let s1 = self.y.mul(&rhs.z).mul(&z2z2);
        let s2 = rhs.y.mul(&self.z).mul(&z1z1);
        if u1 == u2 {
            if s1 == s2 {
                return self.double();
            } else {
                return Self::IDENTITY;
            }
        }
        let h = u2.sub(&u1);
        let i = h.double().square();
        let j = h.mul(&i);
        let r = s2.sub(&s1).double();
        let v = u1.mul(&i);
        let x3 = r.square().sub(&j).sub(&v.double());
        let y3 = r.mul(&v.sub(&x3)).sub(&s1.mul(&j).double());
        let z3 = self.z.add(&rhs.z).square().sub(&z1z1).sub(&z2z2).mul(&h);
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    pub fn mul_scalar(&self, scalar: &Scalar) -> Self {
        self.mul_bits(&scalar.0)
    }

    fn mul_bits(&self, limbs: &[u64]) -> Self {
        let mut acc = Self::IDENTITY;
        for &limb in limbs.iter().rev() {
            for bit in (0..64).rev() {
                acc = acc.double();
                if ((limb >> bit) & 1) == 1 {
                    acc = acc.add(self);
                }
            }
        }
        acc
    }

    /// Clears the `E'(Fp2)` cofactor `h2` so the resulting point lies in the prime-order subgroup `G2`.
    pub fn clear_cofactor(&self) -> Self {
        self.mul_bits(&G2_COFACTOR)
    }
}

// ============================================================================
// Optimal Ate Pairing
// ============================================================================

/// Homogeneous projective point in `G2` used during Miller loop line evaluation.
struct G2HomProjective {
    x: Fp2,
    y: Fp2,
    z: Fp2,
}

#[inline]
fn ell(f: &Fp12, coeffs: &(Fp2, Fp2, Fp2), p: &G1Affine) -> Fp12 {
    // M-type sextic twist line evaluation:
    //   w^3 * l(P) = c0 + (c1 * x_P) * v + (c4 * y_P) * v*w
    let c0 = coeffs.0;
    let c1 = Fp2 {
        c0: coeffs.2.c0.mul(&p.x),
        c1: coeffs.2.c1.mul(&p.x),
    };
    let c4 = Fp2 {
        c0: coeffs.1.c0.mul(&p.y),
        c1: coeffs.1.c1.mul(&p.y),
    };
    f.mul_by_014(&c0, &c1, &c4)
}

fn doubling_step(r: &mut G2HomProjective) -> (Fp2, Fp2, Fp2) {
    // Tangent line at R in homogeneous coordinates (M-type twist, b' = 4(1+u))
    let two_inv = Fp::from_u64(2).invert().unwrap();
    let tmp0 = r.x.square();
    let tmp1 = r.y.square();
    let tmp2 = tmp1.square();
    let tmp3 = tmp1.add(&r.x).square().sub(&tmp0).sub(&tmp2).double();
    let tmp4 = tmp0.double().add(&tmp0); // 3 * x^2
    let tmp6 = r.x.add(&tmp4);
    let tmp5 = tmp4.square();
    let zsquared = r.z.square();

    r.x = tmp5.sub(&tmp3).sub(&tmp3);
    r.z = r.z.add(&r.y).square().sub(&tmp1).sub(&zsquared);
    r.y = tmp3.sub(&r.x).mul(&tmp4);
    let tmp2_8 = tmp2.double().double().double();
    r.y = r.y.sub(&tmp2_8);

    let tmp3_line = tmp4.mul(&zsquared).double().neg();
    let tmp6_line = tmp6.square().sub(&tmp0).sub(&tmp5).sub(&tmp1.double().double());
    let tmp0_line = r.z.mul(&zsquared).double();

    let _ = two_inv;
    // Line coefficients ordered for `mul_by_014(c0, c1, c4)`:
    // c0 = tmp6_line (constant), c1 = tmp0_line (multiplied by Py), c4 = tmp3_line (multiplied by Px)
    (tmp6_line, tmp0_line, tmp3_line)
}

fn addition_step(r: &mut G2HomProjective, q: &G2Affine) -> (Fp2, Fp2, Fp2) {
    let zsquared = r.z.square();
    let ysquared = q.y.square();
    let t0 = zsquared.mul(&q.x);
    let t1 = q.y.add(&r.z).square().sub(&ysquared).sub(&zsquared).mul(&zsquared);
    let t2 = t0.sub(&r.x);
    let t3 = t2.square();
    let t4 = t3.double().double();
    let t5 = t4.mul(&t2);
    let t6 = t1.sub(&r.y.double());
    let t9 = t6.mul(&q.x);
    let t7 = t4.mul(&r.x);

    r.x = t6.square().sub(&t5).sub(&t7.double());
    r.z = r.z.add(&t2).square().sub(&zsquared).sub(&t3);
    let t10 = q.y.add(&r.z);
    let t8 = t7.sub(&r.x).mul(&t6);
    let t0_new = r.y.mul(&t5).double();
    r.y = t8.sub(&t0_new);

    let t10_line = t10.square().sub(&ysquared).sub(&r.z.square());
    let t9_line = t9.double().sub(&t10_line);
    let t10_c1 = r.z.double();
    let t6_c4 = t6.double().neg();

    (t9_line, t10_c1, t6_c4)
}

/// Evaluates the multi-Miller loop `∏_i f_{x, Q_i}(P_i)` for a slice of `(G1Affine, G2Affine)` pairs.
pub fn multi_miller_loop(pairs: &[(G1Affine, G2Affine)]) -> Fp12 {
    const MAX_PAIRS: usize = 32;
    let mut active_p = [G1Affine::IDENTITY; MAX_PAIRS];
    let mut active_q = [G2Affine::IDENTITY; MAX_PAIRS];
    let mut active_r: [Option<G2HomProjective>; MAX_PAIRS] = [const { None }; MAX_PAIRS];
    let mut n = 0usize;

    for &(p, q) in pairs {
        if !p.infinity && !q.infinity {
            assert!(n < MAX_PAIRS, "multi_miller_loop supports up to 32 pairs");
            active_p[n] = p;
            active_q[n] = q;
            active_r[n] = Some(G2HomProjective {
                x: q.x,
                y: q.y,
                z: Fp2::ONE,
            });
            n += 1;
        }
    }

    if n == 0 {
        return Fp12::ONE;
    }

    let mut f = Fp12::ONE;
    // Iterate from bit 62 down to 0 of `|x| = 0xd201000000010000` (bit 63 is 1, initialized in R = Q).
    for bit in (0..63).rev() {
        f = f.square();
        for i in 0..n {
            let r = active_r[i].as_mut().unwrap();
            let coeffs = doubling_step(r);
            f = ell(&f, &coeffs, &active_p[i]);
        }
        if ((BLS_X_ABS >> bit) & 1) == 1 {
            for i in 0..n {
                let r = active_r[i].as_mut().unwrap();
                let coeffs = addition_step(r, &active_q[i]);
                f = ell(&f, &coeffs, &active_p[i]);
            }
        }
    }

    // Because x < 0, conjugate the Miller loop output.
    f.conjugate()
}

/// Computes the optimal Ate pairing `e(P, Q) ∈ GT ⊂ Fp12*`.
pub fn pairing(p: &G1Affine, q: &G2Affine) -> Fp12 {
    multi_miller_loop(&[(*p, *q)]).final_exponentiation()
}

// ============================================================================
// Hash-to-G2 & High-Level BLS Signature / Aggregation API
// ============================================================================

/// Deterministically hashes `(msg, dst)` to a prime-order `G2` point using Blake2b-256
/// try-and-increment followed by `G2` cofactor clearing.
pub fn hash_to_g2(msg: &[u8], dst: &[u8]) -> G2Projective {
    let mut counter: u32 = 0;
    loop {
        // Derive 96 bytes (two 48-byte Fp coordinates for x = c0 + c1*u) via domain-separated Blake2b-256.
        let mut x_c0_bytes = [0u8; 48];
        let mut x_c1_bytes = [0u8; 48];
        let mut ctr_bytes = [0u8; 4];
        ctr_bytes.copy_from_slice(&counter.to_le_bytes());

        // Block 0, 1, 2 -> 96 bytes
        let h0 = blake2b_dst_block(dst, msg, &ctr_bytes, 0);
        let h1 = blake2b_dst_block(dst, msg, &ctr_bytes, 1);
        let h2 = blake2b_dst_block(dst, msg, &ctr_bytes, 2);

        x_c0_bytes[0..32].copy_from_slice(&h0);
        x_c0_bytes[32..48].copy_from_slice(&h1[0..16]);
        x_c1_bytes[0..16].copy_from_slice(&h1[16..32]);
        x_c1_bytes[16..48].copy_from_slice(&h2);
        // Clear top 3 bits so values are guaranteed < 2^381 (usually < p on first try)
        x_c0_bytes[0] &= 0x1f;
        x_c1_bytes[0] &= 0x1f;

        if let (Some(c0), Some(c1)) = (Fp::from_bytes_be(&x_c0_bytes), Fp::from_bytes_be(&x_c1_bytes)) {
            let x = Fp2 { c0, c1 };
            let rhs = x.square().mul(&x).add(&G2Affine::b_coeff());
            if let Some(mut y) = rhs.sqrt() {
                if (h0[0] & 1) == 1 && !y.lexicographically_largest() {
                    y = y.neg();
                }
                let pt = G2Affine {
                    x,
                    y,
                    infinity: false,
                };
                return pt.to_projective().clear_cofactor();
            }
        }
        counter = counter.wrapping_add(1);
    }
}

fn blake2b_dst_block(dst: &[u8], msg: &[u8], ctr: &[u8; 4], idx: u8) -> [u8; 32] {
    // Fixed stack buffer for typical vote hashes/messages (up to 512 B); hashes msg first if longer.
    let mut buf = [0u8; 128];
    let msg_hash = hash_256(msg);
    let dst_len = dst.len().min(64);
    buf[..dst_len].copy_from_slice(&dst[..dst_len]);
    let mut off = dst_len;
    buf[off..off + 32].copy_from_slice(&msg_hash);
    off += 32;
    buf[off..off + 4].copy_from_slice(ctr);
    off += 4;
    buf[off] = idx;
    off += 1;
    hash_256(&buf[..off])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SecretKey(pub Scalar);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicKey(pub G1Affine);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signature(pub G2Affine);

impl SecretKey {
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        let mut sk = Scalar::from_bytes_mod_order(&hash_256(seed));
        if sk.is_zero() {
            sk = Scalar::ONE;
        }
        Self(sk)
    }

    pub fn public_key(&self) -> PublicKey {
        PublicKey(G1Projective::GENERATOR.mul_scalar(&self.0).to_affine())
    }

    pub fn sign(&self, msg: &[u8]) -> Signature {
        let hm = hash_to_g2(msg, BLS_VOTE_DST);
        Signature(hm.mul_scalar(&self.0).to_affine())
    }
}

impl PublicKey {
    pub fn to_bytes(&self) -> [u8; 48] {
        self.0.to_compressed()
    }

    pub fn from_bytes(bytes: &[u8; 48]) -> Option<Self> {
        let pt = G1Affine::from_compressed(bytes)?;
        if pt.infinity {
            return None;
        }
        Some(Self(pt))
    }

    /// Verifies `e(PK, H(msg)) == e(G1, sig)` via a single multi-pairing (`1` final exponentiation).
    pub fn verify(&self, msg: &[u8], sig: &Signature) -> bool {
        if self.0.infinity || sig.0.infinity || !self.0.is_on_curve() || !sig.0.is_on_curve() {
            return false;
        }
        let hm = hash_to_g2(msg, BLS_VOTE_DST).to_affine();
        let prod = multi_miller_loop(&[(self.0, hm), (G1Affine::GENERATOR.neg(), sig.0)])
            .final_exponentiation();
        prod == Fp12::ONE
    }
}

impl Signature {
    pub fn to_bytes(&self) -> [u8; 96] {
        self.0.to_compressed()
    }

    pub fn from_bytes(bytes: &[u8; 96]) -> Option<Self> {
        let pt = G2Affine::from_compressed(bytes)?;
        if pt.infinity {
            return None;
        }
        Some(Self(pt))
    }
}

/// Aggregates multiple BLS signatures (`G2` point addition).
pub fn aggregate_signatures(sigs: &[Signature]) -> Signature {
    let mut acc = G2Projective::IDENTITY;
    for s in sigs {
        acc = acc.add(&s.0.to_projective());
    }
    Signature(acc.to_affine())
}

/// Aggregates multiple BLS public keys (`G1` point addition).
pub fn aggregate_public_keys(pks: &[PublicKey]) -> PublicKey {
    let mut acc = G1Projective::IDENTITY;
    for pk in pks {
        acc = acc.add(&pk.0.to_projective());
    }
    PublicKey(acc.to_affine())
}

/// Fast aggregate verification for `N` signers over the **same** message (e.g., `N` PRs voting
/// on the same block batch): collapses `N` signatures into **1** pairing check.
pub fn verify_aggregated_same_message(
    pks: &[PublicKey],
    msg: &[u8],
    agg_sig: &Signature,
) -> bool {
    if pks.is_empty() {
        return false;
    }
    let agg_pk = aggregate_public_keys(pks);
    agg_pk.verify(msg, agg_sig)
}

/// Aggregate verification for up to 31 distinct `(PublicKey, msg)` pairs using a single
/// multi-Miller loop and a single final exponentiation.
pub fn verify_aggregated_distinct_messages(
    pks: &[PublicKey],
    msgs: &[&[u8]],
    agg_sig: &Signature,
) -> bool {
    if pks.is_empty() || pks.len() != msgs.len() || pks.len() > 31 {
        return false;
    }
    if agg_sig.0.infinity || !agg_sig.0.is_on_curve() {
        return false;
    }
    let mut pairs = [(G1Affine::IDENTITY, G2Affine::IDENTITY); 32];
    for i in 0..pks.len() {
        if pks[i].0.infinity || !pks[i].0.is_on_curve() {
            return false;
        }
        let hm = hash_to_g2(msgs[i], BLS_VOTE_DST).to_affine();
        pairs[i] = (pks[i].0, hm);
    }
    pairs[pks.len()] = (G1Affine::GENERATOR.neg(), agg_sig.0);
    let prod = multi_miller_loop(&pairs[..=pks.len()]).final_exponentiation();
    prod == Fp12::ONE
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fp_arithmetic_and_serialization() {
        let a = Fp::from_u64(123_456_789);
        let b = Fp::from_u64(987_654_321);
        let c = a.mul(&b);
        let a_inv = a.invert().unwrap();
        assert_eq!(a.mul(&a_inv), Fp::ONE);
        assert_eq!(c.mul(&a_inv), b);

        // Square root roundtrip
        let a_sq = a.square();
        let root = a_sq.sqrt().unwrap();
        assert!(root == a || root == a.neg());

        // Constant-time select
        assert_eq!(Fp::ct_select(1, &a, &b), a);
        assert_eq!(Fp::ct_select(0, &a, &b), b);

        // Big-endian serialization roundtrip
        let bytes = c.to_bytes_be();
        assert_eq!(Fp::from_bytes_be(&bytes), Some(c));
    }

    #[test]
    fn fp2_fp6_fp12_inversion() {
        let x2 = Fp2 {
            c0: Fp::from_u64(7),
            c1: Fp::from_u64(13),
        };
        assert_eq!(x2.mul(&x2.invert().unwrap()), Fp2::ONE);

        let x6 = Fp6 {
            c0: x2,
            c1: Fp2 {
                c0: Fp::from_u64(3),
                c1: Fp::from_u64(5),
            },
            c2: Fp2 {
                c0: Fp::from_u64(11),
                c1: Fp::from_u64(17),
            },
        };
        assert_eq!(x6.mul(&x6.invert().unwrap()), Fp6::ONE);

        let x12 = Fp12 {
            c0: x6,
            c1: Fp6 {
                c0: Fp2::ONE,
                c1: x2,
                c2: Fp2::ZERO,
            },
        };
        assert_eq!(x12.mul(&x12.invert().unwrap()), Fp12::ONE);
    }

    #[test]
    fn g1_and_g2_curve_and_compression() {
        assert!(G1Affine::GENERATOR.is_on_curve());
        assert!(G2Affine::GENERATOR.is_on_curve());

        let s = Scalar::from_u64(42);
        let p1 = G1Projective::GENERATOR.mul_scalar(&s).to_affine();
        assert!(p1.is_on_curve());
        let p1_bytes = p1.to_compressed();
        assert_eq!(G1Affine::from_compressed(&p1_bytes), Some(p1));

        let p2 = G2Projective::GENERATOR.mul_scalar(&s).to_affine();
        assert!(p2.is_on_curve());
        let p2_bytes = p2.to_compressed();
        assert_eq!(G2Affine::from_compressed(&p2_bytes), Some(p2));
    }

    #[test]
    fn pairing_bilinearity() {
        let a = Scalar::from_u64(17);
        let b = Scalar::from_u64(29);
        let ab = Scalar::from_u64(17 * 29);

        let a_g1 = G1Projective::GENERATOR.mul_scalar(&a).to_affine();
        let b_g2 = G2Projective::GENERATOR.mul_scalar(&b).to_affine();
        let ab_g1 = G1Projective::GENERATOR.mul_scalar(&ab).to_affine();
        let ab_g2 = G2Projective::GENERATOR.mul_scalar(&ab).to_affine();

        let e1 = pairing(&a_g1, &b_g2);
        let e2 = pairing(&ab_g1, &G2Affine::GENERATOR);
        let e3 = pairing(&G1Affine::GENERATOR, &ab_g2);

        assert_ne!(e1, Fp12::ONE);
        assert_eq!(e1, e2);
        assert_eq!(e1, e3);
    }

    #[test]
    fn bls_sign_verify_and_aggregate_same_message() {
        let sk1 = SecretKey::from_seed(&[1u8; 32]);
        let sk2 = SecretKey::from_seed(&[2u8; 32]);
        let sk3 = SecretKey::from_seed(&[3u8; 32]);
        let pk1 = sk1.public_key();
        let pk2 = sk2.public_key();
        let pk3 = sk3.public_key();

        let vote_msg = b"nano_vote_batch_hash_0123456789abcdef";
        let sig1 = sk1.sign(vote_msg);
        let sig2 = sk2.sign(vote_msg);
        let sig3 = sk3.sign(vote_msg);

        // Individual verification + compressed serialization roundtrip
        let pk1_rt = PublicKey::from_bytes(&pk1.to_bytes()).unwrap();
        let sig1_rt = Signature::from_bytes(&sig1.to_bytes()).unwrap();
        assert!(pk1_rt.verify(vote_msg, &sig1_rt));
        assert!(!pk1_rt.verify(b"wrong_message", &sig1_rt));
        assert!(!pk2.verify(vote_msg, &sig1_rt));

        // Aggregate 3 PR signatures into 1 signature (96 B) and verify with 1 pairing check
        let agg_sig = aggregate_signatures(&[sig1, sig2, sig3]);
        assert!(verify_aggregated_same_message(
            &[pk1, pk2, pk3],
            vote_msg,
            &agg_sig
        ));
        assert!(!verify_aggregated_same_message(
            &[pk1, pk2],
            vote_msg,
            &agg_sig
        ));
    }

    #[test]
    fn bls_aggregate_distinct_messages() {
        let sk1 = SecretKey::from_seed(&[11u8; 32]);
        let sk2 = SecretKey::from_seed(&[22u8; 32]);
        let pk1 = sk1.public_key();
        let pk2 = sk2.public_key();

        let msg1 = b"vote_batch_A";
        let msg2 = b"vote_batch_B";
        let sig1 = sk1.sign(msg1);
        let sig2 = sk2.sign(msg2);
        let agg_sig = aggregate_signatures(&[sig1, sig2]);

        assert!(verify_aggregated_distinct_messages(
            &[pk1, pk2],
            &[msg1, msg2],
            &agg_sig
        ));
        assert!(!verify_aggregated_distinct_messages(
            &[pk1, pk2],
            &[msg2, msg1],
            &agg_sig
        ));
    }
}
