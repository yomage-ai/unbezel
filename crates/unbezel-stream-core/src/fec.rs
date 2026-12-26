//! Systematic Cauchy Reed-Solomon Forward Error Correction over `GF(2^8)`.
//!
//! Uses primitive polynomial `0x11D` (`x^8 + x^4 + x^3 + x^2 + 1`) and a
//! column-normalized Cauchy parity matrix where:
//! - Parity row `0` is all-ones (pure XOR parity — zero GF multiplies).
//! - Every square submatrix of the `64 x 128` parity matrix is guaranteed
//!   invertible over `GF(2^8)` (MDS property), allowing recovery of ANY up to
//!   `parity_m` erased data symbols in-place.
//! - Combines compile-time 4-bit nibble lookup tables (`GF_MUL_LOW[256][16]`,
//!   `GF_MUL_HIGH[256][16]`) with an L1-tiled polynomial-basis SIMD kernel
//!   (`xtime` over 32-byte / 256-byte chunks) so LLVM auto-vectorizes cleanly
//!   to 128-bit NEON / 256-bit AVX2 instructions under `#![forbid(unsafe_code)]`,
//!   achieving multi-GB/s encode and decode throughput.

use thiserror::Error;

/// Maximum supported number of source (data) symbols `K` per FEC block.
pub const MAX_DATA_K: usize = 128;

/// Maximum supported number of parity symbols `M` per FEC block.
pub const MAX_PARITY_M: usize = 64;

/// Maximum total symbols (`K + M`) per FEC block.
pub const MAX_TOTAL_SYMBOLS: usize = MAX_DATA_K + MAX_PARITY_M;

/// Irreducible primitive polynomial for `GF(2^8)`: `x^8 + x^4 + x^3 + x^2 + 1`.
pub const GF_PRIMITIVE_POLY: u16 = 0x11D;

/// Low 8 bits of the reduction polynomial `0x11D` used in vectorized `xtime`.
const GF_POLY_LOW: u8 = 0x1D;

/// L1-cache-resident tile size for multi-row polynomial-basis SIMD accumulation.
const SIMD_TILE_BYTES: usize = 256;

/// Compile-time `GF(2^8)` exponential table (`alpha = 2`), duplicated to 512 entries.
const GF_EXP: [u8; 512] = {
    let mut exp = [0u8; 512];
    let mut x: u16 = 1;
    let mut i = 0;
    while i < 255 {
        exp[i] = x as u8;
        exp[i + 255] = x as u8;
        x <<= 1;
        if (x & 0x100) != 0 {
            x ^= GF_PRIMITIVE_POLY;
        }
        i += 1;
    }
    exp[510] = exp[0];
    exp[511] = exp[1];
    exp
};

/// Compile-time `GF(2^8)` discrete logarithm table (`GF_EXP[GF_LOG[a]] == a` for `a != 0`).
const GF_LOG: [u8; 256] = {
    let mut log = [0u8; 256];
    let mut i = 0;
    while i < 255 {
        log[GF_EXP[i] as usize] = i as u8;
        i += 1;
    }
    log
};

/// Compile-time multiplicative inverse table (`GF_INV[0] = 0`).
const GF_INV: [u8; 256] = {
    let mut inv = [0u8; 256];
    let mut a = 1;
    while a < 256 {
        let log_a = GF_LOG[a] as usize;
        inv[a] = GF_EXP[255 - log_a];
        a += 1;
    }
    inv
};

/// Compile-time `GF(2^8)` multiplication helper used to construct static tables.
const fn const_gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        0
    } else {
        GF_EXP[GF_LOG[a as usize] as usize + GF_LOG[b as usize] as usize]
    }
}

/// Precomputed 4-bit low-nibble multiply tables: `GF_MUL_LOW[c][lo] = gf_mul(c, lo)`.
const GF_MUL_LOW: [[u8; 16]; 256] = {
    let mut tbl = [[0u8; 16]; 256];
    let mut c = 0;
    while c < 256 {
        let mut lo = 0;
        while lo < 16 {
            tbl[c][lo] = const_gf_mul(c as u8, lo as u8);
            lo += 1;
        }
        c += 1;
    }
    tbl
};

/// Precomputed 4-bit high-nibble multiply tables: `GF_MUL_HIGH[c][hi] = gf_mul(c, hi << 4)`.
const GF_MUL_HIGH: [[u8; 16]; 256] = {
    let mut tbl = [[0u8; 16]; 256];
    let mut c = 0;
    while c < 256 {
        let mut hi = 0;
        while hi < 16 {
            tbl[c][hi] = const_gf_mul(c as u8, (hi as u8) << 4);
            hi += 1;
        }
        c += 1;
    }
    tbl
};

/// Precomputed column-normalized Cauchy parity matrix (`64 x 128`).
///
/// With `x_i = 128 + i` (`i in 0..64`) and `y_j = j` (`j in 0..128`), all 192
/// coordinates are distinct elements of `GF(2^8)`. Scaling each column `j` by
/// `(x_0 ^ y_j)` preserves invertibility of every square submatrix while making
/// row `0` identically `1` (pure XOR parity):
///
/// `CAUCHY_MATRIX[i][j] = (128 ^ j) / ((128 + i) ^ j)`.
const CAUCHY_MATRIX: [[u8; MAX_DATA_K]; MAX_PARITY_M] = {
    let mut m = [[0u8; MAX_DATA_K]; MAX_PARITY_M];
    let mut i = 0;
    while i < MAX_PARITY_M {
        let x_i = (128 + i) as u8;
        let mut j = 0;
        while j < MAX_DATA_K {
            let y_j = j as u8;
            let num = 128u8 ^ y_j;
            let den = x_i ^ y_j;
            m[i][j] = const_gf_mul(num, GF_INV[den as usize]);
            j += 1;
        }
        i += 1;
    }
    m
};

/// Errors produced by FEC encoding or decoding operations.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum FecError {
    /// `data_k` must be in `1..=MAX_DATA_K`.
    #[error("invalid data_k {0}: must be in 1..={MAX_DATA_K}")]
    InvalidDataK(usize),
    /// `parity_m` must be in `0..=MAX_PARITY_M`.
    #[error("invalid parity_m {0}: must be in 0..={MAX_PARITY_M}")]
    InvalidParityM(usize),
    /// Input slices did not all share the exact same symbol length.
    #[error("symbol length mismatch: expected {expected} bytes, got {actual}")]
    SymbolLengthMismatch { expected: usize, actual: usize },
    /// Caller slice count did not match expected presence/symbol slice length.
    #[error("slice count mismatch: expected {expected}, got {actual}")]
    SliceCountMismatch { expected: usize, actual: usize },
    /// Fewer than `data_k` total symbols were present, making recovery impossible.
    #[error("insufficient symbols for FEC recovery: received {received}, need {required}")]
    InsufficientSymbols { received: usize, required: usize },
    /// A pre-allocated scratch or block buffer was too small for the requested block.
    #[error("pre-allocated buffer too small: capacity {capacity}, required {required}")]
    BufferTooSmall { capacity: usize, required: usize },
    /// Stride between contiguous symbols was smaller than the symbol byte length.
    #[error("symbol stride {stride} smaller than symbol length {sym_len}")]
    InvalidStride { stride: usize, sym_len: usize },
    /// Defensive error if matrix inversion encountered a zero pivot (unreachable for Cauchy).
    #[error("singular decoding matrix")]
    SingularMatrix,
}

/// Addition (and subtraction) in `GF(2^8)`: bitwise XOR.
#[inline]
pub const fn gf_add(a: u8, b: u8) -> u8 {
    a ^ b
}

/// Multiplication in `GF(2^8)` modulo `0x11D`.
#[inline]
pub const fn gf_mul(a: u8, b: u8) -> u8 {
    const_gf_mul(a, b)
}

/// Multiplicative inverse in `GF(2^8)` (`gf_inv(0) == 0`).
#[inline]
pub const fn gf_inv(a: u8) -> u8 {
    GF_INV[a as usize]
}

/// Division `a / b` in `GF(2^8)` (returns `0` if `a == 0`; panics in debug if `b == 0`).
#[inline]
pub const fn gf_div(a: u8, b: u8) -> u8 {
    debug_assert!(b != 0, "division by zero in GF(2^8)");
    if a == 0 || b == 0 {
        0
    } else {
        const_gf_mul(a, GF_INV[b as usize])
    }
}

/// Exponentiation `a^exp` in `GF(2^8)`.
#[inline]
pub const fn gf_pow(a: u8, exp: u32) -> u8 {
    if exp == 0 {
        return 1;
    }
    if a == 0 {
        return 0;
    }
    let log_a = GF_LOG[a as usize] as u64;
    let idx = ((log_a * (exp as u64)) % 255) as usize;
    GF_EXP[idx]
}

/// Returns the Cauchy parity matrix coefficient `C[parity_row][data_col]`.
#[inline]
pub const fn cauchy_coeff(parity_row: usize, data_col: usize) -> u8 {
    CAUCHY_MATRIX[parity_row][data_col]
}

/// Returns the precomputed 4-bit low- and high-nibble multiply tables for `coeff`.
#[inline]
pub const fn gf_nibble_tables(coeff: u8) -> (&'static [u8; 16], &'static [u8; 16]) {
    (&GF_MUL_LOW[coeff as usize], &GF_MUL_HIGH[coeff as usize])
}

/// Vectorizable single-byte `xtime`: multiplies `x` by `2` modulo `0x11D` without branches.
#[inline]
const fn xtime_byte(x: u8) -> u8 {
    let mask = (x.cast_signed() >> 7).cast_unsigned();
    (x << 1) ^ (mask & GF_POLY_LOW)
}

/// Converts a slice of exact length `SIMD_TILE_BYTES` into a fixed-size array reference.
#[inline]
fn as_tile(s: &[u8]) -> &[u8; SIMD_TILE_BYTES] {
    s.try_into().expect("tile len")
}

/// Converts a mutable slice of exact length `SIMD_TILE_BYTES` into a fixed-size array reference.
#[inline]
fn as_tile_mut(s: &mut [u8]) -> &mut [u8; SIMD_TILE_BYTES] {
    s.try_into().expect("tile len")
}

/// Computes `dst[i] = xtime(src[i])` across a fixed-length tile; LLVM lowers directly
/// to NEON `cmlt + add + and + eor` or AVX2 `vpcmpgtb + vpaddb + vpand + vpxor`.
#[inline]
fn xtime_tile(dst: &mut [u8; SIMD_TILE_BYTES], src: &[u8; SIMD_TILE_BYTES]) {
    for i in 0..SIMD_TILE_BYTES {
        dst[i] = xtime_byte(src[i]);
    }
}

/// Builds the 8 polynomial basis tiles `basis[k] = src * 2^k` in `GF(2^8)` for a 256-byte tile.
#[inline]
fn build_basis_tile(src: &[u8; SIMD_TILE_BYTES], basis: &mut [[u8; SIMD_TILE_BYTES]; 8]) {
    basis[0] = *src;
    for k in 0..7 {
        let (left, right) = basis.split_at_mut(k + 1);
        xtime_tile(&mut right[0], &left[k]);
    }
}

/// Builds the 8 polynomial basis slices `basis[k][..len] = src[..len] * 2^k` for a tail `< 256` bytes.
#[inline]
fn build_basis_partial(src: &[u8], basis: &mut [[u8; SIMD_TILE_BYTES]; 8]) {
    let len = src.len();
    basis[0][..len].copy_from_slice(src);
    for k in 0..7 {
        let (left, right) = basis.split_at_mut(k + 1);
        let prev = &left[k][..len];
        let next = &mut right[0][..len];
        let (nc, nr) = next.as_chunks_mut::<32>();
        let (pc, pr) = prev.as_chunks::<32>();
        for (d, s) in nc.iter_mut().zip(pc.iter()) {
            for i in 0..32 {
                d[i] = xtime_byte(s[i]);
            }
        }
        for (d, &s) in nr.iter_mut().zip(pr.iter()) {
            *d = xtime_byte(s);
        }
    }
}

/// Pure SIMD XOR over a 256-byte fixed tile.
#[inline]
fn xor_tile(dst: &mut [u8; SIMD_TILE_BYTES], src: &[u8; SIMD_TILE_BYTES]) {
    for i in 0..SIMD_TILE_BYTES {
        dst[i] ^= src[i];
    }
}

/// Overwrites `dst` with `coeff * src` using precomputed `basis[0..8]` over a 256-byte tile.
#[inline]
fn apply_basis_overwrite_tile(
    dst: &mut [u8; SIMD_TILE_BYTES],
    basis: &[[u8; SIMD_TILE_BYTES]; 8],
    coeff: u8,
) {
    if coeff == 0 {
        dst.fill(0);
        return;
    }
    let first = coeff.trailing_zeros() as usize;
    *dst = basis[first];
    let mut bits = coeff & (coeff - 1);
    while bits != 0 {
        let k = bits.trailing_zeros() as usize;
        xor_tile(dst, &basis[k]);
        bits &= bits - 1;
    }
}

/// XOR-accumulates `coeff * src` into `dst` using precomputed `basis[0..8]` over a 256-byte tile.
#[inline]
fn apply_basis_add_tile(
    dst: &mut [u8; SIMD_TILE_BYTES],
    basis: &[[u8; SIMD_TILE_BYTES]; 8],
    coeff: u8,
) {
    let mut bits = coeff;
    while bits != 0 {
        let k = bits.trailing_zeros() as usize;
        xor_tile(dst, &basis[k]);
        bits &= bits - 1;
    }
}

/// Overwrites `dst[..len]` with `coeff * src[..len]` using precomputed partial basis.
#[inline]
fn apply_basis_overwrite_partial(dst: &mut [u8], basis: &[[u8; SIMD_TILE_BYTES]; 8], coeff: u8) {
    let len = dst.len();
    if coeff == 0 {
        dst.fill(0);
        return;
    }
    let first = coeff.trailing_zeros() as usize;
    dst.copy_from_slice(&basis[first][..len]);
    let mut bits = coeff & (coeff - 1);
    while bits != 0 {
        let k = bits.trailing_zeros() as usize;
        gf_xor_add_slice(dst, &basis[k][..len]);
        bits &= bits - 1;
    }
}

/// XOR-accumulates `coeff * src[..len]` into `dst[..len]` using precomputed partial basis.
#[inline]
fn apply_basis_add_partial(dst: &mut [u8], basis: &[[u8; SIMD_TILE_BYTES]; 8], coeff: u8) {
    let len = dst.len();
    let mut bits = coeff;
    while bits != 0 {
        let k = bits.trailing_zeros() as usize;
        gf_xor_add_slice(dst, &basis[k][..len]);
        bits &= bits - 1;
    }
}

/// Pure XOR accumulation: `dst[i] ^= src[i]`, unrolled in 32-byte chunks for SIMD vectorization.
#[inline]
pub fn gf_xor_add_slice(dst: &mut [u8], src: &[u8]) {
    debug_assert_eq!(dst.len(), src.len());
    let (dst_chunks, dst_rem) = dst.as_chunks_mut::<32>();
    let (src_chunks, src_rem) = src.as_chunks::<32>();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
        for i in 0..32 {
            d[i] ^= s[i];
        }
    }
    for (d, &s) in dst_rem.iter_mut().zip(src_rem.iter()) {
        *d ^= s;
    }
}

/// Scalar nibble-table multiply for short tail slices (`< 32` bytes).
#[inline]
fn gf_mul_nibble_tail(dst: &mut [u8], src: &[u8], coeff: u8) {
    let low = &GF_MUL_LOW[coeff as usize];
    let high = &GF_MUL_HIGH[coeff as usize];
    for (d, &b) in dst.iter_mut().zip(src.iter()) {
        *d = low[(b & 0x0F) as usize] ^ high[(b >> 4) as usize];
    }
}

/// Scalar nibble-table multiply-accumulate for short tail slices (`< 32` bytes).
#[inline]
fn gf_mul_add_nibble_tail(dst: &mut [u8], src: &[u8], coeff: u8) {
    let low = &GF_MUL_LOW[coeff as usize];
    let high = &GF_MUL_HIGH[coeff as usize];
    for (d, &b) in dst.iter_mut().zip(src.iter()) {
        *d ^= low[(b & 0x0F) as usize] ^ high[(b >> 4) as usize];
    }
}

/// Computes `dst[i] = gf_mul(src[i], coeff)` across slices using SIMD polynomial basis
/// for 32-byte chunks and 4-bit nibble lookup tables for tail bytes.
#[inline]
pub fn gf_mul_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    debug_assert_eq!(dst.len(), src.len());
    match coeff {
        0 => dst.fill(0),
        1 => dst.copy_from_slice(src),
        c => {
            let (dst_chunks, dst_rem) = dst.as_chunks_mut::<32>();
            let (src_chunks, src_rem) = src.as_chunks::<32>();
            let highest_bit = 7 - c.leading_zeros() as usize;
            for (d, s) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
                let mut cur = *s;
                let mut acc = if (c & 1) != 0 { cur } else { [0u8; 32] };
                for bit in 1..=highest_bit {
                    for b in &mut cur {
                        *b = xtime_byte(*b);
                    }
                    if (c & (1u8 << bit)) != 0 {
                        for i in 0..32 {
                            acc[i] ^= cur[i];
                        }
                    }
                }
                *d = acc;
            }
            gf_mul_nibble_tail(dst_rem, src_rem, c);
        }
    }
}

/// Scales `buf[i] = gf_mul(buf[i], coeff)` in place using SIMD polynomial basis
/// for 32-byte chunks and 4-bit nibble lookup tables for tail bytes.
#[inline]
pub fn gf_scale_in_place(buf: &mut [u8], coeff: u8) {
    match coeff {
        0 => buf.fill(0),
        1 => {}
        c => {
            let (chunks, rem) = buf.as_chunks_mut::<32>();
            let highest_bit = 7 - c.leading_zeros() as usize;
            for chunk in chunks {
                let mut cur = *chunk;
                let mut acc = if (c & 1) != 0 { cur } else { [0u8; 32] };
                for bit in 1..=highest_bit {
                    for b in &mut cur {
                        *b = xtime_byte(*b);
                    }
                    if (c & (1u8 << bit)) != 0 {
                        for i in 0..32 {
                            acc[i] ^= cur[i];
                        }
                    }
                }
                *chunk = acc;
            }
            let low = &GF_MUL_LOW[c as usize];
            let high = &GF_MUL_HIGH[c as usize];
            for b in rem {
                let v = *b;
                *b = low[(v & 0x0F) as usize] ^ high[(v >> 4) as usize];
            }
        }
    }
}

/// Computes `dst[i] ^= gf_mul(src[i], coeff)` across slices using SIMD polynomial basis
/// for 32-byte chunks and 4-bit nibble lookup tables for tail bytes.
#[inline]
pub fn gf_mul_add_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    debug_assert_eq!(dst.len(), src.len());
    match coeff {
        0 => {}
        1 => gf_xor_add_slice(dst, src),
        c => {
            let (dst_chunks, dst_rem) = dst.as_chunks_mut::<32>();
            let (src_chunks, src_rem) = src.as_chunks::<32>();
            let highest_bit = 7 - c.leading_zeros() as usize;
            for (d, s) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
                let mut cur = *s;
                if (c & 1) != 0 {
                    for i in 0..32 {
                        d[i] ^= cur[i];
                    }
                }
                for bit in 1..=highest_bit {
                    for b in &mut cur {
                        *b = xtime_byte(*b);
                    }
                    if (c & (1u8 << bit)) != 0 {
                        for i in 0..32 {
                            d[i] ^= cur[i];
                        }
                    }
                }
            }
            gf_mul_add_nibble_tail(dst_rem, src_rem, c);
        }
    }
}

/// Zero-allocation Systematic Cauchy Reed-Solomon FEC Encoder.
///
/// Shares one SIMD polynomial-basis expansion (`x, 2x, ..., 128x`) per source
/// tile across all `parity_m` rows simultaneously so each parity row costs only
/// ~4 pure SIMD XOR instructions per vector. Performs **zero heap allocations**.
#[derive(Debug, Clone)]
pub struct FecEncoder {
    max_data_k: usize,
    max_parity_m: usize,
    basis_tile: [[u8; SIMD_TILE_BYTES]; 8],
}

impl Default for FecEncoder {
    fn default() -> Self {
        Self {
            max_data_k: MAX_DATA_K,
            max_parity_m: MAX_PARITY_M,
            basis_tile: [[0; SIMD_TILE_BYTES]; 8],
        }
    }
}

impl FecEncoder {
    /// Creates an encoder configured for blocks up to `(max_data_k, max_parity_m)`.
    pub fn new(max_data_k: usize, max_parity_m: usize) -> Result<Self, FecError> {
        if max_data_k == 0 || max_data_k > MAX_DATA_K {
            return Err(FecError::InvalidDataK(max_data_k));
        }
        if max_parity_m > MAX_PARITY_M {
            return Err(FecError::InvalidParityM(max_parity_m));
        }
        Ok(Self {
            max_data_k,
            max_parity_m,
            basis_tile: [[0; SIMD_TILE_BYTES]; 8],
        })
    }

    /// Maximum supported `data_k` configured for this encoder.
    #[inline]
    pub const fn max_data_k(&self) -> usize {
        self.max_data_k
    }

    /// Maximum supported `parity_m` configured for this encoder.
    #[inline]
    pub const fn max_parity_m(&self) -> usize {
        self.max_parity_m
    }

    /// Computes systematic Cauchy RS parity symbols from `data` into `parity`.
    ///
    /// Performs **zero heap allocations** and overwrites every slice in `parity`.
    /// All slices in `data` and `parity` must have identical byte length.
    #[allow(clippy::too_many_lines)]
    pub fn encode_parity<D, P>(&mut self, data: &[D], parity: &mut [P]) -> Result<(), FecError>
    where
        D: AsRef<[u8]>,
        P: AsMut<[u8]>,
    {
        let k = data.len();
        let m = parity.len();
        if k == 0 || k > self.max_data_k {
            return Err(FecError::InvalidDataK(k));
        }
        if m > self.max_parity_m {
            return Err(FecError::InvalidParityM(m));
        }
        if m == 0 {
            return Ok(());
        }

        let sym_len = data[0].as_ref().len();
        for d in &data[1..] {
            let actual = d.as_ref().len();
            if actual != sym_len {
                return Err(FecError::SymbolLengthMismatch {
                    expected: sym_len,
                    actual,
                });
            }
        }
        for p in parity.iter_mut() {
            let actual = p.as_mut().len();
            if actual != sym_len {
                return Err(FecError::SymbolLengthMismatch {
                    expected: sym_len,
                    actual,
                });
            }
        }
        if sym_len == 0 {
            return Ok(());
        }

        // Fast path: parity_m == 1 is pure SIMD XOR across all data symbols.
        if m == 1 {
            let p0 = parity[0].as_mut();
            p0.copy_from_slice(data[0].as_ref());
            for d in &data[1..] {
                gf_xor_add_slice(p0, d.as_ref());
            }
            return Ok(());
        }

        // Process in L1-friendly 256-byte tiles so all `m` parity rows stay hot in cache
        // and the 7 SIMD `xtime` steps are amortized across all `m - 1` Cauchy rows!
        let mut offset = 0usize;
        while offset + SIMD_TILE_BYTES <= sym_len {
            let end = offset + SIMD_TILE_BYTES;
            // Source symbol 0 overwrites every parity row.
            let src0 = as_tile(&data[0].as_ref()[offset..end]);
            build_basis_tile(src0, &mut self.basis_tile);
            parity[0].as_mut()[offset..end].copy_from_slice(src0);
            for (row, p_slot) in parity.iter_mut().enumerate().skip(1) {
                let dst = as_tile_mut(&mut p_slot.as_mut()[offset..end]);
                apply_basis_overwrite_tile(dst, &self.basis_tile, CAUCHY_MATRIX[row][0]);
            }

            // Source symbols 1..k XOR-accumulate into every parity row.
            for (j, d_slot) in data.iter().enumerate().skip(1) {
                let src = as_tile(&d_slot.as_ref()[offset..end]);
                build_basis_tile(src, &mut self.basis_tile);
                let dst0 = as_tile_mut(&mut parity[0].as_mut()[offset..end]);
                xor_tile(dst0, src);
                for (row, p_slot) in parity.iter_mut().enumerate().skip(1) {
                    let dst = as_tile_mut(&mut p_slot.as_mut()[offset..end]);
                    apply_basis_add_tile(dst, &self.basis_tile, CAUCHY_MATRIX[row][j]);
                }
            }
            offset = end;
        }

        // Handle remaining tail (< 256 bytes).
        if offset < sym_len {
            let tail_len = sym_len - offset;
            if tail_len >= 32 {
                let src0 = &data[0].as_ref()[offset..sym_len];
                build_basis_partial(src0, &mut self.basis_tile);
                parity[0].as_mut()[offset..sym_len].copy_from_slice(src0);
                for (row, p_slot) in parity.iter_mut().enumerate().skip(1) {
                    apply_basis_overwrite_partial(
                        &mut p_slot.as_mut()[offset..sym_len],
                        &self.basis_tile,
                        CAUCHY_MATRIX[row][0],
                    );
                }
                for (j, d_slot) in data.iter().enumerate().skip(1) {
                    let src = &d_slot.as_ref()[offset..sym_len];
                    build_basis_partial(src, &mut self.basis_tile);
                    gf_xor_add_slice(&mut parity[0].as_mut()[offset..sym_len], src);
                    for (row, p_slot) in parity.iter_mut().enumerate().skip(1) {
                        apply_basis_add_partial(
                            &mut p_slot.as_mut()[offset..sym_len],
                            &self.basis_tile,
                            CAUCHY_MATRIX[row][j],
                        );
                    }
                }
            } else {
                // Short tail (< 32 bytes): use precomputed 4-bit nibble lookup tables directly.
                let src0 = &data[0].as_ref()[offset..sym_len];
                parity[0].as_mut()[offset..sym_len].copy_from_slice(src0);
                for (row, p_slot) in parity.iter_mut().enumerate().skip(1) {
                    gf_mul_nibble_tail(
                        &mut p_slot.as_mut()[offset..sym_len],
                        src0,
                        CAUCHY_MATRIX[row][0],
                    );
                }
                for (j, d_slot) in data.iter().enumerate().skip(1) {
                    let src = &d_slot.as_ref()[offset..sym_len];
                    gf_xor_add_slice(&mut parity[0].as_mut()[offset..sym_len], src);
                    for (row, p_slot) in parity.iter_mut().enumerate().skip(1) {
                        gf_mul_add_nibble_tail(
                            &mut p_slot.as_mut()[offset..sym_len],
                            src,
                            CAUCHY_MATRIX[row][j],
                        );
                    }
                }
            }
        }

        Ok(())
    }

    /// Encodes parity directly between flat contiguous buffers (`data_k * stride` and `parity_m * stride`).
    pub fn encode_parity_contiguous(
        &mut self,
        data_buf: &[u8],
        parity_buf: &mut [u8],
        data_k: usize,
        parity_m: usize,
        sym_len: usize,
        stride: usize,
    ) -> Result<(), FecError> {
        if data_k == 0 || data_k > self.max_data_k {
            return Err(FecError::InvalidDataK(data_k));
        }
        if parity_m > self.max_parity_m {
            return Err(FecError::InvalidParityM(parity_m));
        }
        if stride < sym_len {
            return Err(FecError::InvalidStride { stride, sym_len });
        }
        let req_data = data_k.saturating_mul(stride);
        if data_buf.len() < req_data {
            return Err(FecError::BufferTooSmall {
                capacity: data_buf.len(),
                required: req_data,
            });
        }
        let req_parity = parity_m.saturating_mul(stride);
        if parity_buf.len() < req_parity {
            return Err(FecError::BufferTooSmall {
                capacity: parity_buf.len(),
                required: req_parity,
            });
        }
        if parity_m == 0 || sym_len == 0 {
            return Ok(());
        }

        if parity_m == 1 {
            let p0 = &mut parity_buf[..sym_len];
            p0.copy_from_slice(&data_buf[..sym_len]);
            for j in 1..data_k {
                let off = j * stride;
                gf_xor_add_slice(p0, &data_buf[off..off + sym_len]);
            }
            return Ok(());
        }

        let mut offset = 0usize;
        while offset + SIMD_TILE_BYTES <= sym_len {
            let end = offset + SIMD_TILE_BYTES;
            let src0 = as_tile(&data_buf[offset..end]);
            build_basis_tile(src0, &mut self.basis_tile);
            parity_buf[offset..end].copy_from_slice(src0);
            for (row, coeffs) in CAUCHY_MATRIX.iter().enumerate().take(parity_m).skip(1) {
                let base = row * stride;
                let dst = as_tile_mut(&mut parity_buf[base + offset..base + end]);
                apply_basis_overwrite_tile(dst, &self.basis_tile, coeffs[0]);
            }

            for j in 1..data_k {
                let d_base = j * stride;
                let src = as_tile(&data_buf[d_base + offset..d_base + end]);
                build_basis_tile(src, &mut self.basis_tile);
                let dst0 = as_tile_mut(&mut parity_buf[offset..end]);
                xor_tile(dst0, src);
                for (row, coeffs) in CAUCHY_MATRIX.iter().enumerate().take(parity_m).skip(1) {
                    let base = row * stride;
                    let dst = as_tile_mut(&mut parity_buf[base + offset..base + end]);
                    apply_basis_add_tile(dst, &self.basis_tile, coeffs[j]);
                }
            }
            offset = end;
        }

        if offset < sym_len {
            let src0 = &data_buf[offset..sym_len];
            build_basis_partial(src0, &mut self.basis_tile);
            parity_buf[offset..sym_len].copy_from_slice(src0);
            for (row, coeffs) in CAUCHY_MATRIX.iter().enumerate().take(parity_m).skip(1) {
                let base = row * stride;
                apply_basis_overwrite_partial(
                    &mut parity_buf[base + offset..base + sym_len],
                    &self.basis_tile,
                    coeffs[0],
                );
            }
            for j in 1..data_k {
                let d_base = j * stride;
                let src = &data_buf[d_base + offset..d_base + sym_len];
                build_basis_partial(src, &mut self.basis_tile);
                gf_xor_add_slice(&mut parity_buf[offset..sym_len], src);
                for (row, coeffs) in CAUCHY_MATRIX.iter().enumerate().take(parity_m).skip(1) {
                    let base = row * stride;
                    apply_basis_add_partial(
                        &mut parity_buf[base + offset..base + sym_len],
                        &self.basis_tile,
                        coeffs[j],
                    );
                }
            }
        }

        Ok(())
    }
}

/// Reusable, pre-allocated Systematic Cauchy RS FEC Decoder.
///
/// Allocates its syndrome workspace once at construction; steady-state calls to
/// [`recover_missing`](Self::recover_missing) and
/// [`recover_missing_contiguous`](Self::recover_missing_contiguous) perform
/// **zero heap allocations**.
#[derive(Debug, Clone)]
pub struct FecDecoder {
    max_data_k: usize,
    max_parity_m: usize,
    max_sym_len: usize,
    syndrome_buf: Vec<u8>,
    basis_tile: [[u8; SIMD_TILE_BYTES]; 8],
    erased_data: [usize; MAX_PARITY_M],
    present_data: [usize; MAX_DATA_K],
    used_parity: [usize; MAX_PARITY_M],
    mat: [u8; MAX_PARITY_M * MAX_PARITY_M],
    inv: [u8; MAX_PARITY_M * MAX_PARITY_M],
}

impl FecDecoder {
    /// Creates a decoder with pre-allocated scratch for up to `max_parity_m` simultaneous
    /// erasures of symbols up to `max_sym_len` bytes.
    pub fn new(
        max_data_k: usize,
        max_parity_m: usize,
        max_sym_len: usize,
    ) -> Result<Self, FecError> {
        if max_data_k == 0 || max_data_k > MAX_DATA_K {
            return Err(FecError::InvalidDataK(max_data_k));
        }
        if max_parity_m > MAX_PARITY_M {
            return Err(FecError::InvalidParityM(max_parity_m));
        }
        let syndrome_len = max_parity_m.saturating_mul(max_sym_len);
        Ok(Self {
            max_data_k,
            max_parity_m,
            max_sym_len,
            syndrome_buf: vec![0u8; syndrome_len],
            basis_tile: [[0; SIMD_TILE_BYTES]; 8],
            erased_data: [0; MAX_PARITY_M],
            present_data: [0; MAX_DATA_K],
            used_parity: [0; MAX_PARITY_M],
            mat: [0; MAX_PARITY_M * MAX_PARITY_M],
            inv: [0; MAX_PARITY_M * MAX_PARITY_M],
        })
    }

    /// Maximum configured `data_k`.
    #[inline]
    pub const fn max_data_k(&self) -> usize {
        self.max_data_k
    }

    /// Maximum configured `parity_m`.
    #[inline]
    pub const fn max_parity_m(&self) -> usize {
        self.max_parity_m
    }

    /// Maximum configured symbol length in bytes.
    #[inline]
    pub const fn max_sym_len(&self) -> usize {
        self.max_sym_len
    }

    /// Inverts an `r x r` submatrix in `self.mat[..r*r]` into `self.inv[..r*r]`
    /// via Gauss-Jordan elimination over `GF(2^8)`. Zero heap allocations.
    fn invert_submatrix(&mut self, r: usize) -> Result<(), FecError> {
        self.inv[..r * r].fill(0);
        for i in 0..r {
            self.inv[i * r + i] = 1;
        }

        for col in 0..r {
            let mut pivot_row = col;
            while pivot_row < r && self.mat[pivot_row * r + col] == 0 {
                pivot_row += 1;
            }
            if pivot_row == r {
                return Err(FecError::SingularMatrix);
            }

            if pivot_row != col {
                for j in col..r {
                    self.mat.swap(col * r + j, pivot_row * r + j);
                }
                for j in 0..r {
                    self.inv.swap(col * r + j, pivot_row * r + j);
                }
            }

            let pivot_val = self.mat[col * r + col];
            if pivot_val != 1 {
                let p_inv = GF_INV[pivot_val as usize];
                for j in col..r {
                    self.mat[col * r + j] = const_gf_mul(self.mat[col * r + j], p_inv);
                }
                for j in 0..r {
                    self.inv[col * r + j] = const_gf_mul(self.inv[col * r + j], p_inv);
                }
            }

            for row in 0..r {
                if row == col {
                    continue;
                }
                let factor = self.mat[row * r + col];
                if factor == 0 {
                    continue;
                }
                let low = &GF_MUL_LOW[factor as usize];
                let high = &GF_MUL_HIGH[factor as usize];
                for j in col..r {
                    let v = self.mat[col * r + j];
                    self.mat[row * r + j] ^= low[(v & 0x0F) as usize] ^ high[(v >> 4) as usize];
                }
                for j in 0..r {
                    let v = self.inv[col * r + j];
                    self.inv[row * r + j] ^= low[(v & 0x0F) as usize] ^ high[(v >> 4) as usize];
                }
            }
        }

        Ok(())
    }

    /// Builds and inverts the `r x r` Cauchy submatrix `A[row, col] = C[used_parity[row]][erased_data[col]]`.
    fn invert_cauchy_erasure_matrix(&mut self, r: usize) -> Result<(), FecError> {
        for row in 0..r {
            let p_row = self.used_parity[row];
            for col in 0..r {
                let e_col = self.erased_data[col];
                self.mat[row * r + col] = CAUCHY_MATRIX[p_row][e_col];
            }
        }
        self.invert_submatrix(r)
    }

    /// Accumulates `src[offset..offset+256]` into all `r` syndrome tiles using shared basis.
    #[inline]
    fn accumulate_syndrome_tile(
        &mut self,
        r: usize,
        sym_len: usize,
        offset: usize,
        data_col: usize,
        src_tile: &[u8; SIMD_TILE_BYTES],
    ) {
        build_basis_tile(src_tile, &mut self.basis_tile);
        let end = offset + SIMD_TILE_BYTES;
        for a in 0..r {
            let p_a = self.used_parity[a];
            let base = a * sym_len;
            let dst = as_tile_mut(&mut self.syndrome_buf[base + offset..base + end]);
            apply_basis_add_tile(dst, &self.basis_tile, CAUCHY_MATRIX[p_a][data_col]);
        }
    }

    /// Accumulates `src[offset..sym_len]` into all `r` syndrome tails using shared basis.
    #[inline]
    fn accumulate_syndrome_partial(
        &mut self,
        r: usize,
        sym_len: usize,
        offset: usize,
        data_col: usize,
        src_tail: &[u8],
    ) {
        build_basis_partial(src_tail, &mut self.basis_tile);
        for a in 0..r {
            let p_a = self.used_parity[a];
            let base = a * sym_len;
            apply_basis_add_partial(
                &mut self.syndrome_buf[base + offset..base + sym_len],
                &self.basis_tile,
                CAUCHY_MATRIX[p_a][data_col],
            );
        }
    }

    /// Recovers ANY up to `parity.len()` erased data symbols in-place using
    /// Cauchy matrix inversion over `GF(2^8)`.
    ///
    /// Performs **zero heap allocations**.
    #[allow(clippy::too_many_lines)]
    pub fn recover_missing<D, P>(
        &mut self,
        data: &mut [D],
        data_present: &mut [bool],
        parity: &[P],
        parity_present: &[bool],
    ) -> Result<usize, FecError>
    where
        D: AsMut<[u8]>,
        P: AsRef<[u8]>,
    {
        let k = data.len();
        let m = parity.len();
        if k == 0 || k > self.max_data_k {
            return Err(FecError::InvalidDataK(k));
        }
        if m > self.max_parity_m {
            return Err(FecError::InvalidParityM(m));
        }
        if data_present.len() != k {
            return Err(FecError::SliceCountMismatch {
                expected: k,
                actual: data_present.len(),
            });
        }
        if parity_present.len() != m {
            return Err(FecError::SliceCountMismatch {
                expected: m,
                actual: parity_present.len(),
            });
        }

        let sym_len = data[0].as_mut().len();
        for d in &mut data[1..] {
            let actual = d.as_mut().len();
            if actual != sym_len {
                return Err(FecError::SymbolLengthMismatch {
                    expected: sym_len,
                    actual,
                });
            }
        }
        for p in parity {
            let actual = p.as_ref().len();
            if actual != sym_len {
                return Err(FecError::SymbolLengthMismatch {
                    expected: sym_len,
                    actual,
                });
            }
        }

        let mut erased_count = 0usize;
        let mut present_count = 0usize;
        for (j, &is_present) in data_present.iter().enumerate() {
            if is_present {
                self.present_data[present_count] = j;
                present_count += 1;
            } else {
                if erased_count >= self.max_parity_m {
                    return Err(FecError::InsufficientSymbols {
                        received: present_count,
                        required: k,
                    });
                }
                self.erased_data[erased_count] = j;
                erased_count += 1;
            }
        }

        if erased_count == 0 {
            return Ok(0);
        }

        let mut used_parity_count = 0usize;
        for (p_idx, &is_present) in parity_present.iter().enumerate() {
            if is_present {
                self.used_parity[used_parity_count] = p_idx;
                used_parity_count += 1;
                if used_parity_count == erased_count {
                    break;
                }
            }
        }
        if used_parity_count < erased_count {
            return Err(FecError::InsufficientSymbols {
                received: present_count + used_parity_count,
                required: k,
            });
        }

        if sym_len == 0 {
            for idx in 0..erased_count {
                data_present[self.erased_data[idx]] = true;
            }
            return Ok(erased_count);
        }

        // Fast path: single erasure recovers directly into `data[e0]` without scratch.
        if erased_count == 1 {
            let e0 = self.erased_data[0];
            let p0 = self.used_parity[0];
            let (left, right) = data.split_at_mut(e0);
            let (target_slot, after) = right.split_at_mut(1);
            let target = target_slot[0].as_mut();
            target.copy_from_slice(parity[p0].as_ref());

            if p0 == 0 {
                for (j, slot) in left.iter_mut().enumerate() {
                    if data_present[j] {
                        gf_xor_add_slice(target, slot.as_mut());
                    }
                }
                for (off, slot) in after.iter_mut().enumerate() {
                    let j = e0 + 1 + off;
                    if data_present[j] {
                        gf_xor_add_slice(target, slot.as_mut());
                    }
                }
            } else {
                for (j, slot) in left.iter_mut().enumerate() {
                    if data_present[j] {
                        gf_mul_add_slice(target, slot.as_mut(), CAUCHY_MATRIX[p0][j]);
                    }
                }
                for (off, slot) in after.iter_mut().enumerate() {
                    let j = e0 + 1 + off;
                    if data_present[j] {
                        gf_mul_add_slice(target, slot.as_mut(), CAUCHY_MATRIX[p0][j]);
                    }
                }
                let inv_coeff = GF_INV[CAUCHY_MATRIX[p0][e0] as usize];
                gf_scale_in_place(target, inv_coeff);
            }

            data_present[e0] = true;
            return Ok(1);
        }

        let r = erased_count;
        let required_scratch = r.saturating_mul(sym_len);
        if sym_len > self.max_sym_len || required_scratch > self.syndrome_buf.len() {
            return Err(FecError::BufferTooSmall {
                capacity: self.syndrome_buf.len(),
                required: required_scratch,
            });
        }

        // 1. Seed syndromes from selected parity symbols.
        for a in 0..r {
            let p_a = self.used_parity[a];
            let syn = &mut self.syndrome_buf[a * sym_len..(a + 1) * sym_len];
            syn.copy_from_slice(parity[p_a].as_ref());
        }

        // Subtract present data symbols using L1-tiled shared SIMD basis.
        let mut offset = 0usize;
        while offset + SIMD_TILE_BYTES <= sym_len {
            let end = offset + SIMD_TILE_BYTES;
            for idx in 0..present_count {
                let j = self.present_data[idx];
                let src_tile: &[u8; SIMD_TILE_BYTES] =
                    data[j].as_mut()[offset..end].try_into().expect("tile len");
                self.accumulate_syndrome_tile(r, sym_len, offset, j, src_tile);
            }
            offset = end;
        }
        if offset < sym_len {
            for idx in 0..present_count {
                let j = self.present_data[idx];
                let src_tail = &data[j].as_mut()[offset..sym_len];
                self.accumulate_syndrome_partial(r, sym_len, offset, j, src_tail);
            }
        }

        // 2. Invert r x r Cauchy submatrix.
        self.invert_cauchy_erasure_matrix(r)?;

        // 3. Reconstruct erased data symbols: data[e_row] = sum_col inv[row, col] * syndrome[col]
        //    using shared SIMD basis over each syndrome tile!
        offset = 0;
        while offset + SIMD_TILE_BYTES <= sym_len {
            let end = offset + SIMD_TILE_BYTES;
            let syn0 = as_tile(&self.syndrome_buf[offset..end]);
            build_basis_tile(syn0, &mut self.basis_tile);
            for row in 0..r {
                let e_idx = self.erased_data[row];
                let dst = as_tile_mut(&mut data[e_idx].as_mut()[offset..end]);
                apply_basis_overwrite_tile(dst, &self.basis_tile, self.inv[row * r]);
            }
            for col in 1..r {
                let base = col * sym_len;
                let syn = as_tile(&self.syndrome_buf[base + offset..base + end]);
                build_basis_tile(syn, &mut self.basis_tile);
                for row in 0..r {
                    let coeff = self.inv[row * r + col];
                    if coeff != 0 {
                        let e_idx = self.erased_data[row];
                        let dst = as_tile_mut(&mut data[e_idx].as_mut()[offset..end]);
                        apply_basis_add_tile(dst, &self.basis_tile, coeff);
                    }
                }
            }
            offset = end;
        }
        if offset < sym_len {
            let syn0 = &self.syndrome_buf[offset..sym_len];
            build_basis_partial(syn0, &mut self.basis_tile);
            for row in 0..r {
                let e_idx = self.erased_data[row];
                apply_basis_overwrite_partial(
                    &mut data[e_idx].as_mut()[offset..sym_len],
                    &self.basis_tile,
                    self.inv[row * r],
                );
            }
            for col in 1..r {
                let base = col * sym_len;
                let syn = &self.syndrome_buf[base + offset..base + sym_len];
                build_basis_partial(syn, &mut self.basis_tile);
                for row in 0..r {
                    let coeff = self.inv[row * r + col];
                    if coeff != 0 {
                        let e_idx = self.erased_data[row];
                        apply_basis_add_partial(
                            &mut data[e_idx].as_mut()[offset..sym_len],
                            &self.basis_tile,
                            coeff,
                        );
                    }
                }
            }
        }

        for row in 0..r {
            data_present[self.erased_data[row]] = true;
        }

        Ok(r)
    }

    /// Recovers erased data symbols in-place within a single flat contiguous block buffer.
    ///
    /// Layout: symbol `i` (`0..data_k` data, `data_k..data_k+parity_m` parity) occupies
    /// `block_buf[i * stride .. i * stride + sym_len]`.
    /// Performs **zero heap allocations**.
    #[allow(clippy::too_many_lines)]
    pub fn recover_missing_contiguous(
        &mut self,
        block_buf: &mut [u8],
        data_k: usize,
        parity_m: usize,
        sym_len: usize,
        stride: usize,
        present: &mut [bool],
    ) -> Result<usize, FecError> {
        if data_k == 0 || data_k > self.max_data_k {
            return Err(FecError::InvalidDataK(data_k));
        }
        if parity_m > self.max_parity_m {
            return Err(FecError::InvalidParityM(parity_m));
        }
        if stride < sym_len {
            return Err(FecError::InvalidStride { stride, sym_len });
        }
        let total = data_k + parity_m;
        if present.len() < total {
            return Err(FecError::SliceCountMismatch {
                expected: total,
                actual: present.len(),
            });
        }
        let required_buf = total.saturating_mul(stride);
        if block_buf.len() < required_buf {
            return Err(FecError::BufferTooSmall {
                capacity: block_buf.len(),
                required: required_buf,
            });
        }

        let mut erased_count = 0usize;
        let mut present_count = 0usize;
        for (j, &is_present) in present[..data_k].iter().enumerate() {
            if is_present {
                self.present_data[present_count] = j;
                present_count += 1;
            } else {
                if erased_count >= self.max_parity_m {
                    return Err(FecError::InsufficientSymbols {
                        received: present_count,
                        required: data_k,
                    });
                }
                self.erased_data[erased_count] = j;
                erased_count += 1;
            }
        }

        if erased_count == 0 {
            return Ok(0);
        }

        let mut used_parity_count = 0usize;
        for (p_idx, &is_present) in present[data_k..total].iter().enumerate() {
            if is_present {
                self.used_parity[used_parity_count] = p_idx;
                used_parity_count += 1;
                if used_parity_count == erased_count {
                    break;
                }
            }
        }
        if used_parity_count < erased_count {
            return Err(FecError::InsufficientSymbols {
                received: present_count + used_parity_count,
                required: data_k,
            });
        }

        if sym_len == 0 {
            for idx in 0..erased_count {
                present[self.erased_data[idx]] = true;
            }
            return Ok(erased_count);
        }

        // Fast path: single erasure recovers directly in-place without syndrome scratch.
        if erased_count == 1 {
            let e0 = self.erased_data[0];
            let p0 = self.used_parity[0];
            let e_off = e0 * stride;
            let (left, right) = block_buf.split_at_mut(e_off);
            let (target_full, after) = right.split_at_mut(stride);
            let target = &mut target_full[..sym_len];

            let parity_rel_off = (data_k + p0 - e0 - 1) * stride;
            target.copy_from_slice(&after[parity_rel_off..parity_rel_off + sym_len]);

            if p0 == 0 {
                for (j, &is_present) in present.iter().enumerate().take(e0) {
                    if is_present {
                        let off = j * stride;
                        gf_xor_add_slice(target, &left[off..off + sym_len]);
                    }
                }
                for (j, &is_present) in present.iter().enumerate().take(data_k).skip(e0 + 1) {
                    if is_present {
                        let rel = (j - e0 - 1) * stride;
                        gf_xor_add_slice(target, &after[rel..rel + sym_len]);
                    }
                }
            } else {
                for (j, &is_present) in present.iter().enumerate().take(e0) {
                    if is_present {
                        let off = j * stride;
                        gf_mul_add_slice(target, &left[off..off + sym_len], CAUCHY_MATRIX[p0][j]);
                    }
                }
                for (j, &is_present) in present.iter().enumerate().take(data_k).skip(e0 + 1) {
                    if is_present {
                        let rel = (j - e0 - 1) * stride;
                        gf_mul_add_slice(target, &after[rel..rel + sym_len], CAUCHY_MATRIX[p0][j]);
                    }
                }
                let inv_coeff = GF_INV[CAUCHY_MATRIX[p0][e0] as usize];
                gf_scale_in_place(target, inv_coeff);
            }

            present[e0] = true;
            return Ok(1);
        }

        let r = erased_count;
        let required_scratch = r.saturating_mul(sym_len);
        if sym_len > self.max_sym_len || required_scratch > self.syndrome_buf.len() {
            return Err(FecError::BufferTooSmall {
                capacity: self.syndrome_buf.len(),
                required: required_scratch,
            });
        }

        // 1. Seed syndromes from parity slots and subtract present data slots.
        for a in 0..r {
            let p_a = self.used_parity[a];
            let p_off = (data_k + p_a) * stride;
            let syn = &mut self.syndrome_buf[a * sym_len..(a + 1) * sym_len];
            syn.copy_from_slice(&block_buf[p_off..p_off + sym_len]);
        }

        let mut offset = 0usize;
        while offset + SIMD_TILE_BYTES <= sym_len {
            let end = offset + SIMD_TILE_BYTES;
            for idx in 0..present_count {
                let j = self.present_data[idx];
                let d_base = j * stride;
                let src_tile: &[u8; SIMD_TILE_BYTES] = block_buf[d_base + offset..d_base + end]
                    .try_into()
                    .expect("tile len");
                self.accumulate_syndrome_tile(r, sym_len, offset, j, src_tile);
            }
            offset = end;
        }
        if offset < sym_len {
            for idx in 0..present_count {
                let j = self.present_data[idx];
                let d_base = j * stride;
                let src_tail = &block_buf[d_base + offset..d_base + sym_len];
                self.accumulate_syndrome_partial(r, sym_len, offset, j, src_tail);
            }
        }

        // 2. Invert r x r submatrix.
        self.invert_cauchy_erasure_matrix(r)?;

        // 3. Reconstruct erased data slots directly into `block_buf`.
        offset = 0;
        while offset + SIMD_TILE_BYTES <= sym_len {
            let end = offset + SIMD_TILE_BYTES;
            let syn0 = as_tile(&self.syndrome_buf[offset..end]);
            build_basis_tile(syn0, &mut self.basis_tile);
            for row in 0..r {
                let e_base = self.erased_data[row] * stride;
                let dst = as_tile_mut(&mut block_buf[e_base + offset..e_base + end]);
                apply_basis_overwrite_tile(dst, &self.basis_tile, self.inv[row * r]);
            }
            for col in 1..r {
                let base = col * sym_len;
                let syn = as_tile(&self.syndrome_buf[base + offset..base + end]);
                build_basis_tile(syn, &mut self.basis_tile);
                for row in 0..r {
                    let coeff = self.inv[row * r + col];
                    if coeff != 0 {
                        let e_base = self.erased_data[row] * stride;
                        let dst = as_tile_mut(&mut block_buf[e_base + offset..e_base + end]);
                        apply_basis_add_tile(dst, &self.basis_tile, coeff);
                    }
                }
            }
            offset = end;
        }
        if offset < sym_len {
            let syn0 = &self.syndrome_buf[offset..sym_len];
            build_basis_partial(syn0, &mut self.basis_tile);
            for row in 0..r {
                let e_base = self.erased_data[row] * stride;
                apply_basis_overwrite_partial(
                    &mut block_buf[e_base + offset..e_base + sym_len],
                    &self.basis_tile,
                    self.inv[row * r],
                );
            }
            for col in 1..r {
                let base = col * sym_len;
                let syn = &self.syndrome_buf[base + offset..base + sym_len];
                build_basis_partial(syn, &mut self.basis_tile);
                for row in 0..r {
                    let coeff = self.inv[row * r + col];
                    if coeff != 0 {
                        let e_base = self.erased_data[row] * stride;
                        apply_basis_add_partial(
                            &mut block_buf[e_base + offset..e_base + sym_len],
                            &self.basis_tile,
                            coeff,
                        );
                    }
                }
            }
        }

        for row in 0..r {
            present[self.erased_data[row]] = true;
        }

        Ok(r)
    }
}
