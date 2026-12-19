//! 100% safe, zero-dependency LZ4 block compressor and decompressor with adaptive entropy probing
//! and strict output-length bounds against decompression bombs.

use crate::error::TransportError;

/// Default prefix length inspected by the adaptive entropy bypass probe (8 KiB).
pub const ADAPTIVE_PROBE_BYTES: usize = 8 * 1024;

/// Maximum compressed-to-raw ratio numerator (85%) required to keep LZ4 compression enabled.
pub const ADAPTIVE_RATIO_NUM: usize = 85;

/// Ratio denominator (100%) for [`ADAPTIVE_RATIO_NUM`].
pub const ADAPTIVE_RATIO_DEN: usize = 100;

/// LZ4 minimum match length in bytes.
const MIN_MATCH: usize = 4;

/// LZ4 minimum trailing literal bytes at the end of a block.
const LAST_LITERALS: usize = 5;

/// LZ4 minimum remaining bytes required before starting a new match search.
const MFLIMIT: usize = 12;

/// Maximum backward match offset representable in LZ4's 16-bit little-endian offset field.
const MAX_DISTANCE: usize = 65_535;

/// Hash table exponent (`2^12 = 4096` entries = 16 KiB on stack, fits in L1d cache).
const HASH_LOG: usize = 12;
const HASH_SIZE: usize = 1 << HASH_LOG;

/// Knuth multiplicative hash constant used by reference LZ4.
const LZ4_HASH_PRIME: u32 = 2_654_435_761;

/// Acceleration shift matching reference LZ4 default acceleration=1 (`1 << 6 = 64` misses).
const SKIP_STRENGTH: u32 = 6;

/// Worst-case compressed output size for an LZ4 block of `input_len` bytes.
pub const fn max_compressed_len(input_len: usize) -> usize {
    input_len.saturating_add(input_len / 255).saturating_add(16)
}

/// Computes the adaptive 85% compressed-size budget for a chunk of `raw_len` bytes.
pub const fn adaptive_budget_len(raw_len: usize) -> usize {
    (raw_len.saturating_mul(ADAPTIVE_RATIO_NUM)) / ADAPTIVE_RATIO_DEN
}

/// Probes the leading prefix (up to 8 KiB) of `sample` and returns `true` only when LZ4
/// compression beats the 85% size threshold (rejecting PNG/MP4/ZIP/PRNG in microseconds).
pub fn is_compressible_probe(sample: &[u8]) -> bool {
    let probe_len = sample.len().min(ADAPTIVE_PROBE_BYTES);
    if probe_len < 64 {
        return false;
    }
    let budget = adaptive_budget_len(probe_len);
    let mut scratch = Vec::with_capacity(budget.saturating_add(32));
    compress_block_into(&sample[..probe_len], &mut scratch, budget).is_some()
}

/// Compresses `src` into a new `Vec<u8>` using the standard LZ4 block format.
pub fn compress_block(src: &[u8]) -> Vec<u8> {
    let bound = max_compressed_len(src.len());
    let mut out = Vec::with_capacity(bound.min(src.len().saturating_add(64)));
    let _ = compress_block_into(src, &mut out, bound);
    out
}

/// Appends LZ4-block-compressed bytes for `src` into `out`, aborting immediately and restoring
/// `out` to its original length if the compressed output would exceed `max_out` bytes.
///
/// Returns `Some(written_bytes)` on success or `None` when the output budget `max_out` is exceeded.
#[allow(clippy::too_many_lines)]
pub fn compress_block_into(src: &[u8], out: &mut Vec<u8>, max_out: usize) -> Option<usize> {
    let out_start = out.len();
    if src.is_empty() {
        return Some(0);
    }
    if src.len() > u32::MAX as usize {
        return None;
    }

    let out_limit = out_start.saturating_add(max_out);
    if src.len() <= MFLIMIT {
        return emit_last_literals(src, out, out_start, out_limit);
    }

    let mut table = [0u32; HASH_SIZE];
    let mflimit = src.len() - MFLIMIT;
    let match_limit = src.len() - LAST_LITERALS;

    let mut anchor: usize = 0;
    let mut ip: usize = 0;

    // Seed position 0 into hash table and begin searching at position 1.
    table[hash4(read_u32_le(src, 0))] = 0;
    ip += 1;

    while ip < mflimit {
        let mut step: usize = 1;
        let mut search_match_nb: u32 = 1 << SKIP_STRENGTH;
        let mut candidate: usize;
        let mut cur_val: u32;

        // Fast miss-acceleration scan matching reference LZ4.
        loop {
            cur_val = read_u32_le(src, ip);
            let h = hash4(cur_val);
            candidate = table[h] as usize;
            table[h] = ip as u32;

            if ip - candidate <= MAX_DISTANCE
                && candidate < ip
                && read_u32_le(src, candidate) == cur_val
            {
                break;
            }

            let next_ip = ip + step;
            if next_ip >= mflimit {
                return emit_last_literals(&src[anchor..], out, out_start, out_limit);
            }
            ip = next_ip;
            step = (search_match_nb >> SKIP_STRENGTH) as usize;
            search_match_nb = search_match_nb.saturating_add(1);
        }

        // Extend match backwards to tighten literal runs when possible.
        while ip > anchor && candidate > 0 && src[ip - 1] == src[candidate - 1] {
            ip -= 1;
            candidate -= 1;
        }

        // Emit matched sequence(s) in a tight inner loop (catches consecutive matches cheaply).
        loop {
            let lit_len = ip - anchor;
            let offset = ip - candidate;

            // Count full match length starting after the verified 4-byte prefix.
            let extra_match = count_match(src, candidate + MIN_MATCH, ip + MIN_MATCH, match_limit);
            let match_len = MIN_MATCH + extra_match;
            let ml_code = extra_match; // match_len - MIN_MATCH

            // Budget check before appending token + literal length + literals + offset + match len.
            let lit_extra_bytes = extra_len_bytes(lit_len);
            let match_extra_bytes = extra_len_bytes(ml_code);
            let seq_bytes = 1 + lit_extra_bytes + lit_len + 2 + match_extra_bytes;
            if out.len().saturating_add(seq_bytes) > out_limit {
                out.truncate(out_start);
                return None;
            }

            let token = ((lit_len.min(15) as u8) << 4) | (ml_code.min(15) as u8);
            out.push(token);
            if lit_len >= 15 {
                write_extra_len(out, lit_len - 15);
            }
            out.extend_from_slice(&src[anchor..ip]);
            out.extend_from_slice(&(offset as u16).to_le_bytes());
            if ml_code >= 15 {
                write_extra_len(out, ml_code - 15);
            }

            ip += match_len;
            anchor = ip;
            if ip >= mflimit {
                return emit_last_literals(&src[anchor..], out, out_start, out_limit);
            }

            // Populate hash entry at `ip - 2` for improved ratio on structured text/JSON.
            let prev_pos = ip - 2;
            table[hash4(read_u32_le(src, prev_pos))] = prev_pos as u32;

            // Immediately probe current position for a chained match before returning to miss scan.
            let next_val = read_u32_le(src, ip);
            let h = hash4(next_val);
            let next_cand = table[h] as usize;
            table[h] = ip as u32;

            if ip - next_cand <= MAX_DISTANCE
                && next_cand < ip
                && read_u32_le(src, next_cand) == next_val
            {
                candidate = next_cand;
                continue;
            }

            ip += 1;
            break;
        }
    }

    emit_last_literals(&src[anchor..], out, out_start, out_limit)
}

/// Decompresses an LZ4 block into a fresh `Vec<u8>`, strictly enforcing `max_output_len`.
pub fn decompress_block(src: &[u8], max_output_len: usize) -> Result<Vec<u8>, TransportError> {
    let mut out = Vec::with_capacity(max_output_len.min(src.len().saturating_mul(4)));
    decompress_block_into(src, &mut out, max_output_len)?;
    Ok(out)
}

/// Appends decompressed bytes of an LZ4 block into `out`, strictly enforcing `max_output_len`
/// (guarding against malformed offsets, truncated streams, and decompression bombs).
///
/// Returns the exact number of decompressed bytes appended to `out`.
pub fn decompress_block_into(
    src: &[u8],
    out: &mut Vec<u8>,
    max_output_len: usize,
) -> Result<usize, TransportError> {
    let out_start = out.len();
    if src.is_empty() {
        return Ok(0);
    }

    let mut sp: usize = 0;
    while sp < src.len() {
        let token = src[sp];
        sp += 1;

        // 1. Decode literal length and copy literals.
        let mut lit_len = usize::from(token >> 4);
        if lit_len == 15 {
            lit_len = read_extra_len(src, &mut sp, lit_len, max_output_len)?;
        }

        let produced = out.len() - out_start;
        if lit_len > max_output_len.saturating_sub(produced) {
            return Err(TransportError::Handshake(format!(
                "LZ4 literal length {lit_len} exceeds max output cap {max_output_len}"
            )));
        }
        let lit_end = sp.checked_add(lit_len).ok_or_else(|| {
            TransportError::Handshake("LZ4 literal length arithmetic overflow".to_owned())
        })?;
        if lit_end > src.len() {
            return Err(TransportError::Handshake(format!(
                "LZ4 truncated literals: need {lit_len} bytes, only {} left",
                src.len() - sp
            )));
        }
        out.extend_from_slice(&src[sp..lit_end]);
        sp = lit_end;

        // Standard LZ4 block always terminates cleanly right after the final literals run.
        if sp == src.len() {
            return Ok(out.len() - out_start);
        }

        // 2. Decode 16-bit little-endian match offset.
        if sp + 2 > src.len() {
            return Err(TransportError::Handshake(
                "LZ4 truncated match offset".to_owned(),
            ));
        }
        let offset = usize::from(u16::from_le_bytes([src[sp], src[sp + 1]]));
        sp += 2;
        let produced_after_lit = out.len() - out_start;
        if offset == 0 || offset > produced_after_lit {
            return Err(TransportError::Handshake(format!(
                "LZ4 invalid match offset {offset} at output position {produced_after_lit}"
            )));
        }

        // 3. Decode match length (strictly capped against decompression bombs).
        let mut match_len = usize::from(token & 0x0F) + MIN_MATCH;
        if (token & 0x0F) == 15 {
            match_len = read_extra_len(src, &mut sp, match_len, max_output_len)?;
        }
        if match_len > max_output_len.saturating_sub(produced_after_lit) {
            return Err(TransportError::Handshake(format!(
                "LZ4 match length {match_len} exceeds max output cap {max_output_len}"
            )));
        }

        // 4. Copy match bytes using fast safe stdlib primitives (handling overlap cleanly).
        let match_start = out.len() - offset;
        if offset >= match_len {
            out.extend_from_within(match_start..match_start + match_len);
        } else if offset == 1 {
            let fill = out[match_start];
            out.resize(out.len() + match_len, fill);
        } else {
            // Exponential doubling copy: copies `offset`, `2*offset`, `4*offset`, ... via memcpy.
            let mut remaining = match_len;
            let mut avail = offset;
            while remaining > 0 {
                let copy = remaining.min(avail);
                out.extend_from_within(match_start..match_start + copy);
                remaining -= copy;
                avail += copy;
            }
        }

        if sp == src.len() {
            return Err(TransportError::Handshake(
                "LZ4 block ended after match without trailing literals".to_owned(),
            ));
        }
    }

    Ok(out.len() - out_start)
}

#[inline]
fn emit_last_literals(
    literals: &[u8],
    out: &mut Vec<u8>,
    out_start: usize,
    out_limit: usize,
) -> Option<usize> {
    let lit_len = literals.len();
    let needed = 1 + extra_len_bytes(lit_len) + lit_len;
    if out.len().saturating_add(needed) > out_limit {
        out.truncate(out_start);
        return None;
    }
    let token = (lit_len.min(15) as u8) << 4;
    out.push(token);
    if lit_len >= 15 {
        write_extra_len(out, lit_len - 15);
    }
    out.extend_from_slice(literals);
    Some(out.len() - out_start)
}

#[inline]
const fn extra_len_bytes(len: usize) -> usize {
    if len < 15 {
        0
    } else {
        (len - 15) / 255 + 1
    }
}

#[inline]
fn write_extra_len(out: &mut Vec<u8>, mut rem: usize) {
    while rem >= 255 {
        out.push(255);
        rem -= 255;
    }
    out.push(rem as u8);
}

#[inline]
fn read_extra_len(
    src: &[u8],
    sp: &mut usize,
    mut acc: usize,
    max_output_len: usize,
) -> Result<usize, TransportError> {
    loop {
        if *sp >= src.len() {
            return Err(TransportError::Handshake(
                "LZ4 truncated extended length varint".to_owned(),
            ));
        }
        let b = src[*sp];
        *sp += 1;
        acc = acc.checked_add(usize::from(b)).ok_or_else(|| {
            TransportError::Handshake("LZ4 extended length overflow".to_owned())
        })?;
        if acc > max_output_len {
            return Err(TransportError::Handshake(format!(
                "LZ4 extended length {acc} exceeds max output cap {max_output_len}"
            )));
        }
        if b < 255 {
            return Ok(acc);
        }
    }
}

#[inline]
fn read_u32_le(src: &[u8], pos: usize) -> u32 {
    let s = &src[pos..pos + 4];
    u32::from_le_bytes([s[0], s[1], s[2], s[3]])
}

#[inline]
fn read_u64_le(src: &[u8], pos: usize) -> u64 {
    let s = &src[pos..pos + 8];
    u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
}

#[inline]
const fn hash4(val: u32) -> usize {
    (val.wrapping_mul(LZ4_HASH_PRIME) >> (32 - HASH_LOG)) as usize
}

#[inline]
fn count_match(src: &[u8], mut a: usize, mut b: usize, limit: usize) -> usize {
    let start = b;
    while b + 8 <= limit {
        let diff = read_u64_le(src, a) ^ read_u64_le(src, b);
        if diff != 0 {
            return (b - start) + ((diff.trailing_zeros() as usize) >> 3);
        }
        a += 8;
        b += 8;
    }
    while b < limit && src[a] == src[b] {
        a += 1;
        b += 1;
    }
    b - start
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xorshift_bytes(len: usize, mut state: u64) -> Vec<u8> {
        let mut out = vec![0u8; len];
        for chunk in out.chunks_mut(8) {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let v = state.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes();
            chunk.copy_from_slice(&v[..chunk.len()]);
        }
        out
    }

    #[test]
    fn roundtrip_edge_cases_and_structured_jsonl() {
        // Empty, tiny, boundary sizes, RLE, periodic overlap, and structured JSONL.
        let mut jsonl = Vec::new();
        for seq in 0..2000u64 {
            use std::io::Write as _;
            let _ = writeln!(
                jsonl,
                "{{\"ts\":\"2026-12-19T09:{:02}:{:02}.{:03}Z\",\"level\":\"INFO\",\"req_id\":{seq},\"event\":\"pointer_sync\",\"status\":\"ok\"}}",
                (seq / 60) % 60,
                seq % 60,
                (seq * 17) % 1000,
            );
        }

        let periodic: Vec<u8> = b"ABCD123".iter().copied().cycle().take(65_536).collect();
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![42],
            b"short".to_vec(),
            b"0123456789ab".to_vec(),
            b"0123456789abc".to_vec(),
            vec![0x5Au8; 256 * 1024],
            periodic,
            jsonl.clone(),
            xorshift_bytes(16_384, 0xDEAD_BEEF_CAFE_BABE),
        ];

        for raw in cases {
            let compressed = compress_block(&raw);
            let decompressed = decompress_block(&compressed, raw.len()).expect("decompress ok");
            assert_eq!(decompressed, raw);
        }

        // JSONL must compress dramatically (< 25% of raw size) and pass adaptive probe.
        assert!(is_compressible_probe(&jsonl));
        let comp_jsonl = compress_block(&jsonl);
        assert!(
            comp_jsonl.len() < jsonl.len() / 4,
            "expected strong JSONL compression, got {} / {}",
            comp_jsonl.len(),
            jsonl.len()
        );

        // Random high-entropy data must fail adaptive probe immediately.
        let entropy = xorshift_bytes(32 * 1024, 0xD1B5_4A32_D192_ED03);
        assert!(!is_compressible_probe(&entropy));
    }

    #[test]
    fn decompression_bomb_and_malformed_inputs_are_rejected_safely() {
        // Crafted LZ4 bomb: 1 literal byte + offset 1 + huge match length (many 0xFF bytes).
        let mut bomb = vec![0x1F, b'A', 0x01, 0x00];
        bomb.extend(std::iter::repeat_n(0xFFu8, 4096));
        bomb.push(0x00);
        bomb.extend_from_slice(&[0x50, b'x', b'x', b'x', b'x', b'x']);
        let err = decompress_block(&bomb, 64 * 1024).expect_err("must reject bomb above cap");
        assert!(!err.is_connection_closed());

        // Zero offset must be rejected.
        let zero_offset = [0x10, b'A', 0x00, 0x00, 0x10, b'B'];
        assert!(decompress_block(&zero_offset, 1024).is_err());

        // Offset exceeding produced bytes must be rejected.
        let bad_offset = [0x10, b'A', 0x05, 0x00, 0x10, b'B'];
        assert!(decompress_block(&bad_offset, 1024).is_err());

        // Truncated literal run must be rejected.
        let trunc_lit = [0x50, b'A', b'B'];
        assert!(decompress_block(&trunc_lit, 1024).is_err());

        // Block ending immediately after match without trailing literals must be rejected.
        let ends_after_match = [0x10, b'A', 0x01, 0x00];
        assert!(decompress_block(&ends_after_match, 1024).is_err());
    }
}
