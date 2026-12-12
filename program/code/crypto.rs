//! Base64, SHA-256, SHA-512 and Ed25519 signature checking, so the program
//! doesn't need other people's code for them.
//!
//! The program only checks downloads. It never signs anything or holds a
//! secret, so none of this needs to hide its timing.

use std::ops::{Add, Mul, Neg, Sub};
use std::sync::LazyLock;

/// Decodes standard base64 (RFC 4648: `A-Z a-z 0-9 + /`, padded with `=`).
/// Returns `None` for anything else, including spaces, missing or extra
/// padding, and unused bits that aren't zero, so each text has one meaning.
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.as_bytes();
    let padding = text.iter().rev().take_while(|&&c| c == b'=').count();
    if !text.len().is_multiple_of(4) || padding > 2 {
        return None;
    }
    let digits = &text[..text.len() - padding];
    let mut bytes = Vec::with_capacity(digits.len() / 4 * 3 + 2);
    // Bits not yet output, and how many there are.
    let (mut bits, mut count) = (0u32, 0);
    for &c in digits {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    (bits == 0).then_some(bytes)
}

// SHA-256 and SHA-512 (FIPS 180-4).

/// SHA-512's round constants: the first 64 bits of the fractional parts of
/// the cube roots of the first 80 primes.
const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

/// SHA-512's starting state: the fractional parts of the square roots of the
/// first 8 primes.
const SHA512_START: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

/// SHA-256 uses the first 32 bits of the same roots, so its numbers are the
/// top halves of SHA-512's.
const SHA256_K: [u32; 64] = top_halves(&SHA512_K);
const SHA256_START: [u32; 8] = top_halves(&SHA512_START);

const fn top_halves<const N: usize>(numbers: &[u64]) -> [u32; N] {
    let mut halves = [0; N];
    let mut i = 0;
    while i < N {
        halves[i] = (numbers[i] >> 32) as u32;
        i += 1;
    }
    halves
}

/// Splits data into `N`-byte blocks for `compress`, keeping the last part
/// block in `buffer` until more data arrives.
fn absorb<const N: usize>(
    buffer: &mut [u8; N],
    used: &mut usize,
    mut data: &[u8],
    mut compress: impl FnMut(&[u8; N]),
) {
    if *used > 0 {
        let take = (N - *used).min(data.len());
        buffer[*used..*used + take].copy_from_slice(&data[..take]);
        *used += take;
        data = &data[take..];
        if *used < N {
            return;
        }
        compress(buffer);
        *used = 0;
    }
    let (blocks, rest) = data.as_chunks::<N>();
    for block in blocks {
        compress(block);
    }
    buffer[..rest.len()].copy_from_slice(rest);
    *used = rest.len();
}

/// Adds the padding: a 1 bit, then 0 bits, then the length in bits in the
/// last eighth of a block.
fn absorb_padding<const N: usize>(
    buffer: &mut [u8; N],
    used: &mut usize,
    length: u64,
    compress: impl FnMut(&[u8; N]),
) {
    let length_size = N / 8;
    let zeros = (2 * N - *used - 1 - length_size) % N;
    let mut padding = [0; 256];
    padding[0] = 0x80;
    let end = 1 + zeros + length_size;
    let bits = (u128::from(length) * 8).to_be_bytes();
    padding[end - length_size..end].copy_from_slice(&bits[16 - length_size..]);
    absorb(buffer, used, &padding[..end], compress);
}

/// Calculates a SHA-256 checksum a piece at a time.
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    used: usize,
    length: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: SHA256_START,
            buffer: [0; 64],
            used: 0,
            length: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        let state = &mut self.state;
        absorb(&mut self.buffer, &mut self.used, data, |block| {
            sha256_block(state, block)
        });
    }

    pub fn finish(mut self) -> [u8; 32] {
        let state = &mut self.state;
        absorb_padding(&mut self.buffer, &mut self.used, self.length, |block| {
            sha256_block(state, block)
        });
        let mut checksum = [0; 32];
        for (chunk, word) in checksum.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *chunk = word.to_be_bytes();
        }
        checksum
    }
}

/// The SHA-256 checksum of `data` in lowercase hex, as `shasum -a 256` shows it.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(data);
    hash.finish()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn sha256_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (word, chunk) in w.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for (k, w) in SHA256_K.into_iter().zip(w) {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let choice = (e & f) ^ (!e & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(choice)
            .wrapping_add(k)
            .wrapping_add(w);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(majority);
        (h, g, f, e) = (g, f, e, d.wrapping_add(t1));
        (d, c, b, a) = (c, b, a, t1.wrapping_add(t2));
    }
    for (word, new) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *word = word.wrapping_add(new);
    }
}

/// Calculates a SHA-512 checksum a piece at a time.
#[derive(Clone)]
pub struct Sha512 {
    state: [u64; 8],
    buffer: [u8; 128],
    used: usize,
    length: u64,
}

impl Default for Sha512 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha512 {
    pub fn new() -> Self {
        Self {
            state: SHA512_START,
            buffer: [0; 128],
            used: 0,
            length: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.length = self.length.wrapping_add(data.len() as u64);
        let state = &mut self.state;
        absorb(&mut self.buffer, &mut self.used, data, |block| {
            sha512_block(state, block)
        });
    }

    pub fn finish(mut self) -> [u8; 64] {
        let state = &mut self.state;
        absorb_padding(&mut self.buffer, &mut self.used, self.length, |block| {
            sha512_block(state, block)
        });
        let mut checksum = [0; 64];
        for (chunk, word) in checksum.as_chunks_mut::<8>().0.iter_mut().zip(self.state) {
            *chunk = word.to_be_bytes();
        }
        checksum
    }
}

fn sha512_block(state: &mut [u64; 8], block: &[u8; 128]) {
    let mut w = [0u64; 80];
    for (word, chunk) in w.iter_mut().zip(block.as_chunks::<8>().0) {
        *word = u64::from_be_bytes(*chunk);
    }
    for i in 16..80 {
        let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
        let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for (k, w) in SHA512_K.into_iter().zip(w) {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let choice = (e & f) ^ (!e & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(choice)
            .wrapping_add(k)
            .wrapping_add(w);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(majority);
        (h, g, f, e) = (g, f, e, d.wrapping_add(t1));
        (d, c, b, a) = (c, b, a, t1.wrapping_add(t2));
    }
    for (word, new) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *word = word.wrapping_add(new);
    }
}

// Ed25519 (RFC 8032), checking only.

/// Checks an Ed25519 signature of `message`, accepting exactly what the
/// ed25519-compact crate's `PublicKey::verify` accepted:
/// - The key and the signature's R must be canonical encodings of points, and
///   S must be below the group order L, as RFC 8032 says.
/// - Unlike RFC 8032, the key and R also mustn't be points of small order.
/// - Like libsodium, it accepts if 8(SB - hA - R) is the identity, which RFC
///   8032 allows, rather than needing SB - hA - R to be. The two differ only
///   for keys or signatures made by hand to differ, never for normal ones.
pub fn ed25519_verify(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let (Ok(public_key), Ok(signature)) = (
        <&[u8; 32]>::try_from(public_key),
        <&[u8; 64]>::try_from(signature),
    ) else {
        return false;
    };
    let (r, s) = (
        signature.first_chunk().unwrap(),
        signature.last_chunk().unwrap(),
    );
    if !s.iter().rev().lt(GROUP_ORDER.iter().rev()) {
        return false;
    }
    let Some(a) = Point::decode(public_key).filter(|a| !a.has_small_order()) else {
        return false;
    };
    let Some(r_point) = Point::decode(r).filter(|r| !r.has_small_order()) else {
        return false;
    };
    let mut hash = Sha512::new();
    hash.update(r);
    hash.update(public_key);
    hash.update(message);
    let h = reduce_mod_group_order(&hash.finish());
    let difference = CURVE.base.times(s) + (-a).times(&h) + -r_point;
    difference.has_small_order()
}

/// L, the number of points in the group the base point makes, as
/// little-endian bytes: 2^252 + 27742317777372353535851937790883648493.
const GROUP_ORDER: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
];

/// Returns a little-endian number mod L, by long division one bit at a time.
fn reduce_mod_group_order(number: &[u8; 64]) -> [u8; 32] {
    let order = little_endian_words(&GROUP_ORDER);
    // Stays below L, so doubling it plus one fits in 256 bits.
    let mut remainder = [0u64; 4];
    for bit in (0..512).rev() {
        let mut carry = u64::from(number[bit / 8] >> (bit % 8) & 1);
        for limb in &mut remainder {
            (*limb, carry) = (*limb << 1 | carry, *limb >> 63);
        }
        if remainder.iter().rev().ge(order.iter().rev()) {
            let mut borrow = false;
            for (limb, order) in remainder.iter_mut().zip(order) {
                let (difference, borrow1) = limb.overflowing_sub(order);
                let (difference, borrow2) = difference.overflowing_sub(u64::from(borrow));
                (*limb, borrow) = (difference, borrow1 || borrow2);
            }
        }
    }
    let mut bytes = [0; 32];
    for (chunk, limb) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(remainder) {
        *chunk = limb.to_le_bytes();
    }
    bytes
}

fn little_endian_words(bytes: &[u8; 32]) -> [u64; 4] {
    let chunks = bytes.as_chunks::<8>().0;
    std::array::from_fn(|i| u64::from_le_bytes(chunks[i]))
}

/// 2^power - k as little-endian bytes, for exponents. Needs 1 <= k <= 256.
const fn two_to_the_minus(power: usize, k: u16) -> [u8; 32] {
    let mut bytes = [0; 32];
    let mut bit = 0;
    while bit < power {
        bytes[bit / 8] |= 1 << (bit % 8);
        bit += 1;
    }
    // The lowest byte is 0xff, so this doesn't borrow.
    bytes[0] -= (k - 1) as u8;
    bytes
}

/// The curve's numbers, worked out from their definitions the first time
/// they're needed.
struct Curve {
    d: Fe,
    /// 2d, which point addition uses.
    d2: Fe,
    sqrt_minus_one: Fe,
    /// B, the point (x, 4/5) with x positive.
    base: Point,
}

static CURVE: LazyLock<Curve> = LazyLock::new(|| {
    let d = -Fe::small(121665) * Fe::small(121666).invert();
    // 2 has no square root mod p, so 2^((p-1)/2) = -1, and 2^((p-1)/4)
    // squared is -1.
    let sqrt_minus_one = Fe::small(2).pow(&two_to_the_minus(253, 5));
    let base_y = Fe::small(4) * Fe::small(5).invert();
    let base = Point::from_y(base_y, false, d, sqrt_minus_one).unwrap();
    Curve {
        d,
        d2: d + d,
        sqrt_minus_one,
        base,
    }
});

/// A number mod p = 2^255 - 19, as five 51-bit pieces, lowest first. Each
/// piece stays below 2^52, so nothing overflows.
#[derive(Clone, Copy)]
struct Fe([u64; 5]);

const LOW_51_BITS: u64 = (1 << 51) - 1;

impl Fe {
    const ZERO: Fe = Fe([0; 5]);
    const ONE: Fe = Fe([1, 0, 0, 0, 0]);

    fn small(number: u64) -> Fe {
        Fe([number, 0, 0, 0, 0])
    }

    /// Reads 255 little-endian bits, ignoring the top bit.
    fn from_bytes(bytes: &[u8; 32]) -> Fe {
        let w = little_endian_words(bytes);
        Fe([
            w[0] & LOW_51_BITS,
            (w[0] >> 51 | w[1] << 13) & LOW_51_BITS,
            (w[1] >> 38 | w[2] << 26) & LOW_51_BITS,
            (w[2] >> 25 | w[3] << 39) & LOW_51_BITS,
            (w[3] >> 12) & LOW_51_BITS,
        ])
    }

    /// The only encoding of the number that's below p.
    fn to_bytes(self) -> [u8; 32] {
        // Now each piece is below 2^51 + 2, so the number is below 2p.
        let mut l = Fe::carry(self.0.map(u128::from)).0;
        // Subtracts p if the number is at least p, by adding 19 and dropping
        // the 2^255 bit.
        let mut at_least_p = (l[0] + 19) >> 51;
        for &piece in &l[1..] {
            at_least_p = (piece + at_least_p) >> 51;
        }
        l[0] += 19 * at_least_p;
        for i in 0..4 {
            l[i + 1] += l[i] >> 51;
            l[i] &= LOW_51_BITS;
        }
        l[4] &= LOW_51_BITS;
        let words = [
            l[0] | l[1] << 51,
            l[1] >> 13 | l[2] << 38,
            l[2] >> 26 | l[3] << 25,
            l[3] >> 39 | l[4] << 12,
        ];
        let mut bytes = [0; 32];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip(words) {
            *chunk = word.to_le_bytes();
        }
        bytes
    }

    /// Carries each piece's high bits into the next. The top piece's carry is
    /// worth 2^255 = 19 mod p.
    fn carry(mut pieces: [u128; 5]) -> Fe {
        for i in 0..4 {
            pieces[i + 1] += pieces[i] >> 51;
            pieces[i] &= u128::from(LOW_51_BITS);
        }
        pieces[0] += 19 * (pieces[4] >> 51);
        pieces[4] &= u128::from(LOW_51_BITS);
        pieces[1] += pieces[0] >> 51;
        pieces[0] &= u128::from(LOW_51_BITS);
        Fe(pieces.map(|piece| piece as u64))
    }

    fn square(self) -> Fe {
        self * self
    }

    /// self^exponent, with the exponent as little-endian bytes.
    fn pow(self, exponent: &[u8; 32]) -> Fe {
        let mut result = Fe::ONE;
        for bit in (0..256).rev() {
            result = result.square();
            if exponent[bit / 8] >> (bit % 8) & 1 == 1 {
                result = result * self;
            }
        }
        result
    }

    /// 1/self, as self^(p-2).
    fn invert(self) -> Fe {
        self.pow(&two_to_the_minus(255, 21))
    }

    fn is_zero(self) -> bool {
        self.to_bytes() == [0; 32]
    }

    /// Whether the number is odd, which RFC 8032 calls negative.
    fn is_negative(self) -> bool {
        self.to_bytes()[0] & 1 == 1
    }
}

impl Add for Fe {
    type Output = Fe;
    fn add(self, other: Fe) -> Fe {
        Fe::carry(std::array::from_fn(|i| {
            u128::from(self.0[i]) + u128::from(other.0[i])
        }))
    }
}

impl Sub for Fe {
    type Output = Fe;
    /// Adds 2p first, so no piece goes below zero.
    fn sub(self, other: Fe) -> Fe {
        let two_p = [
            2 * (LOW_51_BITS - 18),
            2 * LOW_51_BITS,
            2 * LOW_51_BITS,
            2 * LOW_51_BITS,
            2 * LOW_51_BITS,
        ];
        Fe::carry(std::array::from_fn(|i| {
            u128::from(self.0[i]) + u128::from(two_p[i]) - u128::from(other.0[i])
        }))
    }
}

impl Neg for Fe {
    type Output = Fe;
    fn neg(self) -> Fe {
        Fe::ZERO - self
    }
}

impl Mul for Fe {
    type Output = Fe;
    /// Pieces that pass 2^255 come back around times 19.
    fn mul(self, other: Fe) -> Fe {
        let a = self.0.map(u128::from);
        let b = other.0.map(u128::from);
        let b19 = b.map(|piece| 19 * piece);
        Fe::carry([
            a[0] * b[0] + a[1] * b19[4] + a[2] * b19[3] + a[3] * b19[2] + a[4] * b19[1],
            a[0] * b[1] + a[1] * b[0] + a[2] * b19[4] + a[3] * b19[3] + a[4] * b19[2],
            a[0] * b[2] + a[1] * b[1] + a[2] * b[0] + a[3] * b19[4] + a[4] * b19[3],
            a[0] * b[3] + a[1] * b[2] + a[2] * b[1] + a[3] * b[0] + a[4] * b19[4],
            a[0] * b[4] + a[1] * b[3] + a[2] * b[2] + a[3] * b[1] + a[4] * b[0],
        ])
    }
}

/// A point on the curve -x^2 + y^2 = 1 + d x^2 y^2, as (X, Y, Z, T) where
/// x = X/Z, y = Y/Z and x y = T/Z.
#[derive(Clone, Copy)]
struct Point {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

impl Point {
    const IDENTITY: Point = Point {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ONE,
        t: Fe::ZERO,
    };

    /// Reads a point as RFC 8032 section 5.1.3 says, also refusing a y that's
    /// not below p.
    fn decode(bytes: &[u8; 32]) -> Option<Point> {
        let y = Fe::from_bytes(bytes);
        let mut y_bytes = *bytes;
        y_bytes[31] &= 0x7f;
        if y.to_bytes() != y_bytes {
            return None;
        }
        Point::from_y(y, bytes[31] >> 7 == 1, CURVE.d, CURVE.sqrt_minus_one)
    }

    /// Finds the point with this y and an x of this sign, if there is one.
    fn from_y(y: Fe, negative: bool, d: Fe, sqrt_minus_one: Fe) -> Option<Point> {
        // x^2 = u/v
        let u = y.square() - Fe::ONE;
        let v = d * y.square() + Fe::ONE;
        let v3 = v.square() * v;
        let v7 = v3.square() * v;
        let mut x = u * v3 * (u * v7).pow(&two_to_the_minus(252, 3));
        let vxx = v * x.square();
        if (vxx + u).is_zero() {
            x = x * sqrt_minus_one;
        } else if !(vxx - u).is_zero() {
            return None;
        }
        if x.is_zero() && negative {
            return None;
        }
        if x.is_negative() != negative {
            x = -x;
        }
        Some(Point {
            x,
            y,
            z: Fe::ONE,
            t: x * y,
        })
    }

    /// self added to itself `scalar` times, with the scalar as little-endian
    /// bytes.
    fn times(self, scalar: &[u8; 32]) -> Point {
        let mut result = Point::IDENTITY;
        for bit in (0..256).rev() {
            result = result + result;
            if scalar[bit / 8] >> (bit % 8) & 1 == 1 {
                result = result + self;
            }
        }
        result
    }

    /// Whether 8 times the point is the identity, so it's one of the 8 points
    /// of small order.
    fn has_small_order(self) -> bool {
        let two = self + self;
        let four = two + two;
        let eight = four + four;
        eight.x.is_zero() && (eight.y - eight.z).is_zero()
    }
}

impl Add for Point {
    type Output = Point;
    /// RFC 8032 section 5.1.4. It also works for doubling.
    fn add(self, other: Point) -> Point {
        let a = (self.y - self.x) * (other.y - other.x);
        let b = (self.y + self.x) * (other.y + other.x);
        let c = CURVE.d2 * self.t * other.t;
        let d = (self.z + self.z) * other.z;
        let (e, f, g, h) = (b - a, d - c, d + c, b + a);
        Point {
            x: e * f,
            y: g * h,
            z: f * g,
            t: e * h,
        }
    }
}

impl Neg for Point {
    type Output = Point;
    fn neg(self) -> Point {
        Point {
            x: -self.x,
            t: -self.t,
            ..self
        }
    }
}
