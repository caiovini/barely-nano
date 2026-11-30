use crate::blake2b;
use crate::curve25519::{Fe51x4, Fe51x16, FieldElement};
use core::convert::TryInto;
use core::iter::Iterator;
use core::option::Option::{self, None, Some};
use crate::base_table::{RADIX16_B, ODD_MULTIPLES_B};
use core::sync::atomic::{AtomicBool, Ordering};

struct TinyLock<T> {
    locked: AtomicBool,
    data: core::cell::UnsafeCell<T>,
}

unsafe impl<T: Send> Sync for TinyLock<T> {}

impl<T> TinyLock<T> {
    const fn new(data: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: core::cell::UnsafeCell::new(data),
        }
    }

    fn try_with<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&mut T) -> R,
    {
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            let res = f(unsafe { &mut *self.data.get() });
            self.locked.store(false, Ordering::Release);
            Some(res)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
struct SigningKeyCache {
    priv_key: [u8; 32],
    pub_key: [u8; 32],
    s_bytes: [u8; 32],
    h_prefix: [u8; 32],
    valid: bool,
}

static SIGN_KEY_CACHE: TinyLock<[SigningKeyCache; 2]> = TinyLock::new([
    SigningKeyCache { priv_key: [0; 32], pub_key: [0; 32], s_bytes: [0; 32], h_prefix: [0; 32], valid: false },
    SigningKeyCache { priv_key: [0; 32], pub_key: [0; 32], s_bytes: [0; 32], h_prefix: [0; 32], valid: false },
]);

/// Point in Extended Coordinates (X, Y, Z, T)
#[derive(Clone, Copy, Debug)]
pub struct Point {
    pub x: FieldElement,
    pub y: FieldElement,
    pub z: FieldElement,
    pub t: FieldElement,
}

/// Precomputed affine point in (Y+X, Y-X, 2dXY) coordinates for ultra-fast mixed additions
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrecomputedPoint {
    pub yplusx: FieldElement,
    pub yminusx: FieldElement,
    pub xy2d: FieldElement,
}

impl PrecomputedPoint {
    pub const ZERO: Self = PrecomputedPoint {
        yplusx: FieldElement::ZERO,
        yminusx: FieldElement::ZERO,
        xy2d: FieldElement::ZERO,
    };

    pub const IDENTITY: Self = PrecomputedPoint {
        yplusx: FieldElement::ONE,
        yminusx: FieldElement::ONE,
        xy2d: FieldElement::ZERO,
    };
}

static mut RADIX16_PRECOMP: [[PrecomputedPoint; 15]; 64] = [[PrecomputedPoint::IDENTITY; 15]; 64];
static RADIX16_PRECOMP_INIT: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn init_radix16_precomp() {
    if RADIX16_PRECOMP_INIT.load(core::sync::atomic::Ordering::Acquire) {
        return;
    }
    unsafe {
        for j in 0..64 {
            for i in 0..15 {
                let pt = &RADIX16_B[j][i];
                RADIX16_PRECOMP[j][i] = PrecomputedPoint {
                    yplusx: pt.y.add(&pt.x).reduce(),
                    yminusx: pt.y.sub(&pt.x).reduce(),
                    xy2d: pt.t.mul(&D_TIMES_TWO).reduce(),
                };
            }
        }
    }
    RADIX16_PRECOMP_INIT.store(true, core::sync::atomic::Ordering::Release);
}

/// Point in standard Projective Coordinates (X : Y : Z)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectivePoint {
    pub x: FieldElement,
    pub y: FieldElement,
    pub z: FieldElement,
}

impl ProjectivePoint {
    pub const IDENTITY: Self = ProjectivePoint {
        x: FieldElement::ZERO,
        y: FieldElement::ONE,
        z: FieldElement::ONE,
    };

    /// Dedicated point doubling: ProjectivePoint -> CompletedPoint.
    /// Exactly 4 squarings, 0 multiplications (Bernstein ref10 ge_p2_dbl).
    #[inline(always)]
    pub fn double(&self) -> CompletedPoint {
        let tr_x = self.x.square();
        let tr_z = self.y.square();
        let z2 = self.z.square();
        let tr_t = z2.add(&z2);
        let r_y_in = self.x.add(&self.y);
        let t0 = r_y_in.square();
        let r_y = tr_z.add(&tr_x);
        let r_z = tr_z.sub(&tr_x);
        let r_x = t0.sub(&r_y);
        let r_t = tr_t.sub(&r_z);
        CompletedPoint {
            x: r_x,
            y: r_y,
            z: r_z,
            t: r_t,
        }
    }

    #[inline(always)]
    pub fn to_bytes_with_z_inv(&self, z_inv: &FieldElement) -> [u8; 32] {
        let x = self.x.mul(z_inv).reduce();
        let y = self.y.mul(z_inv).reduce();
        let mut bytes = y.to_bytes();
        if (x.0[0] & 1) != 0 {
            bytes[31] |= 0x80;
        }
        bytes
    }

    #[inline(always)]
    pub fn to_bytes(&self) -> [u8; 32] {
        let z_inv = self.z.invert();
        self.to_bytes_with_z_inv(&z_inv)
    }

    #[inline(always)]
    pub fn equals_signature_r(&self, signature_r: &[u8; 32]) -> bool {
        let z_inv = self.z.invert();
        let y = self.y.mul(&z_inv).reduce();
        let y_bytes = y.to_bytes();
        if y_bytes[..31] != signature_r[..31] {
            return false;
        }
        if (y_bytes[31] & 0x7f) != (signature_r[31] & 0x7f) {
            return false;
        }
        let x = self.x.mul(&z_inv).reduce();
        let x_bit = (x.0[0] & 1) as u8;
        let expected_x_bit = signature_r[31] >> 7;
        x_bit == expected_x_bit
    }
}

/// Point in Completed Coordinates ((X : Z), (Y : T))
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompletedPoint {
    pub x: FieldElement,
    pub y: FieldElement,
    pub z: FieldElement,
    pub t: FieldElement,
}

impl CompletedPoint {
    /// Convert CompletedPoint to ProjectivePoint (P2). Exactly 3 multiplications, 0 squarings.
    #[inline(always)]
    pub fn to_p2(&self) -> ProjectivePoint {
        ProjectivePoint {
            x: self.x.mul(&self.t),
            y: self.y.mul(&self.z),
            z: self.z.mul(&self.t),
        }
    }

    /// Convert CompletedPoint to Extended Point (P3). Exactly 4 multiplications, 0 squarings.
    #[inline(always)]
    pub fn to_p3(&self) -> Point {
        Point {
            x: self.x.mul(&self.t),
            y: self.y.mul(&self.z),
            z: self.z.mul(&self.t),
            t: self.x.mul(&self.y),
        }
    }
}

#[derive(Clone, Copy)]
pub struct PubkeyPointCache {
    pub key: [u8; 32],
    pub point: Point,
    pub neg_table_a: [PrecomputedPoint; 8],
    pub valid: bool,
}

const EMPTY_PUBKEY_CACHE: PubkeyPointCache = PubkeyPointCache {
    key: [0; 32],
    point: Point { x: FieldElement::ZERO, y: FieldElement::ZERO, z: FieldElement::ZERO, t: FieldElement::ZERO },
    neg_table_a: [PrecomputedPoint::ZERO; 8],
    valid: false,
};

const PUBKEY_CACHE_SETS: usize = 64;
const PUBKEY_CACHE_WAYS: usize = 4;
const COMB_CACHE_SETS: usize = 256;
const COMB_CACHE_WAYS: usize = 8;

const COMB_STATE_EMPTY: u8 = 0;
const COMB_STATE_BUILDING: u8 = 1;
const COMB_STATE_READY: u8 = 2;

struct CombCacheSlot {
    state: core::sync::atomic::AtomicU8,
    key: core::cell::UnsafeCell<[u8; 32]>,
    comb: core::cell::UnsafeCell<[[PrecomputedPoint; 8]; 16]>,
}

// SAFETY: `CombCacheSlot` transitions monotonically `EMPTY -> BUILDING -> READY`.
// Only the single hart that wins the `EMPTY -> BUILDING` CAS mutates `key` and `comb`,
// publishing with `Release` before setting `state = READY`. Readers only access `key`
// and `comb` after observing `state == READY` with `Acquire` ordering.
unsafe impl Sync for CombCacheSlot {}

impl CombCacheSlot {
    const EMPTY: Self = Self {
        state: core::sync::atomic::AtomicU8::new(COMB_STATE_EMPTY),
        key: core::cell::UnsafeCell::new([0u8; 32]),
        comb: core::cell::UnsafeCell::new([[PrecomputedPoint::ZERO; 8]; 16]),
    };
}

static COMB_CACHE: [[CombCacheSlot; COMB_CACHE_WAYS]; COMB_CACHE_SETS] =
    [const { [CombCacheSlot::EMPTY; COMB_CACHE_WAYS] }; COMB_CACHE_SETS];

#[derive(Clone, Copy)]
struct HartPubkeyCache {
    sets: [[PubkeyPointCache; PUBKEY_CACHE_WAYS]; PUBKEY_CACHE_SETS],
    next_way: [u8; PUBKEY_CACHE_SETS],
}

const EMPTY_HART_PUBKEY_CACHE: HartPubkeyCache = HartPubkeyCache {
    sets: [[EMPTY_PUBKEY_CACHE; PUBKEY_CACHE_WAYS]; PUBKEY_CACHE_SETS],
    next_way: [0; PUBKEY_CACHE_SETS],
};

static PUBKEY_POINT_CACHE: [TinyLock<HartPubkeyCache>; 16] = [
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
    TinyLock::new(EMPTY_HART_PUBKEY_CACHE),
];

#[inline(always)]
fn pubkey_cache_shard(bytes: &[u8; 32]) -> usize {
    #[cfg(target_arch = "riscv64")]
    {
        let tp: usize;
        // SAFETY: Reading the RISC-V thread pointer register `tp` is side-effect-free;
        // each bare-metal hart sets `tp` to its `hart_id` (0..15) at boot.
        unsafe {
            core::arch::asm!("mv {}, tp", out(reg) tp, options(nomem, nostack, preserves_flags));
        }
        let _ = bytes;
        tp & 15
    }
    #[cfg(not(target_arch = "riscv64"))]
    {
        (bytes[0] as usize) & 15
    }
}

#[inline(always)]
fn pubkey_cache_set(bytes: &[u8; 32]) -> usize {
    ((bytes[0] as usize) ^ (bytes[15] as usize) ^ (bytes[30] as usize)) & (PUBKEY_CACHE_SETS - 1)
}

#[inline(always)]
fn comb_cache_set(bytes: &[u8; 32]) -> usize {
    let w0 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let w1 = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    let w2 = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
    let h = (w0 ^ w1.rotate_left(7) ^ w2.rotate_left(15)).wrapping_mul(0x9E37_79B9);
    ((h >> 24) as usize) & (COMB_CACHE_SETS - 1)
}

impl PartialEq for Point {
    fn eq(&self, other: &Self) -> bool {
        // Compare normalized coordinates: x1/z1 == x2/z2 and y1/z1 == y2/z2
        // Equiv: x1*z2 == x2*z1 and y1*z2 == y2*z1
        let x1z2 = self.x.mul(&other.z);
        let x2z1 = other.x.mul(&self.z);
        let y1z2 = self.y.mul(&other.z);
        let y2z1 = other.y.mul(&self.z);
        x1z2 == x2z1 && y1z2 == y2z1
    }
}

impl Eq for Point {}

const D: FieldElement = FieldElement([
    0x75eb4dca135978a3,
    0x00700a4d4141d8ab,
    0x8cc740797779e898,
    0x52036cee2b6ffe73,
]); // d = -121665/121666

const D_TIMES_TWO: FieldElement = FieldElement([
    0xebd69b9426b2f159,
    0x00e0149a8283b156,
    0x198e80f2eef3d130,
    0x2406d9dc56dffce7,
]); // 2 * d mod p

pub const B: Point = Point {
    x: FieldElement([
        0xc9562d608f25d51a,
        0x692cc7609525a7b2,
        0xc0a4e231fdd6dc5c,
        0x216936d3cd6e53fe,
    ]),
    y: FieldElement([
        0x6666666666666658,
        0x6666666666666666,
        0x6666666666666666,
        0x6666666666666666,
    ]),
    z: FieldElement::ONE,
    t: FieldElement([
        0x6dde8ab3a5b7dda3,
        0x20f09f80775152f5,
        0x66ea4e8e64abe37d,
        0x67875f0fd78b7665,
    ]), // t = x*y
};

impl Point {
    pub fn identity() -> Self {
        Point {
            x: FieldElement::ZERO,
            y: FieldElement::ONE,
            z: FieldElement::ONE,
            t: FieldElement::ZERO,
        }
    }

    pub fn add(&self, other: &Self) -> Self {
        // Hisil et al. 2008: Extended Coordinates addition in 9M (vs 11M)
        let y1_minus_x1 = self.y.sub(&self.x);
        let y1_plus_x1 = self.y.add(&self.x);
        let y2_minus_x2 = other.y.sub(&other.x);
        let y2_plus_x2 = other.y.add(&other.x);

        let a = y1_minus_x1.mul(&y2_minus_x2);
        let b = y1_plus_x1.mul(&y2_plus_x2);
        let c = self.t.mul(&other.t).mul(&D_TIMES_TWO);
        let z1z2 = self.z.mul(&other.z);
        let d = z1z2.add(&z1z2);

        let e = b.sub(&a);
        let f = d.sub(&c);
        let g = d.add(&c);
        let h = b.add(&a);

        Point {
            x: e.mul(&f),
            y: g.mul(&h),
            z: f.mul(&g),
            t: e.mul(&h),
        }
    }

    /// Mixed addition for when other.z == 1 (8M vs 10M).
    pub fn add_affine(&self, other: &Self) -> Self {
        let y1_minus_x1 = self.y.sub(&self.x);
        let y1_plus_x1 = self.y.add(&self.x);
        let y2_minus_x2 = other.y.sub(&other.x);
        let y2_plus_x2 = other.y.add(&other.x);

        let a = y1_minus_x1.mul(&y2_minus_x2);
        let b = y1_plus_x1.mul(&y2_plus_x2);
        let c = self.t.mul(&other.t).mul(&D_TIMES_TWO);
        let d = self.z.add(&self.z);

        let e = b.sub(&a);
        let f = d.sub(&c);
        let g = d.add(&c);
        let h = b.add(&a);

        Point {
            x: e.mul(&f),
            y: g.mul(&h),
            z: f.mul(&g),
            t: e.mul(&h),
        }
    }

    /// Fast mixed addition with a PrecomputedPoint (7M, 0 additions on table point).
    #[inline(always)]
    pub fn add_precomputed(&self, precomp: &PrecomputedPoint) -> Self {
        let y1_minus_x1 = self.y.sub(&self.x);
        let y1_plus_x1 = self.y.add(&self.x);

        let a = y1_minus_x1.mul(&precomp.yminusx);
        let b = y1_plus_x1.mul(&precomp.yplusx);
        let c = self.t.mul(&precomp.xy2d);
        let d = self.z.add(&self.z);

        let e = b.sub(&a);
        let f = d.sub(&c);
        let g = d.add(&c);
        let h = b.add(&a);

        Point {
            x: e.mul(&f),
            y: g.mul(&h),
            z: f.mul(&g),
            t: e.mul(&h),
        }
    }

    /// Final step addition skipping t coordinate computation when only (X, Y, Z) are needed (6M).
    #[inline(always)]
    pub fn add_precomputed_last(&self, precomp: &PrecomputedPoint) -> Self {
        let y1_minus_x1 = self.y.sub(&self.x);
        let y1_plus_x1 = self.y.add(&self.x);

        let a = y1_minus_x1.mul(&precomp.yminusx);
        let b = y1_plus_x1.mul(&precomp.yplusx);
        let c = self.t.mul(&precomp.xy2d);
        let d = self.z.add(&self.z);

        let e = b.sub(&a);
        let f = d.sub(&c);
        let g = d.add(&c);
        let h = b.add(&a);

        Point {
            x: e.mul(&f),
            y: g.mul(&h),
            z: f.mul(&g),
            t: FieldElement::ZERO,
        }
    }

    #[inline(always)]
    pub fn neg(&self) -> Self {
        Point {
            x: FieldElement::ZERO.sub(&self.x),
            y: self.y,
            z: self.z,
            t: FieldElement::ZERO.sub(&self.t),
        }
    }

    #[inline(always)]
    pub fn sub(&self, other: &Self) -> Self {
        self.add(&other.neg())
    }

    #[inline(always)]
    pub fn sub_affine(&self, other: &Self) -> Self {
        self.add_affine(&other.neg())
    }

    /// Mixed addition of Extended Point (P3) and PrecomputedPoint: P3 + Precomp -> CompletedPoint.
    /// Exactly 3 multiplications, 0 squarings (Bernstein ref10 ge_madd).
    #[inline(always)]
    pub fn madd(&self, q: &PrecomputedPoint) -> CompletedPoint {
        let y_plus_x = self.y.add(&self.x);
        let y_minus_x = self.y.sub(&self.x);
        let a = y_plus_x.mul(&q.yplusx);
        let b = y_minus_x.mul(&q.yminusx);
        let c = q.xy2d.mul(&self.t);
        let d = self.z.add(&self.z);
        CompletedPoint {
            x: a.sub(&b),
            y: a.add(&b),
            z: d.add(&c),
            t: d.sub(&c),
        }
    }

    /// Mixed subtraction of Extended Point (P3) and PrecomputedPoint: P3 - Precomp -> CompletedPoint.
    /// Exactly 3 multiplications, 0 squarings (Bernstein ref10 ge_msub).
    #[inline(always)]
    pub fn msub(&self, q: &PrecomputedPoint) -> CompletedPoint {
        let y_plus_x = self.y.add(&self.x);
        let y_minus_x = self.y.sub(&self.x);
        let a = y_plus_x.mul(&q.yminusx);
        let b = y_minus_x.mul(&q.yplusx);
        let c = q.xy2d.mul(&self.t);
        let d = self.z.add(&self.z);
        CompletedPoint {
            x: a.sub(&b),
            y: a.add(&b),
            z: d.sub(&c),
            t: d.add(&c),
        }
    }

    pub fn double(&self) -> Self {
        // Dedicated point doubling for a = -1 (Ed25519) in Extended Coordinates (Hisil et al. 2008)
        let a = self.x.square();
        let b = self.y.square();
        let z2 = self.z.square();
        let c = z2.add(&z2); // 2 * Z1^2
        let xy = self.x.mul(&self.y);
        let e = xy.add(&xy); // 2 * X1 * Y1 (clean, avoids subtractions)
        let g = b.sub(&a);
        let f = g.sub(&c);
        let a_plus_b = a.add(&b);
        let h = FieldElement::ZERO.sub(&a_plus_b); // -(A + B)

        Point {
            x: e.mul(&f),
            y: g.mul(&h),
            z: f.mul(&g),
            t: e.mul(&h),
        }
    }

    pub fn mul(&self, scalar: &[u8; 32]) -> Self {
        let mut res = Point::identity();
        let mut base = *self;
        let mut has_added = false;
        for i in 0..256 {
            if (scalar[i / 8] >> (i % 8)) & 1 != 0 {
                if !has_added {
                    res = base;
                    has_added = true;
                } else {
                    res = res.add(&base);
                }
            }
            if i < 255 {
                base = base.double();
            }
        }
        res
    }

    /// Fast scalar multiplication with the fixed basepoint B using precomputed 4-bit window table.
    /// Eliminates all point doublings and uses precomputed mixed additions (~60 additions average).
    pub fn mul_base(scalar: &[u8; 32]) -> Self {
        if !RADIX16_PRECOMP_INIT.load(core::sync::atomic::Ordering::Acquire) {
            init_radix16_precomp();
        }
        let mut last_j = 0;
        for j in (0..64).rev() {
            if ((scalar[j / 2] >> ((j % 2) * 4)) & 0x0F) != 0 {
                last_j = j;
                break;
            }
        }

        let mut res = Point::identity();
        let mut has_added = false;
        for j in 0..64 {
            let nibble = ((scalar[j / 2] >> ((j % 2) * 4)) & 0x0F) as usize;
            if nibble != 0 {
                let idx = nibble - 1;
                if !has_added {
                    res = RADIX16_B[j][idx];
                    has_added = true;
                } else {
                    let precomp = unsafe { &RADIX16_PRECOMP[j][idx] };
                    if j == last_j {
                        res = res.add_precomputed_last(precomp);
                    } else {
                        res = res.add_precomputed(precomp);
                    }
                }
            }
        }
        res
    }

    pub fn to_bytes_with_z_inv(&self, z_inv: &FieldElement) -> [u8; 32] {
        let x = self.x.mul(z_inv).reduce();
        let y = self.y.mul(z_inv).reduce();
        let mut bytes = y.to_bytes();
        if (x.0[0] & 1) != 0 {
            bytes[31] |= 0x80;
        }
        bytes
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        let z_inv = self.z.invert();
        self.to_bytes_with_z_inv(&z_inv)
    }

    #[inline(always)]
    fn get_or_create_entry(bytes: &[u8; 32]) -> Option<(Self, [PrecomputedPoint; 8])> {
        let shard = pubkey_cache_shard(bytes);
        let set_idx = pubkey_cache_set(bytes);
        let cached = PUBKEY_POINT_CACHE[shard]
            .try_with(|cache| {
                for entry in cache.sets[set_idx].iter() {
                    if entry.valid && &entry.key == bytes {
                        return Some((entry.point, entry.neg_table_a));
                    }
                }
                None
            })
            .flatten();

        if let Some(hit) = cached {
            return Some(hit);
        }

        let pt = Self::from_bytes_uncached(bytes)?;

        // Precompute the 8 affine odd multiples of -A as PrecomputedPoint for ultra-fast verification
        let neg_a = Point {
            x: FieldElement::ZERO.sub(&pt.x),
            y: pt.y,
            z: pt.z,
            t: FieldElement::ZERO.sub(&pt.t),
        };
        let double_neg_a = neg_a.double();
        let mut proj_table = [neg_a; 8];
        for i in 0..7 {
            proj_table[i + 1] = proj_table[i].add(&double_neg_a);
        }
        let z_invs = FieldElement::batch_invert_8([
            &proj_table[0].z,
            &proj_table[1].z,
            &proj_table[2].z,
            &proj_table[3].z,
            &proj_table[4].z,
            &proj_table[5].z,
            &proj_table[6].z,
            &proj_table[7].z,
        ]);
        let mut precomp_table = [PrecomputedPoint::IDENTITY; 8];
        for i in 0..8 {
            let ax = proj_table[i].x.mul(&z_invs[i]);
            let ay = proj_table[i].y.mul(&z_invs[i]);
            precomp_table[i] = PrecomputedPoint {
                yplusx: ay.add(&ax).reduce(),
                yminusx: ay.sub(&ax).reduce(),
                xy2d: ax.mul(&ay).mul(&D_TIMES_TWO).reduce(),
            };
        }

        let _ = PUBKEY_POINT_CACHE[shard].try_with(|cache| {
            let set = &mut cache.sets[set_idx];
            for entry in set.iter_mut() {
                if !entry.valid || &entry.key == bytes {
                    *entry = PubkeyPointCache {
                        key: *bytes,
                        point: pt,
                        neg_table_a: precomp_table,
                        valid: true,
                    };
                    return;
                }
            }
            let way = (cache.next_way[set_idx] as usize) & (PUBKEY_CACHE_WAYS - 1);
            cache.next_way[set_idx] = cache.next_way[set_idx].wrapping_add(1);
            set[way] = PubkeyPointCache {
                key: *bytes,
                point: pt,
                neg_table_a: precomp_table,
                valid: true,
            };
        });

        Some((pt, precomp_table))
    }

    #[inline(always)]
    pub fn get_or_create_neg_table(bytes: &[u8; 32]) -> Option<[PrecomputedPoint; 8]> {
        if let Some(table) = Self::get_cached_neg_table(bytes) {
            return Some(table);
        }
        Self::get_or_create_entry(bytes).map(|(_, table)| table)
    }

    #[inline(always)]
    pub fn get_cached_neg_table(bytes: &[u8; 32]) -> Option<[PrecomputedPoint; 8]> {
        let shard = pubkey_cache_shard(bytes);
        let set_idx = pubkey_cache_set(bytes);
        PUBKEY_POINT_CACHE[shard]
            .try_with(|cache| {
                for entry in cache.sets[set_idx].iter() {
                    if entry.valid && &entry.key == bytes {
                        return Some(entry.neg_table_a);
                    }
                }
                None
            })
            .flatten()
    }

    /// Lock-free lookup or one-time construction of a 16-comb (`[[PrecomputedPoint; 8]; 16]`)
    /// for `-A` in the 256-slot shared `COMB_CACHE`. Returns a zero-copy `'static` reference.
    #[inline]
    pub fn get_or_create_comb(bytes: &[u8; 32]) -> Option<&'static [[PrecomputedPoint; 8]; 16]> {
        let set_idx = comb_cache_set(bytes);
        let set = &COMB_CACHE[set_idx];

        for slot in set.iter() {
            if slot.state.load(Ordering::Acquire) == COMB_STATE_READY {
                // SAFETY: `state == COMB_STATE_READY` is terminal and observed with `Acquire`,
                // so `slot.key` and `slot.comb` are immutable and initialized.
                let k = unsafe { &*slot.key.get() };
                if k == bytes {
                    return Some(unsafe { &*slot.comb.get() });
                }
            }
        }

        // Check if any slot in this 4-way set is still empty before decompressing/building.
        let has_empty = set
            .iter()
            .any(|s| s.state.load(Ordering::Relaxed) == COMB_STATE_EMPTY);
        if !has_empty {
            return None;
        }

        let pt = Self::from_bytes(bytes)?;

        for slot in set.iter() {
            let st = slot.state.load(Ordering::Acquire);
            if st == COMB_STATE_READY {
                // SAFETY: `state == COMB_STATE_READY` observed with `Acquire`.
                if unsafe { &*slot.key.get() } == bytes {
                    return Some(unsafe { &*slot.comb.get() });
                }
                continue;
            }
            if st == COMB_STATE_EMPTY
                && slot
                    .state
                    .compare_exchange(
                        COMB_STATE_EMPTY,
                        COMB_STATE_BUILDING,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
            {
                let comb = Self::build_comb_16(&pt);
                // SAFETY: This hart exclusively owns `slot` while `state == COMB_STATE_BUILDING`.
                unsafe {
                    *slot.key.get() = *bytes;
                    *slot.comb.get() = comb;
                }
                slot.state.store(COMB_STATE_READY, Ordering::Release);
                // SAFETY: `slot` is now in terminal `COMB_STATE_READY` state.
                return Some(unsafe { &*slot.comb.get() });
            }
        }

        None
    }

    /// Builds `[1..=8] * 2^(16*m) * (-A)` for `m = 0..16` using a single 128-way Montgomery batch inversion.
    fn build_comb_16(pt: &Point) -> [[PrecomputedPoint; 8]; 16] {
        let neg_a = pt.neg();
        let mut proj = [[neg_a; 8]; 16];
        let mut base = neg_a;

        for m in 0..16 {
            let p1 = base;
            let p2 = p1.double();
            let p3 = p2.add(&p1);
            let p4 = p2.double();
            let p5 = p4.add(&p1);
            let p6 = p3.double();
            let p7 = p6.add(&p1);
            let p8 = p4.double();
            proj[m] = [p1, p2, p3, p4, p5, p6, p7, p8];

            if m < 15 {
                // `p8` is `2^3 * P_m`; 13 more doublings give `2^16 * P_m = P_{m+1}`.
                let mut r = ProjectivePoint {
                    x: p8.x,
                    y: p8.y,
                    z: p8.z,
                };
                for _ in 0..12 {
                    r = r.double().to_p2();
                }
                base = r.double().to_p3();
            }
        }

        let mut prefix = [[FieldElement::ONE; 8]; 16];
        let mut acc = FieldElement::ONE;
        for m in 0..16 {
            for j in 0..8 {
                acc = acc.mul(&proj[m][j].z);
                prefix[m][j] = acc;
            }
        }

        let mut inv = acc.invert();
        let mut out = [[PrecomputedPoint::IDENTITY; 8]; 16];

        for m in (0..16).rev() {
            for j in (0..8).rev() {
                let prev = if j > 0 {
                    prefix[m][j - 1]
                } else if m > 0 {
                    prefix[m - 1][7]
                } else {
                    FieldElement::ONE
                };
                let z_inv = prev.mul(&inv);
                inv = inv.mul(&proj[m][j].z);
                let ax = proj[m][j].x.mul(&z_inv);
                let ay = proj[m][j].y.mul(&z_inv);
                out[m][j] = PrecomputedPoint {
                    yplusx: ay.add(&ax).reduce(),
                    yminusx: ay.sub(&ax).reduce(),
                    xy2d: ax.mul(&ay).mul(&D_TIMES_TWO).reduce(),
                };
            }
        }

        out
    }

    pub fn from_bytes(bytes: &[u8; 32]) -> Option<Self> {
        Self::get_or_create_entry(bytes).map(|(pt, _)| pt)
    }

    fn from_bytes_uncached(bytes: &[u8; 32]) -> Option<Self> {
        let mut y_bytes = *bytes;
        let x_bit = (y_bytes[31] >> 7) & 1;
        y_bytes[31] &= 0x7f;
        let y = FieldElement::from_bytes(&y_bytes);

        let y2 = y.square();
        let u = y2.sub(&FieldElement::ONE);
        let v = D.mul(&y2).add(&FieldElement::ONE);
        let v_inv = v.invert();
        let x2 = u.mul(&v_inv);

        let mut x = x2.pow_p38();
        if x.square() != x2 {
            x = x.mul(&FieldElement([
                0xc4ee1b274a0ea0b0,
                0x2f431806ad2fe478,
                0x2b4d00993dfbd7a7,
                0x2b8324804fc1df0b,
            ]));
        }

        if x.square() != x2 {
            return None;
        }

        let x_reduced = x.reduce();
        if (x_reduced.0[0] & 1) as u8 != x_bit {
            x = FieldElement::ZERO.sub(&x);
        }

        Some(Point {
            x,
            y,
            z: FieldElement::ONE,
            t: x.mul(&y),
        })
    }

    /// Scalar multiplication of an arbitrary point using a 4-bit window (Radix-16).
    pub fn mul_window4(&self, scalar: &[u8; 32]) -> Self {
        let mut table = [*self; 16];
        table[0] = Point::identity();
        if self.z == FieldElement::ONE {
            for i in 1..15 {
                table[i + 1] = table[i].add_affine(self);
            }
        } else {
            for i in 1..15 {
                table[i + 1] = table[i].add(self);
            }
        }

        let mut res = Point::identity();
        let mut has_added = false;
        for j in (0..64).rev() {
            let nibble = ((scalar[j / 2] >> ((j % 2) * 4)) & 0x0F) as usize;
            if has_added {
                res = res.double().double().double().double();
            }
            if nibble != 0 {
                if !has_added {
                    res = table[nibble];
                    has_added = true;
                } else {
                    res = res.add(&table[nibble]);
                }
            }
        }
        res
    }

    /// Interleaved double scalar multiplication computing s*B + k*A in a single shared doubling loop.
    /// Evaluates both scalars within at most 255 shared curve doublings using ref10 coordinate pipeline:
    /// - ProjectivePoint::double (4S, 0M)
    /// - CompletedPoint::to_p2 (3M)
    /// - CompletedPoint::to_p3 (4M)
    /// - Point::madd / Point::msub (3M)
    pub fn double_scalar_mul_base_and_point_with_table(
        s: &[u8; 32],
        table_a: &[PrecomputedPoint; 8],
        k: &[u8; 32],
    ) -> ProjectivePoint {
        let slide_a = sliding_window(k, 5);
        let slide_b = sliding_window(s, 7);

        let mut i = 255;
        while i > 0 && slide_a[i] == 0 && slide_b[i] == 0 {
            i -= 1;
        }

        let mut r = ProjectivePoint::IDENTITY;

        loop {
            let mut t = r.double();

            let sa = slide_a[i];
            if sa > 0 {
                let u = t.to_p3();
                t = u.madd(&table_a[(sa as usize) / 2]);
            } else if sa < 0 {
                let u = t.to_p3();
                t = u.msub(&table_a[((-sa) as usize) / 2]);
            }

            let sb = slide_b[i];
            if sb > 0 {
                let u = t.to_p3();
                t = u.madd(&ODD_MULTIPLES_B[(sb as usize) / 2]);
            } else if sb < 0 {
                let u = t.to_p3();
                t = u.msub(&ODD_MULTIPLES_B[((-sb) as usize) / 2]);
            }

            if i == 0 {
                return t.to_p2();
            }
            r = t.to_p2();
            i -= 1;
        }
    }

    /// Evaluates `s*B + k*(-A)` using a 16-tooth signed radix-16 comb (`[[PrecomputedPoint; 8]; 16]`)
    /// for `-A` and the 16 matching rows of `RADIX16_PRECOMP` for `B`.
    /// Requires at most 12 curve doublings (`3 * 4`) instead of 255 curve doublings,
    /// while keeping both lookup tables (`12 KB + 12 KB = 24 KB`) inside the 32 KB L1D cache.
    pub fn double_scalar_mul_comb(
        s: &[u8; 32],
        comb_a: &[[PrecomputedPoint; 8]; 16],
        k: &[u8; 32],
    ) -> ProjectivePoint {
        if !RADIX16_PRECOMP_INIT.load(Ordering::Acquire) {
            init_radix16_precomp();
        }

        let mut da = [0i8; 64];
        let mut db = [0i8; 64];
        for i in 0..32 {
            da[2 * i] = (k[i] & 0x0f) as i8;
            da[2 * i + 1] = (k[i] >> 4) as i8;
            db[2 * i] = (s[i] & 0x0f) as i8;
            db[2 * i + 1] = (s[i] >> 4) as i8;
        }
        let mut carry_a = 0i8;
        let mut carry_b = 0i8;
        for i in 0..63 {
            let va = da[i] + carry_a;
            carry_a = (va + 8) >> 4;
            da[i] = va - (carry_a << 4);

            let vb = db[i] + carry_b;
            carry_b = (vb + 8) >> 4;
            db[i] = vb - (carry_b << 4);
        }
        da[63] += carry_a;
        db[63] += carry_b;

        let mut r = ProjectivePoint::IDENTITY;
        let mut has_point = false;

        for step in (0..4).rev() {
            let mut t = CompletedPoint {
                x: FieldElement::ZERO,
                y: FieldElement::ONE,
                z: FieldElement::ONE,
                t: FieldElement::ONE,
            };
            let mut step_has_t = false;

            if has_point {
                t = r.double();
                r = t.to_p2();
                t = r.double();
                r = t.to_p2();
                t = r.double();
                r = t.to_p2();
                t = r.double();
                step_has_t = true;
            }

            for m in 0..16 {
                let idx = 4 * m + step;

                let mut d = da[idx];
                if idx == 63 && d > 8 {
                    let u = if step_has_t { t.to_p3() } else { Point::identity() };
                    t = u.madd(&comb_a[15][7]);
                    step_has_t = true;
                    has_point = true;
                    d -= 8;
                }
                if d > 0 {
                    let u = if step_has_t { t.to_p3() } else { Point::identity() };
                    t = u.madd(&comb_a[m][(d as usize) - 1]);
                    step_has_t = true;
                    has_point = true;
                } else if d < 0 {
                    let u = if step_has_t { t.to_p3() } else { Point::identity() };
                    t = u.msub(&comb_a[m][((-d) as usize) - 1]);
                    step_has_t = true;
                    has_point = true;
                }

                let mut sb = db[idx];
                if idx == 63 && sb > 8 {
                    let u = if step_has_t { t.to_p3() } else { Point::identity() };
                    // SAFETY: `RADIX16_PRECOMP` is initialized before this loop.
                    t = u.madd(unsafe { &RADIX16_PRECOMP[60][7] });
                    step_has_t = true;
                    has_point = true;
                    sb -= 8;
                }
                if sb > 0 {
                    let u = if step_has_t { t.to_p3() } else { Point::identity() };
                    // SAFETY: `RADIX16_PRECOMP` is initialized before this loop,
                    // `4 * m <= 60 < 64`, and `(sb as usize) - 1 < 8 < 15`.
                    t = u.madd(unsafe { &RADIX16_PRECOMP[4 * m][(sb as usize) - 1] });
                    step_has_t = true;
                    has_point = true;
                } else if sb < 0 {
                    let u = if step_has_t { t.to_p3() } else { Point::identity() };
                    // SAFETY: `RADIX16_PRECOMP` is initialized before this loop,
                    // `4 * m <= 60 < 64`, and `((-sb) as usize) - 1 < 8 < 15`.
                    t = u.msub(unsafe { &RADIX16_PRECOMP[4 * m][((-sb) as usize) - 1] });
                    step_has_t = true;
                    has_point = true;
                }
            }

            if step_has_t {
                r = t.to_p2();
            }
        }

        r
    }

    /// Interleaved double scalar multiplication computing s*B + k*A in a single shared doubling loop.
    /// Dynamically constructs an 8-entry PrecomputedPoint table of odd multiples of A via batch inversion.
    pub fn double_scalar_mul_base_and_point(s: &[u8; 32], a: &Point, k: &[u8; 32]) -> ProjectivePoint {
        let mut table_a = [*a; 8];
        let double_a = a.double();
        for i in 0..7 {
            table_a[i + 1] = table_a[i].add(&double_a);
        }
        let z_invs = FieldElement::batch_invert_8([
            &table_a[0].z,
            &table_a[1].z,
            &table_a[2].z,
            &table_a[3].z,
            &table_a[4].z,
            &table_a[5].z,
            &table_a[6].z,
            &table_a[7].z,
        ]);
        let mut precomp_table = [PrecomputedPoint::IDENTITY; 8];
        for i in 0..8 {
            let ax = table_a[i].x.mul(&z_invs[i]);
            let ay = table_a[i].y.mul(&z_invs[i]);
            precomp_table[i] = PrecomputedPoint {
                yplusx: ay.add(&ax).reduce(),
                yminusx: ay.sub(&ax).reduce(),
                xy2d: ax.mul(&ay).mul(&D_TIMES_TWO).reduce(),
            };
        }
        Self::double_scalar_mul_base_and_point_with_table(s, &precomp_table, k)
    }
}

/// Converts a 256-bit scalar into signed sliding-window representation (wNAF)
/// with odd non-zero digits in range [-(2^(w-1)-1), 2^(w-1)-1].
fn sliding_window(scalar: &[u8; 32], windowsize: usize) -> [i8; 256] {
    let mut r = [0i8; 256];
    for (i, &byte) in scalar.iter().enumerate() {
        let mut b = byte;
        let base = i * 8;
        for bit in 0..8 {
            r[base + bit] = (b & 1) as i8;
            b >>= 1;
        }
    }
    let m = ((1 << (windowsize - 1)) - 1) as i8;
    let max_b = (windowsize - 1).min(6);
    for j in 0..256 {
        if r[j] == 0 {
            continue;
        }
        let limit = (256 - 1 - j).min(max_b);
        for b in 1..=limit {
            let term = r[j + b] << b;
            if r[j] + term <= m {
                r[j] += term;
                r[j + b] = 0;
            } else if r[j] - term >= -m {
                r[j] -= term;
                for k in (j + b)..256 {
                    if r[k] == 0 {
                        r[k] = 1;
                        break;
                    }
                    r[k] = 0;
                }
            } else if r[j + b] != 0 {
                break;
            }
        }
    }
    r
}

const K_BOTTOM_21_BITS: i64 = 0x1fffff;

#[inline(always)]
fn load_3(b: &[u8]) -> i64 {
    (b[0] as i64) | ((b[1] as i64) << 8) | ((b[2] as i64) << 16)
}

#[inline(always)]
fn load_4(b: &[u8]) -> i64 {
    (b[0] as i64) | ((b[1] as i64) << 8) | ((b[2] as i64) << 16) | ((b[3] as i64) << 24)
}

/// Constant-time, branch-free reduction of 24 21-bit limbs modulo L (ref10 sc_reduce).
#[inline(always)]
fn sc_reduce_limbs(
    mut s0: i64, mut s1: i64, mut s2: i64, mut s3: i64, mut s4: i64, mut s5: i64,
    mut s6: i64, mut s7: i64, mut s8: i64, mut s9: i64, mut s10: i64, mut s11: i64,
    mut s12: i64, mut s13: i64, mut s14: i64, mut s15: i64, mut s16: i64, mut s17: i64,
    s18: i64, s19: i64, s20: i64, s21: i64, s22: i64, s23: i64,
) -> [u8; 32] {
    s11 += s23 * 666643; s12 += s23 * 470296; s13 += s23 * 654183; s14 -= s23 * 997805; s15 += s23 * 136657; s16 -= s23 * 683901;
    s10 += s22 * 666643; s11 += s22 * 470296; s12 += s22 * 654183; s13 -= s22 * 997805; s14 += s22 * 136657; s15 -= s22 * 683901;
    s9 += s21 * 666643; s10 += s21 * 470296; s11 += s21 * 654183; s12 -= s21 * 997805; s13 += s21 * 136657; s14 -= s21 * 683901;
    s8 += s20 * 666643; s9 += s20 * 470296; s10 += s20 * 654183; s11 -= s20 * 997805; s12 += s20 * 136657; s13 -= s20 * 683901;
    s7 += s19 * 666643; s8 += s19 * 470296; s9 += s19 * 654183; s10 -= s19 * 997805; s11 += s19 * 136657; s12 -= s19 * 683901;
    s6 += s18 * 666643; s7 += s18 * 470296; s8 += s18 * 654183; s9 -= s18 * 997805; s10 += s18 * 136657; s11 -= s18 * 683901;

    let carry6 = (s6 + (1 << 20)) >> 21; s7 += carry6; s6 -= carry6 * (1 << 21);
    let carry8 = (s8 + (1 << 20)) >> 21; s9 += carry8; s8 -= carry8 * (1 << 21);
    let carry10 = (s10 + (1 << 20)) >> 21; s11 += carry10; s10 -= carry10 * (1 << 21);
    let carry12 = (s12 + (1 << 20)) >> 21; s13 += carry12; s12 -= carry12 * (1 << 21);
    let carry14 = (s14 + (1 << 20)) >> 21; s15 += carry14; s14 -= carry14 * (1 << 21);
    let carry16 = (s16 + (1 << 20)) >> 21; s17 += carry16; s16 -= carry16 * (1 << 21);

    let carry7 = (s7 + (1 << 20)) >> 21; s8 += carry7; s7 -= carry7 * (1 << 21);
    let carry9 = (s9 + (1 << 20)) >> 21; s10 += carry9; s9 -= carry9 * (1 << 21);
    let carry11 = (s11 + (1 << 20)) >> 21; s12 += carry11; s11 -= carry11 * (1 << 21);
    let carry13 = (s13 + (1 << 20)) >> 21; s14 += carry13; s13 -= carry13 * (1 << 21);
    let carry15 = (s15 + (1 << 20)) >> 21; s16 += carry15; s15 -= carry15 * (1 << 21);

    s5 += s17 * 666643; s6 += s17 * 470296; s7 += s17 * 654183; s8 -= s17 * 997805; s9 += s17 * 136657; s10 -= s17 * 683901;
    s4 += s16 * 666643; s5 += s16 * 470296; s6 += s16 * 654183; s7 -= s16 * 997805; s8 += s16 * 136657; s9 -= s16 * 683901;
    s3 += s15 * 666643; s4 += s15 * 470296; s5 += s15 * 654183; s6 -= s15 * 997805; s7 += s15 * 136657; s8 -= s15 * 683901;
    s2 += s14 * 666643; s3 += s14 * 470296; s4 += s14 * 654183; s5 -= s14 * 997805; s6 += s14 * 136657; s7 -= s14 * 683901;
    s1 += s13 * 666643; s2 += s13 * 470296; s3 += s13 * 654183; s4 -= s13 * 997805; s5 += s13 * 136657; s6 -= s13 * 683901;
    s0 += s12 * 666643; s1 += s12 * 470296; s2 += s12 * 654183; s3 -= s12 * 997805; s4 += s12 * 136657; s5 -= s12 * 683901;

    let carry0 = (s0 + (1 << 20)) >> 21; s1 += carry0; s0 -= carry0 * (1 << 21);
    let carry2 = (s2 + (1 << 20)) >> 21; s3 += carry2; s2 -= carry2 * (1 << 21);
    let carry4 = (s4 + (1 << 20)) >> 21; s5 += carry4; s4 -= carry4 * (1 << 21);
    let carry6_b = (s6 + (1 << 20)) >> 21; s7 += carry6_b; s6 -= carry6_b * (1 << 21);
    let carry8_b = (s8 + (1 << 20)) >> 21; s9 += carry8_b; s8 -= carry8_b * (1 << 21);
    let carry10_b = (s10 + (1 << 20)) >> 21; s11 += carry10_b; s10 -= carry10_b * (1 << 21);

    let carry1 = (s1 + (1 << 20)) >> 21; s2 += carry1; s1 -= carry1 * (1 << 21);
    let carry3 = (s3 + (1 << 20)) >> 21; s4 += carry3; s3 -= carry3 * (1 << 21);
    let carry5 = (s5 + (1 << 20)) >> 21; s6 += carry5; s5 -= carry5 * (1 << 21);
    let carry7_b = (s7 + (1 << 20)) >> 21; s8 += carry7_b; s7 -= carry7_b * (1 << 21);
    let carry9_b = (s9 + (1 << 20)) >> 21; s10 += carry9_b; s9 -= carry9_b * (1 << 21);
    let carry11_b = (s11 + (1 << 20)) >> 21; let s12_final = carry11_b; s11 -= carry11_b * (1 << 21);

    s0 += s12_final * 666643; s1 += s12_final * 470296; s2 += s12_final * 654183; s3 -= s12_final * 997805; s4 += s12_final * 136657; s5 -= s12_final * 683901;

    let c0 = s0 >> 21; s1 += c0; s0 -= c0 * (1 << 21);
    let c1 = s1 >> 21; s2 += c1; s1 -= c1 * (1 << 21);
    let c2 = s2 >> 21; s3 += c2; s2 -= c2 * (1 << 21);
    let c3 = s3 >> 21; s4 += c3; s3 -= c3 * (1 << 21);
    let c4 = s4 >> 21; s5 += c4; s4 -= c4 * (1 << 21);
    let c5 = s5 >> 21; s6 += c5; s5 -= c5 * (1 << 21);
    let c6 = s6 >> 21; s7 += c6; s6 -= c6 * (1 << 21);
    let c7 = s7 >> 21; s8 += c7; s7 -= c7 * (1 << 21);
    let c8 = s8 >> 21; s9 += c8; s8 -= c8 * (1 << 21);
    let c9 = s9 >> 21; s10 += c9; s9 -= c9 * (1 << 21);
    let c10 = s10 >> 21; s11 += c10; s10 -= c10 * (1 << 21);
    let c11 = s11 >> 21; let s12_f2 = c11; s11 -= c11 * (1 << 21);

    s0 += s12_f2 * 666643; s1 += s12_f2 * 470296; s2 += s12_f2 * 654183; s3 -= s12_f2 * 997805; s4 += s12_f2 * 136657; s5 -= s12_f2 * 683901;

    let c0 = s0 >> 21; s1 += c0; s0 -= c0 * (1 << 21);
    let c1 = s1 >> 21; s2 += c1; s1 -= c1 * (1 << 21);
    let c2 = s2 >> 21; s3 += c2; s2 -= c2 * (1 << 21);
    let c3 = s3 >> 21; s4 += c3; s3 -= c3 * (1 << 21);
    let c4 = s4 >> 21; s5 += c4; s4 -= c4 * (1 << 21);
    let c5 = s5 >> 21; s6 += c5; s5 -= c5 * (1 << 21);
    let c6 = s6 >> 21; s7 += c6; s6 -= c6 * (1 << 21);
    let c7 = s7 >> 21; s8 += c7; s7 -= c7 * (1 << 21);
    let c8 = s8 >> 21; s9 += c8; s8 -= c8 * (1 << 21);
    let c9 = s9 >> 21; s10 += c9; s9 -= c9 * (1 << 21);
    let c10 = s10 >> 21; s11 += c10; s10 -= c10 * (1 << 21);

    let mut out = [0u8; 32];
    out[0] = (s0 >> 0) as u8;
    out[1] = (s0 >> 8) as u8;
    out[2] = ((s0 >> 16) | (s1 << 5)) as u8;
    out[3] = (s1 >> 3) as u8;
    out[4] = (s1 >> 11) as u8;
    out[5] = ((s1 >> 19) | (s2 << 2)) as u8;
    out[6] = (s2 >> 6) as u8;
    out[7] = ((s2 >> 14) | (s3 << 7)) as u8;
    out[8] = (s3 >> 1) as u8;
    out[9] = (s3 >> 9) as u8;
    out[10] = ((s3 >> 17) | (s4 << 4)) as u8;
    out[11] = (s4 >> 4) as u8;
    out[12] = (s4 >> 12) as u8;
    out[13] = ((s4 >> 20) | (s5 << 1)) as u8;
    out[14] = (s5 >> 7) as u8;
    out[15] = ((s5 >> 15) | (s6 << 6)) as u8;
    out[16] = (s6 >> 2) as u8;
    out[17] = (s6 >> 10) as u8;
    out[18] = ((s6 >> 18) | (s7 << 3)) as u8;
    out[19] = (s7 >> 5) as u8;
    out[20] = (s7 >> 13) as u8;
    out[21] = (s8 >> 0) as u8;
    out[22] = (s8 >> 8) as u8;
    out[23] = ((s8 >> 16) | (s9 << 5)) as u8;
    out[24] = (s9 >> 3) as u8;
    out[25] = (s9 >> 11) as u8;
    out[26] = ((s9 >> 19) | (s10 << 2)) as u8;
    out[27] = (s10 >> 6) as u8;
    out[28] = ((s10 >> 14) | (s11 << 7)) as u8;
    out[29] = (s11 >> 1) as u8;
    out[30] = (s11 >> 9) as u8;
    out[31] = (s11 >> 17) as u8;
    out
}

/// Constant-time, branch-free reduction of a 64-byte scalar modulo L (ref10 sc_reduce).
pub fn sc_reduce(s: &[u8; 64]) -> [u8; 32] {
    let s0 = K_BOTTOM_21_BITS & load_3(&s[0..]);
    let s1 = K_BOTTOM_21_BITS & (load_4(&s[2..]) >> 5);
    let s2 = K_BOTTOM_21_BITS & (load_3(&s[5..]) >> 2);
    let s3 = K_BOTTOM_21_BITS & (load_4(&s[7..]) >> 7);
    let s4 = K_BOTTOM_21_BITS & (load_4(&s[10..]) >> 4);
    let s5 = K_BOTTOM_21_BITS & (load_3(&s[13..]) >> 1);
    let s6 = K_BOTTOM_21_BITS & (load_4(&s[15..]) >> 6);
    let s7 = K_BOTTOM_21_BITS & (load_3(&s[18..]) >> 3);
    let s8 = K_BOTTOM_21_BITS & load_3(&s[21..]);
    let s9 = K_BOTTOM_21_BITS & (load_4(&s[23..]) >> 5);
    let s10 = K_BOTTOM_21_BITS & (load_3(&s[26..]) >> 2);
    let s11 = K_BOTTOM_21_BITS & (load_4(&s[28..]) >> 7);
    let s12 = K_BOTTOM_21_BITS & (load_4(&s[31..]) >> 4);
    let s13 = K_BOTTOM_21_BITS & (load_3(&s[34..]) >> 1);
    let s14 = K_BOTTOM_21_BITS & (load_4(&s[36..]) >> 6);
    let s15 = K_BOTTOM_21_BITS & (load_3(&s[39..]) >> 3);
    let s16 = K_BOTTOM_21_BITS & load_3(&s[42..]);
    let s17 = K_BOTTOM_21_BITS & (load_4(&s[44..]) >> 5);
    let s18 = K_BOTTOM_21_BITS & (load_3(&s[47..]) >> 2);
    let s19 = K_BOTTOM_21_BITS & (load_4(&s[49..]) >> 7);
    let s20 = K_BOTTOM_21_BITS & (load_4(&s[52..]) >> 4);
    let s21 = K_BOTTOM_21_BITS & (load_3(&s[55..]) >> 1);
    let s22 = K_BOTTOM_21_BITS & (load_4(&s[57..]) >> 6);
    let s23 = load_4(&s[60..]) >> 3;

    sc_reduce_limbs(s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, s11,
                    s12, s13, s14, s15, s16, s17, s18, s19, s20, s21, s22, s23)
}

/// Constant-time, branch-free computation of s = (a * b + c) mod L (ref10 sc_muladd).
pub fn sc_muladd(s: &mut [u8; 32], a: &[u8; 32], b: &[u8; 32], c: &[u8; 32]) {
    let a0 = K_BOTTOM_21_BITS & load_3(&a[0..]);
    let a1 = K_BOTTOM_21_BITS & (load_4(&a[2..]) >> 5);
    let a2 = K_BOTTOM_21_BITS & (load_3(&a[5..]) >> 2);
    let a3 = K_BOTTOM_21_BITS & (load_4(&a[7..]) >> 7);
    let a4 = K_BOTTOM_21_BITS & (load_4(&a[10..]) >> 4);
    let a5 = K_BOTTOM_21_BITS & (load_3(&a[13..]) >> 1);
    let a6 = K_BOTTOM_21_BITS & (load_4(&a[15..]) >> 6);
    let a7 = K_BOTTOM_21_BITS & (load_3(&a[18..]) >> 3);
    let a8 = K_BOTTOM_21_BITS & load_3(&a[21..]);
    let a9 = K_BOTTOM_21_BITS & (load_4(&a[23..]) >> 5);
    let a10 = K_BOTTOM_21_BITS & (load_3(&a[26..]) >> 2);
    let a11 = load_4(&a[28..]) >> 7;

    let b0 = K_BOTTOM_21_BITS & load_3(&b[0..]);
    let b1 = K_BOTTOM_21_BITS & (load_4(&b[2..]) >> 5);
    let b2 = K_BOTTOM_21_BITS & (load_3(&b[5..]) >> 2);
    let b3 = K_BOTTOM_21_BITS & (load_4(&b[7..]) >> 7);
    let b4 = K_BOTTOM_21_BITS & (load_4(&b[10..]) >> 4);
    let b5 = K_BOTTOM_21_BITS & (load_3(&b[13..]) >> 1);
    let b6 = K_BOTTOM_21_BITS & (load_4(&b[15..]) >> 6);
    let b7 = K_BOTTOM_21_BITS & (load_3(&b[18..]) >> 3);
    let b8 = K_BOTTOM_21_BITS & load_3(&b[21..]);
    let b9 = K_BOTTOM_21_BITS & (load_4(&b[23..]) >> 5);
    let b10 = K_BOTTOM_21_BITS & (load_3(&b[26..]) >> 2);
    let b11 = load_4(&b[28..]) >> 7;

    let c0 = K_BOTTOM_21_BITS & load_3(&c[0..]);
    let c1 = K_BOTTOM_21_BITS & (load_4(&c[2..]) >> 5);
    let c2 = K_BOTTOM_21_BITS & (load_3(&c[5..]) >> 2);
    let c3 = K_BOTTOM_21_BITS & (load_4(&c[7..]) >> 7);
    let c4 = K_BOTTOM_21_BITS & (load_4(&c[10..]) >> 4);
    let c5 = K_BOTTOM_21_BITS & (load_3(&c[13..]) >> 1);
    let c6 = K_BOTTOM_21_BITS & (load_4(&c[15..]) >> 6);
    let c7 = K_BOTTOM_21_BITS & (load_3(&c[18..]) >> 3);
    let c8 = K_BOTTOM_21_BITS & load_3(&c[21..]);
    let c9 = K_BOTTOM_21_BITS & (load_4(&c[23..]) >> 5);
    let c10 = K_BOTTOM_21_BITS & (load_3(&c[26..]) >> 2);
    let c11 = load_4(&c[28..]) >> 7;

    let mut s0 = c0 + a0 * b0;
    let mut s1 = c1 + a0 * b1 + a1 * b0;
    let mut s2 = c2 + a0 * b2 + a1 * b1 + a2 * b0;
    let mut s3 = c3 + a0 * b3 + a1 * b2 + a2 * b1 + a3 * b0;
    let mut s4 = c4 + a0 * b4 + a1 * b3 + a2 * b2 + a3 * b1 + a4 * b0;
    let mut s5 = c5 + a0 * b5 + a1 * b4 + a2 * b3 + a3 * b2 + a4 * b1 + a5 * b0;
    let mut s6 = c6 + a0 * b6 + a1 * b5 + a2 * b4 + a3 * b3 + a4 * b2 + a5 * b1 + a6 * b0;
    let mut s7 = c7 + a0 * b7 + a1 * b6 + a2 * b5 + a3 * b4 + a4 * b3 + a5 * b2 + a6 * b1 + a7 * b0;
    let mut s8 = c8 + a0 * b8 + a1 * b7 + a2 * b6 + a3 * b5 + a4 * b4 + a5 * b3 + a6 * b2 + a7 * b1 + a8 * b0;
    let mut s9 = c9 + a0 * b9 + a1 * b8 + a2 * b7 + a3 * b6 + a4 * b5 + a5 * b4 + a6 * b3 + a7 * b2 + a8 * b1 + a9 * b0;
    let mut s10 = c10 + a0 * b10 + a1 * b9 + a2 * b8 + a3 * b7 + a4 * b6 + a5 * b5 + a6 * b4 + a7 * b3 + a8 * b2 + a9 * b1 + a10 * b0;
    let mut s11 = c11 + a0 * b11 + a1 * b10 + a2 * b9 + a3 * b8 + a4 * b7 + a5 * b6 + a6 * b5 + a7 * b4 + a8 * b3 + a9 * b2 + a10 * b1 + a11 * b0;
    let mut s12 = a1 * b11 + a2 * b10 + a3 * b9 + a4 * b8 + a5 * b7 + a6 * b6 + a7 * b5 + a8 * b4 + a9 * b3 + a10 * b2 + a11 * b1;
    let mut s13 = a2 * b11 + a3 * b10 + a4 * b9 + a5 * b8 + a6 * b7 + a7 * b6 + a8 * b5 + a9 * b4 + a10 * b3 + a11 * b2;
    let mut s14 = a3 * b11 + a4 * b10 + a5 * b9 + a6 * b8 + a7 * b7 + a8 * b6 + a9 * b5 + a10 * b4 + a11 * b3;
    let mut s15 = a4 * b11 + a5 * b10 + a6 * b9 + a7 * b8 + a8 * b7 + a9 * b6 + a10 * b5 + a11 * b4;
    let mut s16 = a5 * b11 + a6 * b10 + a7 * b9 + a8 * b8 + a9 * b7 + a10 * b6 + a11 * b5;
    let mut s17 = a6 * b11 + a7 * b10 + a8 * b9 + a9 * b8 + a10 * b7 + a11 * b6;
    let mut s18 = a7 * b11 + a8 * b10 + a9 * b9 + a10 * b8 + a11 * b7;
    let mut s19 = a8 * b11 + a9 * b10 + a10 * b9 + a11 * b8;
    let mut s20 = a9 * b11 + a10 * b10 + a11 * b9;
    let mut s21 = a10 * b11 + a11 * b10;
    let mut s22 = a11 * b11;
    let mut s23 = 0i64;

    let carry0 = (s0 + (1 << 20)) >> 21; s1 += carry0; s0 -= carry0 * (1 << 21);
    let carry2 = (s2 + (1 << 20)) >> 21; s3 += carry2; s2 -= carry2 * (1 << 21);
    let carry4 = (s4 + (1 << 20)) >> 21; s5 += carry4; s4 -= carry4 * (1 << 21);
    let carry6 = (s6 + (1 << 20)) >> 21; s7 += carry6; s6 -= carry6 * (1 << 21);
    let carry8 = (s8 + (1 << 20)) >> 21; s9 += carry8; s8 -= carry8 * (1 << 21);
    let carry10 = (s10 + (1 << 20)) >> 21; s11 += carry10; s10 -= carry10 * (1 << 21);
    let carry12 = (s12 + (1 << 20)) >> 21; s13 += carry12; s12 -= carry12 * (1 << 21);
    let carry14 = (s14 + (1 << 20)) >> 21; s15 += carry14; s14 -= carry14 * (1 << 21);
    let carry16 = (s16 + (1 << 20)) >> 21; s17 += carry16; s16 -= carry16 * (1 << 21);
    let carry18 = (s18 + (1 << 20)) >> 21; s19 += carry18; s18 -= carry18 * (1 << 21);
    let carry20 = (s20 + (1 << 20)) >> 21; s21 += carry20; s20 -= carry20 * (1 << 21);
    let carry22 = (s22 + (1 << 20)) >> 21; s23 += carry22; s22 -= carry22 * (1 << 21);

    let carry1 = (s1 + (1 << 20)) >> 21; s2 += carry1; s1 -= carry1 * (1 << 21);
    let carry3 = (s3 + (1 << 20)) >> 21; s4 += carry3; s3 -= carry3 * (1 << 21);
    let carry5 = (s5 + (1 << 20)) >> 21; s6 += carry5; s5 -= carry5 * (1 << 21);
    let carry7 = (s7 + (1 << 20)) >> 21; s8 += carry7; s7 -= carry7 * (1 << 21);
    let carry9 = (s9 + (1 << 20)) >> 21; s10 += carry9; s9 -= carry9 * (1 << 21);
    let carry11 = (s11 + (1 << 20)) >> 21; s12 += carry11; s11 -= carry11 * (1 << 21);
    let carry13 = (s13 + (1 << 20)) >> 21; s14 += carry13; s13 -= carry13 * (1 << 21);
    let carry15 = (s15 + (1 << 20)) >> 21; s16 += carry15; s15 -= carry15 * (1 << 21);
    let carry17 = (s17 + (1 << 20)) >> 21; s18 += carry17; s17 -= carry17 * (1 << 21);
    let carry19 = (s19 + (1 << 20)) >> 21; s20 += carry19; s19 -= carry19 * (1 << 21);
    let carry21 = (s21 + (1 << 20)) >> 21; s22 += carry21; s21 -= carry21 * (1 << 21);

    *s = sc_reduce_limbs(s0, s1, s2, s3, s4, s5, s6, s7, s8, s9, s10, s11,
                         s12, s13, s14, s15, s16, s17, s18, s19, s20, s21, s22, s23);
}

/// Scalar arithmetic modulo L
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scalar(pub [u64; 4]);

pub const L: [u64; 4] = [
    0x5812631a5cf5d3ed,
    0x14def9dea2f79cd6,
    0x0000000000000000,
    0x1000000000000000,
];

/// Returns `true` if the signature scalar `S` (little-endian) passes the reference format check
/// used by RSNano: `ed25519-dalek-blake2b` 1.0.2 with feature `legacy_compatibility`
/// (`check_scalar`), which matches ed25519-donna used by the C++ node:
/// - `S` with any of the top 3 bits set (`S >= 2^253`) is rejected;
/// - any other `S` is used as-is (unreduced; `[S]B == [S mod L]B`), so `S in [L, 2^253)` is accepted.
///   See `rsnano_core::private_key::tests::regression_validate_weird_signature`.
///
/// `S >= 2^253` must be rejected, never reduced: reducing would accept malleated signatures
/// (`S + k*L`) that RSNano and the C++ node reject (consensus divergence).
#[inline]
pub fn s_scalar_accepted(s: &[u8; 32]) -> bool {
    s[31] & 0xE0 == 0
}

impl Scalar {
    pub fn from_bytes_wide(bytes: &[u8; 64]) -> Self {
        let red = sc_reduce(bytes);
        Self::from_bytes(&red)
    }

    pub fn from_bytes_wide_32(bytes: &[u8; 32]) -> Self {
        let mut wide = [0u8; 64];
        wide[..32].copy_from_slice(bytes);
        Self::from_bytes_wide(&wide)
    }

    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let mut limbs = [0u64; 4];
        for i in 0..4 {
            limbs[i] = u64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap());
        }
        Scalar(limbs)
    }

    pub fn reduce(r: &[u64; 8]) -> Self {
        let mut bytes = [0u8; 64];
        for i in 0..8 {
            bytes[i * 8..(i + 1) * 8].copy_from_slice(&r[i].to_le_bytes());
        }
        Self::from_bytes_wide(&bytes)
    }

    pub fn add(&self, other: &Self) -> Self {
        let a = self.to_bytes();
        let b = other.to_bytes();
        let mut one = [0u8; 32];
        one[0] = 1;
        let mut res = [0u8; 32];
        sc_muladd(&mut res, &a, &one, &b);
        Self::from_bytes(&res)
    }

    pub fn mul(&self, other: &Self) -> Self {
        let a = self.to_bytes();
        let b = other.to_bytes();
        let zero = [0u8; 32];
        let mut res = [0u8; 32];
        sc_muladd(&mut res, &a, &b, &zero);
        Self::from_bytes(&res)
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for i in 0..4 {
            bytes[i * 8..(i + 1) * 8].copy_from_slice(&self.0[i].to_le_bytes());
        }
        bytes
    }
}

pub fn sign(private_key: &[u8; 32], message: &[u8]) -> [u8; 64] {
    let cached = SIGN_KEY_CACHE.try_with(|cache| {
        for entry in cache.iter() {
            if entry.valid && &entry.priv_key == private_key {
                return Some((entry.pub_key, entry.s_bytes, entry.h_prefix));
            }
        }
        None
    }).flatten();

    let (public_key, s_bytes, h_prefix) = if let Some(c) = cached {
        c
    } else {
        let h = blake2b::hash64(private_key);
        let mut s = [0u8; 32];
        s.copy_from_slice(&h[..32]);
        s[0] &= 248;
        s[31] &= 63;
        s[31] |= 64;
        let pk = Point::mul_base(&s).to_bytes();
        let mut prefix = [0u8; 32];
        prefix.copy_from_slice(&h[32..64]);

        let _ = SIGN_KEY_CACHE.try_with(|cache| {
            let idx = (private_key[0] as usize) % 2;
            cache[idx] = SigningKeyCache {
                priv_key: *private_key,
                pub_key: pk,
                s_bytes: s,
                h_prefix: prefix,
                valid: true,
            };
        });
        (pk, s, prefix)
    };

    let mut hasher = blake2b::Blake2bHasher::new(64);
    hasher.update(&h_prefix);
    hasher.update(message);
    let r_hash = hasher.finalize();
    let r_bytes = sc_reduce(&r_hash);
    let r_point = Point::mul_base(&r_bytes).to_bytes();

    let mut hasher = blake2b::Blake2bHasher::new(64);
    hasher.update(&r_point);
    hasher.update(&public_key);
    hasher.update(message);
    let k_hash = hasher.finalize();
    let k_bytes = sc_reduce(&k_hash);

    let mut s_bytes_out = [0u8; 32];
    sc_muladd(&mut s_bytes_out, &k_bytes, &s_bytes, &r_bytes);

    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&r_point);
    sig[32..].copy_from_slice(&s_bytes_out);
    sig
}

    pub fn derive_public_key(private_key: &[u8; 32]) -> [u8; 32] {
    let cached = SIGN_KEY_CACHE.try_with(|cache| {
        for entry in cache.iter() {
            if entry.valid && &entry.priv_key == private_key {
                return Some(entry.pub_key);
            }
        }
        None
    }).flatten();

    if let Some(pk) = cached {
        return pk;
    }

    let h = blake2b::hash64(private_key);
    let mut s = [0u8; 32];
    s.copy_from_slice(&h[..32]);
    s[0] &= 248;
    s[31] &= 63;
    s[31] |= 64;
    let pub_key = Point::mul_base(&s).to_bytes();

    let mut prefix = [0u8; 32];
    prefix.copy_from_slice(&h[32..64]);

    let _ = SIGN_KEY_CACHE.try_with(|cache| {
        let idx = (private_key[0] as usize) % 2;
        cache[idx] = SigningKeyCache {
            priv_key: *private_key,
            pub_key,
            s_bytes: s,
            h_prefix: prefix,
            valid: true,
        };
    });

    pub_key
}

/// Computes the deterministic stealth scalar `c_i = sc_reduce(Blake2b-512("BARELY_NANO_STEALTH_V1" || scan_key || index_be))`
/// for Dynamic Invoice QR derivation.
pub fn stealth_invoice_scalar(scan_key: &[u8; 32], index: u32) -> [u8; 32] {
    let mut hasher = blake2b::Blake2bHasher::new(64);
    hasher.update(b"BARELY_NANO_STEALTH_V1");
    hasher.update(scan_key);
    hasher.update(&index.to_be_bytes());
    let wide = hasher.finalize();
    sc_reduce(&wide)
}

/// Derives the one-time stealth public key `P_i = S + c_i * B` from only the
/// Scan Key `v` (`scan_key`), the Cold Spend Public Key `S` (`spend_pub_key`), and invoice `index`.
/// Requires NO knowledge of the Master Spend Private Key.
pub fn derive_stealth_public_key(
    scan_key: &[u8; 32],
    spend_pub_key: &[u8; 32],
    index: u32,
) -> Option<[u8; 32]> {
    let s_point = Point::from_bytes(spend_pub_key)?;
    let c_i = stealth_invoice_scalar(scan_key, index);
    if !RADIX16_PRECOMP_INIT.load(core::sync::atomic::Ordering::Acquire) {
        init_radix16_precomp();
    }
    let mut res = s_point;
    for j in 0..64 {
        let nibble = ((c_i[j / 2] >> ((j % 2) * 4)) & 0x0F) as usize;
        if nibble != 0 {
            let precomp = unsafe { &RADIX16_PRECOMP[j][nibble - 1] };
            res = res.add_precomputed(precomp);
        }
    }
    Some(res.to_bytes())
}

/// Derives the one-time stealth scalar private key `p_i = (s_clamped + c_i) mod L`
/// from the Cold Master Spend Private Key `spend_priv_key`, Scan Key `scan_key`, and invoice `index`.
pub fn derive_stealth_scalar_key(
    spend_priv_key: &[u8; 32],
    scan_key: &[u8; 32],
    index: u32,
) -> [u8; 32] {
    let h = blake2b::hash64(spend_priv_key);
    let mut s_clamped = [0u8; 32];
    s_clamped.copy_from_slice(&h[..32]);
    s_clamped[0] &= 248;
    s_clamped[31] &= 63;
    s_clamped[31] |= 64;

    let s_scalar = Scalar::from_bytes_wide_32(&s_clamped);
    let c_scalar = Scalar::from_bytes(&stealth_invoice_scalar(scan_key, index));
    s_scalar.add(&c_scalar).to_bytes()
}

/// Derives the Ed25519 public key `P = scalar * B` directly from a canonical scalar mod L
/// without applying Blake2b-512 clamping.
pub fn derive_public_key_scalar(scalar_bytes: &[u8; 32]) -> [u8; 32] {
    let reduced = Scalar::from_bytes_wide_32(scalar_bytes).to_bytes();
    Point::mul_base(&reduced).to_bytes()
}

/// Signs `message` directly with a raw canonical Ed25519 scalar `scalar_bytes` (`P = scalar * B`),
/// producing a 100% standard Ed25519-Blake2b signature verifiable by `verify()`.
pub fn sign_scalar(scalar_bytes: &[u8; 32], message: &[u8]) -> [u8; 64] {
    let s_bytes = Scalar::from_bytes_wide_32(scalar_bytes).to_bytes();
    let public_key = Point::mul_base(&s_bytes).to_bytes();

    let mut prefix_hasher = blake2b::Blake2bHasher::new(32);
    prefix_hasher.update(b"BARELY_NANO_SCALAR_NONCE_V1");
    prefix_hasher.update(&s_bytes);
    let h_prefix = prefix_hasher.finalize();

    let mut hasher = blake2b::Blake2bHasher::new(64);
    hasher.update(&h_prefix[..32]);
    hasher.update(message);
    let r_hash = hasher.finalize();
    let r_bytes = sc_reduce(&r_hash);
    let r_point = Point::mul_base(&r_bytes).to_bytes();

    let mut hasher = blake2b::Blake2bHasher::new(64);
    hasher.update(&r_point);
    hasher.update(&public_key);
    hasher.update(message);
    let k_hash = hasher.finalize();
    let k_bytes = sc_reduce(&k_hash);

    let mut s_bytes_out = [0u8; 32];
    sc_muladd(&mut s_bytes_out, &k_bytes, &s_bytes, &r_bytes);

    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&r_point);
    sig[32..].copy_from_slice(&s_bytes_out);
    sig
}

pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let mut s_le = [0u8; 32];
    s_le.copy_from_slice(&signature[32..]);
    if !s_scalar_accepted(&s_le) {
        return false;
    }

    let comb = Point::get_or_create_comb(public_key);
    let neg_table = if comb.is_none() {
        match Point::get_or_create_neg_table(public_key) {
            Some(t) => Some(t),
            None => return false,
        }
    } else {
        None
    };

    let mut hasher = blake2b::Blake2bHasher::new(64);
    hasher.update(&signature[..32]); // Native R
    hasher.update(public_key); // Native A
    hasher.update(message);
    let k_hash = hasher.finalize();
    let k_bytes = sc_reduce(&k_hash);

    let sb_minus_ka = if let Some(c) = comb {
        Point::double_scalar_mul_comb(&s_le, c, &k_bytes)
    } else {
        Point::double_scalar_mul_base_and_point_with_table(&s_le, neg_table.as_ref().unwrap(), &k_bytes)
    };
    sb_minus_ka.equals_signature_r((&signature[..32]).try_into().unwrap())
}

#[repr(C, align(32))]
struct RawPrecomp4(core::mem::MaybeUninit<[[u64; 4]; 12]>);

impl RawPrecomp4 {
    #[inline]
    fn uninit() -> Self {
        Self(core::mem::MaybeUninit::uninit())
    }
}

struct Scratch51x4 {
    t0: core::mem::MaybeUninit<Fe51x4>,
    t1: core::mem::MaybeUninit<Fe51x4>,
    t2: core::mem::MaybeUninit<Fe51x4>,
    t3: core::mem::MaybeUninit<Fe51x4>,
    t4: core::mem::MaybeUninit<Fe51x4>,
    t5: core::mem::MaybeUninit<Fe51x4>,
}

impl Scratch51x4 {
    #[inline]
    fn uninit() -> Self {
        Self {
            t0: core::mem::MaybeUninit::uninit(),
            t1: core::mem::MaybeUninit::uninit(),
            t2: core::mem::MaybeUninit::uninit(),
            t3: core::mem::MaybeUninit::uninit(),
            t4: core::mem::MaybeUninit::uninit(),
            t5: core::mem::MaybeUninit::uninit(),
        }
    }
}

struct Precomp51x4 {
    ypx: Fe51x4,
    ymx: Fe51x4,
    xy2d: Fe51x4,
}

impl Precomp51x4 {
    #[inline]
    fn new_zero() -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `set_zero_raw` initializes every byte of `ypx`, `ymx`, and `xy2d`.
        unsafe {
            let ptr = out.as_mut_ptr();
            Fe51x4::set_zero_raw(core::ptr::addr_of_mut!((*ptr).ypx));
            Fe51x4::set_zero_raw(core::ptr::addr_of_mut!((*ptr).ymx));
            Fe51x4::set_zero_raw(core::ptr::addr_of_mut!((*ptr).xy2d));
            out.assume_init()
        }
    }

    /// Gathers 4 reduced `PrecomputedPoint` references into `raw` and unpacks `4x64 -> 5x51`
    /// limbs across all 4 lanes in RVV (`vsetivli zero, 4, e64, m1`), swapping `(ypx <-> ymx)`
    /// and negating `xy2d` under `neg_mask` without calling `FieldElement::reduce()`, `memset`, or `memcpy`.
    #[inline]
    fn load_from_ptrs(
        &mut self,
        ptrs: &[&PrecomputedPoint; 4],
        neg_mask: u8,
        raw: &mut RawPrecomp4,
    ) {
        let _ = &raw;
        const M51: u64 = (1u64 << 51) - 1;
        const TP0: u64 = (1u64 << 52) - 38;
        const TP14: u64 = (1u64 << 52) - 2;

        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        {
            let raw_ptr = raw.0.as_mut_ptr() as *mut u64;
            // SAFETY: `raw.0` is a `[[u64; 4]; 12]` buffer (`48` contiguous `u64`s).
            unsafe {
                for l in 0..4 {
                    let p = ptrs[l];
                    *raw_ptr.add(l) = p.yplusx.0[0];
                    *raw_ptr.add(4 + l) = p.yplusx.0[1];
                    *raw_ptr.add(8 + l) = p.yplusx.0[2];
                    *raw_ptr.add(12 + l) = p.yplusx.0[3];
                    *raw_ptr.add(16 + l) = p.yminusx.0[0];
                    *raw_ptr.add(20 + l) = p.yminusx.0[1];
                    *raw_ptr.add(24 + l) = p.yminusx.0[2];
                    *raw_ptr.add(28 + l) = p.yminusx.0[3];
                    *raw_ptr.add(32 + l) = p.xy2d.0[0];
                    *raw_ptr.add(36 + l) = p.xy2d.0[1];
                    *raw_ptr.add(40 + l) = p.xy2d.0[2];
                    *raw_ptr.add(44 + l) = p.xy2d.0[3];
                }
            }

            // SAFETY: Target enables `+v,+zvl256b` (`VLMAX >= 4` for `e64, m1`). `raw_ptr` holds
            // `12 * 32` initialized bytes and `self.{ypx, ymx, xy2d}` are valid `5 * 32`-byte
            // `Fe51x4` buffers. Every table entry was reduced `< p < 2^255` at construction time.
            unsafe {
                if neg_mask == 0 {
                    core::arch::asm!(
                        "vsetivli zero, 4, e64, m1",
                        // Unpack ypx (raw + 0..96) -> v1..v5 -> self.ypx
                        "vle64.v v26, ({r})",
                        "addi {tr}, {r}, 32",  "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 64",  "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 96",  "vle64.v v29, ({tr})",
                        "vand.vx v1, v26, {mask51}",
                        "vsrl.vx v2, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v2, v2, v30", "vand.vx v2, v2, {mask51}",
                        "vsrl.vx v3, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v3, v3, v30", "vand.vx v3, v3, {mask51}",
                        "vsrl.vi v4, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v4, v4, v30", "vand.vx v4, v4, {mask51}",
                        "vsrl.vi v5, v29, 12",     "vand.vx v5, v5, {mask51}",
                        "vse64.v v1, ({oypx})",
                        "addi {tr}, {oypx}, 32",  "vse64.v v2, ({tr})",
                        "addi {tr}, {oypx}, 64",  "vse64.v v3, ({tr})",
                        "addi {tr}, {oypx}, 96",  "vse64.v v4, ({tr})",
                        "addi {tr}, {oypx}, 128", "vse64.v v5, ({tr})",

                        // Unpack ymx (raw + 128..224) -> v1..v5 -> self.ymx
                        "addi {tr}, {r}, 128", "vle64.v v26, ({tr})",
                        "addi {tr}, {r}, 160", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 192", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 224", "vle64.v v29, ({tr})",
                        "vand.vx v1, v26, {mask51}",
                        "vsrl.vx v2, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v2, v2, v30", "vand.vx v2, v2, {mask51}",
                        "vsrl.vx v3, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v3, v3, v30", "vand.vx v3, v3, {mask51}",
                        "vsrl.vi v4, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v4, v4, v30", "vand.vx v4, v4, {mask51}",
                        "vsrl.vi v5, v29, 12",     "vand.vx v5, v5, {mask51}",
                        "vse64.v v1, ({oymx})",
                        "addi {tr}, {oymx}, 32",  "vse64.v v2, ({tr})",
                        "addi {tr}, {oymx}, 64",  "vse64.v v3, ({tr})",
                        "addi {tr}, {oymx}, 96",  "vse64.v v4, ({tr})",
                        "addi {tr}, {oymx}, 128", "vse64.v v5, ({tr})",

                        // Unpack xy2d (raw + 256..352) -> v1..v5 -> self.xy2d
                        "addi {tr}, {r}, 256", "vle64.v v26, ({tr})",
                        "addi {tr}, {r}, 288", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 320", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 352", "vle64.v v29, ({tr})",
                        "vand.vx v1, v26, {mask51}",
                        "vsrl.vx v2, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v2, v2, v30", "vand.vx v2, v2, {mask51}",
                        "vsrl.vx v3, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v3, v3, v30", "vand.vx v3, v3, {mask51}",
                        "vsrl.vi v4, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v4, v4, v30", "vand.vx v4, v4, {mask51}",
                        "vsrl.vi v5, v29, 12",     "vand.vx v5, v5, {mask51}",
                        "vse64.v v1, ({oxy})",
                        "addi {tr}, {oxy}, 32",  "vse64.v v2, ({tr})",
                        "addi {tr}, {oxy}, 64",  "vse64.v v3, ({tr})",
                        "addi {tr}, {oxy}, 96",  "vse64.v v4, ({tr})",
                        "addi {tr}, {oxy}, 128", "vse64.v v5, ({tr})",

                        r = in(reg) raw_ptr,
                        oypx = in(reg) self.ypx.0.as_mut_ptr(),
                        oymx = in(reg) self.ymx.0.as_mut_ptr(),
                        oxy = in(reg) self.xy2d.0.as_mut_ptr(),
                        mask51 = in(reg) M51,
                        sh51 = in(reg) 51usize,
                        sh38 = in(reg) 38usize,
                        sh39 = in(reg) 39usize,
                        tr = out(reg) _,
                        out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                        out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _,
                        options(nostack),
                    );
                } else {
                    core::arch::asm!(
                        "vsetivli zero, 1, e64, m1",
                        "vmv.s.x v0, {mask}",
                        "vsetivli zero, 4, e64, m1",

                        "vle64.v v26, ({r})",
                        "addi {tr}, {r}, 32",  "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 64",  "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 96",  "vle64.v v29, ({tr})",
                        "vand.vx v1, v26, {mask51}",
                        "vsrl.vx v2, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v2, v2, v30", "vand.vx v2, v2, {mask51}",
                        "vsrl.vx v3, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v3, v3, v30", "vand.vx v3, v3, {mask51}",
                        "vsrl.vi v4, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v4, v4, v30", "vand.vx v4, v4, {mask51}",
                        "vsrl.vi v5, v29, 12",     "vand.vx v5, v5, {mask51}",

                        "addi {tr}, {r}, 128", "vle64.v v26, ({tr})",
                        "addi {tr}, {r}, 160", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 192", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 224", "vle64.v v29, ({tr})",
                        "vand.vx v6, v26, {mask51}",
                        "vsrl.vx v7, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v7, v7, v30", "vand.vx v7, v7, {mask51}",
                        "vsrl.vx v8, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v8, v8, v30", "vand.vx v8, v8, {mask51}",
                        "vsrl.vi v9, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v9, v9, v30", "vand.vx v9, v9, {mask51}",
                        "vsrl.vi v10, v29, 12",    "vand.vx v10, v10, {mask51}",

                        "vmerge.vvm v16, v1, v6,  v0",
                        "vmerge.vvm v17, v2, v7,  v0",
                        "vmerge.vvm v18, v3, v8,  v0",
                        "vmerge.vvm v19, v4, v9,  v0",
                        "vmerge.vvm v20, v5, v10, v0",
                        "vmerge.vvm v6,  v6, v1,  v0",
                        "vmerge.vvm v7,  v7, v2,  v0",
                        "vmerge.vvm v8,  v8, v3,  v0",
                        "vmerge.vvm v9,  v9, v4,  v0",
                        "vmerge.vvm v10, v10, v5, v0",

                        "vse64.v v16, ({oypx})",
                        "addi {tr}, {oypx}, 32",  "vse64.v v17, ({tr})",
                        "addi {tr}, {oypx}, 64",  "vse64.v v18, ({tr})",
                        "addi {tr}, {oypx}, 96",  "vse64.v v19, ({tr})",
                        "addi {tr}, {oypx}, 128", "vse64.v v20, ({tr})",

                        "vse64.v v6, ({oymx})",
                        "addi {tr}, {oymx}, 32",  "vse64.v v7, ({tr})",
                        "addi {tr}, {oymx}, 64",  "vse64.v v8, ({tr})",
                        "addi {tr}, {oymx}, 96",  "vse64.v v9, ({tr})",
                        "addi {tr}, {oymx}, 128", "vse64.v v10, ({tr})",

                        "addi {tr}, {r}, 256", "vle64.v v26, ({tr})",
                        "addi {tr}, {r}, 288", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 320", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 352", "vle64.v v29, ({tr})",
                        "vand.vx v11, v26, {mask51}",
                        "vsrl.vx v12, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v12, v12, v30", "vand.vx v12, v12, {mask51}",
                        "vsrl.vx v13, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v13, v13, v30", "vand.vx v13, v13, {mask51}",
                        "vsrl.vi v14, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v14, v14, v30", "vand.vx v14, v14, {mask51}",
                        "vsrl.vi v15, v29, 12",     "vand.vx v15, v15, {mask51}",

                        "vrsub.vx v21, v11, {tp0}",
                        "vrsub.vx v22, v12, {tp14}",
                        "vrsub.vx v23, v13, {tp14}",
                        "vrsub.vx v24, v14, {tp14}",
                        "vrsub.vx v25, v15, {tp14}",

                        "vsrl.vx v26, v21, {sh51}",
                        "vsrl.vx v27, v22, {sh51}",
                        "vsrl.vx v28, v23, {sh51}",
                        "vsrl.vx v29, v24, {sh51}",
                        "vsrl.vx v30, v25, {sh51}",

                        "vand.vx v21, v21, {mask51}",
                        "vand.vx v22, v22, {mask51}",
                        "vand.vx v23, v23, {mask51}",
                        "vand.vx v24, v24, {mask51}",
                        "vand.vx v25, v25, {mask51}",

                        "vmul.vx v30, v30, {c19}",
                        "vadd.vv v21, v21, v30",
                        "vadd.vv v22, v22, v26",
                        "vadd.vv v23, v23, v27",
                        "vadd.vv v24, v24, v28",
                        "vadd.vv v25, v25, v29",

                        "vmerge.vvm v11, v11, v21, v0",
                        "vmerge.vvm v12, v12, v22, v0",
                        "vmerge.vvm v13, v13, v23, v0",
                        "vmerge.vvm v14, v14, v24, v0",
                        "vmerge.vvm v15, v15, v25, v0",

                        "vse64.v v11, ({oxy})",
                        "addi {tr}, {oxy}, 32",  "vse64.v v12, ({tr})",
                        "addi {tr}, {oxy}, 64",  "vse64.v v13, ({tr})",
                        "addi {tr}, {oxy}, 96",  "vse64.v v14, ({tr})",
                        "addi {tr}, {oxy}, 128", "vse64.v v15, ({tr})",

                        mask = in(reg) neg_mask as usize,
                        r = in(reg) raw_ptr,
                        oypx = in(reg) self.ypx.0.as_mut_ptr(),
                        oymx = in(reg) self.ymx.0.as_mut_ptr(),
                        oxy = in(reg) self.xy2d.0.as_mut_ptr(),
                        mask51 = in(reg) M51,
                        sh51 = in(reg) 51usize,
                        sh38 = in(reg) 38usize,
                        sh39 = in(reg) 39usize,
                        tp0 = in(reg) TP0,
                        tp14 = in(reg) TP14,
                        c19 = in(reg) 19u64,
                        tr = out(reg) _,
                        out("v0") _,
                        out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                        out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                        out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                        out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _,
                        out("v21") _, out("v22") _, out("v23") _, out("v24") _, out("v25") _,
                        out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _,
                        options(nostack),
                    );
                }
            }
            return;
        }

        #[cfg(not(all(target_arch = "riscv64", feature = "simd")))]
        {
            #[inline(always)]
            fn pack51_4(fe: &FieldElement) -> [u64; 5] {
                let (w0, w1, w2, w3) = (fe.0[0], fe.0[1], fe.0[2], fe.0[3]);
                [
                    w0 & M51,
                    ((w0 >> 51) | (w1 << 13)) & M51,
                    ((w1 >> 38) | (w2 << 26)) & M51,
                    ((w2 >> 25) | (w3 << 39)) & M51,
                    (w3 >> 12) & M51,
                ]
            }

            for l in 0..4 {
                let p = ptrs[l];
                let ypx = pack51_4(&p.yplusx);
                let ymx = pack51_4(&p.yminusx);
                let xy = pack51_4(&p.xy2d);
                if ((neg_mask >> l) & 1) == 0 {
                    for k in 0..5 {
                        self.ypx.0[k][l] = ypx[k];
                        self.ymx.0[k][l] = ymx[k];
                        self.xy2d.0[k][l] = xy[k];
                    }
                } else {
                    let d0 = TP0 - xy[0];
                    let d1 = TP14 - xy[1];
                    let d2 = TP14 - xy[2];
                    let d3 = TP14 - xy[3];
                    let d4 = TP14 - xy[4];
                    let neg_xy = [
                        (d0 & M51) + (d4 >> 51) * 19,
                        (d1 & M51) + (d0 >> 51),
                        (d2 & M51) + (d1 >> 51),
                        (d3 & M51) + (d2 >> 51),
                        (d4 & M51) + (d3 >> 51),
                    ];
                    for k in 0..5 {
                        self.ypx.0[k][l] = ymx[k];
                        self.ymx.0[k][l] = ypx[k];
                        self.xy2d.0[k][l] = neg_xy[k];
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Point51x4 {
    x: Fe51x4,
    y: Fe51x4,
    z: Fe51x4,
    t: Fe51x4,
}

#[derive(Clone, Copy)]
struct Proj51x4 {
    x: Fe51x4,
    y: Fe51x4,
    z: Fe51x4,
}

impl Proj51x4 {
    #[inline]
    fn new_identity() -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `set_zero_raw` / `set_one_raw` initialize every byte of `x`, `y`, and `z`.
        unsafe {
            let ptr = out.as_mut_ptr();
            Fe51x4::set_zero_raw(core::ptr::addr_of_mut!((*ptr).x));
            Fe51x4::set_one_raw(core::ptr::addr_of_mut!((*ptr).y));
            Fe51x4::set_one_raw(core::ptr::addr_of_mut!((*ptr).z));
            out.assume_init()
        }
    }

    #[inline]
    fn double_in_place(&mut self, s: &mut Scratch51x4) {
        // SAFETY: `s.t0..t5` and `self` are valid `Fe51x4` allocations; inputs are read before outputs are written.
        unsafe {
            let (t0, t1, t2, t3, t4, t5) = (
                s.t0.as_mut_ptr(),
                s.t1.as_mut_ptr(),
                s.t2.as_mut_ptr(),
                s.t3.as_mut_ptr(),
                s.t4.as_mut_ptr(),
                s.t5.as_mut_ptr(),
            );
            Fe51x4::square_raw(t0, &self.x);
            Fe51x4::square_raw(t1, &self.y);
            Fe51x4::square_raw(t2, &self.z);
            Fe51x4::add_raw(t2, t2, t2);
            Fe51x4::add_raw(t3, &self.x, &self.y);
            Fe51x4::square_raw(t3, t3);
            Fe51x4::add_raw(t4, t1, t0);
            Fe51x4::sub_raw(t5, t1, t0);
            Fe51x4::sub_raw(t0, t3, t4);
            Fe51x4::sub_raw(t1, t2, t5);
            Fe51x4::mul_raw(&mut self.x, t0, t1);
            Fe51x4::mul_raw(&mut self.y, t4, t5);
            Fe51x4::mul_raw(&mut self.z, t5, t1);
        }
    }

    #[inline]
    fn double_into_p3(&self, out: &mut Point51x4, s: &mut Scratch51x4) {
        // SAFETY: `s.t0..t5`, `self`, and `out` are valid disjoint `Fe51x4` allocations.
        unsafe {
            let (t0, t1, t2, t3, t4, t5) = (
                s.t0.as_mut_ptr(),
                s.t1.as_mut_ptr(),
                s.t2.as_mut_ptr(),
                s.t3.as_mut_ptr(),
                s.t4.as_mut_ptr(),
                s.t5.as_mut_ptr(),
            );
            Fe51x4::square_raw(t0, &self.x);
            Fe51x4::square_raw(t1, &self.y);
            Fe51x4::square_raw(t2, &self.z);
            Fe51x4::add_raw(t2, t2, t2);
            Fe51x4::add_raw(t3, &self.x, &self.y);
            Fe51x4::square_raw(t3, t3);
            Fe51x4::add_raw(t4, t1, t0);
            Fe51x4::sub_raw(t5, t1, t0);
            Fe51x4::sub_raw(t0, t3, t4);
            Fe51x4::sub_raw(t1, t2, t5);
            Fe51x4::mul_raw(&mut out.x, t0, t1);
            Fe51x4::mul_raw(&mut out.y, t4, t5);
            Fe51x4::mul_raw(&mut out.z, t5, t1);
            Fe51x4::mul_raw(&mut out.t, t0, t4);
        }
    }
}

impl Point51x4 {
    #[inline]
    fn new_identity() -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `set_zero_raw` / `set_one_raw` initialize every byte of `x`, `y`, `z`, and `t`.
        unsafe {
            let ptr = out.as_mut_ptr();
            Fe51x4::set_zero_raw(core::ptr::addr_of_mut!((*ptr).x));
            Fe51x4::set_one_raw(core::ptr::addr_of_mut!((*ptr).y));
            Fe51x4::set_one_raw(core::ptr::addr_of_mut!((*ptr).z));
            Fe51x4::set_zero_raw(core::ptr::addr_of_mut!((*ptr).t));
            out.assume_init()
        }
    }

    #[inline]
    fn set_identity(&mut self) {
        self.x.set_zero();
        self.y.set_one();
        self.z.set_one();
        self.t.set_zero();
    }

    #[inline]
    fn madd_in_place(&mut self, q: &Precomp51x4, s: &mut Scratch51x4) {
        // SAFETY: `s.t0..t5`, `self`, and `q` are valid `Fe51x4` allocations; inputs are read before `self` is overwritten.
        unsafe {
            let (t0, t1, t2, t3, t4, t5) = (
                s.t0.as_mut_ptr(),
                s.t1.as_mut_ptr(),
                s.t2.as_mut_ptr(),
                s.t3.as_mut_ptr(),
                s.t4.as_mut_ptr(),
                s.t5.as_mut_ptr(),
            );
            Fe51x4::add_raw(t0, &self.y, &self.x);
            Fe51x4::sub_raw(t1, &self.y, &self.x);
            Fe51x4::mul_raw(t0, t0, &q.ypx);
            Fe51x4::mul_raw(t1, t1, &q.ymx);
            Fe51x4::mul_raw(t2, &q.xy2d, &self.t);
            Fe51x4::add_raw(t3, &self.z, &self.z);
            Fe51x4::sub_raw(t4, t0, t1);
            Fe51x4::add_raw(t5, t0, t1);
            Fe51x4::add_raw(t0, t3, t2);
            Fe51x4::sub_raw(t1, t3, t2);
            Fe51x4::mul_raw(&mut self.x, t4, t1);
            Fe51x4::mul_raw(&mut self.y, t5, t0);
            Fe51x4::mul_raw(&mut self.z, t0, t1);
            Fe51x4::mul_raw(&mut self.t, t4, t5);
        }
    }

    #[inline]
    fn madd_into_p2(&self, q: &Precomp51x4, out: &mut Proj51x4, s: &mut Scratch51x4) {
        // SAFETY: `s.t0..t5`, `self`, `q`, and `out` are valid disjoint `Fe51x4` allocations.
        unsafe {
            let (t0, t1, t2, t3, t4, t5) = (
                s.t0.as_mut_ptr(),
                s.t1.as_mut_ptr(),
                s.t2.as_mut_ptr(),
                s.t3.as_mut_ptr(),
                s.t4.as_mut_ptr(),
                s.t5.as_mut_ptr(),
            );
            Fe51x4::add_raw(t0, &self.y, &self.x);
            Fe51x4::sub_raw(t1, &self.y, &self.x);
            Fe51x4::mul_raw(t0, t0, &q.ypx);
            Fe51x4::mul_raw(t1, t1, &q.ymx);
            Fe51x4::mul_raw(t2, &q.xy2d, &self.t);
            Fe51x4::add_raw(t3, &self.z, &self.z);
            Fe51x4::sub_raw(t4, t0, t1);
            Fe51x4::add_raw(t5, t0, t1);
            Fe51x4::add_raw(t0, t3, t2);
            Fe51x4::sub_raw(t1, t3, t2);
            Fe51x4::mul_raw(&mut out.x, t4, t1);
            Fe51x4::mul_raw(&mut out.y, t5, t0);
            Fe51x4::mul_raw(&mut out.z, t0, t1);
        }
    }

    #[inline]
    fn add_p3_into_p2(
        &self,
        rhs: &Self,
        d2_4: &Fe51x4,
        out: &mut Proj51x4,
        s: &mut Scratch51x4,
    ) {
        // SAFETY: `s.t0..t5`, `self`, `rhs`, `d2_4`, and `out` are valid disjoint `Fe51x4` allocations.
        unsafe {
            let (t0, t1, t2, t3, t4, t5) = (
                s.t0.as_mut_ptr(),
                s.t1.as_mut_ptr(),
                s.t2.as_mut_ptr(),
                s.t3.as_mut_ptr(),
                s.t4.as_mut_ptr(),
                s.t5.as_mut_ptr(),
            );
            Fe51x4::sub_raw(t0, &self.y, &self.x);
            Fe51x4::add_raw(t1, &self.y, &self.x);
            Fe51x4::sub_raw(t2, &rhs.y, &rhs.x);
            Fe51x4::add_raw(t3, &rhs.y, &rhs.x);

            Fe51x4::mul_raw(t0, t0, t2);
            Fe51x4::mul_raw(t1, t1, t3);
            Fe51x4::mul_raw(t2, &self.t, &rhs.t);
            Fe51x4::mul_raw(t2, t2, d2_4);
            Fe51x4::mul_raw(t3, &self.z, &rhs.z);
            Fe51x4::add_raw(t3, t3, t3);

            Fe51x4::sub_raw(t4, t1, t0);
            Fe51x4::add_raw(t5, t1, t0);
            Fe51x4::sub_raw(t0, t3, t2);
            Fe51x4::add_raw(t1, t3, t2);

            Fe51x4::mul_raw(&mut out.x, t4, t0);
            Fe51x4::mul_raw(&mut out.y, t1, t5);
            Fe51x4::mul_raw(&mut out.z, t0, t1);
        }
    }
}

/// Evaluates `[s_i]B + [k_i](-A_i)` for 4 signatures simultaneously in `Fe51x4` (`VLEN=256` X100)
/// using 16-tooth signed radix-16 combs (`12` curve doublings total across all 4 lanes).
#[allow(dead_code)]
fn double_scalar_mul_comb_batch_4(
    s_scalars: &[[u8; 32]; 4],
    combs: [&[[PrecomputedPoint; 8]; 16]; 4],
    k_scalars: &[[u8; 32]; 4],
) -> [ProjectivePoint; 4] {
    if !RADIX16_PRECOMP_INIT.load(Ordering::Acquire) {
        init_radix16_precomp();
    }

    let mut da: [[i8; 64]; 4] = core::array::from_fn(|i| signed_radix16_digits(&k_scalars[i]));
    let mut db: [[i8; 64]; 4] = core::array::from_fn(|i| signed_radix16_digits(&s_scalars[i]));

    let mut r = Proj51x4::new_identity();
    let mut p = Point51x4::new_identity();
    let mut q = Precomp51x4::new_zero();
    let mut sc = Scratch51x4::uninit();
    let mut raw = RawPrecomp4::uninit();

    for step in (0..4).rev() {
        if step == 3 {
            p.set_identity();
        } else {
            r.double_in_place(&mut sc);
            r.double_in_place(&mut sc);
            r.double_in_place(&mut sc);
            r.double_into_p3(&mut p, &mut sc);
        }

        for m in 0..16 {
            let idx = 4 * m + step;

            if idx == 63 {
                let mut any_overflow_a = false;
                let mut any_overflow_b = false;
                for l in 0..4 {
                    if da[l][63] > 8 {
                        any_overflow_a = true;
                    }
                    if db[l][63] > 8 {
                        any_overflow_b = true;
                    }
                }
                if any_overflow_a {
                    let ptrs_a: [&PrecomputedPoint; 4] = core::array::from_fn(|l| {
                        if da[l][63] > 8 {
                            da[l][63] -= 8;
                            &combs[l][15][7]
                        } else {
                            &PrecomputedPoint::IDENTITY
                        }
                    });
                    q.load_from_ptrs(&ptrs_a, 0, &mut raw);
                    p.madd_in_place(&q, &mut sc);
                }
                if any_overflow_b {
                    let ptrs_b: [&PrecomputedPoint; 4] = core::array::from_fn(|l| {
                        if db[l][63] > 8 {
                            db[l][63] -= 8;
                            // SAFETY: `RADIX16_PRECOMP` is initialized above.
                            unsafe { &RADIX16_PRECOMP[60][7] }
                        } else {
                            &PrecomputedPoint::IDENTITY
                        }
                    });
                    q.load_from_ptrs(&ptrs_b, 0, &mut raw);
                    p.madd_in_place(&q, &mut sc);
                }
            }

            let mut neg_a: u8 = 0;
            let ptrs_a: [&PrecomputedPoint; 4] = core::array::from_fn(|l| {
                let d = da[l][idx];
                if d > 0 {
                    &combs[l][m][(d as usize) - 1]
                } else if d < 0 {
                    neg_a |= 1u8 << l;
                    &combs[l][m][((-d) as usize) - 1]
                } else {
                    &PrecomputedPoint::IDENTITY
                }
            });
            q.load_from_ptrs(&ptrs_a, neg_a, &mut raw);
            p.madd_in_place(&q, &mut sc);

            let mut neg_b: u8 = 0;
            let ptrs_b: [&PrecomputedPoint; 4] = core::array::from_fn(|l| {
                let sb = db[l][idx];
                if sb > 0 {
                    // SAFETY: `RADIX16_PRECOMP` is initialized above; `4*m <= 60`, `sb-1 < 8`.
                    unsafe { &RADIX16_PRECOMP[4 * m][(sb as usize) - 1] }
                } else if sb < 0 {
                    neg_b |= 1u8 << l;
                    // SAFETY: `RADIX16_PRECOMP` is initialized above; `4*m <= 60`, `-sb-1 < 8`.
                    unsafe { &RADIX16_PRECOMP[4 * m][((-sb) as usize) - 1] }
                } else {
                    &PrecomputedPoint::IDENTITY
                }
            });
            q.load_from_ptrs(&ptrs_b, neg_b, &mut raw);

            if m == 15 {
                p.madd_into_p2(&q, &mut r, &mut sc);
            } else {
                p.madd_in_place(&q, &mut sc);
            }
        }
    }

    let xs = r.x.to_fe_array();
    let ys = r.y.to_fe_array();
    let zs = r.z.to_fe_array();
    core::array::from_fn(|i| ProjectivePoint {
        x: xs[i],
        y: ys[i],
        z: zs[i],
    })
}

/// 4-lane `VLEN=256` fallback verifier when one or more public keys miss `COMB_CACHE`.
#[allow(dead_code)]
fn double_scalar_mul_window4_batch_4(
    s_scalars: &[[u8; 32]; 4],
    tables_a: &[[PrecomputedPoint; 8]; 4],
    k_scalars: &[[u8; 32]; 4],
) -> [ProjectivePoint; 4] {
    if !RADIX16_PRECOMP_INIT.load(Ordering::Acquire) {
        init_radix16_precomp();
    }

    let mut sb_pt = Point51x4::new_identity();
    let mut ka_p2 = Proj51x4::new_identity();
    let mut ka_p3 = Point51x4::new_identity();
    let mut p = Point51x4::new_identity();
    let mut sum = Proj51x4::new_identity();
    let mut q = Precomp51x4::new_zero();
    let mut sc = Scratch51x4::uninit();
    let mut raw = RawPrecomp4::uninit();

    for j in 0..64 {
        let ptrs_b: [&PrecomputedPoint; 4] = core::array::from_fn(|l| {
            let nibble = ((s_scalars[l][j / 2] >> ((j % 2) * 4)) & 0x0f) as usize;
            if nibble > 0 {
                // SAFETY: `RADIX16_PRECOMP` is initialized; `j < 64`, `nibble - 1 < 15`.
                unsafe { &RADIX16_PRECOMP[j][nibble - 1] }
            } else {
                &PrecomputedPoint::IDENTITY
            }
        });
        q.load_from_ptrs(&ptrs_b, 0, &mut raw);
        sb_pt.madd_in_place(&q, &mut sc);
    }

    let mut da: [[i8; 64]; 4] = core::array::from_fn(|l| signed_radix16_digits(&k_scalars[l]));

    for j in (0..64).rev() {
        if j == 63 {
            p.set_identity();
        } else {
            ka_p2.double_in_place(&mut sc);
            ka_p2.double_in_place(&mut sc);
            ka_p2.double_in_place(&mut sc);
            ka_p2.double_into_p3(&mut p, &mut sc);
        }

        if j == 63 && da.iter().any(|d| d[63] > 8) {
            let over_ptrs: [&PrecomputedPoint; 4] = core::array::from_fn(|l| {
                if da[l][63] > 8 {
                    da[l][63] -= 8;
                    &tables_a[l][7]
                } else {
                    &PrecomputedPoint::IDENTITY
                }
            });
            q.load_from_ptrs(&over_ptrs, 0, &mut raw);
            p.madd_in_place(&q, &mut sc);
        }

        let mut neg_a: u8 = 0;
        let ptrs_a: [&PrecomputedPoint; 4] = core::array::from_fn(|l| {
            let d = da[l][j];
            if d > 0 {
                &tables_a[l][(d as usize) - 1]
            } else if d < 0 {
                neg_a |= 1u8 << l;
                &tables_a[l][((-d) as usize) - 1]
            } else {
                &PrecomputedPoint::IDENTITY
            }
        });
        q.load_from_ptrs(&ptrs_a, neg_a, &mut raw);

        if j == 0 {
            p.madd_in_place(&q, &mut sc);
            ka_p3 = p;
        } else {
            p.madd_into_p2(&q, &mut ka_p2, &mut sc);
        }
    }

    let d2_arr = [D_TIMES_TWO; 4];
    let d2_4 = Fe51x4::from_fe_array(&d2_arr);
    sb_pt.add_p3_into_p2(&ka_p3, &d2_4, &mut sum, &mut sc);

    let xs = sum.x.to_fe_array();
    let ys = sum.y.to_fe_array();
    let zs = sum.z.to_fe_array();
    core::array::from_fn(|i| ProjectivePoint {
        x: xs[i],
        y: ys[i],
        z: zs[i],
    })
}

pub fn verify_batch_4(
    public_keys: [&[u8; 32]; 4],
    messages: [&[u8]; 4],
    signatures: [&[u8; 64]; 4],
) -> [bool; 4] {
    let mut results = [false; 4];

    let len0 = messages[0].len();
    let all_match =
        messages[1].len() == len0 && messages[2].len() == len0 && messages[3].len() == len0;

    if all_match && len0 <= 128 {
        let mut combs: [Option<&'static [[PrecomputedPoint; 8]; 16]>; 4] = [None; 4];
        let mut fallback_tables: [Option<[PrecomputedPoint; 8]>; 4] = [None; 4];

        for i in 0..4 {
            let mut reused = false;
            for j in 0..i {
                if public_keys[i] == public_keys[j] {
                    combs[i] = combs[j];
                    fallback_tables[i] = fallback_tables[j];
                    reused = true;
                    break;
                }
            }
            if reused {
                continue;
            }
            if let Some(c) = Point::get_or_create_comb(public_keys[i]) {
                combs[i] = Some(c);
            } else if let Some(t) = Point::get_or_create_neg_table(public_keys[i]) {
                fallback_tables[i] = Some(t);
            } else {
                for k in 0..4 {
                    results[k] = verify(public_keys[k], messages[k], signatures[k]);
                }
                return results;
            }
        }

        let mut payloads = [[0u8; 64 + 128]; 4];
        for i in 0..4 {
            payloads[i][0..32].copy_from_slice(&signatures[i][..32]);
            payloads[i][32..64].copy_from_slice(public_keys[i]);
            payloads[i][64..64 + len0].copy_from_slice(messages[i]);
        }

        let payload_refs: [&[u8]; 4] = core::array::from_fn(|i| &payloads[i][..64 + len0]);
        let k_hashes = blake2b::hash64_batch_4(payload_refs);

        // On SpacemiT X100 (4-issue OoO scalar ALUs with native 64x64->128 `mul`+`mulhu`),
        // 4-limb Radix-2^64 `double_scalar_mul_comb` (16 muls/mul, in registers) beats 5-limb
        // Radix-2^51 `Fe51x4` (`98.3` vs `103.7 us/sig` measured @ `1.93 GHz`), while 4-way RVV
        // `hash64_batch_4` and 4-way Montgomery `batch_invert_4` accelerate hashing & inversion.
        let mut sb_minus_ka = [ProjectivePoint::IDENTITY; 4];
        let mut s_ok = [true; 4];
        for i in 0..4 {
            let k_bytes = sc_reduce(&k_hashes[i]);
            let mut s_le = [0u8; 32];
            s_le.copy_from_slice(&signatures[i][32..]);
            if !s_scalar_accepted(&s_le) {
                s_ok[i] = false;
                s_le = [0u8; 32];
            }
            sb_minus_ka[i] = if let Some(c) = combs[i] {
                Point::double_scalar_mul_comb(&s_le, c, &k_bytes)
            } else {
                Point::double_scalar_mul_base_and_point_with_table(
                    &s_le,
                    fallback_tables[i].as_ref().unwrap(),
                    &k_bytes,
                )
            };
        }

        let z_invs = FieldElement::batch_invert_4([
            &sb_minus_ka[0].z,
            &sb_minus_ka[1].z,
            &sb_minus_ka[2].z,
            &sb_minus_ka[3].z,
        ]);

        for i in 0..4 {
            results[i] = s_ok[i]
                && sb_minus_ka[i].to_bytes_with_z_inv(&z_invs[i]) == signatures[i][..32];
        }
    } else {
        for i in 0..4 {
            results[i] = verify(public_keys[i], messages[i], signatures[i]);
        }
    }

    results
}

#[repr(C, align(128))]
struct RawPrecomp16(core::mem::MaybeUninit<[[u64; 16]; 12]>);

impl RawPrecomp16 {
    #[inline]
    fn uninit() -> Self {
        Self(core::mem::MaybeUninit::uninit())
    }
}

struct Scratch51x16 {
    t0: core::mem::MaybeUninit<Fe51x16>,
    t1: core::mem::MaybeUninit<Fe51x16>,
    t2: core::mem::MaybeUninit<Fe51x16>,
    t3: core::mem::MaybeUninit<Fe51x16>,
    t4: core::mem::MaybeUninit<Fe51x16>,
    t5: core::mem::MaybeUninit<Fe51x16>,
}

impl Scratch51x16 {
    #[inline]
    fn uninit() -> Self {
        Self {
            t0: core::mem::MaybeUninit::uninit(),
            t1: core::mem::MaybeUninit::uninit(),
            t2: core::mem::MaybeUninit::uninit(),
            t3: core::mem::MaybeUninit::uninit(),
            t4: core::mem::MaybeUninit::uninit(),
            t5: core::mem::MaybeUninit::uninit(),
        }
    }
}

struct Precomp51x16 {
    ypx: Fe51x16,
    ymx: Fe51x16,
    xy2d: Fe51x16,
}

impl Precomp51x16 {
    #[inline]
    fn new_zero() -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `set_zero_raw` initializes every byte of `ypx`, `ymx`, and `xy2d`.
        unsafe {
            let ptr = out.as_mut_ptr();
            Fe51x16::set_zero_raw(core::ptr::addr_of_mut!((*ptr).ypx));
            Fe51x16::set_zero_raw(core::ptr::addr_of_mut!((*ptr).ymx));
            Fe51x16::set_zero_raw(core::ptr::addr_of_mut!((*ptr).xy2d));
            out.assume_init()
        }
    }

    /// Gathers 16 reduced `PrecomputedPoint` references into `raw` and unpacks `4x64 -> 5x51`
    /// limbs across all 16 lanes in RVV `VLEN=1024`, swapping `(ypx <-> ymx)` and negating `xy2d`
    /// under `neg_mask` without calling `FieldElement::reduce()`, `memset`, or `memcpy`.
    #[inline]
    fn load_from_ptrs(
        &mut self,
        ptrs: &[&PrecomputedPoint; 16],
        neg_mask: u16,
        raw: &mut RawPrecomp16,
    ) {
        let _ = &raw;
        const M51: u64 = (1u64 << 51) - 1;
        const TP0: u64 = (1u64 << 52) - 38;
        const TP14: u64 = (1u64 << 52) - 2;

        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            let raw_ptr = raw.0.as_mut_ptr() as *mut u64;
            // SAFETY: `raw.0` is a `[[u64; 16]; 12]` buffer (`192` contiguous `u64`s).
            unsafe {
                for l in 0..16 {
                    let p = ptrs[l];
                    *raw_ptr.add(l) = p.yplusx.0[0];
                    *raw_ptr.add(16 + l) = p.yplusx.0[1];
                    *raw_ptr.add(32 + l) = p.yplusx.0[2];
                    *raw_ptr.add(48 + l) = p.yplusx.0[3];
                    *raw_ptr.add(64 + l) = p.yminusx.0[0];
                    *raw_ptr.add(80 + l) = p.yminusx.0[1];
                    *raw_ptr.add(96 + l) = p.yminusx.0[2];
                    *raw_ptr.add(112 + l) = p.yminusx.0[3];
                    *raw_ptr.add(128 + l) = p.xy2d.0[0];
                    *raw_ptr.add(144 + l) = p.xy2d.0[1];
                    *raw_ptr.add(160 + l) = p.xy2d.0[2];
                    *raw_ptr.add(176 + l) = p.xy2d.0[3];
                }
            }

            // SAFETY: `has_vlen_1024()` verified `vlenb >= 128` (`VL = 16` for `e64, m1`).
            // `raw_ptr` holds `12 * 128` initialized bytes and `self.{ypx, ymx, xy2d}` are valid
            // `5 * 128`-byte `Fe51x16` buffers. Every table entry was reduced `< p < 2^255` at
            // construction time so `w3 >> 12 < 2^51`.
            unsafe {
                if neg_mask == 0 {
                    core::arch::asm!(
                        "vsetivli zero, 16, e64, m1",
                        // Unpack ypx (raw + 0..384) -> v1..v5 -> self.ypx
                        "vle64.v v26, ({r})",
                        "addi {tr}, {r}, 128", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 256", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 384", "vle64.v v29, ({tr})",
                        "vand.vx v1, v26, {mask51}",
                        "vsrl.vx v2, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v2, v2, v30", "vand.vx v2, v2, {mask51}",
                        "vsrl.vx v3, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v3, v3, v30", "vand.vx v3, v3, {mask51}",
                        "vsrl.vi v4, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v4, v4, v30", "vand.vx v4, v4, {mask51}",
                        "vsrl.vi v5, v29, 12",     "vand.vx v5, v5, {mask51}",
                        "vse64.v v1, ({oypx})",
                        "addi {tr}, {oypx}, 128", "vse64.v v2, ({tr})",
                        "addi {tr}, {oypx}, 256", "vse64.v v3, ({tr})",
                        "addi {tr}, {oypx}, 384", "vse64.v v4, ({tr})",
                        "addi {tr}, {oypx}, 512", "vse64.v v5, ({tr})",

                        // Unpack ymx (raw + 512..896) -> v1..v5 -> self.ymx
                        "addi {tr}, {r}, 512", "vle64.v v26, ({tr})",
                        "addi {tr}, {r}, 640", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 768", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 896", "vle64.v v29, ({tr})",
                        "vand.vx v1, v26, {mask51}",
                        "vsrl.vx v2, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v2, v2, v30", "vand.vx v2, v2, {mask51}",
                        "vsrl.vx v3, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v3, v3, v30", "vand.vx v3, v3, {mask51}",
                        "vsrl.vi v4, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v4, v4, v30", "vand.vx v4, v4, {mask51}",
                        "vsrl.vi v5, v29, 12",     "vand.vx v5, v5, {mask51}",
                        "vse64.v v1, ({oymx})",
                        "addi {tr}, {oymx}, 128", "vse64.v v2, ({tr})",
                        "addi {tr}, {oymx}, 256", "vse64.v v3, ({tr})",
                        "addi {tr}, {oymx}, 384", "vse64.v v4, ({tr})",
                        "addi {tr}, {oymx}, 512", "vse64.v v5, ({tr})",

                        // Unpack xy2d (raw + 1024..1408) -> v1..v5 -> self.xy2d
                        "addi {tr}, {r}, 1024", "vle64.v v26, ({tr})",
                        "addi {tr}, {r}, 1152", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 1280", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 1408", "vle64.v v29, ({tr})",
                        "vand.vx v1, v26, {mask51}",
                        "vsrl.vx v2, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v2, v2, v30", "vand.vx v2, v2, {mask51}",
                        "vsrl.vx v3, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v3, v3, v30", "vand.vx v3, v3, {mask51}",
                        "vsrl.vi v4, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v4, v4, v30", "vand.vx v4, v4, {mask51}",
                        "vsrl.vi v5, v29, 12",     "vand.vx v5, v5, {mask51}",
                        "vse64.v v1, ({oxy})",
                        "addi {tr}, {oxy}, 128", "vse64.v v2, ({tr})",
                        "addi {tr}, {oxy}, 256", "vse64.v v3, ({tr})",
                        "addi {tr}, {oxy}, 384", "vse64.v v4, ({tr})",
                        "addi {tr}, {oxy}, 512", "vse64.v v5, ({tr})",

                        r = in(reg) raw_ptr,
                        oypx = in(reg) self.ypx.0.as_mut_ptr(),
                        oymx = in(reg) self.ymx.0.as_mut_ptr(),
                        oxy = in(reg) self.xy2d.0.as_mut_ptr(),
                        mask51 = in(reg) M51,
                        sh51 = in(reg) 51usize,
                        sh38 = in(reg) 38usize,
                        sh39 = in(reg) 39usize,
                        tr = out(reg) _,
                        out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                        out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _,
                        options(nostack),
                    );
                } else {
                    core::arch::asm!(
                        "vsetivli zero, 1, e64, m1",
                        "vmv.s.x v0, {mask}",
                        "vsetivli zero, 16, e64, m1",

                        // Unpack ypx -> v1..v5
                        "vle64.v v26, ({r})",
                        "addi {tr}, {r}, 128", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 256", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 384", "vle64.v v29, ({tr})",
                        "vand.vx v1, v26, {mask51}",
                        "vsrl.vx v2, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v2, v2, v30", "vand.vx v2, v2, {mask51}",
                        "vsrl.vx v3, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v3, v3, v30", "vand.vx v3, v3, {mask51}",
                        "vsrl.vi v4, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v4, v4, v30", "vand.vx v4, v4, {mask51}",
                        "vsrl.vi v5, v29, 12",     "vand.vx v5, v5, {mask51}",

                        // Unpack ymx -> v6..v10
                        "addi {tr}, {r}, 512", "vle64.v v26, ({tr})",
                        "addi {tr}, {r}, 640", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 768", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 896", "vle64.v v29, ({tr})",
                        "vand.vx v6, v26, {mask51}",
                        "vsrl.vx v7, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v7, v7, v30", "vand.vx v7, v7, {mask51}",
                        "vsrl.vx v8, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v8, v8, v30", "vand.vx v8, v8, {mask51}",
                        "vsrl.vi v9, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v9, v9, v30", "vand.vx v9, v9, {mask51}",
                        "vsrl.vi v10, v29, 12",    "vand.vx v10, v10, {mask51}",

                        // Conditional swap under v0 (v0 ? ymx : ypx -> self.ypx; v0 ? ypx : ymx -> self.ymx)
                        "vmerge.vvm v16, v1, v6,  v0",
                        "vmerge.vvm v17, v2, v7,  v0",
                        "vmerge.vvm v18, v3, v8,  v0",
                        "vmerge.vvm v19, v4, v9,  v0",
                        "vmerge.vvm v20, v5, v10, v0",
                        "vmerge.vvm v6,  v6, v1,  v0",
                        "vmerge.vvm v7,  v7, v2,  v0",
                        "vmerge.vvm v8,  v8, v3,  v0",
                        "vmerge.vvm v9,  v9, v4,  v0",
                        "vmerge.vvm v10, v10, v5, v0",

                        "vse64.v v16, ({oypx})",
                        "addi {tr}, {oypx}, 128", "vse64.v v17, ({tr})",
                        "addi {tr}, {oypx}, 256", "vse64.v v18, ({tr})",
                        "addi {tr}, {oypx}, 384", "vse64.v v19, ({tr})",
                        "addi {tr}, {oypx}, 512", "vse64.v v20, ({tr})",

                        "vse64.v v6, ({oymx})",
                        "addi {tr}, {oymx}, 128", "vse64.v v7, ({tr})",
                        "addi {tr}, {oymx}, 256", "vse64.v v8, ({tr})",
                        "addi {tr}, {oymx}, 384", "vse64.v v9, ({tr})",
                        "addi {tr}, {oymx}, 512", "vse64.v v10, ({tr})",

                        // Unpack xy2d -> v11..v15, compute neg_xy -> v21..v25, merge under v0 -> self.xy2d
                        "addi {tr}, {r}, 1024", "vle64.v v26, ({tr})",
                        "addi {tr}, {r}, 1152", "vle64.v v27, ({tr})",
                        "addi {tr}, {r}, 1280", "vle64.v v28, ({tr})",
                        "addi {tr}, {r}, 1408", "vle64.v v29, ({tr})",
                        "vand.vx v11, v26, {mask51}",
                        "vsrl.vx v12, v26, {sh51}", "vsll.vi v30, v27, 13", "vor.vv v12, v12, v30", "vand.vx v12, v12, {mask51}",
                        "vsrl.vx v13, v27, {sh38}", "vsll.vi v30, v28, 26", "vor.vv v13, v13, v30", "vand.vx v13, v13, {mask51}",
                        "vsrl.vi v14, v28, 25",     "vsll.vx v30, v29, {sh39}", "vor.vv v14, v14, v30", "vand.vx v14, v14, {mask51}",
                        "vsrl.vi v15, v29, 12",     "vand.vx v15, v15, {mask51}",

                        "vrsub.vx v21, v11, {tp0}",
                        "vrsub.vx v22, v12, {tp14}",
                        "vrsub.vx v23, v13, {tp14}",
                        "vrsub.vx v24, v14, {tp14}",
                        "vrsub.vx v25, v15, {tp14}",

                        "vsrl.vx v26, v21, {sh51}",
                        "vsrl.vx v27, v22, {sh51}",
                        "vsrl.vx v28, v23, {sh51}",
                        "vsrl.vx v29, v24, {sh51}",
                        "vsrl.vx v30, v25, {sh51}",

                        "vand.vx v21, v21, {mask51}",
                        "vand.vx v22, v22, {mask51}",
                        "vand.vx v23, v23, {mask51}",
                        "vand.vx v24, v24, {mask51}",
                        "vand.vx v25, v25, {mask51}",

                        "vmul.vx v30, v30, {c19}",
                        "vadd.vv v21, v21, v30",
                        "vadd.vv v22, v22, v26",
                        "vadd.vv v23, v23, v27",
                        "vadd.vv v24, v24, v28",
                        "vadd.vv v25, v25, v29",

                        "vmerge.vvm v11, v11, v21, v0",
                        "vmerge.vvm v12, v12, v22, v0",
                        "vmerge.vvm v13, v13, v23, v0",
                        "vmerge.vvm v14, v14, v24, v0",
                        "vmerge.vvm v15, v15, v25, v0",

                        "vse64.v v11, ({oxy})",
                        "addi {tr}, {oxy}, 128", "vse64.v v12, ({tr})",
                        "addi {tr}, {oxy}, 256", "vse64.v v13, ({tr})",
                        "addi {tr}, {oxy}, 384", "vse64.v v14, ({tr})",
                        "addi {tr}, {oxy}, 512", "vse64.v v15, ({tr})",

                        mask = in(reg) neg_mask as usize,
                        r = in(reg) raw_ptr,
                        oypx = in(reg) self.ypx.0.as_mut_ptr(),
                        oymx = in(reg) self.ymx.0.as_mut_ptr(),
                        oxy = in(reg) self.xy2d.0.as_mut_ptr(),
                        mask51 = in(reg) M51,
                        sh51 = in(reg) 51usize,
                        sh38 = in(reg) 38usize,
                        sh39 = in(reg) 39usize,
                        tp0 = in(reg) TP0,
                        tp14 = in(reg) TP14,
                        c19 = in(reg) 19u64,
                        tr = out(reg) _,
                        out("v0") _,
                        out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                        out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                        out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                        out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _,
                        out("v21") _, out("v22") _, out("v23") _, out("v24") _, out("v25") _,
                        out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _,
                        options(nostack),
                    );
                }
            }
            return;
        }

        // Exact scalar fallback (host unit tests and non-VLEN=1024 targets).
        #[inline(always)]
        fn pack51(fe: &FieldElement) -> [u64; 5] {
            let (w0, w1, w2, w3) = (fe.0[0], fe.0[1], fe.0[2], fe.0[3]);
            [
                w0 & M51,
                ((w0 >> 51) | (w1 << 13)) & M51,
                ((w1 >> 38) | (w2 << 26)) & M51,
                ((w2 >> 25) | (w3 << 39)) & M51,
                (w3 >> 12) & M51,
            ]
        }

        for l in 0..16 {
            let p = ptrs[l];
            let ypx = pack51(&p.yplusx);
            let ymx = pack51(&p.yminusx);
            let xy = pack51(&p.xy2d);
            if ((neg_mask >> l) & 1) == 0 {
                for k in 0..5 {
                    self.ypx.0[k][l] = ypx[k];
                    self.ymx.0[k][l] = ymx[k];
                    self.xy2d.0[k][l] = xy[k];
                }
            } else {
                let d0 = TP0 - xy[0];
                let d1 = TP14 - xy[1];
                let d2 = TP14 - xy[2];
                let d3 = TP14 - xy[3];
                let d4 = TP14 - xy[4];
                let neg_xy = [
                    (d0 & M51) + (d4 >> 51) * 19,
                    (d1 & M51) + (d0 >> 51),
                    (d2 & M51) + (d1 >> 51),
                    (d3 & M51) + (d2 >> 51),
                    (d4 & M51) + (d3 >> 51),
                ];
                for k in 0..5 {
                    self.ypx.0[k][l] = ymx[k];
                    self.ymx.0[k][l] = ypx[k];
                    self.xy2d.0[k][l] = neg_xy[k];
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Point51x16 {
    x: Fe51x16,
    y: Fe51x16,
    z: Fe51x16,
    t: Fe51x16,
}

#[derive(Clone, Copy)]
struct Proj51x16 {
    x: Fe51x16,
    y: Fe51x16,
    z: Fe51x16,
}

impl Proj51x16 {
    #[inline]
    fn new_identity() -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `set_zero_raw` / `set_one_raw` initialize every byte of `x`, `y`, and `z`.
        unsafe {
            let ptr = out.as_mut_ptr();
            Fe51x16::set_zero_raw(core::ptr::addr_of_mut!((*ptr).x));
            Fe51x16::set_one_raw(core::ptr::addr_of_mut!((*ptr).y));
            Fe51x16::set_one_raw(core::ptr::addr_of_mut!((*ptr).z));
            out.assume_init()
        }
    }

    /// 16-lane in-place `ProjectivePoint::double -> ProjectivePoint` (`4S + 3M`, zero `memset`/`memcpy`).
    #[inline]
    fn double_in_place(&mut self, s: &mut Scratch51x16) {
        // SAFETY: `s.t0..t4` are valid aligned `Fe51x16` allocations; each temporary is written
        // via `*_raw` before being read, and `self.{x,y,z}` are consumed before being overwritten.
        unsafe {
            let (t0, t1, t2, t3, t4) = (
                s.t0.as_mut_ptr(),
                s.t1.as_mut_ptr(),
                s.t2.as_mut_ptr(),
                s.t3.as_mut_ptr(),
                s.t4.as_mut_ptr(),
            );
            Fe51x16::square_raw(t0, &self.x);
            Fe51x16::square_raw(t1, &self.y);
            Fe51x16::square_raw(t2, &self.z);
            Fe51x16::add_raw(t3, &self.x, &self.y);
            Fe51x16::square_raw(t3, t3);
            Fe51x16::double_post_raw(
                &mut self.x,
                &mut self.y,
                &mut self.z,
                None,
                t0,
                t1,
                t2,
                t3,
                t4,
            );
        }
    }

    /// 16-lane `ProjectivePoint::double -> Extended Point51x16` (`4S + 4M`, zero `memset`/`memcpy`).
    #[inline]
    fn double_into_p3(&self, out: &mut Point51x16, s: &mut Scratch51x16) {
        // SAFETY: `s.t0..t4`, `self`, and `out` are valid disjoint `Fe51x16` allocations.
        unsafe {
            let (t0, t1, t2, t3, t4) = (
                s.t0.as_mut_ptr(),
                s.t1.as_mut_ptr(),
                s.t2.as_mut_ptr(),
                s.t3.as_mut_ptr(),
                s.t4.as_mut_ptr(),
            );
            Fe51x16::square_raw(t0, &self.x);
            Fe51x16::square_raw(t1, &self.y);
            Fe51x16::square_raw(t2, &self.z);
            Fe51x16::add_raw(t3, &self.x, &self.y);
            Fe51x16::square_raw(t3, t3);
            Fe51x16::double_post_raw(
                &mut out.x,
                &mut out.y,
                &mut out.z,
                Some(&mut out.t),
                t0,
                t1,
                t2,
                t3,
                t4,
            );
        }
    }
}

impl Point51x16 {
    #[inline]
    fn new_identity() -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `set_zero_raw` / `set_one_raw` initialize every byte of `x`, `y`, `z`, and `t`.
        unsafe {
            let ptr = out.as_mut_ptr();
            Fe51x16::set_zero_raw(core::ptr::addr_of_mut!((*ptr).x));
            Fe51x16::set_one_raw(core::ptr::addr_of_mut!((*ptr).y));
            Fe51x16::set_one_raw(core::ptr::addr_of_mut!((*ptr).z));
            Fe51x16::set_zero_raw(core::ptr::addr_of_mut!((*ptr).t));
            out.assume_init()
        }
    }

    #[inline]
    fn set_identity(&mut self) {
        self.x.set_zero();
        self.y.set_one();
        self.z.set_one();
        self.t.set_zero();
    }

    /// Complete, strongly unified 16-lane in-place `P3 + Precomp -> P3` (`7M`, zero `memset`/`memcpy`).
    /// Adding `PrecomputedPoint::IDENTITY (1, 1, 0)` scales `(X : Y : Z : T)` by `4Z != 0`,
    /// preserving projective equivalence cleanly for `digit == 0` lanes.
    #[inline]
    fn madd_in_place(&mut self, q: &Precomp51x16, s: &mut Scratch51x16) {
        // SAFETY: `s.t4..t5`, `self`, and `q` are valid `Fe51x16` allocations; `madd_pre_raw` reads
        // `self.{y,x}` into `t4..t5`, and `madd_post_p3_raw` consumes `self.{t,z}` before writing `self`.
        unsafe {
            let (t4, t5) = (s.t4.as_mut_ptr(), s.t5.as_mut_ptr());
            Fe51x16::madd_pre_raw(t4, t5, &self.y, &self.x, &q.ypx, &q.ymx);
            Fe51x16::madd_post_p3_raw(
                &mut self.x,
                &mut self.y,
                &mut self.z,
                &mut self.t,
                &self.t,
                &self.z,
                &q.xy2d,
                t4,
                t5,
            );
        }
    }

    /// Complete 16-lane `P3 + Precomp -> P2` (`6M`, skipping `t` on final step of a tooth).
    #[inline]
    fn madd_into_p2(&self, q: &Precomp51x16, out: &mut Proj51x16, s: &mut Scratch51x16) {
        // SAFETY: `s.t4..t5`, `self`, `q`, and `out` are valid disjoint `Fe51x16` allocations.
        unsafe {
            let (t4, t5) = (s.t4.as_mut_ptr(), s.t5.as_mut_ptr());
            Fe51x16::madd_pre_raw(t4, t5, &self.y, &self.x, &q.ypx, &q.ymx);
            Fe51x16::madd_post_p2_raw(
                &mut out.x,
                &mut out.y,
                &mut out.z,
                &self.t,
                &self.z,
                &q.xy2d,
                t4,
                t5,
            );
        }
    }

    /// Complete 16-lane `P3 + P3 -> P2` (`8M`).
    #[inline]
    fn add_p3_into_p2(
        &self,
        rhs: &Self,
        d2_16: &Fe51x16,
        out: &mut Proj51x16,
        s: &mut Scratch51x16,
    ) {
        // SAFETY: `s.t0..t5`, `self`, `rhs`, `d2_16`, and `out` are valid disjoint `Fe51x16` allocations.
        unsafe {
            let (t0, t1, t2, t3, t4, t5) = (
                s.t0.as_mut_ptr(),
                s.t1.as_mut_ptr(),
                s.t2.as_mut_ptr(),
                s.t3.as_mut_ptr(),
                s.t4.as_mut_ptr(),
                s.t5.as_mut_ptr(),
            );
            Fe51x16::sub_raw(t0, &self.y, &self.x); // y1 - x1
            Fe51x16::add_raw(t1, &self.y, &self.x); // y1 + x1
            Fe51x16::sub_raw(t2, &rhs.y, &rhs.x); // y2 - x2
            Fe51x16::add_raw(t3, &rhs.y, &rhs.x); // y2 + x2

            Fe51x16::mul_raw(t0, t0, t2); // a
            Fe51x16::mul_raw(t1, t1, t3); // b
            Fe51x16::mul_raw(t2, &self.t, &rhs.t);
            Fe51x16::mul_raw(t2, t2, d2_16); // c
            Fe51x16::mul_raw(t3, &self.z, &rhs.z);
            Fe51x16::add_raw(t3, t3, t3); // d = 2*z1*z2

            Fe51x16::sub_raw(t4, t1, t0); // e = b - a
            Fe51x16::add_raw(t5, t1, t0); // h = b + a
            Fe51x16::sub_raw(t0, t3, t2); // f = d - c
            Fe51x16::add_raw(t1, t3, t2); // g = d + c

            Fe51x16::mul_raw(&mut out.x, t4, t0); // e * f
            Fe51x16::mul_raw(&mut out.y, t1, t5); // g * h
            Fe51x16::mul_raw(&mut out.z, t0, t1); // f * g
        }
    }
}

#[inline]
fn signed_radix16_digits(scalar: &[u8; 32]) -> [i8; 64] {
    let mut d = [0i8; 64];
    for i in 0..32 {
        d[2 * i] = (scalar[i] & 0x0f) as i8;
        d[2 * i + 1] = (scalar[i] >> 4) as i8;
    }
    let mut carry = 0i8;
    for i in 0..63 {
        let v = d[i] + carry;
        carry = (v + 8) >> 4;
        d[i] = v - (carry << 4);
    }
    d[63] += carry;
    d
}

/// 16-lane lockstep `sc_reduce` (`Blake2b-512 mod L`) for `verify_batch_16`.
#[inline]
fn sc_reduce_batch_16(hashes: &[[u8; 64]; 16]) -> [[u8; 32]; 16] {
    core::array::from_fn(|i| sc_reduce(&hashes[i]))
}

/// Evaluates `[s_i]B + [k_i](-A_i)` for 16 signatures simultaneously in `Fe51x16` (`VLEN=1024`)
/// using 16-tooth signed radix-16 combs (`12` curve doublings total across all 16 lanes).
fn double_scalar_mul_comb_batch_16(
    s_scalars: &[[u8; 32]; 16],
    combs: [&[[PrecomputedPoint; 8]; 16]; 16],
    k_scalars: &[[u8; 32]; 16],
) -> [ProjectivePoint; 16] {
    if !RADIX16_PRECOMP_INIT.load(Ordering::Acquire) {
        init_radix16_precomp();
    }

    let mut da: [[i8; 64]; 16] = core::array::from_fn(|i| signed_radix16_digits(&k_scalars[i]));
    let mut db: [[i8; 64]; 16] = core::array::from_fn(|i| signed_radix16_digits(&s_scalars[i]));

    let mut r = Proj51x16::new_identity();
    let mut p = Point51x16::new_identity();
    let mut q = Precomp51x16::new_zero();
    let mut sc = Scratch51x16::uninit();
    let mut raw = RawPrecomp16::uninit();

    for step in (0..4).rev() {
        if step == 3 {
            p.set_identity();
        } else {
            r.double_in_place(&mut sc);
            r.double_in_place(&mut sc);
            r.double_in_place(&mut sc);
            r.double_into_p3(&mut p, &mut sc);
        }

        for m in 0..16 {
            let idx = 4 * m + step;

            if idx == 63 {
                let mut any_overflow_a = false;
                let mut any_overflow_b = false;
                for l in 0..16 {
                    if da[l][63] > 8 {
                        any_overflow_a = true;
                    }
                    if db[l][63] > 8 {
                        any_overflow_b = true;
                    }
                }
                if any_overflow_a {
                    let ptrs_a: [&PrecomputedPoint; 16] = core::array::from_fn(|l| {
                        if da[l][63] > 8 {
                            da[l][63] -= 8;
                            &combs[l][15][7]
                        } else {
                            &PrecomputedPoint::IDENTITY
                        }
                    });
                    q.load_from_ptrs(&ptrs_a, 0, &mut raw);
                    p.madd_in_place(&q, &mut sc);
                }
                if any_overflow_b {
                    let ptrs_b: [&PrecomputedPoint; 16] = core::array::from_fn(|l| {
                        if db[l][63] > 8 {
                            db[l][63] -= 8;
                            // SAFETY: `RADIX16_PRECOMP` is initialized above.
                            unsafe { &RADIX16_PRECOMP[60][7] }
                        } else {
                            &PrecomputedPoint::IDENTITY
                        }
                    });
                    q.load_from_ptrs(&ptrs_b, 0, &mut raw);
                    p.madd_in_place(&q, &mut sc);
                }
            }

            #[cfg(target_arch = "riscv64")]
            if m + 1 < 16 {
                let next_idx = 4 * (m + 1) + step;
                if next_idx < 63 {
                    for l in 0..16 {
                        let nd = da[l][next_idx];
                        if nd != 0 {
                            let p_next = &combs[l][m + 1][(nd.unsigned_abs() as usize) - 1]
                                as *const PrecomputedPoint as *const u8;
                            // SAFETY: `ori zero, rs1, 1` is RISC-V Zicbop `prefetch.r 0(rs1)`
                            // writing to `x0` with no architectural side effects; `p_next..p_next+96`
                            // lies within `combs[l][m + 1]`.
                            unsafe {
                                core::arch::asm!("ori zero, {0}, 1", in(reg) p_next, options(nostack, preserves_flags));
                                core::arch::asm!("ori zero, {0}, 1", in(reg) p_next.add(64), options(nostack, preserves_flags));
                            }
                        }
                    }
                }
            }

            let mut neg_a: u16 = 0;
            let mut any_nonzero_a = false;
            let ptrs_a: [&PrecomputedPoint; 16] = core::array::from_fn(|l| {
                let d = da[l][idx];
                if d > 0 {
                    any_nonzero_a = true;
                    &combs[l][m][(d as usize) - 1]
                } else if d < 0 {
                    any_nonzero_a = true;
                    neg_a |= 1u16 << l;
                    &combs[l][m][((-d) as usize) - 1]
                } else {
                    &PrecomputedPoint::IDENTITY
                }
            });
            if any_nonzero_a {
                q.load_from_ptrs(&ptrs_a, neg_a, &mut raw);
                p.madd_in_place(&q, &mut sc);
            }

            let mut neg_b: u16 = 0;
            let mut any_nonzero_b = false;
            let ptrs_b: [&PrecomputedPoint; 16] = core::array::from_fn(|l| {
                let sb = db[l][idx];
                if sb > 0 {
                    any_nonzero_b = true;
                    // SAFETY: `RADIX16_PRECOMP` is initialized above; `4*m <= 60`, `sb-1 < 8`.
                    unsafe { &RADIX16_PRECOMP[4 * m][(sb as usize) - 1] }
                } else if sb < 0 {
                    any_nonzero_b = true;
                    neg_b |= 1u16 << l;
                    // SAFETY: `RADIX16_PRECOMP` is initialized above; `4*m <= 60`, `-sb-1 < 8`.
                    unsafe { &RADIX16_PRECOMP[4 * m][((-sb) as usize) - 1] }
                } else {
                    &PrecomputedPoint::IDENTITY
                }
            });

            if m == 15 {
                q.load_from_ptrs(&ptrs_b, neg_b, &mut raw);
                p.madd_into_p2(&q, &mut r, &mut sc);
            } else if any_nonzero_b {
                q.load_from_ptrs(&ptrs_b, neg_b, &mut raw);
                p.madd_in_place(&q, &mut sc);
            }
        }
    }

    let xs = r.x.to_fe_array();
    let ys = r.y.to_fe_array();
    let zs = r.z.to_fe_array();
    core::array::from_fn(|i| ProjectivePoint {
        x: xs[i],
        y: ys[i],
        z: zs[i],
    })
}

/// Builds `[1..=8] * (-A)` in affine `PrecomputedPoint` coordinates using a single 8-way batch inversion.
fn build_radix16_neg_table(pt: &Point) -> [PrecomputedPoint; 8] {
    let p1 = pt.neg();
    let p2 = p1.double();
    let p3 = p2.add(&p1);
    let p4 = p2.double();
    let p5 = p4.add(&p1);
    let p6 = p3.double();
    let p7 = p6.add(&p1);
    let p8 = p4.double();
    let proj = [p1, p2, p3, p4, p5, p6, p7, p8];
    let z_invs = FieldElement::batch_invert_8([
        &proj[0].z, &proj[1].z, &proj[2].z, &proj[3].z,
        &proj[4].z, &proj[5].z, &proj[6].z, &proj[7].z,
    ]);
    core::array::from_fn(|i| {
        let ax = proj[i].x.mul(&z_invs[i]);
        let ay = proj[i].y.mul(&z_invs[i]);
        PrecomputedPoint {
            yplusx: ay.add(&ax).reduce(),
            yminusx: ay.sub(&ax).reduce(),
            xy2d: ax.mul(&ay).mul(&D_TIMES_TWO).reduce(),
        }
    })
}

/// 16-lane `VLEN=1024` fallback verifier when one or more public keys miss the 256-slot `COMB_CACHE`:
/// evaluates `[s_i]B` with zero doublings via `RADIX16_PRECOMP` and `[k_i](-A_i)` via signed radix-16
/// across all 16 lanes simultaneously in `Fe51x16`.
fn double_scalar_mul_window4_batch_16(
    s_scalars: &[[u8; 32]; 16],
    tables_a: &[[PrecomputedPoint; 8]; 16],
    k_scalars: &[[u8; 32]; 16],
) -> [ProjectivePoint; 16] {
    if !RADIX16_PRECOMP_INIT.load(Ordering::Acquire) {
        init_radix16_precomp();
    }

    let mut sb_pt = Point51x16::new_identity();
    let mut ka_p2 = Proj51x16::new_identity();
    let mut ka_p3 = Point51x16::new_identity();
    let mut p = Point51x16::new_identity();
    let mut sum = Proj51x16::new_identity();
    let mut q = Precomp51x16::new_zero();
    let mut sc = Scratch51x16::uninit();
    let mut raw = RawPrecomp16::uninit();

    // 1. Evaluate [s_i] * B across all 16 lanes using unsigned 4-bit nibbles of s_i (0 doublings!).
    for j in 0..64 {
        let ptrs_b: [&PrecomputedPoint; 16] = core::array::from_fn(|l| {
            let nibble = ((s_scalars[l][j / 2] >> ((j % 2) * 4)) & 0x0f) as usize;
            if nibble > 0 {
                // SAFETY: `RADIX16_PRECOMP` is initialized; `j < 64`, `nibble - 1 < 15`.
                unsafe { &RADIX16_PRECOMP[j][nibble - 1] }
            } else {
                &PrecomputedPoint::IDENTITY
            }
        });
        q.load_from_ptrs(&ptrs_b, 0, &mut raw);
        sb_pt.madd_in_place(&q, &mut sc);
    }

    // 2. Evaluate [k_i] * (-A_i) across all 16 lanes using signed radix-16 digits.
    let mut da: [[i8; 64]; 16] = core::array::from_fn(|l| signed_radix16_digits(&k_scalars[l]));

    for j in (0..64).rev() {
        if j == 63 {
            p.set_identity();
        } else {
            ka_p2.double_in_place(&mut sc);
            ka_p2.double_in_place(&mut sc);
            ka_p2.double_in_place(&mut sc);
            ka_p2.double_into_p3(&mut p, &mut sc);
        }

        if j == 63 && da.iter().any(|d| d[63] > 8) {
            let over_ptrs: [&PrecomputedPoint; 16] = core::array::from_fn(|l| {
                if da[l][63] > 8 {
                    da[l][63] -= 8;
                    &tables_a[l][7]
                } else {
                    &PrecomputedPoint::IDENTITY
                }
            });
            q.load_from_ptrs(&over_ptrs, 0, &mut raw);
            p.madd_in_place(&q, &mut sc);
        }

        let mut neg_a: u16 = 0;
        let ptrs_a: [&PrecomputedPoint; 16] = core::array::from_fn(|l| {
            let d = da[l][j];
            if d > 0 {
                &tables_a[l][(d as usize) - 1]
            } else if d < 0 {
                neg_a |= 1u16 << l;
                &tables_a[l][((-d) as usize) - 1]
            } else {
                &PrecomputedPoint::IDENTITY
            }
        });
        q.load_from_ptrs(&ptrs_a, neg_a, &mut raw);

        if j == 0 {
            p.madd_in_place(&q, &mut sc);
            ka_p3 = p;
        } else {
            p.madd_into_p2(&q, &mut ka_p2, &mut sc);
        }
    }

    let d2_arr = [D_TIMES_TWO; 16];
    let d2_16 = Fe51x16::from_fe_array(&d2_arr);
    sb_pt.add_p3_into_p2(&ka_p3, &d2_16, &mut sum, &mut sc);

    let xs = sum.x.to_fe_array();
    let ys = sum.y.to_fe_array();
    let zs = sum.z.to_fe_array();
    core::array::from_fn(|i| ProjectivePoint {
        x: xs[i],
        y: ys[i],
        z: zs[i],
    })
}

/// 16-way batched Ed25519 signature verification designed for SpacemiT K3 Cluster 2 & 3
/// A100 cores (`VLEN=1024`), executing 16-lane `VLEN=1024` `Blake2b-512` challenge hashing,
/// 16-lane `Fe51x16` (`GF(2^255-19)`) curve scalar multiplication, and 16-way Montgomery inversion.
pub fn verify_batch_16(
    public_keys: [&[u8; 32]; 16],
    messages: [&[u8]; 16],
    signatures: [&[u8; 64]; 16],
) -> [bool; 16] {
    let mut results = [false; 16];
    let len0 = messages[0].len();
    let all_match = messages.iter().all(|m| m.len() == len0);

    if all_match && len0 <= 128 {
        let mut combs: [Option<&'static [[PrecomputedPoint; 8]; 16]>; 16] = [None; 16];
        let mut points: [Option<Point>; 16] = [None; 16];
        let mut all_have_comb = true;

        for i in 0..16 {
            let mut reused = false;
            for j in 0..i {
                if public_keys[i] == public_keys[j] {
                    combs[i] = combs[j];
                    points[i] = points[j];
                    reused = true;
                    break;
                }
            }
            if reused {
                continue;
            }
            if let Some(c) = Point::get_or_create_comb(public_keys[i]) {
                combs[i] = Some(c);
            } else if let Some(pt) = Point::from_bytes(public_keys[i]) {
                all_have_comb = false;
                points[i] = Some(pt);
            } else {
                for k in 0..16 {
                    results[k] = verify(public_keys[k], messages[k], signatures[k]);
                }
                return results;
            }
        }

        let mut payloads = [[0u8; 64 + 128]; 16];
        for i in 0..16 {
            payloads[i][0..32].copy_from_slice(&signatures[i][..32]);
            payloads[i][32..64].copy_from_slice(public_keys[i]);
            payloads[i][64..64 + len0].copy_from_slice(messages[i]);
        }

        let payload_refs: [&[u8]; 16] = core::array::from_fn(|i| &payloads[i][..64 + len0]);
        let k_hashes = blake2b::hash64_batch_16(payload_refs);
        let k_scalars = sc_reduce_batch_16(&k_hashes);

        let mut s_ok = [true; 16];
        let s_scalars: [[u8; 32]; 16] = core::array::from_fn(|i| {
            let mut s_le = [0u8; 32];
            s_le.copy_from_slice(&signatures[i][32..]);
            if !s_scalar_accepted(&s_le) {
                // Rejected lane: result is forced to `false` below; zero keeps the 16-lane
                // arithmetic well-defined.
                s_ok[i] = false;
                s_le = [0u8; 32];
            }
            s_le
        });

        let sb_minus_ka = if all_have_comb {
            let comb_refs: [&[[PrecomputedPoint; 8]; 16]; 16] =
                core::array::from_fn(|i| combs[i].unwrap());
            double_scalar_mul_comb_batch_16(&s_scalars, comb_refs, &k_scalars)
        } else {
            let mut tables: [Option<[PrecomputedPoint; 8]>; 16] = [None; 16];
            for i in 0..16 {
                if let Some(c) = combs[i] {
                    tables[i] = Some(c[0]);
                    continue;
                }
                let mut reused = false;
                for j in 0..i {
                    if public_keys[i] == public_keys[j] {
                        tables[i] = tables[j];
                        reused = true;
                        break;
                    }
                }
                if !reused {
                    tables[i] = Some(build_radix16_neg_table(&points[i].unwrap()));
                }
            }
            let tables_unwrapped: [[PrecomputedPoint; 8]; 16] =
                core::array::from_fn(|i| tables[i].unwrap());
            double_scalar_mul_window4_batch_16(&s_scalars, &tables_unwrapped, &k_scalars)
        };

        let z_refs: [&FieldElement; 16] = core::array::from_fn(|i| &sb_minus_ka[i].z);
        let z_invs = FieldElement::batch_invert_16(z_refs);

        for i in 0..16 {
            results[i] = s_ok[i]
                && sb_minus_ka[i].to_bytes_with_z_inv(&z_invs[i]) == signatures[i][..32];
        }
    } else {
        for i in 0..16 {
            results[i] = verify(public_keys[i], messages[i], signatures[i]);
        }
    }

    results
}

/// On-device consistency check of the 16-lane `Fe51x16` (`VLEN=1024`) Ed25519 verifier
/// against scalar `verify()`. Returns `0` on exact match across valid and invalid lanes.
#[cfg(all(target_arch = "riscv64", feature = "simd"))]
pub fn self_test() -> u8 {
    let mut privs = [[0u8; 32]; 16];
    let mut pubs = [[0u8; 32]; 16];
    let mut msgs = [[0u8; 32]; 16];
    let mut sigs = [[0u8; 64]; 16];

    for i in 0..16 {
        for b in 0..32 {
            privs[i][b] = ((i * 53 + b * 29 + 11) & 0xff) as u8;
            msgs[i][b] = ((i * 97 + b * 17 + 3) & 0xff) as u8;
        }
        pubs[i] = derive_public_key(&privs[i]);
        sigs[i] = sign(&privs[i], &msgs[i]);
    }
    sigs[5][12] ^= 0x01; // Corrupt lane 5 signature

    let pk_refs: [&[u8; 32]; 16] = core::array::from_fn(|i| &pubs[i]);
    let msg_refs: [&[u8]; 16] = core::array::from_fn(|i| &msgs[i][..]);
    let sig_refs: [&[u8; 64]; 16] = core::array::from_fn(|i| &sigs[i]);

    let res = verify_batch_16(pk_refs, msg_refs, sig_refs);
    for i in 0..16 {
        let expected = i != 5;
        if res[i] != expected {
            return 1;
        }
    }

    // Also verify the 16-lane `window4` fallback path directly on A100 hardware.
    let tables: [[PrecomputedPoint; 8]; 16] = core::array::from_fn(|i| {
        let pt = Point::from_bytes(&pubs[i]).unwrap();
        build_radix16_neg_table(&pt)
    });
    let mut payloads = [[0u8; 96]; 16];
    for i in 0..16 {
        payloads[i][0..32].copy_from_slice(&sigs[i][..32]);
        payloads[i][32..64].copy_from_slice(&pubs[i]);
        payloads[i][64..96].copy_from_slice(&msgs[i]);
    }
    let k_hashes = blake2b::hash64_batch_16(core::array::from_fn(|i| &payloads[i][..]));
    let k_scalars = sc_reduce_batch_16(&k_hashes);
    let s_scalars: [[u8; 32]; 16] = core::array::from_fn(|i| {
        let mut s = [0u8; 32];
        s.copy_from_slice(&sigs[i][32..]);
        s
    });
    let pts_w4 = double_scalar_mul_window4_batch_16(&s_scalars, &tables, &k_scalars);
    let z_refs: [&FieldElement; 16] = core::array::from_fn(|i| &pts_w4[i].z);
    let z_invs = FieldElement::batch_invert_16(z_refs);
    for i in 0..16 {
        let ok = pts_w4[i].to_bytes_with_z_inv(&z_invs[i]) == sigs[i][..32];
        if ok != (i != 5) {
            return 2;
        }
    }

    // Verify both 4-lane `comb` and `window4` RVV `Fe51x4` paths as well.
    let res4 = verify_batch_4(
        [&pubs[3], &pubs[4], &pubs[5], &pubs[6]],
        [&msgs[3][..], &msgs[4][..], &msgs[5][..], &msgs[6][..]],
        [&sigs[3], &sigs[4], &sigs[5], &sigs[6]],
    );
    if res4 != [true, true, false, true] {
        return 3;
    }
    let tables4: [[PrecomputedPoint; 8]; 4] = [
        tables[3], tables[4], tables[5], tables[6],
    ];
    let s4: [[u8; 32]; 4] = [s_scalars[3], s_scalars[4], s_scalars[5], s_scalars[6]];
    let k4: [[u8; 32]; 4] = [k_scalars[3], k_scalars[4], k_scalars[5], k_scalars[6]];
    let pts4_w4 = double_scalar_mul_window4_batch_4(&s4, &tables4, &k4);
    let z4_invs = FieldElement::batch_invert_4([
        &pts4_w4[0].z,
        &pts4_w4[1].z,
        &pts4_w4[2].z,
        &pts4_w4[3].z,
    ]);
    for i in 0..4 {
        let ok = pts4_w4[i].to_bytes_with_z_inv(&z4_invs[i]) == sigs[3 + i][..32];
        if ok != (3 + i != 5) {
            return 4;
        }
    }
    0
}

/// On-device consistency check of the 4-lane `Fe51x4` (`VLEN=256`) Ed25519 verifier
/// safe to run directly on X100 (`VLEN=256`) harts at boot.
#[cfg(all(target_arch = "riscv64", feature = "simd"))]
pub fn self_test_4() -> u8 {
    let mut privs = [[0u8; 32]; 4];
    let mut pubs = [[0u8; 32]; 4];
    let mut msgs = [[0u8; 32]; 4];
    let mut sigs = [[0u8; 64]; 4];

    for i in 0..4 {
        for b in 0..32 {
            privs[i][b] = ((i * 71 + b * 37 + 19) & 0xff) as u8;
            msgs[i][b] = ((i * 113 + b * 23 + 7) & 0xff) as u8;
        }
        pubs[i] = derive_public_key(&privs[i]);
        sigs[i] = sign(&privs[i], &msgs[i]);
    }
    sigs[2][9] ^= 0x04;

    let res = verify_batch_4(
        [&pubs[0], &pubs[1], &pubs[2], &pubs[3]],
        [&msgs[0][..], &msgs[1][..], &msgs[2][..], &msgs[3][..]],
        [&sigs[0], &sigs[1], &sigs[2], &sigs[3]],
    );
    if res != [true, true, false, true] {
        return 1;
    }

    let tables: [[PrecomputedPoint; 8]; 4] = core::array::from_fn(|i| {
        build_radix16_neg_table(&Point::from_bytes(&pubs[i]).unwrap())
    });
    let mut payloads = [[0u8; 96]; 4];
    for i in 0..4 {
        payloads[i][0..32].copy_from_slice(&sigs[i][..32]);
        payloads[i][32..64].copy_from_slice(&pubs[i]);
        payloads[i][64..96].copy_from_slice(&msgs[i]);
    }
    let k_hashes = blake2b::hash64_batch_4(core::array::from_fn(|i| &payloads[i][..]));
    let k_scalars: [[u8; 32]; 4] = core::array::from_fn(|i| sc_reduce(&k_hashes[i]));
    let s_scalars: [[u8; 32]; 4] = core::array::from_fn(|i| {
        let mut s = [0u8; 32];
        s.copy_from_slice(&sigs[i][32..]);
        s
    });
    let pts_w4 = double_scalar_mul_window4_batch_4(&s_scalars, &tables, &k_scalars);
    let z_invs = FieldElement::batch_invert_4([
        &pts_w4[0].z,
        &pts_w4[1].z,
        &pts_w4[2].z,
        &pts_w4[3].z,
    ]);
    for i in 0..4 {
        let ok = pts_w4[i].to_bytes_with_z_inv(&z_invs[i]) == sigs[i][..32];
        if ok != (i != 2) {
            return 2;
        }
    }
    0
}


#[cfg(test)]
mod tests {
    use super::*;
    use core::{assert, assert_eq};

    /// Returns `sig` with `S` replaced by `S + k*L` (no reduction), i.e. a malleated signature
    /// that RSNano's `ed25519-dalek-blake2b` `check_scalar` rejects.
    fn malleate_s(sig: &[u8; 64], k: u64) -> [u8; 64] {
        let mut out = *sig;
        for _ in 0..k {
            let mut carry = 0u128;
            for limb in 0..4 {
                let mut w = [0u8; 8];
                w.copy_from_slice(&out[32 + limb * 8..32 + limb * 8 + 8]);
                let sum = u64::from_le_bytes(w) as u128 + L[limb] as u128 + carry;
                out[32 + limb * 8..32 + limb * 8 + 8].copy_from_slice(&(sum as u64).to_le_bytes());
                carry = sum >> 64;
            }
            assert_eq!(carry, 0);
        }
        out
    }

    #[test]
    fn test_s_scalar_accepted_boundaries() {
        let mut l_bytes = [0u8; 32];
        for limb in 0..4 {
            l_bytes[limb * 8..limb * 8 + 8].copy_from_slice(&L[limb].to_le_bytes());
        }
        // legacy_compatibility: unreduced S below 2^253 is accepted.
        assert!(s_scalar_accepted(&l_bytes));
        let mut max_ok = [0xFFu8; 32];
        max_ok[31] = 0x1F;
        assert!(s_scalar_accepted(&max_ok), "S = 2^253 - 1 must be accepted");
        let mut top = [0u8; 32];
        top[31] = 0x20;
        assert!(!s_scalar_accepted(&top), "S = 2^253 must be rejected");
        top[31] = 0x80;
        assert!(!s_scalar_accepted(&top), "top bit set must be rejected");
    }

    /// RSNano regression signature (`S >= L`, top 3 bits clear) that requires
    /// `legacy_compatibility` semantics: must be accepted by every verify path.
    #[test]
    fn test_weird_signature_all_paths() {
        let pk = hex_to_32("49FEC0594D6E7F7040312E400F5F5285CB51FAF5DD8EB10CADBB02915058CCF7");
        let msg = hex_to_32("E03D646E37DAE61E4D21281054418EF733CCFB9943B424B36B203ED063340A88");
        let sig = hex_to_64("3C14AF3E82BFC7DFD04EDF1639CDBF3580C02450CED478F269A4169A941617097D73A77721B62847558659371DBC3F6830724A7A55117750E5743562D1CF671E");
        assert!(verify(&pk, &msg, &sig));
        assert_eq!(verify_batch_4([&pk; 4], [&msg[..]; 4], [&sig; 4]), [true; 4]);
        assert_eq!(verify_batch_16([&pk; 16], [&msg[..]; 16], [&sig; 16]), [true; 16]);
    }

    #[test]
    fn test_reject_malleated_s() {
        let priv_key =
            hex_to_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let pub_key = derive_public_key(&priv_key);
        let msg = b"hello riscv";
        let sig = sign(&priv_key, msg);
        assert!(verify(&pub_key, msg, &sig));

        // S + L (< 2^253 for this signature) is accepted by RSNano's legacy check as well.
        let plus_l = malleate_s(&sig, 1);
        assert_eq!(plus_l[63] & 0xE0, 0);
        assert!(verify(&pub_key, msg, &plus_l), "unreduced S < 2^253 must be accepted");

        // S + k*L for k >= 2 is always >= 2^253 and must be rejected (previously reduced).
        for k in [2u64, 8, 14] {
            let bad = malleate_s(&sig, k);
            assert_ne!(bad[63] & 0xE0, 0);
            assert!(!verify(&pub_key, msg, &bad), "S + {}*L must be rejected", k);

            let r4 = verify_batch_4([&pub_key; 4], [&msg[..]; 4], [&sig, &bad, &sig, &bad]);
            assert_eq!(r4, [true, false, true, false]);

            let mut sigs16 = [sig; 16];
            sigs16[3] = bad;
            sigs16[11] = bad;
            let sig_refs: [&[u8; 64]; 16] = core::array::from_fn(|i| &sigs16[i]);
            let r16 = verify_batch_16([&pub_key; 16], [&msg[..]; 16], sig_refs);
            for (i, r) in r16.iter().enumerate() {
                assert_eq!(*r, i != 3 && i != 11, "lane {} k={}", i, k);
            }
        }
    }

    #[test]
    fn test_field_invert() {
        let one = FieldElement::ONE;
        let inv_one = one.invert();
        assert_eq!(inv_one.to_bytes(), one.to_bytes());

        let two = FieldElement([2, 0, 0, 0]);
        let inv_two = two.invert();
        let prod = two.mul(&inv_two).reduce();
        assert_eq!(prod.to_bytes(), one.to_bytes());
    }

    #[test]
    fn test_derive_public_key() {
        let priv_key =
            hex_to_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let expected_pub =
            hex_to_32("78e65bf30f893d32fc57ef051c341bdede242544fc2a2112f0fa2c7afdebc02f");
        let actual_pub = derive_public_key(&priv_key);
        assert_eq!(actual_pub, expected_pub);
    }

    #[test]
    fn test_point_identity() {
        let id = Point::identity();
        let p = B.add(&id);
        assert_eq!(p.to_bytes(), B.to_bytes());
    }

    #[test]
    fn test_point_double() {
        let b2 = B.add(&B);
        let b2_mul = B.mul(&[
            2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0,
        ]);
        assert_eq!(b2.to_bytes(), b2_mul.to_bytes());
    }

    #[test]
    fn test_sign_verify() {
        let priv_key =
            hex_to_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let pub_key = derive_public_key(&priv_key);
        let message = b"hello riscv";

        let signature = sign(&priv_key, message);
        assert!(verify(&pub_key, message, &signature));
    }

    #[test]
    fn test_nano_blake2b_vector() {
        // Test Case generated with Python hashlib.blake2b
        let priv_key =
            hex_to_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let message = b"hello riscv";
        let expected_sig = hex_to_64("d9c55a774266ff9affac714049a50befaada8f587b79b2fd2436746a68eaace24384b84a4c721d3c5ca5f9456dca44739d09f6cc12467932fb9a24455e3f3b04");

        let pub_key = derive_public_key(&priv_key);
        assert_eq!(
            pub_key,
            hex_to_32("78e65bf30f893d32fc57ef051c341bdede242544fc2a2112f0fa2c7afdebc02f")
        );

        assert!(
            verify(&pub_key, message, &expected_sig),
            "Verification of Nano Blake2b signature failed"
        );

        let actual_sig = sign(&priv_key, message);
        assert_eq!(actual_sig, expected_sig);
    }

    fn hex_to_32(s: &str) -> [u8; 32] {
        let mut bytes = [0u8; 32];
        for i in 0..32 {
            bytes[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        bytes
    }

    fn hex_to_64(s: &str) -> [u8; 64] {
        let mut bytes = [0u8; 64];
        for i in 0..64 {
            bytes[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        bytes
    }

    #[test]
    fn test_point_encoding() {
        let b_bytes = B.to_bytes();
        let b2 = Point::from_bytes(&b_bytes).expect("Failed to parse B");
        assert_eq!(b2.to_bytes(), b_bytes);
    }

    #[test]
    fn test_nano_genesis_verification() {
        let public_key_hex = "E89208DD038FBB269987689621D52292AE9C35941A7484756ECCED92A65093BA";
        let signature_hex = "9F0C933C8ADE004D808EA1985FA746A7E95BA2A38F867640F53EC8F180BDFE9E2C1268DEAD7C2664F356E37ABA362BC58E46DBA03E523A7B5A19E4B6EB12BB02";
        let message_hex = "991CF190094C00F0B68E2E5F75F6BEE95A2E0BD93CEAA4A6734DB9F19B728948"; // Mathematically correct Open Block hash
        
        let public_key = hex_to_32(public_key_hex);
        let signature = hex_to_64(signature_hex);
        let message = hex_to_32(message_hex);
        
        assert!(verify(&public_key, &message, &signature));
    }

    #[test]
    fn test_scalar_reduce_l() {
        let mut l_wide = [0u64; 8];
        l_wide[0..4].copy_from_slice(&L);
        let s = Scalar::reduce(&l_wide);
        assert_eq!(s.0, [0, 0, 0, 0]);
    }

    #[test]
    fn test_b_mul_1() {
        let mut scalar = [0u8; 32];
        scalar[0] = 1;
        let p = B.mul(&scalar);
        assert_eq!(p.to_bytes(), B.to_bytes());
    }

    #[test]
    fn test_b_mul_2() {
        let mut scalar = [0u8; 32];
        scalar[0] = 2;
        let p1 = B.mul(&scalar);
        let p2 = B.double();
        assert_eq!(p1.to_bytes(), p2.to_bytes());
    }
    #[test]
    fn test_scalar_mul_large() {
        let mut l_minus_1 = L;
        l_minus_1[0] -= 1;
        let s = Scalar(l_minus_1);
        let prod = s.mul(&s);
        // (L-1)*(L-1) = L^2 - 2L + 1 \equiv 1 (mod L)
        assert_eq!(prod.0, [1, 0, 0, 0]);
    }

    /// Test that our Ed25519 produces a valid sign+verify round-trip
    /// for the exact V2 handshake payload: cookie || salt || genesis_hash
    #[test]
    fn test_v2_handshake_roundtrip() {
        // A known private key (32 bytes)
        let priv_key =
            hex_to_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let pub_key = derive_public_key(&priv_key);

        // Simulate handshake payload: cookie (32) + salt (32) + genesis (32) = 96 bytes
        let cookie = [0x01u8; 32];
        let salt = [0x02u8; 32];
        let genesis_hash = hex_to_32(
            "991cf190094c00f0b68e2e5f75f6bee95a2e0bd93ceaa4a6734db9f19b728948",
        );

        let mut payload = [0u8; 96];
        payload[0..32].copy_from_slice(&cookie);
        payload[32..64].copy_from_slice(&salt);
        payload[64..96].copy_from_slice(&genesis_hash);

        let sig = sign(&priv_key, &payload);
        assert!(
            verify(&pub_key, &payload, &sig),
            "V2 handshake round-trip failed: sign+verify mismatch"
        );
    }

    /// Cross-check: produce a signature with our code, verify it matches
    /// what the Nano network expects by checking against a reference value
    /// generated offline with the reference ed25519-dalek (Blake2b) library.
    ///
    /// Reference was generated with:
    ///   priv = 9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60
    ///   msg  = "hello riscv"
    ///   using Nano's fork of ed25519-dalek (Blake2b based)
    #[test]
    fn test_reference_signature_cross_check() {
        let priv_key =
            hex_to_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let pub_key = derive_public_key(&priv_key);
        assert_eq!(
            pub_key,
            hex_to_32("78e65bf30f893d32fc57ef051c341bdede242544fc2a2112f0fa2c7afdebc02f"),
            "Public key derivation mismatch — ed25519 scalar multiply is broken"
        );

        let message = b"hello riscv";
        let sig = sign(&priv_key, message);
        // Verify our own signature round-trips
        assert!(verify(&pub_key, message, &sig), "self-verify failed");

        // Cross-check against stored reference signature
        let reference_sig = hex_to_64(
            "d9c55a774266ff9affac714049a50befaada8f587b79b2fd2436746a68eaace24384b84a4c721d3c5ca5f9456dca44739d09f6cc12467932fb9a24455e3f3b04",
        );
        // If this fails the signing is not deterministic or differs from reference
        assert_eq!(
            sig, reference_sig,
            "Our signature differs from the reference Blake2b-based ed25519 signature"
        );
    }

    #[test]
    fn test_verify_batch_4() {
        let priv_key =
            hex_to_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let pub_key = derive_public_key(&priv_key);
        let message0 = b"hello riscv 0";
        let message1 = b"hello riscv 1";
        let message2 = b"hello riscv 2";
        let message3 = b"hello riscv 3";
        
        let sig0 = sign(&priv_key, message0);
        let sig1 = sign(&priv_key, message1);
        let sig2 = sign(&priv_key, message2);
        let sig3 = sign(&priv_key, message3);
        
        let results = verify_batch_4(
            [&pub_key, &pub_key, &pub_key, &pub_key],
            [message0, message1, message2, message3],
            [&sig0, &sig1, &sig2, &sig3],
        );
        
        assert!(results[0]);
        assert!(results[1]);
        assert!(results[2]);
        assert!(results[3]);
    }

    #[test]
    fn test_verify_batch_16_comb_and_window4() {
        let mut privs = [[0u8; 32]; 16];
        let mut pubs = [[0u8; 32]; 16];
        let mut msgs = [[0u8; 32]; 16];
        let mut sigs = [[0u8; 64]; 16];

        for i in 0..16 {
            for b in 0..32 {
                privs[i][b] = ((i * 53 + b * 29 + 11) & 0xff) as u8;
                msgs[i][b] = ((i * 97 + b * 17 + 3) & 0xff) as u8;
            }
            pubs[i] = derive_public_key(&privs[i]);
            sigs[i] = sign(&privs[i], &msgs[i]);
        }

        let pk_refs: [&[u8; 32]; 16] = core::array::from_fn(|i| &pubs[i]);
        let msg_refs: [&[u8]; 16] = core::array::from_fn(|i| &msgs[i][..]);
        let sig_refs: [&[u8; 64]; 16] = core::array::from_fn(|i| &sigs[i]);

        // 1. Comb fast path
        let res_comb = verify_batch_16(pk_refs, msg_refs, sig_refs);
        assert_eq!(res_comb, [true; 16]);

        // 2. Direct test of window4 16-lane fallback path
        let tables: [[PrecomputedPoint; 8]; 16] = core::array::from_fn(|i| {
            let pt = Point::from_bytes(&pubs[i]).unwrap();
            build_radix16_neg_table(&pt)
        });
        let mut payloads = [[0u8; 96]; 16];
        for i in 0..16 {
            payloads[i][0..32].copy_from_slice(&sigs[i][..32]);
            payloads[i][32..64].copy_from_slice(&pubs[i]);
            payloads[i][64..96].copy_from_slice(&msgs[i]);
        }
        let k_hashes = blake2b::hash64_batch_16(core::array::from_fn(|i| &payloads[i][..]));
        let k_scalars = sc_reduce_batch_16(&k_hashes);
        let s_scalars: [[u8; 32]; 16] = core::array::from_fn(|i| {
            let mut s = [0u8; 32];
            s.copy_from_slice(&sigs[i][32..]);
            s
        });
        let pts_w4 = double_scalar_mul_window4_batch_16(&s_scalars, &tables, &k_scalars);
        for i in 0..16 {
            assert_eq!(&pts_w4[i].to_bytes()[..], &sigs[i][..32]);
        }

        // 3. Corrupted signature detection in single lane
        let mut bad_sigs = sigs;
        bad_sigs[9][4] ^= 0x80;
        let bad_refs: [&[u8; 64]; 16] = core::array::from_fn(|i| &bad_sigs[i]);
        let res_bad = verify_batch_16(pk_refs, msg_refs, bad_refs);
        for i in 0..16 {
            assert_eq!(res_bad[i], i != 9);
        }
    }

    #[test]
    fn test_double_scalar_mul_comb_matches_ref10() {
        let priv_key =
            hex_to_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let pub_key = derive_public_key(&priv_key);
        let comb = Point::get_or_create_comb(&pub_key).expect("valid public key comb");
        let neg_table = Point::get_or_create_neg_table(&pub_key).expect("valid neg table");

        let scalars: [[u8; 32]; 6] = [
            [0u8; 32],
            {
                let mut s = [0u8; 32];
                s[0] = 1;
                s
            },
            {
                let mut s = [0xffu8; 32];
                s[31] = 0x7f;
                s
            },
            Scalar::from_bytes_wide_32(&[0xffu8; 32]).to_bytes(),
            Scalar::from_bytes_wide_32(&hex_to_32(
                "d9c55a774266ff9affac714049a50befaada8f587b79b2fd2436746a68eaace2",
            ))
            .to_bytes(),
            hex_to_32("4384b84a4c721d3c5ca5f9456dca44739d09f6cc12467932fb9a24455e3f3b04"),
        ];

        for s in &scalars {
            for k in &scalars {
                let p_comb = Point::double_scalar_mul_comb(s, comb, k);
                let p_ref = Point::double_scalar_mul_base_and_point_with_table(s, &neg_table, k);
                assert_eq!(p_comb.to_bytes(), p_ref.to_bytes());
            }
        }
    }

    #[test]
    fn test_stealth_option_b_derivation_and_scalar_signing() {
        let master_spend_priv =
            hex_to_32("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let scan_key =
            hex_to_32("4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb");
        let master_spend_pub = derive_public_key(&master_spend_priv);

        for index in [0u32, 1, 7, 42, 9999] {
            // POS watch-only derivation (knows only scan_key + master_spend_pub)
            let pos_stealth_pub =
                derive_stealth_public_key(&scan_key, &master_spend_pub, index)
                    .expect("valid stealth public key");

            // Cold vault derivation (knows master_spend_priv + scan_key)
            let stealth_scalar =
                derive_stealth_scalar_key(&master_spend_priv, &scan_key, index);
            let vault_stealth_pub = derive_public_key_scalar(&stealth_scalar);

            assert_eq!(
                pos_stealth_pub, vault_stealth_pub,
                "Stealth public key mismatch at index {}",
                index
            );

            // Sign a block hash with the derived stealth scalar and verify with standard Ed25519 verify()
            let msg = b"barely-nano stealth state block hash";
            let sig = sign_scalar(&stealth_scalar, msg);
            assert!(
                verify(&pos_stealth_pub, msg, &sig),
                "Standard Ed25519 verify failed for stealth scalar signature at index {}",
                index
            );
        }
    }

    #[test]
    fn test_verify_batch_4_comb_and_window4() {
        let mut pubs = [[0u8; 32]; 4];
        let mut msgs = [[0u8; 32]; 4];
        let mut sigs = [[0u8; 64]; 4];
        for i in 0..4 {
            let mut sk = [0u8; 32];
            for b in 0..32 {
                sk[b] = ((i * 71 + b * 37 + 19) & 0xff) as u8;
                msgs[i][b] = ((i * 113 + b * 23 + 7) & 0xff) as u8;
            }
            pubs[i] = derive_public_key(&sk);
            sigs[i] = sign(&sk, &msgs[i]);
        }
        sigs[2][9] ^= 0x04;
        let res = verify_batch_4(
            [&pubs[0], &pubs[1], &pubs[2], &pubs[3]],
            [&msgs[0][..], &msgs[1][..], &msgs[2][..], &msgs[3][..]],
            [&sigs[0], &sigs[1], &sigs[2], &sigs[3]],
        );
        assert_eq!(res, [true, true, false, true]);

        let tables: [[PrecomputedPoint; 8]; 4] = core::array::from_fn(|i| {
            build_radix16_neg_table(&Point::from_bytes(&pubs[i]).unwrap())
        });
        let mut payloads = [[0u8; 96]; 4];
        for i in 0..4 {
            payloads[i][0..32].copy_from_slice(&sigs[i][..32]);
            payloads[i][32..64].copy_from_slice(&pubs[i]);
            payloads[i][64..96].copy_from_slice(&msgs[i]);
        }
        let k_hashes = blake2b::hash64_batch_4(core::array::from_fn(|i| &payloads[i][..]));
        let k_scalars: [[u8; 32]; 4] = core::array::from_fn(|i| sc_reduce(&k_hashes[i]));
        let s_scalars: [[u8; 32]; 4] = core::array::from_fn(|i| {
            let mut s = [0u8; 32];
            s.copy_from_slice(&sigs[i][32..]);
            s
        });
        let pts_w4 = double_scalar_mul_window4_batch_4(&s_scalars, &tables, &k_scalars);
        let z_invs = FieldElement::batch_invert_4([
            &pts_w4[0].z,
            &pts_w4[1].z,
            &pts_w4[2].z,
            &pts_w4[3].z,
        ]);
        for i in 0..4 {
            let ok = pts_w4[i].to_bytes_with_z_inv(&z_invs[i]) == sigs[i][..32];
            assert_eq!(ok, i != 2);
        }
    }
}

