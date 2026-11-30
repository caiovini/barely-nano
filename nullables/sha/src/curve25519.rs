//! Curve25519 field arithmetic optimized for RISC-V.
//! Prime p = 2^255 - 19.

use core::convert::TryInto;

/// A field element in Curve25519.
/// Represented as 4 x u64 in little-endian.
#[derive(Clone, Copy, Debug, Eq)]
pub struct FieldElement(pub [u64; 4]);

impl PartialEq for FieldElement {
    fn eq(&self, other: &Self) -> bool {
        self.reduce().0 == other.reduce().0
    }
}

impl FieldElement {
    pub const ZERO: Self = FieldElement([0, 0, 0, 0]);
    pub const ONE: Self = FieldElement([1, 0, 0, 0]);

    pub fn from_bytes(bytes: &[u8; 32]) -> Self {
        let mut limbs = [0u64; 4];
        for i in 0..4 {
            limbs[i] = u64::from_le_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap());
        }
        // Clear bit 255 as per Curve25519 spec
        limbs[3] &= 0x7FFFFFFFFFFFFFFF;
        FieldElement(limbs)
    }

    pub fn to_bytes(&self) -> [u8; 32] {
        let reduced = self.reduce();
        let mut bytes = [0u8; 32];
        for i in 0..4 {
            bytes[i * 8..(i + 1) * 8].copy_from_slice(&reduced.0[i].to_le_bytes());
        }
        bytes
    }

    /// Fully reduce the element to the range [0, p-1]
    pub fn reduce(&self) -> Self {
        let mut res = *self;
        
        // First pass: handle bit 255+
        let h = res.0[3] >> 63;
        res.0[3] &= 0x7FFFFFFFFFFFFFFF;
        res = res.add_u64(h * 19);
        
        // Second pass: handle any carry into bit 255 from the first pass
        let h = res.0[3] >> 63;
        res.0[3] &= 0x7FFFFFFFFFFFFFFF;
        res = res.add_u64(h * 19);
        
        // Trial subtraction of p = 2^255 - 19
        // res >= p  <=>  res + 19 >= 2^255
        let (r0, c0) = res.0[0].overflowing_add(19);
        let (r1, c1) = res.0[1].overflowing_add(c0 as u64);
        let (r2, c2) = res.0[2].overflowing_add(c1 as u64);
        let (r3, c3) = res.0[3].overflowing_add(c2 as u64);
        
        if c3 || (r3 >> 63) != 0 {
            FieldElement([r0, r1, r2, r3 & 0x7FFFFFFFFFFFFFFF])
        } else {
            res
        }
    }

    #[inline(always)]
    pub fn add_u64(&self, val: u64) -> Self {
        let c0 = (self.0[0] as u128) + (val as u128);
        let c1 = (self.0[1] as u128) + (c0 >> 64);
        let c2 = (self.0[2] as u128) + (c1 >> 64);
        let c3 = (self.0[3] as u128) + (c2 >> 64);

        let carry = (c3 >> 64) as u64;
        let r0 = c0 as u64;
        let r1 = c1 as u64;
        let r2 = c2 as u64;
        let r3 = c3 as u64;

        let c0_red = (r0 as u128) + ((carry * 38) as u128);
        let c1_red = (r1 as u128) + (c0_red >> 64);
        let c2_red = (r2 as u128) + (c1_red >> 64);
        let c3_red = (r3 as u128) + (c2_red >> 64);

        FieldElement([c0_red as u64, c1_red as u64, c2_red as u64, c3_red as u64])
    }


    #[inline(always)]
    pub fn add(&self, other: &Self) -> Self {
        let c0 = (self.0[0] as u128) + (other.0[0] as u128);
        let c1 = (self.0[1] as u128) + (other.0[1] as u128) + (c0 >> 64);
        let c2 = (self.0[2] as u128) + (other.0[2] as u128) + (c1 >> 64);
        let c3 = (self.0[3] as u128) + (other.0[3] as u128) + (c2 >> 64);

        let carry = (c3 >> 64) as u64;
        let r0 = c0 as u64;
        let r1 = c1 as u64;
        let r2 = c2 as u64;
        let r3 = c3 as u64;

        let c0_red = (r0 as u128) + ((carry * 38) as u128);
        let c1_red = (r1 as u128) + (c0_red >> 64);
        let c2_red = (r2 as u128) + (c1_red >> 64);
        let c3_red = (r3 as u128) + (c2_red >> 64);

        FieldElement([c0_red as u64, c1_red as u64, c2_red as u64, c3_red as u64])
    }

    #[inline(always)]
    pub fn sub(&self, other: &Self) -> Self {
        let b0 = ((self.0[0] as u128) | (1 << 64)) - (other.0[0] as u128);
        let b1 = ((self.0[1] as u128) | (1 << 64)) - (other.0[1] as u128) + (b0 >> 64) - 1;
        let b2 = ((self.0[2] as u128) | (1 << 64)) - (other.0[2] as u128) + (b1 >> 64) - 1;
        let b3 = ((self.0[3] as u128) | (1 << 64)) - (other.0[3] as u128) + (b2 >> 64) - 1;

        let borrow = 1 - (b3 >> 64) as u64;
        let r0 = b0 as u64;
        let r1 = b1 as u64;
        let r2 = b2 as u64;
        let r3 = b3 as u64;

        let b0_red = ((r0 as u128) | (1 << 64)) - ((borrow * 38) as u128);
        let b1_red = ((r1 as u128) | (1 << 64)) + (b0_red >> 64) - 1;
        let b2_red = ((r2 as u128) | (1 << 64)) + (b1_red >> 64) - 1;
        let b3_red = ((r3 as u128) | (1 << 64)) + (b2_red >> 64) - 1;

        FieldElement([b0_red as u64, b1_red as u64, b2_red as u64, b3_red as u64])
    }
    
    #[inline(always)]
    pub fn sub_u64(&self, val: u64) -> Self {
        let b0 = ((self.0[0] as u128) | (1 << 64)) - (val as u128);
        let b1 = ((self.0[1] as u128) | (1 << 64)) + (b0 >> 64) - 1;
        let b2 = ((self.0[2] as u128) | (1 << 64)) + (b1 >> 64) - 1;
        let b3 = ((self.0[3] as u128) | (1 << 64)) + (b2 >> 64) - 1;

        let borrow = 1 - (b3 >> 64) as u64;
        let r0 = b0 as u64;
        let r1 = b1 as u64;
        let r2 = b2 as u64;
        let r3 = b3 as u64;

        let b0_red = ((r0 as u128) | (1 << 64)) - ((borrow * 38) as u128);
        let b1_red = ((r1 as u128) | (1 << 64)) + (b0_red >> 64) - 1;
        let b2_red = ((r2 as u128) | (1 << 64)) + (b1_red >> 64) - 1;
        let b3_red = ((r3 as u128) | (1 << 64)) + (b2_red >> 64) - 1;

        FieldElement([b0_red as u64, b1_red as u64, b2_red as u64, b3_red as u64])
    }


    #[inline(always)]
    fn reduce_product(r: &[u64; 8]) -> Self {
        let t0 = (r[4] as u128) * 38 + (r[0] as u128);
        let t1 = (r[5] as u128) * 38 + (r[1] as u128) + (t0 >> 64);
        let t2 = (r[6] as u128) * 38 + (r[2] as u128) + (t1 >> 64);
        let t3 = (r[7] as u128) * 38 + (r[3] as u128) + (t2 >> 64);

        // Split t3 at bit 63: 2^255 == 19 (mod p), so ((t3 >> 63) * 19) folds both the high carry
        // and bit 255 in a single carry chain instead of two separate 256-bit carry chains.
        let carry255 = ((t3 >> 63) as u64) * 19;
        let r0 = t0 as u64;
        let r1 = t1 as u64;
        let r2 = t2 as u64;
        let r3 = (t3 as u64) & 0x7FFFFFFFFFFFFFFF;

        let c0 = (r0 as u128) + (carry255 as u128);
        let c1 = (r1 as u128) + (c0 >> 64);
        let c2 = (r2 as u128) + (c1 >> 64);
        let c3 = (r3 as u128) + (c2 >> 64);

        FieldElement([c0 as u64, c1 as u64, c2 as u64, c3 as u64])
    }

    #[inline(always)]
    pub fn mul(&self, other: &Self) -> Self {
        let a = &self.0;
        let b = &other.0;

        // Row 0
        let p0 = (a[0] as u128) * (b[0] as u128);
        let r0 = p0 as u64;
        let mut carry = p0 >> 64;

        let p1 = (a[0] as u128) * (b[1] as u128) + carry;
        let mut r1 = p1 as u64;
        carry = p1 >> 64;

        let p2 = (a[0] as u128) * (b[2] as u128) + carry;
        let mut r2 = p2 as u64;
        carry = p2 >> 64;

        let p3 = (a[0] as u128) * (b[3] as u128) + carry;
        let mut r3 = p3 as u64;
        let mut r4 = (p3 >> 64) as u64;

        // Row 1
        let p0 = (a[1] as u128) * (b[0] as u128) + (r1 as u128);
        r1 = p0 as u64;
        carry = p0 >> 64;

        let p1 = (a[1] as u128) * (b[1] as u128) + (r2 as u128) + carry;
        r2 = p1 as u64;
        carry = p1 >> 64;

        let p2 = (a[1] as u128) * (b[2] as u128) + (r3 as u128) + carry;
        r3 = p2 as u64;
        carry = p2 >> 64;

        let p3 = (a[1] as u128) * (b[3] as u128) + (r4 as u128) + carry;
        r4 = p3 as u64;
        let mut r5 = (p3 >> 64) as u64;

        // Row 2
        let p0 = (a[2] as u128) * (b[0] as u128) + (r2 as u128);
        r2 = p0 as u64;
        carry = p0 >> 64;

        let p1 = (a[2] as u128) * (b[1] as u128) + (r3 as u128) + carry;
        r3 = p1 as u64;
        carry = p1 >> 64;

        let p2 = (a[2] as u128) * (b[2] as u128) + (r4 as u128) + carry;
        r4 = p2 as u64;
        carry = p2 >> 64;

        let p3 = (a[2] as u128) * (b[3] as u128) + (r5 as u128) + carry;
        r5 = p3 as u64;
        let mut r6 = (p3 >> 64) as u64;

        // Row 3
        let p0 = (a[3] as u128) * (b[0] as u128) + (r3 as u128);
        r3 = p0 as u64;
        carry = p0 >> 64;

        let p1 = (a[3] as u128) * (b[1] as u128) + (r4 as u128) + carry;
        r4 = p1 as u64;
        carry = p1 >> 64;

        let p2 = (a[3] as u128) * (b[2] as u128) + (r5 as u128) + carry;
        r5 = p2 as u64;
        carry = p2 >> 64;

        let p3 = (a[3] as u128) * (b[3] as u128) + (r6 as u128) + carry;
        r6 = p3 as u64;
        let r7 = (p3 >> 64) as u64;

        Self::reduce_product(&[r0, r1, r2, r3, r4, r5, r6, r7])
    }

    /// Dedicated 256-bit squaring using upper-triangular cross products (10M vs 16M).
    #[inline(always)]
    pub fn square(&self) -> Self {
        let a = &self.0;

        // Step 1: Strictly upper-triangular products (6 multiplications)
        let p01 = (a[0] as u128) * (a[1] as u128);
        let p02 = (a[0] as u128) * (a[2] as u128);
        let p03 = (a[0] as u128) * (a[3] as u128);

        let w1 = p01 as u64;
        let mut c = p01 >> 64;

        let t = p02 + c;
        let w2 = t as u64;
        c = t >> 64;

        let t = p03 + c;
        let mut w3 = t as u64;
        let mut w4 = (t >> 64) as u64;

        // Row 1
        let p12 = (a[1] as u128) * (a[2] as u128);
        let p13 = (a[1] as u128) * (a[3] as u128);

        let t = (p12 as u128) + (w3 as u128);
        w3 = t as u64;
        c = t >> 64;

        let t = (p13 as u128) + (w4 as u128) + c;
        w4 = t as u64;
        let mut w5 = (t >> 64) as u64;

        // Row 2
        let p23 = (a[2] as u128) * (a[3] as u128);

        let t = (p23 as u128) + (w5 as u128);
        w5 = t as u64;
        let w6 = (t >> 64) as u64;

        // Step 2: Unrolled shift left by 1 bit (2 * cross products)
        let r0 = 0u64;
        let r1 = w1 << 1;
        let r2 = (w2 << 1) | (w1 >> 63);
        let r3 = (w3 << 1) | (w2 >> 63);
        let r4 = (w4 << 1) | (w3 >> 63);
        let r5 = (w5 << 1) | (w4 >> 63);
        let r6 = (w6 << 1) | (w5 >> 63);
        let r7 = w6 >> 63;

        // Step 3: Add diagonal squares a[i]^2 (4 multiplications)
        let sq0 = (a[0] as u128) * (a[0] as u128);
        let t = (r0 as u128) + (sq0 as u64 as u128);
        let out0 = t as u64;
        let mut c = (sq0 >> 64) + (t >> 64);

        let t = (r1 as u128) + c;
        let out1 = t as u64;
        c = t >> 64;

        let sq1 = (a[1] as u128) * (a[1] as u128);
        let t = (r2 as u128) + (sq1 as u64 as u128) + c;
        let out2 = t as u64;
        c = (sq1 >> 64) + (t >> 64);

        let t = (r3 as u128) + c;
        let out3 = t as u64;
        c = t >> 64;

        let sq2 = (a[2] as u128) * (a[2] as u128);
        let t = (r4 as u128) + (sq2 as u64 as u128) + c;
        let out4 = t as u64;
        c = (sq2 >> 64) + (t >> 64);

        let t = (r5 as u128) + c;
        let out5 = t as u64;
        c = t >> 64;

        let sq3 = (a[3] as u128) * (a[3] as u128);
        let t = (r6 as u128) + (sq3 as u64 as u128) + c;
        let out6 = t as u64;
        c = (sq3 >> 64) + (t >> 64);

        let t = (r7 as u128) + c;
        let out7 = t as u64;

        Self::reduce_product(&[out0, out1, out2, out3, out4, out5, out6, out7])
    }

    #[inline(always)]
    fn sqn(&self, n: usize) -> Self {
        let mut x = *self;
        for _ in 0..n {
            x = x.square();
        }
        x
    }

    /// Computes self^(p-2) mod p = self^(2^255 - 21) using an optimal addition chain
    /// (254 squarings and 11 multiplications) instead of 253 full multiplications.
    pub fn invert(&self) -> Self {
        let z3 = self.sqn(1).mul(self);
        let z_11 = self.sqn(3).mul(&z3);
        let z7 = z3.sqn(1).mul(self);
        let z15 = z7.sqn(1).mul(self);
        let z31 = z15.sqn(1).mul(self);

        let t0 = z31.sqn(5).mul(&z31);     // 2^10 - 1
        let t1 = t0.sqn(10).mul(&t0);       // 2^20 - 1
        let t2 = t1.sqn(20).mul(&t1);       // 2^40 - 1
        let t3 = t2.sqn(10).mul(&t0);       // 2^50 - 1
        let t4 = t3.sqn(50).mul(&t3);       // 2^100 - 1
        let t5 = t4.sqn(100).mul(&t4);      // 2^200 - 1
        let t6 = t5.sqn(50).mul(&t3);       // 2^250 - 1

        t6.sqn(5).mul(&z_11)
    }

    /// Computes self^((p+3)/8) = self^(2^252 - 2) using an optimal addition chain
    /// (252 squarings and 10 multiplications) instead of 250 full multiplications.
    pub fn pow_p38(&self) -> Self {
        let z3 = self.sqn(1).mul(self);
        let z7 = z3.sqn(1).mul(self);
        let z15 = z7.sqn(1).mul(self);
        let z31 = z15.sqn(1).mul(self);

        let t0 = z31.sqn(5).mul(&z31);     // 2^10 - 1
        let t1 = t0.sqn(10).mul(&t0);       // 2^20 - 1
        let t2 = t1.sqn(20).mul(&t1);       // 2^40 - 1
        let t3 = t2.sqn(10).mul(&t0);       // 2^50 - 1
        let t4 = t3.sqn(50).mul(&t3);       // 2^100 - 1
        let t5 = t4.sqn(100).mul(&t4);      // 2^200 - 1
        let t6 = t5.sqn(50).mul(&t3);       // 2^250 - 1

        t6.sqn(1).mul(self).sqn(1)
    }

    /// Invert 4 field elements simultaneously using Montgomery's trick.
    /// Uses 1 inversion and 9 multiplications instead of 4 full inversions.
    pub fn batch_invert_4(elements: [&FieldElement; 4]) -> [FieldElement; 4] {
        if elements[0] == &FieldElement::ZERO
            || elements[1] == &FieldElement::ZERO
            || elements[2] == &FieldElement::ZERO
            || elements[3] == &FieldElement::ZERO
        {
            return [
                elements[0].invert(),
                elements[1].invert(),
                elements[2].invert(),
                elements[3].invert(),
            ];
        }

        let c0 = *elements[0];
        let c1 = c0.mul(elements[1]);
        let c2 = c1.mul(elements[2]);
        let c3 = c2.mul(elements[3]);

        let mut inv = c3.invert();

        let inv3 = inv.mul(&c2);
        inv = inv.mul(elements[3]);

        let inv2 = inv.mul(&c1);
        inv = inv.mul(elements[2]);

        let inv1 = inv.mul(&c0);
        let inv0 = inv.mul(elements[1]);

        [inv0, inv1, inv2, inv3]
    }

    /// Invert 8 field elements simultaneously using Montgomery's trick.
    /// Uses 1 inversion and 21 multiplications instead of 8 full inversions.
    pub fn batch_invert_8(elements: [&FieldElement; 8]) -> [FieldElement; 8] {
        if elements.iter().any(|e| *e == &FieldElement::ZERO) {
            return core::array::from_fn(|i| elements[i].invert());
        }
        let mut c = [FieldElement::ZERO; 8];
        c[0] = *elements[0];
        for i in 1..8 {
            c[i] = c[i - 1].mul(elements[i]);
        }

        let mut inv = c[7].invert();
        let mut invs = [FieldElement::ZERO; 8];
        for i in (1..8).rev() {
            invs[i] = inv.mul(&c[i - 1]);
            inv = inv.mul(elements[i]);
        }
        invs[0] = inv;
        invs
    }

    /// Invert 16 field elements simultaneously using Montgomery's trick.
    /// Uses 1 inversion and 45 multiplications instead of 16 full inversions.
    pub fn batch_invert_16(elements: [&FieldElement; 16]) -> [FieldElement; 16] {
        if elements.iter().any(|e| *e == &FieldElement::ZERO) {
            return core::array::from_fn(|i| elements[i].invert());
        }
        let mut c = [FieldElement::ZERO; 16];
        c[0] = *elements[0];
        for i in 1..16 {
            c[i] = c[i - 1].mul(elements[i]);
        }

        let mut inv = c[15].invert();
        let mut invs = [FieldElement::ZERO; 16];
        for i in (1..16).rev() {
            invs[i] = inv.mul(&c[i - 1]);
            inv = inv.mul(elements[i]);
        }
        invs[0] = inv;
        invs
    }
}

const MASK51: u64 = (1u64 << 51) - 1;
const TWO_P0: u64 = (1u64 << 52) - 38;
const TWO_P14: u64 = (1u64 << 52) - 2;

/// 16-lane transposed Curve25519 field element in Radix-`2^51` (`5 x 16 x u64` = `5` `VLEN=1024`
/// `LMUL=1` vector registers). All arithmetic maintains the strict limb invariant `limb < 2^51 + 4096`.
#[repr(C, align(128))]
#[derive(Clone, Copy, Debug)]
pub struct Fe51x16(pub [[u64; 16]; 5]);

impl Fe51x16 {
    pub const ZERO: Self = Self([[0u64; 16]; 5]);
    pub const ONE: Self = Self([[1u64; 16], [0u64; 16], [0u64; 16], [0u64; 16], [0u64; 16]]);

    #[inline]
    pub fn from_fe_array(elems: &[FieldElement; 16]) -> Self {
        let mut out = Self::ZERO;
        for lane in 0..16 {
            let r = elems[lane].reduce();
            let w0 = r.0[0];
            let w1 = r.0[1];
            let w2 = r.0[2];
            let w3 = r.0[3];
            out.0[0][lane] = w0 & MASK51;
            out.0[1][lane] = ((w0 >> 51) | (w1 << 13)) & MASK51;
            out.0[2][lane] = ((w1 >> 38) | (w2 << 26)) & MASK51;
            out.0[3][lane] = ((w2 >> 25) | (w3 << 39)) & MASK51;
            out.0[4][lane] = (w3 >> 12) & MASK51;
        }
        out
    }

    #[inline]
    pub fn to_fe_array(&self) -> [FieldElement; 16] {
        let mut out = [FieldElement::ZERO; 16];
        for lane in 0..16 {
            let mut l0 = self.0[0][lane];
            let mut l1 = self.0[1][lane];
            let mut l2 = self.0[2][lane];
            let mut l3 = self.0[3][lane];
            let mut l4 = self.0[4][lane];

            let c0 = l0 >> 51; l0 &= MASK51; l1 += c0;
            let c1 = l1 >> 51; l1 &= MASK51; l2 += c1;
            let c2 = l2 >> 51; l2 &= MASK51; l3 += c2;
            let c3 = l3 >> 51; l3 &= MASK51; l4 += c3;
            let c4 = l4 >> 51; l4 &= MASK51; l0 += c4 * 19;
            let c0b = l0 >> 51; l0 &= MASK51; l1 += c0b;

            let w0 = l0 | (l1 << 51);
            let w1 = (l1 >> 13) | (l2 << 38);
            let w2 = (l2 >> 26) | (l3 << 25);
            let w3 = (l3 >> 39) | (l4 << 12);
            out[lane] = FieldElement([w0, w1, w2, w3]).reduce();
        }
        out
    }

    /// Initializes `out` to all-zero limbs without requiring `out` to be initialized beforehand.
    ///
    /// # Safety
    /// `out` must point to a valid, aligned `Fe51x16` allocation.
    #[inline]
    pub unsafe fn set_zero_raw(out: *mut Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            core::arch::asm!(
                "vsetivli zero, 16, e64, m1",
                "vmv.v.i v1, 0",
                "vse64.v v1, ({o})",
                "addi {ta}, {o}, 128",
                "vse64.v v1, ({ta})",
                "addi {ta}, {o}, 256",
                "vse64.v v1, ({ta})",
                "addi {ta}, {o}, 384",
                "vse64.v v1, ({ta})",
                "addi {ta}, {o}, 512",
                "vse64.v v1, ({ta})",
                o = in(reg) (*out).0.as_mut_ptr(),
                ta = out(reg) _,
                out("v1") _,
                options(nostack),
            );
            return;
        }
        out.write(Self::ZERO);
    }

    /// Initializes `out` to limb `[1, 0, 0, 0, 0]` across all 16 lanes without requiring prior init.
    ///
    /// # Safety
    /// `out` must point to a valid, aligned `Fe51x16` allocation.
    #[inline]
    pub unsafe fn set_one_raw(out: *mut Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            core::arch::asm!(
                "vsetivli zero, 16, e64, m1",
                "vmv.v.i v1, 1",
                "vmv.v.i v2, 0",
                "vse64.v v1, ({o})",
                "addi {ta}, {o}, 128",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 256",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 384",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 512",
                "vse64.v v2, ({ta})",
                o = in(reg) (*out).0.as_mut_ptr(),
                ta = out(reg) _,
                out("v1") _, out("v2") _,
                options(nostack),
            );
            return;
        }
        out.write(Self::ONE);
    }

    #[inline]
    pub fn set_zero(&mut self) {
        // SAFETY: `self` is a valid aligned `Fe51x16`.
        unsafe { Self::set_zero_raw(self) }
    }

    #[inline]
    pub fn set_one(&mut self) {
        // SAFETY: `self` is a valid aligned `Fe51x16`.
        unsafe { Self::set_one_raw(self) }
    }

    /// Writes `a + b` directly to `out` without zero-initializing `out` or returning 640 bytes by value.
    ///
    /// # Safety
    /// `out`, `a`, and `b` must point to valid `Fe51x16` buffers; `out` may alias `a` or `b`
    /// because all input limbs are loaded before any output limb is stored.
    #[inline]
    pub unsafe fn add_raw(out: *mut Self, a: *const Self, b: *const Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            core::arch::asm!(
                "vsetivli zero, 16, e64, m1",
                "vle64.v v1, ({a})",
                "vle64.v v6, ({b})",
                "addi {ta}, {a}, 128",
                "addi {tb}, {b}, 128",
                "vle64.v v2, ({ta})",
                "vle64.v v7, ({tb})",
                "addi {ta}, {a}, 256",
                "addi {tb}, {b}, 256",
                "vle64.v v3, ({ta})",
                "vle64.v v8, ({tb})",
                "addi {ta}, {a}, 384",
                "addi {tb}, {b}, 384",
                "vle64.v v4, ({ta})",
                "vle64.v v9, ({tb})",
                "addi {ta}, {a}, 512",
                "addi {tb}, {b}, 512",
                "vle64.v v5, ({ta})",
                "vle64.v v10, ({tb})",

                "vadd.vv v1, v1, v6",
                "vadd.vv v2, v2, v7",
                "vadd.vv v3, v3, v8",
                "vadd.vv v4, v4, v9",
                "vadd.vv v5, v5, v10",

                "vsrl.vx v11, v1, {sh51}",
                "vsrl.vx v12, v2, {sh51}",
                "vsrl.vx v13, v3, {sh51}",
                "vsrl.vx v14, v4, {sh51}",
                "vsrl.vx v15, v5, {sh51}",

                "vand.vx v1, v1, {mask51}",
                "vand.vx v2, v2, {mask51}",
                "vand.vx v3, v3, {mask51}",
                "vand.vx v4, v4, {mask51}",
                "vand.vx v5, v5, {mask51}",

                "vmul.vx v15, v15, {c19}",
                "vadd.vv v1, v1, v15",
                "vadd.vv v2, v2, v11",
                "vadd.vv v3, v3, v12",
                "vadd.vv v4, v4, v13",
                "vadd.vv v5, v5, v14",

                "vse64.v v1, ({o})",
                "addi {ta}, {o}, 128",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 256",
                "vse64.v v3, ({ta})",
                "addi {ta}, {o}, 384",
                "vse64.v v4, ({ta})",
                "addi {ta}, {o}, 512",
                "vse64.v v5, ({ta})",

                a = in(reg) (*a).0.as_ptr(),
                b = in(reg) (*b).0.as_ptr(),
                o = in(reg) (*out).0.as_mut_ptr(),
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                c19 = in(reg) 19u64,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                options(nostack),
            );
            return;
        }

        for lane in 0..16 {
            let s0 = (*a).0[0][lane] + (*b).0[0][lane];
            let s1 = (*a).0[1][lane] + (*b).0[1][lane];
            let s2 = (*a).0[2][lane] + (*b).0[2][lane];
            let s3 = (*a).0[3][lane] + (*b).0[3][lane];
            let s4 = (*a).0[4][lane] + (*b).0[4][lane];

            (*out).0[0][lane] = (s0 & MASK51) + (s4 >> 51) * 19;
            (*out).0[1][lane] = (s1 & MASK51) + (s0 >> 51);
            (*out).0[2][lane] = (s2 & MASK51) + (s1 >> 51);
            (*out).0[3][lane] = (s3 & MASK51) + (s2 >> 51);
            (*out).0[4][lane] = (s4 & MASK51) + (s3 >> 51);
        }
    }

    #[inline]
    pub fn add(&self, rhs: &Self) -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `add_raw` initializes all `5 * 16` `u64` limbs of `out`.
        unsafe {
            Self::add_raw(out.as_mut_ptr(), self, rhs);
            out.assume_init()
        }
    }

    /// Writes `a - b` directly to `out` without zero-initializing `out` or returning 640 bytes by value.
    ///
    /// # Safety
    /// `out`, `a`, and `b` must point to valid `Fe51x16` buffers (`b` limbs `< 2^51 + 4096`); `out` may alias `a` or `b`.
    #[inline]
    pub unsafe fn sub_raw(out: *mut Self, a: *const Self, b: *const Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            core::arch::asm!(
                "vsetivli zero, 16, e64, m1",
                "vle64.v v1, ({a})",
                "vle64.v v6, ({b})",
                "addi {ta}, {a}, 128",
                "addi {tb}, {b}, 128",
                "vle64.v v2, ({ta})",
                "vle64.v v7, ({tb})",
                "addi {ta}, {a}, 256",
                "addi {tb}, {b}, 256",
                "vle64.v v3, ({ta})",
                "vle64.v v8, ({tb})",
                "addi {ta}, {a}, 384",
                "addi {tb}, {b}, 384",
                "vle64.v v4, ({ta})",
                "vle64.v v9, ({tb})",
                "addi {ta}, {a}, 512",
                "addi {tb}, {b}, 512",
                "vle64.v v5, ({ta})",
                "vle64.v v10, ({tb})",

                "vadd.vx v1, v1, {tp0}",
                "vadd.vx v2, v2, {tp14}",
                "vadd.vx v3, v3, {tp14}",
                "vadd.vx v4, v4, {tp14}",
                "vadd.vx v5, v5, {tp14}",

                "vsub.vv v1, v1, v6",
                "vsub.vv v2, v2, v7",
                "vsub.vv v3, v3, v8",
                "vsub.vv v4, v4, v9",
                "vsub.vv v5, v5, v10",

                "vsrl.vx v11, v1, {sh51}",
                "vsrl.vx v12, v2, {sh51}",
                "vsrl.vx v13, v3, {sh51}",
                "vsrl.vx v14, v4, {sh51}",
                "vsrl.vx v15, v5, {sh51}",

                "vand.vx v1, v1, {mask51}",
                "vand.vx v2, v2, {mask51}",
                "vand.vx v3, v3, {mask51}",
                "vand.vx v4, v4, {mask51}",
                "vand.vx v5, v5, {mask51}",

                "vmul.vx v15, v15, {c19}",
                "vadd.vv v1, v1, v15",
                "vadd.vv v2, v2, v11",
                "vadd.vv v3, v3, v12",
                "vadd.vv v4, v4, v13",
                "vadd.vv v5, v5, v14",

                "vse64.v v1, ({o})",
                "addi {ta}, {o}, 128",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 256",
                "vse64.v v3, ({ta})",
                "addi {ta}, {o}, 384",
                "vse64.v v4, ({ta})",
                "addi {ta}, {o}, 512",
                "vse64.v v5, ({ta})",

                a = in(reg) (*a).0.as_ptr(),
                b = in(reg) (*b).0.as_ptr(),
                o = in(reg) (*out).0.as_mut_ptr(),
                tp0 = in(reg) TWO_P0,
                tp14 = in(reg) TWO_P14,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                c19 = in(reg) 19u64,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                options(nostack),
            );
            return;
        }

        for lane in 0..16 {
            let d0 = ((*a).0[0][lane] + TWO_P0) - (*b).0[0][lane];
            let d1 = ((*a).0[1][lane] + TWO_P14) - (*b).0[1][lane];
            let d2 = ((*a).0[2][lane] + TWO_P14) - (*b).0[2][lane];
            let d3 = ((*a).0[3][lane] + TWO_P14) - (*b).0[3][lane];
            let d4 = ((*a).0[4][lane] + TWO_P14) - (*b).0[4][lane];

            (*out).0[0][lane] = (d0 & MASK51) + (d4 >> 51) * 19;
            (*out).0[1][lane] = (d1 & MASK51) + (d0 >> 51);
            (*out).0[2][lane] = (d2 & MASK51) + (d1 >> 51);
            (*out).0[3][lane] = (d3 & MASK51) + (d2 >> 51);
            (*out).0[4][lane] = (d4 & MASK51) + (d3 >> 51);
        }
    }

    #[inline]
    pub fn sub(&self, rhs: &Self) -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `sub_raw` initializes all `5 * 16` `u64` limbs of `out`.
        unsafe {
            Self::sub_raw(out.as_mut_ptr(), self, rhs);
            out.assume_init()
        }
    }

    /// Writes `a * b` directly to `out` without zero-initializing `out` or returning 640 bytes by value.
    ///
    /// # Safety
    /// `out`, `a`, and `b` must point to valid `Fe51x16` buffers; `out` may alias `a` or `b`.
    #[inline]
    pub unsafe fn mul_raw(out: *mut Self, a: *const Self, b: *const Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            macro_rules! rvv_mul_only {
                () => {
                    concat!(
                        "vmul.vv   v15, v1, v6\n",
                        "vmulhu.vv v16, v1, v6\n",
                        "vmul.vv   v25, v2, v14\n", "vmulhu.vv v26, v2, v14\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v3, v13\n", "vmulhu.vv v26, v3, v13\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v4, v12\n", "vmulhu.vv v26, v4, v12\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v5, v11\n", "vmulhu.vv v26, v5, v11\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",

                        "vmul.vv   v17, v1, v7\n",
                        "vmulhu.vv v18, v1, v7\n",
                        "vmul.vv   v25, v2, v6\n",  "vmulhu.vv v26, v2, v6\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v3, v14\n", "vmulhu.vv v26, v3, v14\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v4, v13\n", "vmulhu.vv v26, v4, v13\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v5, v12\n", "vmulhu.vv v26, v5, v12\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",

                        "vmul.vv   v19, v1, v8\n",
                        "vmulhu.vv v20, v1, v8\n",
                        "vmul.vv   v25, v2, v7\n",  "vmulhu.vv v26, v2, v7\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v3, v6\n",  "vmulhu.vv v26, v3, v6\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v4, v14\n", "vmulhu.vv v26, v4, v14\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v5, v13\n", "vmulhu.vv v26, v5, v13\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",

                        "vmul.vv   v21, v1, v9\n",
                        "vmulhu.vv v22, v1, v9\n",
                        "vmul.vv   v25, v2, v8\n",  "vmulhu.vv v26, v2, v8\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v3, v7\n",  "vmulhu.vv v26, v3, v7\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v4, v6\n",  "vmulhu.vv v26, v4, v6\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v5, v14\n", "vmulhu.vv v26, v5, v14\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",

                        "vmul.vv   v23, v1, v10\n",
                        "vmulhu.vv v24, v1, v10\n",
                        "vmul.vv   v25, v2, v9\n",  "vmulhu.vv v26, v2, v9\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v3, v8\n",  "vmulhu.vv v26, v3, v8\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v4, v7\n",  "vmulhu.vv v26, v4, v7\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v5, v6\n",  "vmulhu.vv v26, v5, v6\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",

                        "vsrl.vx   v25, v15, {sh51}\n", "vsll.vi v26, v16, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v1,  v15, {mask51}\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vxm v18, v18, zero, v0\n",

                        "vsrl.vx   v25, v17, {sh51}\n", "vsll.vi v26, v18, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v2,  v17, {mask51}\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vxm v20, v20, zero, v0\n",

                        "vsrl.vx   v25, v19, {sh51}\n", "vsll.vi v26, v20, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v3,  v19, {mask51}\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vxm v22, v22, zero, v0\n",

                        "vsrl.vx   v25, v21, {sh51}\n", "vsll.vi v26, v22, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v4,  v21, {mask51}\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vxm v24, v24, zero, v0\n",

                        "vsrl.vx   v25, v23, {sh51}\n", "vsll.vi v26, v24, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v5,  v23, {mask51}\n",
                        "vmul.vx   v25, v25, {c19}\n",
                        "vadd.vv   v1,  v1,  v25\n",
                        "vsrl.vx   v25, v1,  {sh51}\n",
                        "vand.vx   v1,  v1,  {mask51}\n",
                        "vadd.vv   v2,  v2,  v25\n",
                    )
                };
            }
            core::arch::asm!(
                concat!(
                    "vsetivli zero, 16, e64, m1\n",
                    "vle64.v v1, ({a})\n",
                    "vle64.v v6, ({b})\n",
                    "addi {ta}, {a}, 128\n",
                    "addi {tb}, {b}, 128\n",
                    "vle64.v v2, ({ta})\n",
                    "vle64.v v7, ({tb})\n",
                    "addi {ta}, {a}, 256\n",
                    "addi {tb}, {b}, 256\n",
                    "vle64.v v3, ({ta})\n",
                    "vle64.v v8, ({tb})\n",
                    "addi {ta}, {a}, 384\n",
                    "addi {tb}, {b}, 384\n",
                    "vle64.v v4, ({ta})\n",
                    "vle64.v v9, ({tb})\n",
                    "addi {ta}, {a}, 512\n",
                    "addi {tb}, {b}, 512\n",
                    "vle64.v v5, ({ta})\n",
                    "vle64.v v10, ({tb})\n",
                    "vmul.vx v11, v7, {c19}\n",
                    "vmul.vx v12, v8, {c19}\n",
                    "vmul.vx v13, v9, {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",
                    rvv_mul_only!(),
                    "vse64.v   v1, ({o})\n",
                    "addi      {ta}, {o}, 128\n",
                    "vse64.v   v2, ({ta})\n",
                    "addi      {ta}, {o}, 256\n",
                    "vse64.v   v3, ({ta})\n",
                    "addi      {ta}, {o}, 384\n",
                    "vse64.v   v4, ({ta})\n",
                    "addi      {ta}, {o}, 512\n",
                    "vse64.v   v5, ({ta})\n",
                ),
                a = in(reg) (*a).0.as_ptr(),
                b = in(reg) (*b).0.as_ptr(),
                o = in(reg) (*out).0.as_mut_ptr(),
                c19 = in(reg) 19u64,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v0") _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _,
                out("v15") _, out("v16") _, out("v17") _, out("v18") _, out("v19") _,
                out("v20") _, out("v21") _, out("v22") _, out("v23") _, out("v24") _,
                out("v25") _, out("v26") _,
                options(nostack),
            );
            return;
        }

        for lane in 0..16 {
            let a0 = (*a).0[0][lane] as u128;
            let a1 = (*a).0[1][lane] as u128;
            let a2 = (*a).0[2][lane] as u128;
            let a3 = (*a).0[3][lane] as u128;
            let a4 = (*a).0[4][lane] as u128;

            let b0 = (*b).0[0][lane] as u128;
            let b1 = (*b).0[1][lane] as u128;
            let b2 = (*b).0[2][lane] as u128;
            let b3 = (*b).0[3][lane] as u128;
            let b4 = (*b).0[4][lane] as u128;

            let b1_19 = b1 * 19;
            let b2_19 = b2 * 19;
            let b3_19 = b3 * 19;
            let b4_19 = b4 * 19;

            let t0 = a0 * b0 + a1 * b4_19 + a2 * b3_19 + a3 * b2_19 + a4 * b1_19;
            let mut t1 = a0 * b1 + a1 * b0 + a2 * b4_19 + a3 * b3_19 + a4 * b2_19;
            let mut t2 = a0 * b2 + a1 * b1 + a2 * b0 + a3 * b4_19 + a4 * b3_19;
            let mut t3 = a0 * b3 + a1 * b2 + a2 * b1 + a3 * b0 + a4 * b4_19;
            let mut t4 = a0 * b4 + a1 * b3 + a2 * b2 + a3 * b1 + a4 * b0;

            let mut r0 = (t0 as u64) & MASK51;
            t1 += t0 >> 51;
            let mut r1 = (t1 as u64) & MASK51;
            t2 += t1 >> 51;
            let r2 = (t2 as u64) & MASK51;
            t3 += t2 >> 51;
            let r3 = (t3 as u64) & MASK51;
            t4 += t3 >> 51;
            let r4 = (t4 as u64) & MASK51;
            let c4 = (t4 >> 51) as u64;

            r0 += c4 * 19;
            r1 += r0 >> 51;
            r0 &= MASK51;

            (*out).0[0][lane] = r0;
            (*out).0[1][lane] = r1;
            (*out).0[2][lane] = r2;
            (*out).0[3][lane] = r3;
            (*out).0[4][lane] = r4;
        }
    }

    #[inline]
    pub fn mul(&self, rhs: &Self) -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `mul_raw` initializes all `5 * 16` `u64` limbs of `out`.
        unsafe {
            Self::mul_raw(out.as_mut_ptr(), self, rhs);
            out.assume_init()
        }
    }

    /// Writes `a^2` directly to `out` without zero-initializing `out` or returning 640 bytes by value.
    ///
    /// # Safety
    /// `out` and `a` must point to valid `Fe51x16` buffers; `out` may alias `a`.
    #[inline]
    pub unsafe fn square_raw(out: *mut Self, a: *const Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            core::arch::asm!(
                "vsetivli zero, 16, e64, m1",
                "vle64.v v1, ({a})",
                "addi {ta}, {a}, 128",
                "vle64.v v2, ({ta})",
                "addi {ta}, {a}, 256",
                "vle64.v v3, ({ta})",
                "addi {ta}, {a}, 384",
                "vle64.v v4, ({ta})",
                "addi {ta}, {a}, 512",
                "vle64.v v5, ({ta})",

                "vadd.vv v6,  v1, v1",        // 2 * a0
                "vadd.vv v7,  v2, v2",        // 2 * a1
                "vmul.vx v8,  v5, {c19}",     // 19 * a4
                "vmul.vx v9,  v4, {c19}",     // 19 * a3
                "vmul.vx v12, v4, {c38}",     // 38 * a3
                "vmul.vx v13, v5, {c38}",     // 38 * a4

                // t0 = a0*a0 + a1*(38*a4) + a2*(38*a3)
                "vmul.vv   v15, v1, v1",
                "vmulhu.vv v16, v1, v1",
                "vmul.vv   v25, v2, v13", "vmulhu.vv v26, v2, v13",
                "vadd.vv   v15, v15, v25", "vmsltu.vv v0, v15, v25", "vadc.vvm v16, v16, v26, v0",
                "vmul.vv   v25, v3, v12", "vmulhu.vv v26, v3, v12",
                "vadd.vv   v15, v15, v25", "vmsltu.vv v0, v15, v25", "vadc.vvm v16, v16, v26, v0",

                // t1 = (2*a0)*a1 + a2*(38*a4) + a3*(19*a3)
                "vmul.vv   v17, v6, v2",
                "vmulhu.vv v18, v6, v2",
                "vmul.vv   v25, v3, v13", "vmulhu.vv v26, v3, v13",
                "vadd.vv   v17, v17, v25", "vmsltu.vv v0, v17, v25", "vadc.vvm v18, v18, v26, v0",
                "vmul.vv   v25, v4, v9",  "vmulhu.vv v26, v4, v9",
                "vadd.vv   v17, v17, v25", "vmsltu.vv v0, v17, v25", "vadc.vvm v18, v18, v26, v0",

                // t2 = (2*a0)*a2 + a1*a1 + a3*(38*a4)
                "vmul.vv   v19, v6, v3",
                "vmulhu.vv v20, v6, v3",
                "vmul.vv   v25, v2, v2",  "vmulhu.vv v26, v2, v2",
                "vadd.vv   v19, v19, v25", "vmsltu.vv v0, v19, v25", "vadc.vvm v20, v20, v26, v0",
                "vmul.vv   v25, v4, v13", "vmulhu.vv v26, v4, v13",
                "vadd.vv   v19, v19, v25", "vmsltu.vv v0, v19, v25", "vadc.vvm v20, v20, v26, v0",

                // t3 = (2*a0)*a3 + (2*a1)*a2 + a4*(19*a4)
                "vmul.vv   v21, v6, v4",
                "vmulhu.vv v22, v6, v4",
                "vmul.vv   v25, v7, v3",  "vmulhu.vv v26, v7, v3",
                "vadd.vv   v21, v21, v25", "vmsltu.vv v0, v21, v25", "vadc.vvm v22, v22, v26, v0",
                "vmul.vv   v25, v5, v8",  "vmulhu.vv v26, v5, v8",
                "vadd.vv   v21, v21, v25", "vmsltu.vv v0, v21, v25", "vadc.vvm v22, v22, v26, v0",

                // t4 = (2*a0)*a4 + (2*a1)*a3 + a2*a2
                "vmul.vv   v23, v6, v5",
                "vmulhu.vv v24, v6, v5",
                "vmul.vv   v25, v7, v4",  "vmulhu.vv v26, v7, v4",
                "vadd.vv   v23, v23, v25", "vmsltu.vv v0, v23, v25", "vadc.vvm v24, v24, v26, v0",
                "vmul.vv   v25, v3, v3",  "vmulhu.vv v26, v3, v3",
                "vadd.vv   v23, v23, v25", "vmsltu.vv v0, v23, v25", "vadc.vvm v24, v24, v26, v0",

                "vsrl.vx   v25, v15, {sh51}", "vsll.vi v26, v16, 13", "vor.vv v25, v25, v26",
                "vand.vx   v1,  v15, {mask51}",
                "vadd.vv   v17, v17, v25", "vmsltu.vv v0, v17, v25", "vadc.vxm v18, v18, zero, v0",

                "vsrl.vx   v25, v17, {sh51}", "vsll.vi v26, v18, 13", "vor.vv v25, v25, v26",
                "vand.vx   v2,  v17, {mask51}",
                "vadd.vv   v19, v19, v25", "vmsltu.vv v0, v19, v25", "vadc.vxm v20, v20, zero, v0",

                "vsrl.vx   v25, v19, {sh51}", "vsll.vi v26, v20, 13", "vor.vv v25, v25, v26",
                "vand.vx   v3,  v19, {mask51}",
                "vadd.vv   v21, v21, v25", "vmsltu.vv v0, v21, v25", "vadc.vxm v22, v22, zero, v0",

                "vsrl.vx   v25, v21, {sh51}", "vsll.vi v26, v22, 13", "vor.vv v25, v25, v26",
                "vand.vx   v4,  v21, {mask51}",
                "vadd.vv   v23, v23, v25", "vmsltu.vv v0, v23, v25", "vadc.vxm v24, v24, zero, v0",

                "vsrl.vx   v25, v23, {sh51}", "vsll.vi v26, v24, 13", "vor.vv v25, v25, v26",
                "vand.vx   v5,  v23, {mask51}",
                "vmul.vx   v25, v25, {c19}",
                "vadd.vv   v1,  v1,  v25",
                "vsrl.vx   v25, v1,  {sh51}",
                "vand.vx   v1,  v1,  {mask51}",
                "vadd.vv   v2,  v2,  v25",

                "vse64.v   v1, ({o})",
                "addi      {ta}, {o}, 128",
                "vse64.v   v2, ({ta})",
                "addi      {ta}, {o}, 256",
                "vse64.v   v3, ({ta})",
                "addi      {ta}, {o}, 384",
                "vse64.v   v4, ({ta})",
                "addi      {ta}, {o}, 512",
                "vse64.v   v5, ({ta})",

                a = in(reg) (*a).0.as_ptr(),
                o = in(reg) (*out).0.as_mut_ptr(),
                c19 = in(reg) 19u64,
                c38 = in(reg) 38u64,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                ta = out(reg) _,
                out("v0") _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _,
                out("v12") _, out("v13") _,
                out("v15") _, out("v16") _, out("v17") _, out("v18") _, out("v19") _,
                out("v20") _, out("v21") _, out("v22") _, out("v23") _, out("v24") _,
                out("v25") _, out("v26") _,
                options(nostack),
            );
            return;
        }

        for lane in 0..16 {
            let a0 = (*a).0[0][lane] as u128;
            let a1 = (*a).0[1][lane] as u128;
            let a2 = (*a).0[2][lane] as u128;
            let a3 = (*a).0[3][lane] as u128;
            let a4 = (*a).0[4][lane] as u128;

            let a0_2 = a0 * 2;
            let a1_2 = a1 * 2;
            let a3_19 = a3 * 19;
            let a4_19 = a4 * 19;
            let a3_38 = a3 * 38;
            let a4_38 = a4 * 38;

            let t0 = a0 * a0 + a1 * a4_38 + a2 * a3_38;
            let mut t1 = a0_2 * a1 + a2 * a4_38 + a3 * a3_19;
            let mut t2 = a0_2 * a2 + a1 * a1 + a3 * a4_38;
            let mut t3 = a0_2 * a3 + a1_2 * a2 + a4 * a4_19;
            let mut t4 = a0_2 * a4 + a1_2 * a3 + a2 * a2;

            let mut r0 = (t0 as u64) & MASK51;
            t1 += t0 >> 51;
            let mut r1 = (t1 as u64) & MASK51;
            t2 += t1 >> 51;
            let r2 = (t2 as u64) & MASK51;
            t3 += t2 >> 51;
            let r3 = (t3 as u64) & MASK51;
            t4 += t3 >> 51;
            let r4 = (t4 as u64) & MASK51;
            let c4 = (t4 >> 51) as u64;

            r0 += c4 * 19;
            r1 += r0 >> 51;
            r0 &= MASK51;

            (*out).0[0][lane] = r0;
            (*out).0[1][lane] = r1;
            (*out).0[2][lane] = r2;
            (*out).0[3][lane] = r3;
            (*out).0[4][lane] = r4;
        }
    }

    #[inline]
    pub fn square(&self) -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `square_raw` initializes all `5 * 16` `u64` limbs of `out`.
        unsafe {
            Self::square_raw(out.as_mut_ptr(), self);
            out.assume_init()
        }
    }

    /// Fused first half of 16-lane mixed extended addition (`madd`):
    /// computes `a = (y + x) * q_ypx`, `b = (y - x) * q_ymx`, `*rx_out = a - b`, `*ry_out = a + b`
    /// in a single RVV `VLEN=1024` register block (`20` loads + `10` stores instead of `60` loads + `30` stores).
    ///
    /// # Safety
    /// All pointers must reference valid `Fe51x16` allocations; `rx_out` and `ry_out` must not alias
    /// `y`, `x`, `q_ypx`, `q_ymx`, or each other.
    #[inline]
    pub unsafe fn madd_pre_raw(
        rx_out: *mut Self,
        ry_out: *mut Self,
        y: *const Self,
        x: *const Self,
        q_ypx: *const Self,
        q_ymx: *const Self,
    ) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            macro_rules! rvv_mul_core {
                () => {
                    concat!(
                        "vmul.vv   v15, v1, v6\n",  "vmulhu.vv v16, v1, v6\n",
                        "vmul.vv   v25, v2, v14\n", "vmulhu.vv v26, v2, v14\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v3, v13\n", "vmulhu.vv v26, v3, v13\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v4, v12\n", "vmulhu.vv v26, v4, v12\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v5, v11\n", "vmulhu.vv v26, v5, v11\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",

                        "vmul.vv   v17, v1, v7\n",  "vmulhu.vv v18, v1, v7\n",
                        "vmul.vv   v25, v2, v6\n",  "vmulhu.vv v26, v2, v6\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v3, v14\n", "vmulhu.vv v26, v3, v14\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v4, v13\n", "vmulhu.vv v26, v4, v13\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v5, v12\n", "vmulhu.vv v26, v5, v12\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",

                        "vmul.vv   v19, v1, v8\n",  "vmulhu.vv v20, v1, v8\n",
                        "vmul.vv   v25, v2, v7\n",  "vmulhu.vv v26, v2, v7\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v3, v6\n",  "vmulhu.vv v26, v3, v6\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v4, v14\n", "vmulhu.vv v26, v4, v14\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v5, v13\n", "vmulhu.vv v26, v5, v13\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",

                        "vmul.vv   v21, v1, v9\n",  "vmulhu.vv v22, v1, v9\n",
                        "vmul.vv   v25, v2, v8\n",  "vmulhu.vv v26, v2, v8\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v3, v7\n",  "vmulhu.vv v26, v3, v7\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v4, v6\n",  "vmulhu.vv v26, v4, v6\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v5, v14\n", "vmulhu.vv v26, v5, v14\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",

                        "vmul.vv   v23, v1, v10\n", "vmulhu.vv v24, v1, v10\n",
                        "vmul.vv   v25, v2, v9\n",  "vmulhu.vv v26, v2, v9\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v3, v8\n",  "vmulhu.vv v26, v3, v8\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v4, v7\n",  "vmulhu.vv v26, v4, v7\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v5, v6\n",  "vmulhu.vv v26, v5, v6\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",

                        "vsrl.vx   v25, v15, {sh51}\n", "vsll.vi v26, v16, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v1,  v15, {mask51}\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vxm v18, v18, zero, v0\n",

                        "vsrl.vx   v25, v17, {sh51}\n", "vsll.vi v26, v18, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v2,  v17, {mask51}\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vxm v20, v20, zero, v0\n",

                        "vsrl.vx   v25, v19, {sh51}\n", "vsll.vi v26, v20, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v3,  v19, {mask51}\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vxm v22, v22, zero, v0\n",

                        "vsrl.vx   v25, v21, {sh51}\n", "vsll.vi v26, v22, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v4,  v21, {mask51}\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vxm v24, v24, zero, v0\n",

                        "vsrl.vx   v25, v23, {sh51}\n", "vsll.vi v26, v24, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v5,  v23, {mask51}\n",
                        "vmul.vx   v25, v25, {c19}\n",
                        "vadd.vv   v1,  v1,  v25\n",
                        "vsrl.vx   v25, v1,  {sh51}\n",
                        "vand.vx   v1,  v1,  {mask51}\n",
                        "vadd.vv   v2,  v2,  v25\n",
                    )
                };
            }
            core::arch::asm!(
                concat!(
                    "vsetivli zero, 16, e64, m1\n",
                    // Load y -> v1..v5, x -> v6..v10
                    "vle64.v v1, ({y})\n",
                    "vle64.v v6, ({x})\n",
                    "addi {ta}, {y}, 128\n", "addi {tb}, {x}, 128\n",
                    "vle64.v v2, ({ta})\n",  "vle64.v v7, ({tb})\n",
                    "addi {ta}, {y}, 256\n", "addi {tb}, {x}, 256\n",
                    "vle64.v v3, ({ta})\n",  "vle64.v v8, ({tb})\n",
                    "addi {ta}, {y}, 384\n", "addi {tb}, {x}, 384\n",
                    "vle64.v v4, ({ta})\n",  "vle64.v v9, ({tb})\n",
                    "addi {ta}, {y}, 512\n", "addi {tb}, {x}, 512\n",
                    "vle64.v v5, ({ta})\n",  "vle64.v v10, ({tb})\n",

                    // ymx = y - x -> v27..v31
                    "vadd.vx v11, v1, {tp0}\n",
                    "vadd.vx v12, v2, {tp14}\n",
                    "vadd.vx v13, v3, {tp14}\n",
                    "vadd.vx v14, v4, {tp14}\n",
                    "vadd.vx v15, v5, {tp14}\n",
                    "vsub.vv v11, v11, v6\n",
                    "vsub.vv v12, v12, v7\n",
                    "vsub.vv v13, v13, v8\n",
                    "vsub.vv v14, v14, v9\n",
                    "vsub.vv v15, v15, v10\n",
                    "vsrl.vx v16, v11, {sh51}\n",
                    "vsrl.vx v17, v12, {sh51}\n",
                    "vsrl.vx v18, v13, {sh51}\n",
                    "vsrl.vx v19, v14, {sh51}\n",
                    "vsrl.vx v20, v15, {sh51}\n",
                    "vand.vx v27, v11, {mask51}\n",
                    "vand.vx v28, v12, {mask51}\n",
                    "vand.vx v29, v13, {mask51}\n",
                    "vand.vx v30, v14, {mask51}\n",
                    "vand.vx v31, v15, {mask51}\n",
                    "vmul.vx v20, v20, {c19}\n",
                    "vadd.vv v27, v27, v20\n",
                    "vadd.vv v28, v28, v16\n",
                    "vadd.vv v29, v29, v17\n",
                    "vadd.vv v30, v30, v18\n",
                    "vadd.vv v31, v31, v19\n",

                    // ypx = y + x -> v1..v5
                    "vadd.vv v1, v1, v6\n",
                    "vadd.vv v2, v2, v7\n",
                    "vadd.vv v3, v3, v8\n",
                    "vadd.vv v4, v4, v9\n",
                    "vadd.vv v5, v5, v10\n",
                    "vsrl.vx v16, v1, {sh51}\n",
                    "vsrl.vx v17, v2, {sh51}\n",
                    "vsrl.vx v18, v3, {sh51}\n",
                    "vsrl.vx v19, v4, {sh51}\n",
                    "vsrl.vx v20, v5, {sh51}\n",
                    "vand.vx v1, v1, {mask51}\n",
                    "vand.vx v2, v2, {mask51}\n",
                    "vand.vx v3, v3, {mask51}\n",
                    "vand.vx v4, v4, {mask51}\n",
                    "vand.vx v5, v5, {mask51}\n",
                    "vmul.vx v20, v20, {c19}\n",
                    "vadd.vv v1, v1, v20\n",
                    "vadd.vv v2, v2, v16\n",
                    "vadd.vv v3, v3, v17\n",
                    "vadd.vv v4, v4, v18\n",
                    "vadd.vv v5, v5, v19\n",

                    // Load q_ypx -> v6..v10, multiply a = ypx * q_ypx -> v1..v5 (ymx stays in v27..v31)
                    "vle64.v v6, ({qypx})\n",
                    "addi {tb}, {qypx}, 128\n", "vle64.v v7, ({tb})\n",
                    "addi {tb}, {qypx}, 256\n", "vle64.v v8, ({tb})\n",
                    "addi {tb}, {qypx}, 384\n", "vle64.v v9, ({tb})\n",
                    "addi {tb}, {qypx}, 512\n", "vle64.v v10, ({tb})\n",
                    "vmul.vx v11, v7, {c19}\n",
                    "vmul.vx v12, v8, {c19}\n",
                    "vmul.vx v13, v9, {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",
                    rvv_mul_core!(),

                    // Swap a (v1..v5) <-> ymx (v27..v31)
                    "vmv.v.v v6,  v1\n",  "vmv.v.v v1, v27\n", "vmv.v.v v27, v6\n",
                    "vmv.v.v v7,  v2\n",  "vmv.v.v v2, v28\n", "vmv.v.v v28, v7\n",
                    "vmv.v.v v8,  v3\n",  "vmv.v.v v3, v29\n", "vmv.v.v v29, v8\n",
                    "vmv.v.v v9,  v4\n",  "vmv.v.v v4, v30\n", "vmv.v.v v30, v9\n",
                    "vmv.v.v v10, v5\n",  "vmv.v.v v5, v31\n", "vmv.v.v v31, v10\n",

                    // Load q_ymx -> v6..v10, multiply b = ymx * q_ymx -> v1..v5 (a stays in v27..v31)
                    "vle64.v v6, ({qymx})\n",
                    "addi {tb}, {qymx}, 128\n", "vle64.v v7, ({tb})\n",
                    "addi {tb}, {qymx}, 256\n", "vle64.v v8, ({tb})\n",
                    "addi {tb}, {qymx}, 384\n", "vle64.v v9, ({tb})\n",
                    "addi {tb}, {qymx}, 512\n", "vle64.v v10, ({tb})\n",
                    "vmul.vx v11, v7, {c19}\n",
                    "vmul.vx v12, v8, {c19}\n",
                    "vmul.vx v13, v9, {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",
                    rvv_mul_core!(),

                    // rx = a - b -> rx_out (a in v27..v31, b in v1..v5)
                    "vadd.vx v6,  v27, {tp0}\n",
                    "vadd.vx v7,  v28, {tp14}\n",
                    "vadd.vx v8,  v29, {tp14}\n",
                    "vadd.vx v9,  v30, {tp14}\n",
                    "vadd.vx v10, v31, {tp14}\n",
                    "vsub.vv v6,  v6,  v1\n",
                    "vsub.vv v7,  v7,  v2\n",
                    "vsub.vv v8,  v8,  v3\n",
                    "vsub.vv v9,  v9,  v4\n",
                    "vsub.vv v10, v10, v5\n",
                    "vsrl.vx v11, v6,  {sh51}\n",
                    "vsrl.vx v12, v7,  {sh51}\n",
                    "vsrl.vx v13, v8,  {sh51}\n",
                    "vsrl.vx v14, v9,  {sh51}\n",
                    "vsrl.vx v15, v10, {sh51}\n",
                    "vand.vx v6,  v6,  {mask51}\n",
                    "vand.vx v7,  v7,  {mask51}\n",
                    "vand.vx v8,  v8,  {mask51}\n",
                    "vand.vx v9,  v9,  {mask51}\n",
                    "vand.vx v10, v10, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v6,  v6,  v15\n",
                    "vadd.vv v7,  v7,  v11\n",
                    "vadd.vv v8,  v8,  v12\n",
                    "vadd.vv v9,  v9,  v13\n",
                    "vadd.vv v10, v10, v14\n",
                    "vse64.v v6,  ({orx})\n",
                    "addi {ta}, {orx}, 128\n", "vse64.v v7,  ({ta})\n",
                    "addi {ta}, {orx}, 256\n", "vse64.v v8,  ({ta})\n",
                    "addi {ta}, {orx}, 384\n", "vse64.v v9,  ({ta})\n",
                    "addi {ta}, {orx}, 512\n", "vse64.v v10, ({ta})\n",

                    // ry = a + b -> ry_out
                    "vadd.vv v27, v27, v1\n",
                    "vadd.vv v28, v28, v2\n",
                    "vadd.vv v29, v29, v3\n",
                    "vadd.vv v30, v30, v4\n",
                    "vadd.vv v31, v31, v5\n",
                    "vsrl.vx v11, v27, {sh51}\n",
                    "vsrl.vx v12, v28, {sh51}\n",
                    "vsrl.vx v13, v29, {sh51}\n",
                    "vsrl.vx v14, v30, {sh51}\n",
                    "vsrl.vx v15, v31, {sh51}\n",
                    "vand.vx v27, v27, {mask51}\n",
                    "vand.vx v28, v28, {mask51}\n",
                    "vand.vx v29, v29, {mask51}\n",
                    "vand.vx v30, v30, {mask51}\n",
                    "vand.vx v31, v31, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v27, v27, v15\n",
                    "vadd.vv v28, v28, v11\n",
                    "vadd.vv v29, v29, v12\n",
                    "vadd.vv v30, v30, v13\n",
                    "vadd.vv v31, v31, v14\n",
                    "vse64.v v27, ({ory})\n",
                    "addi {ta}, {ory}, 128\n", "vse64.v v28, ({ta})\n",
                    "addi {ta}, {ory}, 256\n", "vse64.v v29, ({ta})\n",
                    "addi {ta}, {ory}, 384\n", "vse64.v v30, ({ta})\n",
                    "addi {ta}, {ory}, 512\n", "vse64.v v31, ({ta})\n",
                ),
                y = in(reg) (*y).0.as_ptr(),
                x = in(reg) (*x).0.as_ptr(),
                qypx = in(reg) (*q_ypx).0.as_ptr(),
                qymx = in(reg) (*q_ymx).0.as_ptr(),
                orx = in(reg) (*rx_out).0.as_mut_ptr(),
                ory = in(reg) (*ry_out).0.as_mut_ptr(),
                tp0 = in(reg) TWO_P0,
                tp14 = in(reg) TWO_P14,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                c19 = in(reg) 19u64,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v0") _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _,
                out("v21") _, out("v22") _, out("v23") _, out("v24") _, out("v25") _,
                out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _,
                out("v31") _,
                options(nostack),
            );
            return;
        }

        let mut t0 = core::mem::MaybeUninit::<Self>::uninit();
        let mut t1 = core::mem::MaybeUninit::<Self>::uninit();
        Self::add_raw(t0.as_mut_ptr(), y, x);
        Self::sub_raw(t1.as_mut_ptr(), y, x);
        Self::mul_raw(t0.as_mut_ptr(), t0.as_ptr(), q_ypx);
        Self::mul_raw(t1.as_mut_ptr(), t1.as_ptr(), q_ymx);
        Self::sub_raw(rx_out, t0.as_ptr(), t1.as_ptr());
        Self::add_raw(ry_out, t0.as_ptr(), t1.as_ptr());
    }

    /// Fused second half of 16-lane mixed extended addition (`P3 + Precomp -> P3`):
    /// computes `c = pt * q_xy2d`, `d = 2 * pz`, `rz = d + c`, `rt = d - c`, and writes
    /// `*ox = rx * rt`, `*oz = rz * rt`, `*oy = rz * ry`, `*ot = rx * ry` keeping `(rz, rt, ry)`
    /// in vector registers across shared-operand multiplications.
    ///
    /// # Safety
    /// All pointers must reference valid `Fe51x16` allocations; `ox, oy, oz, ot` may alias `pt, pz`
    /// (inputs `pt, pz` are consumed before any store to `ox, oy, oz, ot`), and must not alias `rx` or `ry`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn madd_post_p3_raw(
        ox: *mut Self,
        oy: *mut Self,
        oz: *mut Self,
        ot: *mut Self,
        pt: *const Self,
        pz: *const Self,
        q_xy2d: *const Self,
        rx: *const Self,
        ry: *const Self,
    ) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            macro_rules! rvv_mul_core {
                () => {
                    concat!(
                        "vmul.vv   v15, v1, v6\n",  "vmulhu.vv v16, v1, v6\n",
                        "vmul.vv   v25, v2, v14\n", "vmulhu.vv v26, v2, v14\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v3, v13\n", "vmulhu.vv v26, v3, v13\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v4, v12\n", "vmulhu.vv v26, v4, v12\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v5, v11\n", "vmulhu.vv v26, v5, v11\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",

                        "vmul.vv   v17, v1, v7\n",  "vmulhu.vv v18, v1, v7\n",
                        "vmul.vv   v25, v2, v6\n",  "vmulhu.vv v26, v2, v6\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v3, v14\n", "vmulhu.vv v26, v3, v14\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v4, v13\n", "vmulhu.vv v26, v4, v13\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v5, v12\n", "vmulhu.vv v26, v5, v12\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",

                        "vmul.vv   v19, v1, v8\n",  "vmulhu.vv v20, v1, v8\n",
                        "vmul.vv   v25, v2, v7\n",  "vmulhu.vv v26, v2, v7\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v3, v6\n",  "vmulhu.vv v26, v3, v6\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v4, v14\n", "vmulhu.vv v26, v4, v14\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v5, v13\n", "vmulhu.vv v26, v5, v13\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",

                        "vmul.vv   v21, v1, v9\n",  "vmulhu.vv v22, v1, v9\n",
                        "vmul.vv   v25, v2, v8\n",  "vmulhu.vv v26, v2, v8\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v3, v7\n",  "vmulhu.vv v26, v3, v7\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v4, v6\n",  "vmulhu.vv v26, v4, v6\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v5, v14\n", "vmulhu.vv v26, v5, v14\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",

                        "vmul.vv   v23, v1, v10\n", "vmulhu.vv v24, v1, v10\n",
                        "vmul.vv   v25, v2, v9\n",  "vmulhu.vv v26, v2, v9\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v3, v8\n",  "vmulhu.vv v26, v3, v8\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v4, v7\n",  "vmulhu.vv v26, v4, v7\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v5, v6\n",  "vmulhu.vv v26, v5, v6\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",

                        "vsrl.vx   v25, v15, {sh51}\n", "vsll.vi v26, v16, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v1,  v15, {mask51}\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vxm v18, v18, zero, v0\n",

                        "vsrl.vx   v25, v17, {sh51}\n", "vsll.vi v26, v18, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v2,  v17, {mask51}\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vxm v20, v20, zero, v0\n",

                        "vsrl.vx   v25, v19, {sh51}\n", "vsll.vi v26, v20, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v3,  v19, {mask51}\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vxm v22, v22, zero, v0\n",

                        "vsrl.vx   v25, v21, {sh51}\n", "vsll.vi v26, v22, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v4,  v21, {mask51}\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vxm v24, v24, zero, v0\n",

                        "vsrl.vx   v25, v23, {sh51}\n", "vsll.vi v26, v24, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v5,  v23, {mask51}\n",
                        "vmul.vx   v25, v25, {c19}\n",
                        "vadd.vv   v1,  v1,  v25\n",
                        "vsrl.vx   v25, v1,  {sh51}\n",
                        "vand.vx   v1,  v1,  {mask51}\n",
                        "vadd.vv   v2,  v2,  v25\n",
                    )
                };
            }
            core::arch::asm!(
                concat!(
                    "vsetivli zero, 16, e64, m1\n",
                    // c = pt * q_xy2d -> v1..v5
                    "vle64.v v1, ({pt})\n",
                    "vle64.v v6, ({qxy})\n",
                    "addi {ta}, {pt}, 128\n", "addi {tb}, {qxy}, 128\n",
                    "vle64.v v2, ({ta})\n",   "vle64.v v7, ({tb})\n",
                    "addi {ta}, {pt}, 256\n", "addi {tb}, {qxy}, 256\n",
                    "vle64.v v3, ({ta})\n",   "vle64.v v8, ({tb})\n",
                    "addi {ta}, {pt}, 384\n", "addi {tb}, {qxy}, 384\n",
                    "vle64.v v4, ({ta})\n",   "vle64.v v9, ({tb})\n",
                    "addi {ta}, {pt}, 512\n", "addi {tb}, {qxy}, 512\n",
                    "vle64.v v5, ({ta})\n",   "vle64.v v10, ({tb})\n",
                    "vmul.vx v11, v7, {c19}\n",
                    "vmul.vx v12, v8, {c19}\n",
                    "vmul.vx v13, v9, {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",
                    rvv_mul_core!(),

                    // Load pz -> v6..v10 (all self inputs now consumed!), d = 2 * pz -> v6..v10
                    "vle64.v v6, ({pz})\n",
                    "addi {tb}, {pz}, 128\n", "vle64.v v7, ({tb})\n",
                    "addi {tb}, {pz}, 256\n", "vle64.v v8, ({tb})\n",
                    "addi {tb}, {pz}, 384\n", "vle64.v v9, ({tb})\n",
                    "addi {tb}, {pz}, 512\n", "vle64.v v10, ({tb})\n",
                    "vadd.vv v6,  v6,  v6\n",
                    "vadd.vv v7,  v7,  v7\n",
                    "vadd.vv v8,  v8,  v8\n",
                    "vadd.vv v9,  v9,  v9\n",
                    "vadd.vv v10, v10, v10\n",
                    "vsrl.vx v11, v6,  {sh51}\n",
                    "vsrl.vx v12, v7,  {sh51}\n",
                    "vsrl.vx v13, v8,  {sh51}\n",
                    "vsrl.vx v14, v9,  {sh51}\n",
                    "vsrl.vx v15, v10, {sh51}\n",
                    "vand.vx v6,  v6,  {mask51}\n",
                    "vand.vx v7,  v7,  {mask51}\n",
                    "vand.vx v8,  v8,  {mask51}\n",
                    "vand.vx v9,  v9,  {mask51}\n",
                    "vand.vx v10, v10, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v6,  v6,  v15\n",
                    "vadd.vv v7,  v7,  v11\n",
                    "vadd.vv v8,  v8,  v12\n",
                    "vadd.vv v9,  v9,  v13\n",
                    "vadd.vv v10, v10, v14\n",

                    // rz = d + c -> v27..v31
                    "vadd.vv v27, v6,  v1\n",
                    "vadd.vv v28, v7,  v2\n",
                    "vadd.vv v29, v8,  v3\n",
                    "vadd.vv v30, v9,  v4\n",
                    "vadd.vv v31, v10, v5\n",
                    "vsrl.vx v11, v27, {sh51}\n",
                    "vsrl.vx v12, v28, {sh51}\n",
                    "vsrl.vx v13, v29, {sh51}\n",
                    "vsrl.vx v14, v30, {sh51}\n",
                    "vsrl.vx v15, v31, {sh51}\n",
                    "vand.vx v27, v27, {mask51}\n",
                    "vand.vx v28, v28, {mask51}\n",
                    "vand.vx v29, v29, {mask51}\n",
                    "vand.vx v30, v30, {mask51}\n",
                    "vand.vx v31, v31, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v27, v27, v15\n",
                    "vadd.vv v28, v28, v11\n",
                    "vadd.vv v29, v29, v12\n",
                    "vadd.vv v30, v30, v13\n",
                    "vadd.vv v31, v31, v14\n",

                    // rt = d - c -> v6..v10, 19 * rt[1..4] -> v11..v14
                    "vadd.vx v6,  v6,  {tp0}\n",
                    "vadd.vx v7,  v7,  {tp14}\n",
                    "vadd.vx v8,  v8,  {tp14}\n",
                    "vadd.vx v9,  v9,  {tp14}\n",
                    "vadd.vx v10, v10, {tp14}\n",
                    "vsub.vv v6,  v6,  v1\n",
                    "vsub.vv v7,  v7,  v2\n",
                    "vsub.vv v8,  v8,  v3\n",
                    "vsub.vv v9,  v9,  v4\n",
                    "vsub.vv v10, v10, v5\n",
                    "vsrl.vx v11, v6,  {sh51}\n",
                    "vsrl.vx v12, v7,  {sh51}\n",
                    "vsrl.vx v13, v8,  {sh51}\n",
                    "vsrl.vx v14, v9,  {sh51}\n",
                    "vsrl.vx v15, v10, {sh51}\n",
                    "vand.vx v6,  v6,  {mask51}\n",
                    "vand.vx v7,  v7,  {mask51}\n",
                    "vand.vx v8,  v8,  {mask51}\n",
                    "vand.vx v9,  v9,  {mask51}\n",
                    "vand.vx v10, v10, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v6,  v6,  v15\n",
                    "vadd.vv v7,  v7,  v11\n",
                    "vadd.vv v8,  v8,  v12\n",
                    "vadd.vv v9,  v9,  v13\n",
                    "vadd.vv v10, v10, v14\n",
                    "vmul.vx v11, v7,  {c19}\n",
                    "vmul.vx v12, v8,  {c19}\n",
                    "vmul.vx v13, v9,  {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",

                    // 1) ox = rx * rt
                    "vle64.v v1, ({rx})\n",
                    "addi {ta}, {rx}, 128\n", "vle64.v v2, ({ta})\n",
                    "addi {ta}, {rx}, 256\n", "vle64.v v3, ({ta})\n",
                    "addi {ta}, {rx}, 384\n", "vle64.v v4, ({ta})\n",
                    "addi {ta}, {rx}, 512\n", "vle64.v v5, ({ta})\n",
                    rvv_mul_core!(),
                    "vse64.v v1, ({ox})\n",
                    "addi {ta}, {ox}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {ox}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {ox}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {ox}, 512\n", "vse64.v v5, ({ta})\n",

                    // 2) oz = rz * rt (rt still in v6..v14, rz in v27..v31!)
                    "vmv.v.v v1, v27\n",
                    "vmv.v.v v2, v28\n",
                    "vmv.v.v v3, v29\n",
                    "vmv.v.v v4, v30\n",
                    "vmv.v.v v5, v31\n",
                    rvv_mul_core!(),
                    "vse64.v v1, ({oz})\n",
                    "addi {ta}, {oz}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {oz}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {oz}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {oz}, 512\n", "vse64.v v5, ({ta})\n",

                    // Load ry -> v6..v14
                    "vle64.v v6, ({ry})\n",
                    "addi {tb}, {ry}, 128\n", "vle64.v v7, ({tb})\n",
                    "addi {tb}, {ry}, 256\n", "vle64.v v8, ({tb})\n",
                    "addi {tb}, {ry}, 384\n", "vle64.v v9, ({tb})\n",
                    "addi {tb}, {ry}, 512\n", "vle64.v v10, ({tb})\n",
                    "vmul.vx v11, v7,  {c19}\n",
                    "vmul.vx v12, v8,  {c19}\n",
                    "vmul.vx v13, v9,  {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",

                    // 3) oy = rz * ry
                    "vmv.v.v v1, v27\n",
                    "vmv.v.v v2, v28\n",
                    "vmv.v.v v3, v29\n",
                    "vmv.v.v v4, v30\n",
                    "vmv.v.v v5, v31\n",
                    rvv_mul_core!(),
                    "vse64.v v1, ({oy})\n",
                    "addi {ta}, {oy}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {oy}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {oy}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {oy}, 512\n", "vse64.v v5, ({ta})\n",

                    // 4) ot = rx * ry (ry still in v6..v14!)
                    "vle64.v v1, ({rx})\n",
                    "addi {ta}, {rx}, 128\n", "vle64.v v2, ({ta})\n",
                    "addi {ta}, {rx}, 256\n", "vle64.v v3, ({ta})\n",
                    "addi {ta}, {rx}, 384\n", "vle64.v v4, ({ta})\n",
                    "addi {ta}, {rx}, 512\n", "vle64.v v5, ({ta})\n",
                    rvv_mul_core!(),
                    "vse64.v v1, ({ot})\n",
                    "addi {ta}, {ot}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {ot}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {ot}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {ot}, 512\n", "vse64.v v5, ({ta})\n",
                ),
                ox = in(reg) (*ox).0.as_mut_ptr(),
                oy = in(reg) (*oy).0.as_mut_ptr(),
                oz = in(reg) (*oz).0.as_mut_ptr(),
                ot = in(reg) (*ot).0.as_mut_ptr(),
                pt = in(reg) (*pt).0.as_ptr(),
                pz = in(reg) (*pz).0.as_ptr(),
                qxy = in(reg) (*q_xy2d).0.as_ptr(),
                rx = in(reg) (*rx).0.as_ptr(),
                ry = in(reg) (*ry).0.as_ptr(),
                tp0 = in(reg) TWO_P0,
                tp14 = in(reg) TWO_P14,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                c19 = in(reg) 19u64,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v0") _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _,
                out("v21") _, out("v22") _, out("v23") _, out("v24") _, out("v25") _,
                out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _,
                out("v31") _,
                options(nostack),
            );
            return;
        }

        let mut c = core::mem::MaybeUninit::<Self>::uninit();
        let mut d = core::mem::MaybeUninit::<Self>::uninit();
        let mut rz = core::mem::MaybeUninit::<Self>::uninit();
        let mut rt = core::mem::MaybeUninit::<Self>::uninit();
        Self::mul_raw(c.as_mut_ptr(), q_xy2d, pt);
        Self::add_raw(d.as_mut_ptr(), pz, pz);
        Self::add_raw(rz.as_mut_ptr(), d.as_ptr(), c.as_ptr());
        Self::sub_raw(rt.as_mut_ptr(), d.as_ptr(), c.as_ptr());
        Self::mul_raw(ox, rx, rt.as_ptr());
        Self::mul_raw(oy, ry, rz.as_ptr());
        Self::mul_raw(oz, rz.as_ptr(), rt.as_ptr());
        Self::mul_raw(ot, rx, ry);
    }

    /// Fused second half of 16-lane mixed addition into projective `P2` (`P3 + Precomp -> P2`, `6M`).
    ///
    /// # Safety
    /// All pointers must reference valid `Fe51x16` allocations; `ox, oy, oz` must not alias `rx` or `ry`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn madd_post_p2_raw(
        ox: *mut Self,
        oy: *mut Self,
        oz: *mut Self,
        pt: *const Self,
        pz: *const Self,
        q_xy2d: *const Self,
        rx: *const Self,
        ry: *const Self,
    ) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            macro_rules! rvv_mul_core {
                () => {
                    concat!(
                        "vmul.vv   v15, v1, v6\n",  "vmulhu.vv v16, v1, v6\n",
                        "vmul.vv   v25, v2, v14\n", "vmulhu.vv v26, v2, v14\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v3, v13\n", "vmulhu.vv v26, v3, v13\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v4, v12\n", "vmulhu.vv v26, v4, v12\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v5, v11\n", "vmulhu.vv v26, v5, v11\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",

                        "vmul.vv   v17, v1, v7\n",  "vmulhu.vv v18, v1, v7\n",
                        "vmul.vv   v25, v2, v6\n",  "vmulhu.vv v26, v2, v6\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v3, v14\n", "vmulhu.vv v26, v3, v14\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v4, v13\n", "vmulhu.vv v26, v4, v13\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v5, v12\n", "vmulhu.vv v26, v5, v12\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",

                        "vmul.vv   v19, v1, v8\n",  "vmulhu.vv v20, v1, v8\n",
                        "vmul.vv   v25, v2, v7\n",  "vmulhu.vv v26, v2, v7\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v3, v6\n",  "vmulhu.vv v26, v3, v6\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v4, v14\n", "vmulhu.vv v26, v4, v14\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v5, v13\n", "vmulhu.vv v26, v5, v13\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",

                        "vmul.vv   v21, v1, v9\n",  "vmulhu.vv v22, v1, v9\n",
                        "vmul.vv   v25, v2, v8\n",  "vmulhu.vv v26, v2, v8\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v3, v7\n",  "vmulhu.vv v26, v3, v7\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v4, v6\n",  "vmulhu.vv v26, v4, v6\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v5, v14\n", "vmulhu.vv v26, v5, v14\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",

                        "vmul.vv   v23, v1, v10\n", "vmulhu.vv v24, v1, v10\n",
                        "vmul.vv   v25, v2, v9\n",  "vmulhu.vv v26, v2, v9\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v3, v8\n",  "vmulhu.vv v26, v3, v8\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v4, v7\n",  "vmulhu.vv v26, v4, v7\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v5, v6\n",  "vmulhu.vv v26, v5, v6\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",

                        "vsrl.vx   v25, v15, {sh51}\n", "vsll.vi v26, v16, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v1,  v15, {mask51}\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vxm v18, v18, zero, v0\n",

                        "vsrl.vx   v25, v17, {sh51}\n", "vsll.vi v26, v18, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v2,  v17, {mask51}\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vxm v20, v20, zero, v0\n",

                        "vsrl.vx   v25, v19, {sh51}\n", "vsll.vi v26, v20, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v3,  v19, {mask51}\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vxm v22, v22, zero, v0\n",

                        "vsrl.vx   v25, v21, {sh51}\n", "vsll.vi v26, v22, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v4,  v21, {mask51}\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vxm v24, v24, zero, v0\n",

                        "vsrl.vx   v25, v23, {sh51}\n", "vsll.vi v26, v24, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v5,  v23, {mask51}\n",
                        "vmul.vx   v25, v25, {c19}\n",
                        "vadd.vv   v1,  v1,  v25\n",
                        "vsrl.vx   v25, v1,  {sh51}\n",
                        "vand.vx   v1,  v1,  {mask51}\n",
                        "vadd.vv   v2,  v2,  v25\n",
                    )
                };
            }
            core::arch::asm!(
                concat!(
                    "vsetivli zero, 16, e64, m1\n",
                    "vle64.v v1, ({pt})\n",
                    "vle64.v v6, ({qxy})\n",
                    "addi {ta}, {pt}, 128\n", "addi {tb}, {qxy}, 128\n",
                    "vle64.v v2, ({ta})\n",   "vle64.v v7, ({tb})\n",
                    "addi {ta}, {pt}, 256\n", "addi {tb}, {qxy}, 256\n",
                    "vle64.v v3, ({ta})\n",   "vle64.v v8, ({tb})\n",
                    "addi {ta}, {pt}, 384\n", "addi {tb}, {qxy}, 384\n",
                    "vle64.v v4, ({ta})\n",   "vle64.v v9, ({tb})\n",
                    "addi {ta}, {pt}, 512\n", "addi {tb}, {qxy}, 512\n",
                    "vle64.v v5, ({ta})\n",   "vle64.v v10, ({tb})\n",
                    "vmul.vx v11, v7, {c19}\n",
                    "vmul.vx v12, v8, {c19}\n",
                    "vmul.vx v13, v9, {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",
                    rvv_mul_core!(),

                    "vle64.v v6, ({pz})\n",
                    "addi {tb}, {pz}, 128\n", "vle64.v v7, ({tb})\n",
                    "addi {tb}, {pz}, 256\n", "vle64.v v8, ({tb})\n",
                    "addi {tb}, {pz}, 384\n", "vle64.v v9, ({tb})\n",
                    "addi {tb}, {pz}, 512\n", "vle64.v v10, ({tb})\n",
                    "vadd.vv v6,  v6,  v6\n",
                    "vadd.vv v7,  v7,  v7\n",
                    "vadd.vv v8,  v8,  v8\n",
                    "vadd.vv v9,  v9,  v9\n",
                    "vadd.vv v10, v10, v10\n",
                    "vsrl.vx v11, v6,  {sh51}\n",
                    "vsrl.vx v12, v7,  {sh51}\n",
                    "vsrl.vx v13, v8,  {sh51}\n",
                    "vsrl.vx v14, v9,  {sh51}\n",
                    "vsrl.vx v15, v10, {sh51}\n",
                    "vand.vx v6,  v6,  {mask51}\n",
                    "vand.vx v7,  v7,  {mask51}\n",
                    "vand.vx v8,  v8,  {mask51}\n",
                    "vand.vx v9,  v9,  {mask51}\n",
                    "vand.vx v10, v10, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v6,  v6,  v15\n",
                    "vadd.vv v7,  v7,  v11\n",
                    "vadd.vv v8,  v8,  v12\n",
                    "vadd.vv v9,  v9,  v13\n",
                    "vadd.vv v10, v10, v14\n",

                    "vadd.vv v27, v6,  v1\n",
                    "vadd.vv v28, v7,  v2\n",
                    "vadd.vv v29, v8,  v3\n",
                    "vadd.vv v30, v9,  v4\n",
                    "vadd.vv v31, v10, v5\n",
                    "vsrl.vx v11, v27, {sh51}\n",
                    "vsrl.vx v12, v28, {sh51}\n",
                    "vsrl.vx v13, v29, {sh51}\n",
                    "vsrl.vx v14, v30, {sh51}\n",
                    "vsrl.vx v15, v31, {sh51}\n",
                    "vand.vx v27, v27, {mask51}\n",
                    "vand.vx v28, v28, {mask51}\n",
                    "vand.vx v29, v29, {mask51}\n",
                    "vand.vx v30, v30, {mask51}\n",
                    "vand.vx v31, v31, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v27, v27, v15\n",
                    "vadd.vv v28, v28, v11\n",
                    "vadd.vv v29, v29, v12\n",
                    "vadd.vv v30, v30, v13\n",
                    "vadd.vv v31, v31, v14\n",

                    "vadd.vx v6,  v6,  {tp0}\n",
                    "vadd.vx v7,  v7,  {tp14}\n",
                    "vadd.vx v8,  v8,  {tp14}\n",
                    "vadd.vx v9,  v9,  {tp14}\n",
                    "vadd.vx v10, v10, {tp14}\n",
                    "vsub.vv v6,  v6,  v1\n",
                    "vsub.vv v7,  v7,  v2\n",
                    "vsub.vv v8,  v8,  v3\n",
                    "vsub.vv v9,  v9,  v4\n",
                    "vsub.vv v10, v10, v5\n",
                    "vsrl.vx v11, v6,  {sh51}\n",
                    "vsrl.vx v12, v7,  {sh51}\n",
                    "vsrl.vx v13, v8,  {sh51}\n",
                    "vsrl.vx v14, v9,  {sh51}\n",
                    "vsrl.vx v15, v10, {sh51}\n",
                    "vand.vx v6,  v6,  {mask51}\n",
                    "vand.vx v7,  v7,  {mask51}\n",
                    "vand.vx v8,  v8,  {mask51}\n",
                    "vand.vx v9,  v9,  {mask51}\n",
                    "vand.vx v10, v10, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v6,  v6,  v15\n",
                    "vadd.vv v7,  v7,  v11\n",
                    "vadd.vv v8,  v8,  v12\n",
                    "vadd.vv v9,  v9,  v13\n",
                    "vadd.vv v10, v10, v14\n",
                    "vmul.vx v11, v7,  {c19}\n",
                    "vmul.vx v12, v8,  {c19}\n",
                    "vmul.vx v13, v9,  {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",

                    "vle64.v v1, ({rx})\n",
                    "addi {ta}, {rx}, 128\n", "vle64.v v2, ({ta})\n",
                    "addi {ta}, {rx}, 256\n", "vle64.v v3, ({ta})\n",
                    "addi {ta}, {rx}, 384\n", "vle64.v v4, ({ta})\n",
                    "addi {ta}, {rx}, 512\n", "vle64.v v5, ({ta})\n",
                    rvv_mul_core!(),
                    "vse64.v v1, ({ox})\n",
                    "addi {ta}, {ox}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {ox}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {ox}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {ox}, 512\n", "vse64.v v5, ({ta})\n",

                    "vmv.v.v v1, v27\n",
                    "vmv.v.v v2, v28\n",
                    "vmv.v.v v3, v29\n",
                    "vmv.v.v v4, v30\n",
                    "vmv.v.v v5, v31\n",
                    rvv_mul_core!(),
                    "vse64.v v1, ({oz})\n",
                    "addi {ta}, {oz}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {oz}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {oz}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {oz}, 512\n", "vse64.v v5, ({ta})\n",

                    "vle64.v v6, ({ry})\n",
                    "addi {tb}, {ry}, 128\n", "vle64.v v7, ({tb})\n",
                    "addi {tb}, {ry}, 256\n", "vle64.v v8, ({tb})\n",
                    "addi {tb}, {ry}, 384\n", "vle64.v v9, ({tb})\n",
                    "addi {tb}, {ry}, 512\n", "vle64.v v10, ({tb})\n",
                    "vmul.vx v11, v7,  {c19}\n",
                    "vmul.vx v12, v8,  {c19}\n",
                    "vmul.vx v13, v9,  {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",

                    "vmv.v.v v1, v27\n",
                    "vmv.v.v v2, v28\n",
                    "vmv.v.v v3, v29\n",
                    "vmv.v.v v4, v30\n",
                    "vmv.v.v v5, v31\n",
                    rvv_mul_core!(),
                    "vse64.v v1, ({oy})\n",
                    "addi {ta}, {oy}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {oy}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {oy}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {oy}, 512\n", "vse64.v v5, ({ta})\n",
                ),
                ox = in(reg) (*ox).0.as_mut_ptr(),
                oy = in(reg) (*oy).0.as_mut_ptr(),
                oz = in(reg) (*oz).0.as_mut_ptr(),
                pt = in(reg) (*pt).0.as_ptr(),
                pz = in(reg) (*pz).0.as_ptr(),
                qxy = in(reg) (*q_xy2d).0.as_ptr(),
                rx = in(reg) (*rx).0.as_ptr(),
                ry = in(reg) (*ry).0.as_ptr(),
                tp0 = in(reg) TWO_P0,
                tp14 = in(reg) TWO_P14,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                c19 = in(reg) 19u64,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v0") _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _,
                out("v21") _, out("v22") _, out("v23") _, out("v24") _, out("v25") _,
                out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _,
                out("v31") _,
                options(nostack),
            );
            return;
        }

        let mut c = core::mem::MaybeUninit::<Self>::uninit();
        let mut d = core::mem::MaybeUninit::<Self>::uninit();
        let mut rz = core::mem::MaybeUninit::<Self>::uninit();
        let mut rt = core::mem::MaybeUninit::<Self>::uninit();
        Self::mul_raw(c.as_mut_ptr(), q_xy2d, pt);
        Self::add_raw(d.as_mut_ptr(), pz, pz);
        Self::add_raw(rz.as_mut_ptr(), d.as_ptr(), c.as_ptr());
        Self::sub_raw(rt.as_mut_ptr(), d.as_ptr(), c.as_ptr());
        Self::mul_raw(ox, rx, rt.as_ptr());
        Self::mul_raw(oy, ry, rz.as_ptr());
        Self::mul_raw(oz, rz.as_ptr(), rt.as_ptr());
    }

    /// Fused linear + shared-operand multiply tail of 16-lane curve doubling (`P2 -> P2` or `P2 -> P3`):
    /// given `tr_x = x^2`, `tr_z = y^2`, `z2 = z^2`, `xy2 = (x + y)^2`, computes
    /// `r_y = tr_z + tr_x`, `r_z = tr_z - tr_x`, `r_x = xy2 - r_y`, `r_t = 2*z2 - r_z`, and
    /// `*ox = r_x * r_t`, `*oz = r_z * r_t`, `*oy = r_z * r_y` (plus `*ot = r_x * r_y` if `ot` is `Some`).
    ///
    /// # Safety
    /// All pointers must reference valid disjoint `Fe51x16` allocations (`tr_x` and `ry_scratch` are used as scratch).
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn double_post_raw(
        ox: *mut Self,
        oy: *mut Self,
        oz: *mut Self,
        ot: Option<*mut Self>,
        tr_x: *mut Self,
        tr_z: *const Self,
        z2: *const Self,
        xy2: *const Self,
        ry_scratch: *mut Self,
    ) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        if crate::blake2b::has_vlen_1024() {
            macro_rules! rvv_mul_core {
                () => {
                    concat!(
                        "vmul.vv   v15, v1, v6\n",  "vmulhu.vv v16, v1, v6\n",
                        "vmul.vv   v25, v2, v14\n", "vmulhu.vv v26, v2, v14\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v3, v13\n", "vmulhu.vv v26, v3, v13\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v4, v12\n", "vmulhu.vv v26, v4, v12\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",
                        "vmul.vv   v25, v5, v11\n", "vmulhu.vv v26, v5, v11\n",
                        "vadd.vv   v15, v15, v25\n", "vmsltu.vv v0, v15, v25\n", "vadc.vvm v16, v16, v26, v0\n",

                        "vmul.vv   v17, v1, v7\n",  "vmulhu.vv v18, v1, v7\n",
                        "vmul.vv   v25, v2, v6\n",  "vmulhu.vv v26, v2, v6\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v3, v14\n", "vmulhu.vv v26, v3, v14\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v4, v13\n", "vmulhu.vv v26, v4, v13\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",
                        "vmul.vv   v25, v5, v12\n", "vmulhu.vv v26, v5, v12\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vvm v18, v18, v26, v0\n",

                        "vmul.vv   v19, v1, v8\n",  "vmulhu.vv v20, v1, v8\n",
                        "vmul.vv   v25, v2, v7\n",  "vmulhu.vv v26, v2, v7\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v3, v6\n",  "vmulhu.vv v26, v3, v6\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v4, v14\n", "vmulhu.vv v26, v4, v14\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",
                        "vmul.vv   v25, v5, v13\n", "vmulhu.vv v26, v5, v13\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vvm v20, v20, v26, v0\n",

                        "vmul.vv   v21, v1, v9\n",  "vmulhu.vv v22, v1, v9\n",
                        "vmul.vv   v25, v2, v8\n",  "vmulhu.vv v26, v2, v8\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v3, v7\n",  "vmulhu.vv v26, v3, v7\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v4, v6\n",  "vmulhu.vv v26, v4, v6\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",
                        "vmul.vv   v25, v5, v14\n", "vmulhu.vv v26, v5, v14\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vvm v22, v22, v26, v0\n",

                        "vmul.vv   v23, v1, v10\n", "vmulhu.vv v24, v1, v10\n",
                        "vmul.vv   v25, v2, v9\n",  "vmulhu.vv v26, v2, v9\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v3, v8\n",  "vmulhu.vv v26, v3, v8\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v4, v7\n",  "vmulhu.vv v26, v4, v7\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",
                        "vmul.vv   v25, v5, v6\n",  "vmulhu.vv v26, v5, v6\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vvm v24, v24, v26, v0\n",

                        "vsrl.vx   v25, v15, {sh51}\n", "vsll.vi v26, v16, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v1,  v15, {mask51}\n",
                        "vadd.vv   v17, v17, v25\n", "vmsltu.vv v0, v17, v25\n", "vadc.vxm v18, v18, zero, v0\n",

                        "vsrl.vx   v25, v17, {sh51}\n", "vsll.vi v26, v18, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v2,  v17, {mask51}\n",
                        "vadd.vv   v19, v19, v25\n", "vmsltu.vv v0, v19, v25\n", "vadc.vxm v20, v20, zero, v0\n",

                        "vsrl.vx   v25, v19, {sh51}\n", "vsll.vi v26, v20, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v3,  v19, {mask51}\n",
                        "vadd.vv   v21, v21, v25\n", "vmsltu.vv v0, v21, v25\n", "vadc.vxm v22, v22, zero, v0\n",

                        "vsrl.vx   v25, v21, {sh51}\n", "vsll.vi v26, v22, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v4,  v21, {mask51}\n",
                        "vadd.vv   v23, v23, v25\n", "vmsltu.vv v0, v23, v25\n", "vadc.vxm v24, v24, zero, v0\n",

                        "vsrl.vx   v25, v23, {sh51}\n", "vsll.vi v26, v24, 13\n", "vor.vv v25, v25, v26\n",
                        "vand.vx   v5,  v23, {mask51}\n",
                        "vmul.vx   v25, v25, {c19}\n",
                        "vadd.vv   v1,  v1,  v25\n",
                        "vsrl.vx   v25, v1,  {sh51}\n",
                        "vand.vx   v1,  v1,  {mask51}\n",
                        "vadd.vv   v2,  v2,  v25\n",
                    )
                };
            }
            core::arch::asm!(
                concat!(
                    "vsetivli zero, 16, e64, m1\n",
                    // Load tr_z -> v1..v5, tr_x -> v6..v10
                    "vle64.v v1, ({trz})\n",
                    "vle64.v v6, ({trx})\n",
                    "addi {ta}, {trz}, 128\n", "addi {tb}, {trx}, 128\n",
                    "vle64.v v2, ({ta})\n",    "vle64.v v7, ({tb})\n",
                    "addi {ta}, {trz}, 256\n", "addi {tb}, {trx}, 256\n",
                    "vle64.v v3, ({ta})\n",    "vle64.v v8, ({tb})\n",
                    "addi {ta}, {trz}, 384\n", "addi {tb}, {trx}, 384\n",
                    "vle64.v v4, ({ta})\n",    "vle64.v v9, ({tb})\n",
                    "addi {ta}, {trz}, 512\n", "addi {tb}, {trx}, 512\n",
                    "vle64.v v5, ({ta})\n",    "vle64.v v10, ({tb})\n",

                    // r_z = tr_z - tr_x -> v27..v31
                    "vadd.vx v11, v1, {tp0}\n",
                    "vadd.vx v12, v2, {tp14}\n",
                    "vadd.vx v13, v3, {tp14}\n",
                    "vadd.vx v14, v4, {tp14}\n",
                    "vadd.vx v15, v5, {tp14}\n",
                    "vsub.vv v11, v11, v6\n",
                    "vsub.vv v12, v12, v7\n",
                    "vsub.vv v13, v13, v8\n",
                    "vsub.vv v14, v14, v9\n",
                    "vsub.vv v15, v15, v10\n",
                    "vsrl.vx v16, v11, {sh51}\n",
                    "vsrl.vx v17, v12, {sh51}\n",
                    "vsrl.vx v18, v13, {sh51}\n",
                    "vsrl.vx v19, v14, {sh51}\n",
                    "vsrl.vx v20, v15, {sh51}\n",
                    "vand.vx v27, v11, {mask51}\n",
                    "vand.vx v28, v12, {mask51}\n",
                    "vand.vx v29, v13, {mask51}\n",
                    "vand.vx v30, v14, {mask51}\n",
                    "vand.vx v31, v15, {mask51}\n",
                    "vmul.vx v20, v20, {c19}\n",
                    "vadd.vv v27, v27, v20\n",
                    "vadd.vv v28, v28, v16\n",
                    "vadd.vv v29, v29, v17\n",
                    "vadd.vv v30, v30, v18\n",
                    "vadd.vv v31, v31, v19\n",

                    // r_y = tr_z + tr_x -> v11..v15, store to ry_scratch
                    "vadd.vv v11, v1, v6\n",
                    "vadd.vv v12, v2, v7\n",
                    "vadd.vv v13, v3, v8\n",
                    "vadd.vv v14, v4, v9\n",
                    "vadd.vv v15, v5, v10\n",
                    "vsrl.vx v16, v11, {sh51}\n",
                    "vsrl.vx v17, v12, {sh51}\n",
                    "vsrl.vx v18, v13, {sh51}\n",
                    "vsrl.vx v19, v14, {sh51}\n",
                    "vsrl.vx v20, v15, {sh51}\n",
                    "vand.vx v11, v11, {mask51}\n",
                    "vand.vx v12, v12, {mask51}\n",
                    "vand.vx v13, v13, {mask51}\n",
                    "vand.vx v14, v14, {mask51}\n",
                    "vand.vx v15, v15, {mask51}\n",
                    "vmul.vx v20, v20, {c19}\n",
                    "vadd.vv v11, v11, v20\n",
                    "vadd.vv v12, v12, v16\n",
                    "vadd.vv v13, v13, v17\n",
                    "vadd.vv v14, v14, v18\n",
                    "vadd.vv v15, v15, v19\n",
                    "vse64.v v11, ({rys})\n",
                    "addi {ta}, {rys}, 128\n", "vse64.v v12, ({ta})\n",
                    "addi {ta}, {rys}, 256\n", "vse64.v v13, ({ta})\n",
                    "addi {ta}, {rys}, 384\n", "vse64.v v14, ({ta})\n",
                    "addi {ta}, {rys}, 512\n", "vse64.v v15, ({ta})\n",

                    // r_x = xy2 - r_y -> store into trx scratch
                    "vle64.v v1, ({xy2})\n",
                    "addi {ta}, {xy2}, 128\n", "vle64.v v2, ({ta})\n",
                    "addi {ta}, {xy2}, 256\n", "vle64.v v3, ({ta})\n",
                    "addi {ta}, {xy2}, 384\n", "vle64.v v4, ({ta})\n",
                    "addi {ta}, {xy2}, 512\n", "vle64.v v5, ({ta})\n",
                    "vadd.vx v1, v1, {tp0}\n",
                    "vadd.vx v2, v2, {tp14}\n",
                    "vadd.vx v3, v3, {tp14}\n",
                    "vadd.vx v4, v4, {tp14}\n",
                    "vadd.vx v5, v5, {tp14}\n",
                    "vsub.vv v1, v1, v11\n",
                    "vsub.vv v2, v2, v12\n",
                    "vsub.vv v3, v3, v13\n",
                    "vsub.vv v4, v4, v14\n",
                    "vsub.vv v5, v5, v15\n",
                    "vsrl.vx v16, v1, {sh51}\n",
                    "vsrl.vx v17, v2, {sh51}\n",
                    "vsrl.vx v18, v3, {sh51}\n",
                    "vsrl.vx v19, v4, {sh51}\n",
                    "vsrl.vx v20, v5, {sh51}\n",
                    "vand.vx v1, v1, {mask51}\n",
                    "vand.vx v2, v2, {mask51}\n",
                    "vand.vx v3, v3, {mask51}\n",
                    "vand.vx v4, v4, {mask51}\n",
                    "vand.vx v5, v5, {mask51}\n",
                    "vmul.vx v20, v20, {c19}\n",
                    "vadd.vv v1, v1, v20\n",
                    "vadd.vv v2, v2, v16\n",
                    "vadd.vv v3, v3, v17\n",
                    "vadd.vv v4, v4, v18\n",
                    "vadd.vv v5, v5, v19\n",
                    "vse64.v v1, ({trx})\n",
                    "addi {ta}, {trx}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {trx}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {trx}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {trx}, 512\n", "vse64.v v5, ({ta})\n",

                    // tr_t = 2 * z2 -> v6..v10, then r_t = tr_t - r_z -> v6..v14
                    "vle64.v v6, ({z2})\n",
                    "addi {tb}, {z2}, 128\n", "vle64.v v7, ({tb})\n",
                    "addi {tb}, {z2}, 256\n", "vle64.v v8, ({tb})\n",
                    "addi {tb}, {z2}, 384\n", "vle64.v v9, ({tb})\n",
                    "addi {tb}, {z2}, 512\n", "vle64.v v10, ({tb})\n",
                    "vadd.vv v6,  v6,  v6\n",
                    "vadd.vv v7,  v7,  v7\n",
                    "vadd.vv v8,  v8,  v8\n",
                    "vadd.vv v9,  v9,  v9\n",
                    "vadd.vv v10, v10, v10\n",
                    "vsrl.vx v11, v6,  {sh51}\n",
                    "vsrl.vx v12, v7,  {sh51}\n",
                    "vsrl.vx v13, v8,  {sh51}\n",
                    "vsrl.vx v14, v9,  {sh51}\n",
                    "vsrl.vx v15, v10, {sh51}\n",
                    "vand.vx v6,  v6,  {mask51}\n",
                    "vand.vx v7,  v7,  {mask51}\n",
                    "vand.vx v8,  v8,  {mask51}\n",
                    "vand.vx v9,  v9,  {mask51}\n",
                    "vand.vx v10, v10, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v6,  v6,  v15\n",
                    "vadd.vv v7,  v7,  v11\n",
                    "vadd.vv v8,  v8,  v12\n",
                    "vadd.vv v9,  v9,  v13\n",
                    "vadd.vv v10, v10, v14\n",

                    "vadd.vx v6,  v6,  {tp0}\n",
                    "vadd.vx v7,  v7,  {tp14}\n",
                    "vadd.vx v8,  v8,  {tp14}\n",
                    "vadd.vx v9,  v9,  {tp14}\n",
                    "vadd.vx v10, v10, {tp14}\n",
                    "vsub.vv v6,  v6,  v27\n",
                    "vsub.vv v7,  v7,  v28\n",
                    "vsub.vv v8,  v8,  v29\n",
                    "vsub.vv v9,  v9,  v30\n",
                    "vsub.vv v10, v10, v31\n",
                    "vsrl.vx v11, v6,  {sh51}\n",
                    "vsrl.vx v12, v7,  {sh51}\n",
                    "vsrl.vx v13, v8,  {sh51}\n",
                    "vsrl.vx v14, v9,  {sh51}\n",
                    "vsrl.vx v15, v10, {sh51}\n",
                    "vand.vx v6,  v6,  {mask51}\n",
                    "vand.vx v7,  v7,  {mask51}\n",
                    "vand.vx v8,  v8,  {mask51}\n",
                    "vand.vx v9,  v9,  {mask51}\n",
                    "vand.vx v10, v10, {mask51}\n",
                    "vmul.vx v15, v15, {c19}\n",
                    "vadd.vv v6,  v6,  v15\n",
                    "vadd.vv v7,  v7,  v11\n",
                    "vadd.vv v8,  v8,  v12\n",
                    "vadd.vv v9,  v9,  v13\n",
                    "vadd.vv v10, v10, v14\n",
                    "vmul.vx v11, v7,  {c19}\n",
                    "vmul.vx v12, v8,  {c19}\n",
                    "vmul.vx v13, v9,  {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",

                    // 1) ox = r_x * r_t (r_x already in v1..v5!)
                    rvv_mul_core!(),
                    "vse64.v v1, ({ox})\n",
                    "addi {ta}, {ox}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {ox}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {ox}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {ox}, 512\n", "vse64.v v5, ({ta})\n",

                    // 2) oz = r_z * r_t (r_t still in v6..v14, r_z in v27..v31!)
                    "vmv.v.v v1, v27\n",
                    "vmv.v.v v2, v28\n",
                    "vmv.v.v v3, v29\n",
                    "vmv.v.v v4, v30\n",
                    "vmv.v.v v5, v31\n",
                    rvv_mul_core!(),
                    "vse64.v v1, ({oz})\n",
                    "addi {ta}, {oz}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {oz}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {oz}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {oz}, 512\n", "vse64.v v5, ({ta})\n",

                    // 3) oy = r_z * r_y
                    "vle64.v v6, ({rys})\n",
                    "addi {tb}, {rys}, 128\n", "vle64.v v7, ({tb})\n",
                    "addi {tb}, {rys}, 256\n", "vle64.v v8, ({tb})\n",
                    "addi {tb}, {rys}, 384\n", "vle64.v v9, ({tb})\n",
                    "addi {tb}, {rys}, 512\n", "vle64.v v10, ({tb})\n",
                    "vmul.vx v11, v7,  {c19}\n",
                    "vmul.vx v12, v8,  {c19}\n",
                    "vmul.vx v13, v9,  {c19}\n",
                    "vmul.vx v14, v10, {c19}\n",
                    "vmv.v.v v1, v27\n",
                    "vmv.v.v v2, v28\n",
                    "vmv.v.v v3, v29\n",
                    "vmv.v.v v4, v30\n",
                    "vmv.v.v v5, v31\n",
                    rvv_mul_core!(),
                    "vse64.v v1, ({oy})\n",
                    "addi {ta}, {oy}, 128\n", "vse64.v v2, ({ta})\n",
                    "addi {ta}, {oy}, 256\n", "vse64.v v3, ({ta})\n",
                    "addi {ta}, {oy}, 384\n", "vse64.v v4, ({ta})\n",
                    "addi {ta}, {oy}, 512\n", "vse64.v v5, ({ta})\n",
                ),
                ox = in(reg) (*ox).0.as_mut_ptr(),
                oy = in(reg) (*oy).0.as_mut_ptr(),
                oz = in(reg) (*oz).0.as_mut_ptr(),
                trx = in(reg) (*tr_x).0.as_mut_ptr(),
                trz = in(reg) (*tr_z).0.as_ptr(),
                z2 = in(reg) (*z2).0.as_ptr(),
                xy2 = in(reg) (*xy2).0.as_ptr(),
                rys = in(reg) (*ry_scratch).0.as_mut_ptr(),
                tp0 = in(reg) TWO_P0,
                tp14 = in(reg) TWO_P14,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                c19 = in(reg) 19u64,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v0") _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _,
                out("v21") _, out("v22") _, out("v23") _, out("v24") _, out("v25") _,
                out("v26") _, out("v27") _, out("v28") _, out("v29") _, out("v30") _,
                out("v31") _,
                options(nostack),
            );
            if let Some(ot_ptr) = ot {
                Self::mul_raw(ot_ptr, tr_x, ry_scratch);
            }
            return;
        }

        let mut rz = core::mem::MaybeUninit::<Self>::uninit();
        let mut rt = core::mem::MaybeUninit::<Self>::uninit();
        Self::add_raw(ry_scratch, tr_z, tr_x);
        Self::sub_raw(rz.as_mut_ptr(), tr_z, tr_x);
        Self::sub_raw(tr_x, xy2, ry_scratch);
        Self::add_raw(rt.as_mut_ptr(), z2, z2);
        Self::sub_raw(rt.as_mut_ptr(), rt.as_ptr(), rz.as_ptr());
        Self::mul_raw(ox, tr_x, rt.as_ptr());
        Self::mul_raw(oy, ry_scratch, rz.as_ptr());
        Self::mul_raw(oz, rz.as_ptr(), rt.as_ptr());
        if let Some(ot_ptr) = ot {
            Self::mul_raw(ot_ptr, tr_x, ry_scratch);
        }
    }
}

/// 4-lane transposed Curve25519 field element in Radix-`2^51` (`5 x 4 x u64` = `5` `VLEN=256`
/// `LMUL=1` vector registers on SpacemiT X100 / Ky X1, and active `vl=4` prefix on A100 `VLEN=1024`).
/// All arithmetic maintains the strict limb invariant `limb < 2^51 + 4096`.
#[repr(C, align(32))]
#[derive(Clone, Copy, Debug)]
pub struct Fe51x4(pub [[u64; 4]; 5]);

impl Fe51x4 {
    pub const ZERO: Self = Self([[0u64; 4]; 5]);
    pub const ONE: Self = Self([[1u64; 4], [0u64; 4], [0u64; 4], [0u64; 4], [0u64; 4]]);

    #[inline]
    pub fn from_fe_array(elems: &[FieldElement; 4]) -> Self {
        let mut out = Self::ZERO;
        for lane in 0..4 {
            let r = elems[lane].reduce();
            let (w0, w1, w2, w3) = (r.0[0], r.0[1], r.0[2], r.0[3]);
            out.0[0][lane] = w0 & MASK51;
            out.0[1][lane] = ((w0 >> 51) | (w1 << 13)) & MASK51;
            out.0[2][lane] = ((w1 >> 38) | (w2 << 26)) & MASK51;
            out.0[3][lane] = ((w2 >> 25) | (w3 << 39)) & MASK51;
            out.0[4][lane] = (w3 >> 12) & MASK51;
        }
        out
    }

    #[inline]
    pub fn to_fe_array(&self) -> [FieldElement; 4] {
        let mut out = [FieldElement::ZERO; 4];
        for lane in 0..4 {
            let mut l0 = self.0[0][lane];
            let mut l1 = self.0[1][lane];
            let mut l2 = self.0[2][lane];
            let mut l3 = self.0[3][lane];
            let mut l4 = self.0[4][lane];

            let c0 = l0 >> 51; l0 &= MASK51; l1 += c0;
            let c1 = l1 >> 51; l1 &= MASK51; l2 += c1;
            let c2 = l2 >> 51; l2 &= MASK51; l3 += c2;
            let c3 = l3 >> 51; l3 &= MASK51; l4 += c3;
            let c4 = l4 >> 51; l4 &= MASK51; l0 += c4 * 19;
            let c0b = l0 >> 51; l0 &= MASK51; l1 += c0b;

            let w0 = l0 | (l1 << 51);
            let w1 = (l1 >> 13) | (l2 << 38);
            let w2 = (l2 >> 26) | (l3 << 25);
            let w3 = (l3 >> 39) | (l4 << 12);
            out[lane] = FieldElement([w0, w1, w2, w3]).reduce();
        }
        out
    }

    /// Initializes `out` to all-zero limbs without requiring `out` to be initialized beforehand.
    ///
    /// # Safety
    /// `out` must point to a valid, aligned `Fe51x4` allocation.
    #[inline]
    pub unsafe fn set_zero_raw(out: *mut Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        {
            core::arch::asm!(
                "vsetivli zero, 4, e64, m1",
                "vmv.v.i v1, 0",
                "vse64.v v1, ({o})",
                "addi {ta}, {o}, 32",
                "vse64.v v1, ({ta})",
                "addi {ta}, {o}, 64",
                "vse64.v v1, ({ta})",
                "addi {ta}, {o}, 96",
                "vse64.v v1, ({ta})",
                "addi {ta}, {o}, 128",
                "vse64.v v1, ({ta})",
                o = in(reg) (*out).0.as_mut_ptr(),
                ta = out(reg) _,
                out("v1") _,
                options(nostack),
            );
            return;
        }
        #[cfg(not(all(target_arch = "riscv64", feature = "simd")))]
        {
            out.write(Self::ZERO);
        }
    }

    /// Initializes `out` to limb `[1, 0, 0, 0, 0]` across all 4 lanes without requiring prior init.
    ///
    /// # Safety
    /// `out` must point to a valid, aligned `Fe51x4` allocation.
    #[inline]
    pub unsafe fn set_one_raw(out: *mut Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        {
            core::arch::asm!(
                "vsetivli zero, 4, e64, m1",
                "vmv.v.i v1, 1",
                "vmv.v.i v2, 0",
                "vse64.v v1, ({o})",
                "addi {ta}, {o}, 32",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 64",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 96",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 128",
                "vse64.v v2, ({ta})",
                o = in(reg) (*out).0.as_mut_ptr(),
                ta = out(reg) _,
                out("v1") _, out("v2") _,
                options(nostack),
            );
            return;
        }
        #[cfg(not(all(target_arch = "riscv64", feature = "simd")))]
        {
            out.write(Self::ONE);
        }
    }

    #[inline]
    pub fn set_zero(&mut self) {
        // SAFETY: `self` is a valid aligned `Fe51x4`.
        unsafe { Self::set_zero_raw(self) }
    }

    #[inline]
    pub fn set_one(&mut self) {
        // SAFETY: `self` is a valid aligned `Fe51x4`.
        unsafe { Self::set_one_raw(self) }
    }

    /// Writes `a + b` directly to `out` without zero-initializing `out` or returning 160 bytes by value.
    ///
    /// # Safety
    /// `out`, `a`, and `b` must point to valid `Fe51x4` buffers; `out` may alias `a` or `b`.
    #[inline]
    pub unsafe fn add_raw(out: *mut Self, a: *const Self, b: *const Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        {
            core::arch::asm!(
                "vsetivli zero, 4, e64, m1",
                "vle64.v v1, ({a})",
                "vle64.v v6, ({b})",
                "addi {ta}, {a}, 32",
                "addi {tb}, {b}, 32",
                "vle64.v v2, ({ta})",
                "vle64.v v7, ({tb})",
                "addi {ta}, {a}, 64",
                "addi {tb}, {b}, 64",
                "vle64.v v3, ({ta})",
                "vle64.v v8, ({tb})",
                "addi {ta}, {a}, 96",
                "addi {tb}, {b}, 96",
                "vle64.v v4, ({ta})",
                "vle64.v v9, ({tb})",
                "addi {ta}, {a}, 128",
                "addi {tb}, {b}, 128",
                "vle64.v v5, ({ta})",
                "vle64.v v10, ({tb})",

                "vadd.vv v1, v1, v6",
                "vadd.vv v2, v2, v7",
                "vadd.vv v3, v3, v8",
                "vadd.vv v4, v4, v9",
                "vadd.vv v5, v5, v10",

                "vsrl.vx v11, v1, {sh51}",
                "vsrl.vx v12, v2, {sh51}",
                "vsrl.vx v13, v3, {sh51}",
                "vsrl.vx v14, v4, {sh51}",
                "vsrl.vx v15, v5, {sh51}",

                "vand.vx v1, v1, {mask51}",
                "vand.vx v2, v2, {mask51}",
                "vand.vx v3, v3, {mask51}",
                "vand.vx v4, v4, {mask51}",
                "vand.vx v5, v5, {mask51}",

                "vmul.vx v15, v15, {c19}",
                "vadd.vv v1, v1, v15",
                "vadd.vv v2, v2, v11",
                "vadd.vv v3, v3, v12",
                "vadd.vv v4, v4, v13",
                "vadd.vv v5, v5, v14",

                "vse64.v v1, ({o})",
                "addi {ta}, {o}, 32",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 64",
                "vse64.v v3, ({ta})",
                "addi {ta}, {o}, 96",
                "vse64.v v4, ({ta})",
                "addi {ta}, {o}, 128",
                "vse64.v v5, ({ta})",

                a = in(reg) (*a).0.as_ptr(),
                b = in(reg) (*b).0.as_ptr(),
                o = in(reg) (*out).0.as_mut_ptr(),
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                c19 = in(reg) 19u64,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                options(nostack),
            );
            return;
        }

        #[cfg(not(all(target_arch = "riscv64", feature = "simd")))]
        for lane in 0..4 {
            let s0 = (*a).0[0][lane] + (*b).0[0][lane];
            let s1 = (*a).0[1][lane] + (*b).0[1][lane];
            let s2 = (*a).0[2][lane] + (*b).0[2][lane];
            let s3 = (*a).0[3][lane] + (*b).0[3][lane];
            let s4 = (*a).0[4][lane] + (*b).0[4][lane];

            (*out).0[0][lane] = (s0 & MASK51) + (s4 >> 51) * 19;
            (*out).0[1][lane] = (s1 & MASK51) + (s0 >> 51);
            (*out).0[2][lane] = (s2 & MASK51) + (s1 >> 51);
            (*out).0[3][lane] = (s3 & MASK51) + (s2 >> 51);
            (*out).0[4][lane] = (s4 & MASK51) + (s3 >> 51);
        }
    }

    #[inline]
    pub fn add(&self, rhs: &Self) -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `add_raw` initializes all `5 * 4` `u64` limbs of `out`.
        unsafe {
            Self::add_raw(out.as_mut_ptr(), self, rhs);
            out.assume_init()
        }
    }

    /// Writes `a - b` directly to `out` without zero-initializing `out` or returning 160 bytes by value.
    ///
    /// # Safety
    /// `out`, `a`, and `b` must point to valid `Fe51x4` buffers (`b` limbs `< 2^51 + 4096`); `out` may alias `a` or `b`.
    #[inline]
    pub unsafe fn sub_raw(out: *mut Self, a: *const Self, b: *const Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        {
            core::arch::asm!(
                "vsetivli zero, 4, e64, m1",
                "vle64.v v1, ({a})",
                "vle64.v v6, ({b})",
                "addi {ta}, {a}, 32",
                "addi {tb}, {b}, 32",
                "vle64.v v2, ({ta})",
                "vle64.v v7, ({tb})",
                "addi {ta}, {a}, 64",
                "addi {tb}, {b}, 64",
                "vle64.v v3, ({ta})",
                "vle64.v v8, ({tb})",
                "addi {ta}, {a}, 96",
                "addi {tb}, {b}, 96",
                "vle64.v v4, ({ta})",
                "vle64.v v9, ({tb})",
                "addi {ta}, {a}, 128",
                "addi {tb}, {b}, 128",
                "vle64.v v5, ({ta})",
                "vle64.v v10, ({tb})",

                "vadd.vx v1, v1, {tp0}",
                "vadd.vx v2, v2, {tp14}",
                "vadd.vx v3, v3, {tp14}",
                "vadd.vx v4, v4, {tp14}",
                "vadd.vx v5, v5, {tp14}",

                "vsub.vv v1, v1, v6",
                "vsub.vv v2, v2, v7",
                "vsub.vv v3, v3, v8",
                "vsub.vv v4, v4, v9",
                "vsub.vv v5, v5, v10",

                "vsrl.vx v11, v1, {sh51}",
                "vsrl.vx v12, v2, {sh51}",
                "vsrl.vx v13, v3, {sh51}",
                "vsrl.vx v14, v4, {sh51}",
                "vsrl.vx v15, v5, {sh51}",

                "vand.vx v1, v1, {mask51}",
                "vand.vx v2, v2, {mask51}",
                "vand.vx v3, v3, {mask51}",
                "vand.vx v4, v4, {mask51}",
                "vand.vx v5, v5, {mask51}",

                "vmul.vx v15, v15, {c19}",
                "vadd.vv v1, v1, v15",
                "vadd.vv v2, v2, v11",
                "vadd.vv v3, v3, v12",
                "vadd.vv v4, v4, v13",
                "vadd.vv v5, v5, v14",

                "vse64.v v1, ({o})",
                "addi {ta}, {o}, 32",
                "vse64.v v2, ({ta})",
                "addi {ta}, {o}, 64",
                "vse64.v v3, ({ta})",
                "addi {ta}, {o}, 96",
                "vse64.v v4, ({ta})",
                "addi {ta}, {o}, 128",
                "vse64.v v5, ({ta})",

                a = in(reg) (*a).0.as_ptr(),
                b = in(reg) (*b).0.as_ptr(),
                o = in(reg) (*out).0.as_mut_ptr(),
                tp0 = in(reg) TWO_P0,
                tp14 = in(reg) TWO_P14,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                c19 = in(reg) 19u64,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
                options(nostack),
            );
            return;
        }

        #[cfg(not(all(target_arch = "riscv64", feature = "simd")))]
        for lane in 0..4 {
            let d0 = ((*a).0[0][lane] + TWO_P0) - (*b).0[0][lane];
            let d1 = ((*a).0[1][lane] + TWO_P14) - (*b).0[1][lane];
            let d2 = ((*a).0[2][lane] + TWO_P14) - (*b).0[2][lane];
            let d3 = ((*a).0[3][lane] + TWO_P14) - (*b).0[3][lane];
            let d4 = ((*a).0[4][lane] + TWO_P14) - (*b).0[4][lane];

            (*out).0[0][lane] = (d0 & MASK51) + (d4 >> 51) * 19;
            (*out).0[1][lane] = (d1 & MASK51) + (d0 >> 51);
            (*out).0[2][lane] = (d2 & MASK51) + (d1 >> 51);
            (*out).0[3][lane] = (d3 & MASK51) + (d2 >> 51);
            (*out).0[4][lane] = (d4 & MASK51) + (d3 >> 51);
        }
    }

    #[inline]
    pub fn sub(&self, rhs: &Self) -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `sub_raw` initializes all `5 * 4` `u64` limbs of `out`.
        unsafe {
            Self::sub_raw(out.as_mut_ptr(), self, rhs);
            out.assume_init()
        }
    }

    /// Writes `a * b` directly to `out` without zero-initializing `out` or returning 160 bytes by value.
    ///
    /// # Safety
    /// `out`, `a`, and `b` must point to valid `Fe51x4` buffers; `out` may alias `a` or `b`.
    #[inline]
    pub unsafe fn mul_raw(out: *mut Self, a: *const Self, b: *const Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        {
            core::arch::asm!(
                "vsetivli zero, 4, e64, m1",
                "vle64.v v1, ({a})",
                "vle64.v v6, ({b})",
                "addi {ta}, {a}, 32",
                "addi {tb}, {b}, 32",
                "vle64.v v2, ({ta})",
                "vle64.v v7, ({tb})",
                "addi {ta}, {a}, 64",
                "addi {tb}, {b}, 64",
                "vle64.v v3, ({ta})",
                "vle64.v v8, ({tb})",
                "addi {ta}, {a}, 96",
                "addi {tb}, {b}, 96",
                "vle64.v v4, ({ta})",
                "vle64.v v9, ({tb})",
                "addi {ta}, {a}, 128",
                "addi {tb}, {b}, 128",
                "vle64.v v5, ({ta})",
                "vle64.v v10, ({tb})",

                "vmul.vx v11, v7, {c19}",
                "vmul.vx v12, v8, {c19}",
                "vmul.vx v13, v9, {c19}",
                "vmul.vx v14, v10, {c19}",

                // t0 = a0*b0 + a1*(19*b4) + a2*(19*b3) + a3*(19*b2) + a4*(19*b1)
                "vmul.vv   v15, v1, v6",
                "vmulhu.vv v16, v1, v6",
                "vmul.vv   v25, v2, v14", "vmulhu.vv v26, v2, v14",
                "vadd.vv   v27, v15, v25", "vmsltu.vv v0, v27, v15", "vmv.v.v v15, v27", "vadc.vvm v16, v16, v26, v0",
                "vmul.vv   v25, v3, v13", "vmulhu.vv v26, v3, v13",
                "vadd.vv   v27, v15, v25", "vmsltu.vv v0, v27, v15", "vmv.v.v v15, v27", "vadc.vvm v16, v16, v26, v0",
                "vmul.vv   v25, v4, v12", "vmulhu.vv v26, v4, v12",
                "vadd.vv   v27, v15, v25", "vmsltu.vv v0, v27, v15", "vmv.v.v v15, v27", "vadc.vvm v16, v16, v26, v0",
                "vmul.vv   v25, v5, v11", "vmulhu.vv v26, v5, v11",
                "vadd.vv   v27, v15, v25", "vmsltu.vv v0, v27, v15", "vmv.v.v v15, v27", "vadc.vvm v16, v16, v26, v0",

                // t1 = a0*b1 + a1*b0 + a2*(19*b4) + a3*(19*b3) + a4*(19*b2)
                "vmul.vv   v17, v1, v7",
                "vmulhu.vv v18, v1, v7",
                "vmul.vv   v25, v2, v6",  "vmulhu.vv v26, v2, v6",
                "vadd.vv   v27, v17, v25", "vmsltu.vv v0, v27, v17", "vmv.v.v v17, v27", "vadc.vvm v18, v18, v26, v0",
                "vmul.vv   v25, v3, v14", "vmulhu.vv v26, v3, v14",
                "vadd.vv   v27, v17, v25", "vmsltu.vv v0, v27, v17", "vmv.v.v v17, v27", "vadc.vvm v18, v18, v26, v0",
                "vmul.vv   v25, v4, v13", "vmulhu.vv v26, v4, v13",
                "vadd.vv   v27, v17, v25", "vmsltu.vv v0, v27, v17", "vmv.v.v v17, v27", "vadc.vvm v18, v18, v26, v0",
                "vmul.vv   v25, v5, v12", "vmulhu.vv v26, v5, v12",
                "vadd.vv   v27, v17, v25", "vmsltu.vv v0, v27, v17", "vmv.v.v v17, v27", "vadc.vvm v18, v18, v26, v0",

                // t2 = a0*b2 + a1*b1 + a2*b0 + a3*(19*b4) + a4*(19*b3)
                "vmul.vv   v19, v1, v8",
                "vmulhu.vv v20, v1, v8",
                "vmul.vv   v25, v2, v7",  "vmulhu.vv v26, v2, v7",
                "vadd.vv   v27, v19, v25", "vmsltu.vv v0, v27, v19", "vmv.v.v v19, v27", "vadc.vvm v20, v20, v26, v0",
                "vmul.vv   v25, v3, v6",  "vmulhu.vv v26, v3, v6",
                "vadd.vv   v27, v19, v25", "vmsltu.vv v0, v27, v19", "vmv.v.v v19, v27", "vadc.vvm v20, v20, v26, v0",
                "vmul.vv   v25, v4, v14", "vmulhu.vv v26, v4, v14",
                "vadd.vv   v27, v19, v25", "vmsltu.vv v0, v27, v19", "vmv.v.v v19, v27", "vadc.vvm v20, v20, v26, v0",
                "vmul.vv   v25, v5, v13", "vmulhu.vv v26, v5, v13",
                "vadd.vv   v27, v19, v25", "vmsltu.vv v0, v27, v19", "vmv.v.v v19, v27", "vadc.vvm v20, v20, v26, v0",

                // t3 = a0*b3 + a1*b2 + a2*b1 + a3*b0 + a4*(19*b4)
                "vmul.vv   v21, v1, v9",
                "vmulhu.vv v22, v1, v9",
                "vmul.vv   v25, v2, v8",  "vmulhu.vv v26, v2, v8",
                "vadd.vv   v27, v21, v25", "vmsltu.vv v0, v27, v21", "vmv.v.v v21, v27", "vadc.vvm v22, v22, v26, v0",
                "vmul.vv   v25, v3, v7",  "vmulhu.vv v26, v3, v7",
                "vadd.vv   v27, v21, v25", "vmsltu.vv v0, v27, v21", "vmv.v.v v21, v27", "vadc.vvm v22, v22, v26, v0",
                "vmul.vv   v25, v4, v6",  "vmulhu.vv v26, v4, v6",
                "vadd.vv   v27, v21, v25", "vmsltu.vv v0, v27, v21", "vmv.v.v v21, v27", "vadc.vvm v22, v22, v26, v0",
                "vmul.vv   v25, v5, v14", "vmulhu.vv v26, v5, v14",
                "vadd.vv   v27, v21, v25", "vmsltu.vv v0, v27, v21", "vmv.v.v v21, v27", "vadc.vvm v22, v22, v26, v0",

                // t4 = a0*b4 + a1*b3 + a2*b2 + a3*b1 + a4*b0
                "vmul.vv   v23, v1, v10",
                "vmulhu.vv v24, v1, v10",
                "vmul.vv   v25, v2, v9",  "vmulhu.vv v26, v2, v9",
                "vadd.vv   v27, v23, v25", "vmsltu.vv v0, v27, v23", "vmv.v.v v23, v27", "vadc.vvm v24, v24, v26, v0",
                "vmul.vv   v25, v3, v8",  "vmulhu.vv v26, v3, v8",
                "vadd.vv   v27, v23, v25", "vmsltu.vv v0, v27, v23", "vmv.v.v v23, v27", "vadc.vvm v24, v24, v26, v0",
                "vmul.vv   v25, v4, v7",  "vmulhu.vv v26, v4, v7",
                "vadd.vv   v27, v23, v25", "vmsltu.vv v0, v27, v23", "vmv.v.v v23, v27", "vadc.vvm v24, v24, v26, v0",
                "vmul.vv   v25, v5, v6",  "vmulhu.vv v26, v5, v6",
                "vadd.vv   v27, v23, v25", "vmsltu.vv v0, v27, v23", "vmv.v.v v23, v27", "vadc.vvm v24, v24, v26, v0",

                // Sequential 51-bit carry reduction
                "vmv.v.i   v28, 0",

                "vsrl.vx   v25, v15, {sh51}", "vsll.vi v26, v16, 13", "vor.vv v25, v25, v26",
                "vand.vx   v1,  v15, {mask51}",
                "vadd.vv   v27, v17, v25", "vmsltu.vv v0, v27, v17", "vmv.v.v v17, v27", "vadc.vvm v18, v18, v28, v0",

                "vsrl.vx   v25, v17, {sh51}", "vsll.vi v26, v18, 13", "vor.vv v25, v25, v26",
                "vand.vx   v2,  v17, {mask51}",
                "vadd.vv   v27, v19, v25", "vmsltu.vv v0, v27, v19", "vmv.v.v v19, v27", "vadc.vvm v20, v20, v28, v0",

                "vsrl.vx   v25, v19, {sh51}", "vsll.vi v26, v20, 13", "vor.vv v25, v25, v26",
                "vand.vx   v3,  v19, {mask51}",
                "vadd.vv   v27, v21, v25", "vmsltu.vv v0, v27, v21", "vmv.v.v v21, v27", "vadc.vvm v22, v22, v28, v0",

                "vsrl.vx   v25, v21, {sh51}", "vsll.vi v26, v22, 13", "vor.vv v25, v25, v26",
                "vand.vx   v4,  v21, {mask51}",
                "vadd.vv   v27, v23, v25", "vmsltu.vv v0, v27, v23", "vmv.v.v v23, v27", "vadc.vvm v24, v24, v28, v0",

                "vsrl.vx   v25, v23, {sh51}", "vsll.vi v26, v24, 13", "vor.vv v25, v25, v26",
                "vand.vx   v5,  v23, {mask51}",
                "vmul.vx   v25, v25, {c19}",
                "vadd.vv   v1,  v1,  v25",
                "vsrl.vx   v25, v1,  {sh51}",
                "vand.vx   v1,  v1,  {mask51}",
                "vadd.vv   v2,  v2,  v25",

                "vse64.v   v1, ({o})",
                "addi      {ta}, {o}, 32",
                "vse64.v   v2, ({ta})",
                "addi      {ta}, {o}, 64",
                "vse64.v   v3, ({ta})",
                "addi      {ta}, {o}, 96",
                "vse64.v   v4, ({ta})",
                "addi      {ta}, {o}, 128",
                "vse64.v   v5, ({ta})",

                a = in(reg) (*a).0.as_ptr(),
                b = in(reg) (*b).0.as_ptr(),
                o = in(reg) (*out).0.as_mut_ptr(),
                c19 = in(reg) 19u64,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                ta = out(reg) _,
                tb = out(reg) _,
                out("v0") _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v10") _,
                out("v11") _, out("v12") _, out("v13") _, out("v14") _,
                out("v15") _, out("v16") _, out("v17") _, out("v18") _, out("v19") _,
                out("v20") _, out("v21") _, out("v22") _, out("v23") _, out("v24") _,
                out("v25") _, out("v26") _, out("v27") _, out("v28") _,
                options(nostack),
            );
            return;
        }

        #[cfg(not(all(target_arch = "riscv64", feature = "simd")))]
        for lane in 0..4 {
            let a0 = (*a).0[0][lane] as u128;
            let a1 = (*a).0[1][lane] as u128;
            let a2 = (*a).0[2][lane] as u128;
            let a3 = (*a).0[3][lane] as u128;
            let a4 = (*a).0[4][lane] as u128;

            let b0 = (*b).0[0][lane] as u128;
            let b1 = (*b).0[1][lane] as u128;
            let b2 = (*b).0[2][lane] as u128;
            let b3 = (*b).0[3][lane] as u128;
            let b4 = (*b).0[4][lane] as u128;

            let b1_19 = b1 * 19;
            let b2_19 = b2 * 19;
            let b3_19 = b3 * 19;
            let b4_19 = b4 * 19;

            let t0 = a0 * b0 + a1 * b4_19 + a2 * b3_19 + a3 * b2_19 + a4 * b1_19;
            let mut t1 = a0 * b1 + a1 * b0 + a2 * b4_19 + a3 * b3_19 + a4 * b2_19;
            let mut t2 = a0 * b2 + a1 * b1 + a2 * b0 + a3 * b4_19 + a4 * b3_19;
            let mut t3 = a0 * b3 + a1 * b2 + a2 * b1 + a3 * b0 + a4 * b4_19;
            let mut t4 = a0 * b4 + a1 * b3 + a2 * b2 + a3 * b1 + a4 * b0;

            let mut r0 = (t0 as u64) & MASK51;
            t1 += t0 >> 51;
            let mut r1 = (t1 as u64) & MASK51;
            t2 += t1 >> 51;
            let r2 = (t2 as u64) & MASK51;
            t3 += t2 >> 51;
            let r3 = (t3 as u64) & MASK51;
            t4 += t3 >> 51;
            let r4 = (t4 as u64) & MASK51;
            let c4 = (t4 >> 51) as u64;

            r0 += c4 * 19;
            r1 += r0 >> 51;
            r0 &= MASK51;

            (*out).0[0][lane] = r0;
            (*out).0[1][lane] = r1;
            (*out).0[2][lane] = r2;
            (*out).0[3][lane] = r3;
            (*out).0[4][lane] = r4;
        }
    }

    #[inline]
    pub fn mul(&self, rhs: &Self) -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `mul_raw` initializes all `5 * 4` `u64` limbs of `out`.
        unsafe {
            Self::mul_raw(out.as_mut_ptr(), self, rhs);
            out.assume_init()
        }
    }

    /// Writes `a^2` directly to `out` without zero-initializing `out` or returning 160 bytes by value.
    ///
    /// # Safety
    /// `out` and `a` must point to valid `Fe51x4` buffers; `out` may alias `a`.
    #[inline]
    pub unsafe fn square_raw(out: *mut Self, a: *const Self) {
        #[cfg(all(target_arch = "riscv64", feature = "simd"))]
        {
            core::arch::asm!(
                "vsetivli zero, 4, e64, m1",
                "vle64.v v1, ({a})",
                "addi {ta}, {a}, 32",
                "vle64.v v2, ({ta})",
                "addi {ta}, {a}, 64",
                "vle64.v v3, ({ta})",
                "addi {ta}, {a}, 96",
                "vle64.v v4, ({ta})",
                "addi {ta}, {a}, 128",
                "vle64.v v5, ({ta})",

                "vadd.vv v6,  v1, v1",
                "vadd.vv v7,  v2, v2",
                "vmul.vx v8,  v5, {c19}",
                "vmul.vx v9,  v4, {c19}",
                "vmul.vx v11, v3, {c38}",
                "vmul.vx v12, v4, {c38}",
                "vmul.vx v13, v5, {c38}",

                "vmul.vv   v15, v1, v1",
                "vmulhu.vv v16, v1, v1",
                "vmul.vv   v25, v2, v13", "vmulhu.vv v26, v2, v13",
                "vadd.vv   v27, v15, v25", "vmsltu.vv v0, v27, v15", "vmv.v.v v15, v27", "vadc.vvm v16, v16, v26, v0",
                "vmul.vv   v25, v3, v12", "vmulhu.vv v26, v3, v12",
                "vadd.vv   v27, v15, v25", "vmsltu.vv v0, v27, v15", "vmv.v.v v15, v27", "vadc.vvm v16, v16, v26, v0",

                "vmul.vv   v17, v6, v2",
                "vmulhu.vv v18, v6, v2",
                "vmul.vv   v25, v3, v13", "vmulhu.vv v26, v3, v13",
                "vadd.vv   v27, v17, v25", "vmsltu.vv v0, v27, v17", "vmv.v.v v17, v27", "vadc.vvm v18, v18, v26, v0",
                "vmul.vv   v25, v4, v9",  "vmulhu.vv v26, v4, v9",
                "vadd.vv   v27, v17, v25", "vmsltu.vv v0, v27, v17", "vmv.v.v v17, v27", "vadc.vvm v18, v18, v26, v0",

                "vmul.vv   v19, v6, v3",
                "vmulhu.vv v20, v6, v3",
                "vmul.vv   v25, v2, v2",  "vmulhu.vv v26, v2, v2",
                "vadd.vv   v27, v19, v25", "vmsltu.vv v0, v27, v19", "vmv.v.v v19, v27", "vadc.vvm v20, v20, v26, v0",
                "vmul.vv   v25, v4, v13", "vmulhu.vv v26, v4, v13",
                "vadd.vv   v27, v19, v25", "vmsltu.vv v0, v27, v19", "vmv.v.v v19, v27", "vadc.vvm v20, v20, v26, v0",

                "vmul.vv   v21, v6, v4",
                "vmulhu.vv v22, v6, v4",
                "vmul.vv   v25, v7, v3",  "vmulhu.vv v26, v7, v3",
                "vadd.vv   v27, v21, v25", "vmsltu.vv v0, v27, v21", "vmv.v.v v21, v27", "vadc.vvm v22, v22, v26, v0",
                "vmul.vv   v25, v5, v8",  "vmulhu.vv v26, v5, v8",
                "vadd.vv   v27, v21, v25", "vmsltu.vv v0, v27, v21", "vmv.v.v v21, v27", "vadc.vvm v22, v22, v26, v0",

                "vmul.vv   v23, v6, v5",
                "vmulhu.vv v24, v6, v5",
                "vmul.vv   v25, v7, v4",  "vmulhu.vv v26, v7, v4",
                "vadd.vv   v27, v23, v25", "vmsltu.vv v0, v27, v23", "vmv.v.v v23, v27", "vadc.vvm v24, v24, v26, v0",
                "vmul.vv   v25, v3, v3",  "vmulhu.vv v26, v3, v3",
                "vadd.vv   v27, v23, v25", "vmsltu.vv v0, v27, v23", "vmv.v.v v23, v27", "vadc.vvm v24, v24, v26, v0",

                "vmv.v.i   v28, 0",
                "vsrl.vx   v25, v15, {sh51}", "vsll.vi v26, v16, 13", "vor.vv v25, v25, v26",
                "vand.vx   v1,  v15, {mask51}",
                "vadd.vv   v27, v17, v25", "vmsltu.vv v0, v27, v17", "vmv.v.v v17, v27", "vadc.vvm v18, v18, v28, v0",

                "vsrl.vx   v25, v17, {sh51}", "vsll.vi v26, v18, 13", "vor.vv v25, v25, v26",
                "vand.vx   v2,  v17, {mask51}",
                "vadd.vv   v27, v19, v25", "vmsltu.vv v0, v27, v19", "vmv.v.v v19, v27", "vadc.vvm v20, v20, v28, v0",

                "vsrl.vx   v25, v19, {sh51}", "vsll.vi v26, v20, 13", "vor.vv v25, v25, v26",
                "vand.vx   v3,  v19, {mask51}",
                "vadd.vv   v27, v21, v25", "vmsltu.vv v0, v27, v21", "vmv.v.v v21, v27", "vadc.vvm v22, v22, v28, v0",

                "vsrl.vx   v25, v21, {sh51}", "vsll.vi v26, v22, 13", "vor.vv v25, v25, v26",
                "vand.vx   v4,  v21, {mask51}",
                "vadd.vv   v27, v23, v25", "vmsltu.vv v0, v27, v23", "vmv.v.v v23, v27", "vadc.vvm v24, v24, v28, v0",

                "vsrl.vx   v25, v23, {sh51}", "vsll.vi v26, v24, 13", "vor.vv v25, v25, v26",
                "vand.vx   v5,  v23, {mask51}",
                "vmul.vx   v25, v25, {c19}",
                "vadd.vv   v1,  v1,  v25",
                "vsrl.vx   v25, v1,  {sh51}",
                "vand.vx   v1,  v1,  {mask51}",
                "vadd.vv   v2,  v2,  v25",

                "vse64.v   v1, ({o})",
                "addi      {ta}, {o}, 32",
                "vse64.v   v2, ({ta})",
                "addi      {ta}, {o}, 64",
                "vse64.v   v3, ({ta})",
                "addi      {ta}, {o}, 96",
                "vse64.v   v4, ({ta})",
                "addi      {ta}, {o}, 128",
                "vse64.v   v5, ({ta})",

                a = in(reg) (*a).0.as_ptr(),
                o = in(reg) (*out).0.as_mut_ptr(),
                c19 = in(reg) 19u64,
                c38 = in(reg) 38u64,
                sh51 = in(reg) 51usize,
                mask51 = in(reg) MASK51,
                ta = out(reg) _,
                out("v0") _,
                out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
                out("v6") _, out("v7") _, out("v8") _, out("v9") _, out("v11") _,
                out("v12") _, out("v13") _,
                out("v15") _, out("v16") _, out("v17") _, out("v18") _, out("v19") _,
                out("v20") _, out("v21") _, out("v22") _, out("v23") _, out("v24") _,
                out("v25") _, out("v26") _, out("v27") _, out("v28") _,
                options(nostack),
            );
            return;
        }

        #[cfg(not(all(target_arch = "riscv64", feature = "simd")))]
        for lane in 0..4 {
            let a0 = (*a).0[0][lane] as u128;
            let a1 = (*a).0[1][lane] as u128;
            let a2 = (*a).0[2][lane] as u128;
            let a3 = (*a).0[3][lane] as u128;
            let a4 = (*a).0[4][lane] as u128;

            let a0_2 = a0 * 2;
            let a1_2 = a1 * 2;
            let a3_19 = a3 * 19;
            let a4_19 = a4 * 19;
            let a3_38 = a3 * 38;
            let a4_38 = a4 * 38;

            let t0 = a0 * a0 + a1 * a4_38 + a2 * a3_38;
            let mut t1 = a0_2 * a1 + a2 * a4_38 + a3 * a3_19;
            let mut t2 = a0_2 * a2 + a1 * a1 + a3 * a4_38;
            let mut t3 = a0_2 * a3 + a1_2 * a2 + a4 * a4_19;
            let mut t4 = a0_2 * a4 + a1_2 * a3 + a2 * a2;

            let mut r0 = (t0 as u64) & MASK51;
            t1 += t0 >> 51;
            let mut r1 = (t1 as u64) & MASK51;
            t2 += t1 >> 51;
            let r2 = (t2 as u64) & MASK51;
            t3 += t2 >> 51;
            let r3 = (t3 as u64) & MASK51;
            t4 += t3 >> 51;
            let r4 = (t4 as u64) & MASK51;
            let c4 = (t4 >> 51) as u64;

            r0 += c4 * 19;
            r1 += r0 >> 51;
            r0 &= MASK51;

            (*out).0[0][lane] = r0;
            (*out).0[1][lane] = r1;
            (*out).0[2][lane] = r2;
            (*out).0[3][lane] = r3;
            (*out).0[4][lane] = r4;
        }
    }

    #[inline]
    pub fn square(&self) -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `square_raw` initializes all `5 * 4` `u64` limbs of `out`.
        unsafe {
            Self::square_raw(out.as_mut_ptr(), self);
            out.assume_init()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::assert_eq;

    #[test]
    fn test_sub_reduce() {
        let zero = FieldElement::ZERO;
        let one = FieldElement::ONE;
        let res = zero.sub(&one).reduce();
        
        // Expected: 2^255 - 20
        // Limb 0: 0xFFFFFFFFFFFFFFEC (18446744073709551596)
        // Limb 1: 0xFFFFFFFFFFFFFFFF
        // Limb 2: 0xFFFFFFFFFFFFFFFF
        // Limb 3: 0x7FFFFFFFFFFFFFFF (9223372036854775807)
        assert_eq!(res.0[0], 0xFFFFFFFFFFFFFFEC);
        assert_eq!(res.0[1], 0xFFFFFFFFFFFFFFFF);
        assert_eq!(res.0[2], 0xFFFFFFFFFFFFFFFF);
        assert_eq!(res.0[3], 0x7FFFFFFFFFFFFFFF);
    }

    #[test]
    fn test_batch_invert_4() {
        let a = FieldElement([3, 0, 0, 0]);
        let b = FieldElement([7, 0, 0, 0]);
        let c = FieldElement([11, 0, 0, 0]);
        let d = FieldElement([13, 0, 0, 0]);

        let invs = FieldElement::batch_invert_4([&a, &b, &c, &d]);

        assert_eq!(a.mul(&invs[0]).reduce(), FieldElement::ONE);
        assert_eq!(b.mul(&invs[1]).reduce(), FieldElement::ONE);
        assert_eq!(c.mul(&invs[2]).reduce(), FieldElement::ONE);
        assert_eq!(d.mul(&invs[3]).reduce(), FieldElement::ONE);
    }

    #[test]
    fn test_fe51x16_and_batch_invert_16() {
        let a: [FieldElement; 16] = core::array::from_fn(|i| {
            FieldElement([
                0x75eb4dca135978a3u64.wrapping_add((i as u64) * 97),
                0x00700a4d4141d8abu64.wrapping_add((i as u64) * 31),
                0x8cc740797779e898u64,
                0x52036cee2b6ffe73u64 ^ (i as u64),
            ])
        });
        let b: [FieldElement; 16] = core::array::from_fn(|i| {
            FieldElement([
                0xc9562d608f25d51au64.wrapping_add((i as u64) * 53),
                0x692cc7609525a7b2u64,
                0xc0a4e231fdd6dc5cu64.wrapping_add((i as u64) * 19),
                0x216936d3cd6e53feu64,
            ])
        });

        let a16 = Fe51x16::from_fe_array(&a);
        let b16 = Fe51x16::from_fe_array(&b);

        let sum = a16.add(&b16).to_fe_array();
        let diff = a16.sub(&b16).to_fe_array();
        let prod = a16.mul(&b16).to_fe_array();
        let sq = a16.square().to_fe_array();

        let a_refs: [&FieldElement; 16] = core::array::from_fn(|i| &a[i]);
        let invs = FieldElement::batch_invert_16(a_refs);

        for i in 0..16 {
            assert_eq!(sum[i], a[i].add(&b[i]).reduce());
            assert_eq!(diff[i], a[i].sub(&b[i]).reduce());
            assert_eq!(prod[i], a[i].mul(&b[i]).reduce());
            assert_eq!(sq[i], a[i].square().reduce());
            assert_eq!(a[i].mul(&invs[i]).reduce(), FieldElement::ONE);
        }

        let a4_in: [FieldElement; 4] = [a[0], a[5], a[10], a[15]];
        let b4_in: [FieldElement; 4] = [b[3], b[7], b[11], b[14]];
        let a4 = Fe51x4::from_fe_array(&a4_in);
        let b4 = Fe51x4::from_fe_array(&b4_in);
        let sum4 = a4.add(&b4).to_fe_array();
        let diff4 = a4.sub(&b4).to_fe_array();
        let prod4 = a4.mul(&b4).to_fe_array();
        let sq4 = a4.square().to_fe_array();
        for i in 0..4 {
            assert_eq!(sum4[i], a4_in[i].add(&b4_in[i]).reduce());
            assert_eq!(diff4[i], a4_in[i].sub(&b4_in[i]).reduce());
            assert_eq!(prod4[i], a4_in[i].mul(&b4_in[i]).reduce());
            assert_eq!(sq4[i], a4_in[i].square().reduce());
        }
    }
}
