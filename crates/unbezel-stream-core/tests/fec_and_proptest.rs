//! Exhaustive GF(2^8) algebraic verification, Cauchy RS FEC recovery tests,
//! and proptest property suites.

use proptest::prelude::*;
use unbezel_stream_core::{
    FLAG_END_OF_FRAME, PacketMeta,
    fec::{
        FecDecoder, FecEncoder, FecError, GF_PRIMITIVE_POLY, MAX_DATA_K, MAX_PARITY_M,
        cauchy_coeff, gf_add, gf_div, gf_inv, gf_mul, gf_mul_add_slice, gf_mul_slice,
        gf_nibble_tables, gf_pow, gf_scale_in_place,
    },
    reassembler::{FrameRingReassembler, IngestEvent, ReassemblerConfig},
};

/// Reference bit-by-bit Russian peasant multiplication modulo `0x11D`.
fn ref_gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut acc: u16 = 0;
    while b != 0 {
        if (b & 1) != 0 {
            acc ^= u16::from(a);
        }
        let carry = (a & 0x80) != 0;
        a <<= 1;
        if carry {
            a ^= (GF_PRIMITIVE_POLY & 0xFF) as u8;
        }
        b >>= 1;
    }
    acc as u8
}

#[test]
fn gf256_exhaustive_algebraic_axioms_and_nibble_tables() {
    for a in 0u8..=255 {
        assert_eq!(gf_add(a, 0), a);
        assert_eq!(gf_add(a, a), 0);
        assert_eq!(gf_mul(a, 0), 0);
        assert_eq!(gf_mul(0, a), 0);
        assert_eq!(gf_mul(a, 1), a);
        assert_eq!(gf_mul(1, a), a);

        if a != 0 {
            let inv = gf_inv(a);
            assert_ne!(inv, 0);
            assert_eq!(gf_mul(a, inv), 1);
            assert_eq!(gf_mul(inv, a), 1);
            // Fermat's little theorem in GF(2^8): a^255 == 1, a^254 == a^-1.
            assert_eq!(gf_pow(a, 255), 1);
            assert_eq!(gf_pow(a, 254), inv);
        } else {
            assert_eq!(gf_inv(0), 0);
        }

        let (low, high) = gf_nibble_tables(a);
        for b in 0u8..=255 {
            let expected = ref_gf_mul(a, b);
            assert_eq!(gf_mul(a, b), expected);
            assert_eq!(gf_mul(b, a), expected);
            let via_nibble = low[(b & 0x0F) as usize] ^ high[(b >> 4) as usize];
            assert_eq!(via_nibble, expected);
            if b != 0 {
                assert_eq!(gf_div(expected, b), a);
            }
        }
    }

    // Verify distributivity over a dense grid.
    for a in (0u8..=255).step_by(7) {
        for b in (0u8..=255).step_by(11) {
            for c in (0u8..=255).step_by(13) {
                assert_eq!(gf_mul(a, gf_add(b, c)), gf_add(gf_mul(a, b), gf_mul(a, c)));
            }
        }
    }

    // Verify Cauchy parity row 0 is pure XOR (all 1s) and all entries are non-zero.
    for j in 0..MAX_DATA_K {
        assert_eq!(cauchy_coeff(0, j), 1);
    }
    for i in 0..MAX_PARITY_M {
        for j in 0..MAX_DATA_K {
            assert_ne!(cauchy_coeff(i, j), 0);
        }
    }
}

#[test]
fn gf_slice_ops_unaligned_lengths() {
    let lengths = [
        0, 1, 2, 3, 7, 15, 16, 17, 31, 32, 33, 47, 48, 49, 63, 64, 65, 127, 1199, 1200, 1451, 1452,
    ];
    for &len in &lengths {
        let src: Vec<u8> = (0..len).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();
        let base: Vec<u8> = (0..len).map(|i| ((i * 41 + 7) & 0xFF) as u8).collect();
        for coeff in [0u8, 1, 2, 3, 17, 128, 255] {
            let mut out = vec![0xAAu8; len];
            gf_mul_slice(&mut out, &src, coeff);
            for i in 0..len {
                assert_eq!(out[i], gf_mul(src[i], coeff));
            }

            let mut acc = base.clone();
            gf_mul_add_slice(&mut acc, &src, coeff);
            for i in 0..len {
                assert_eq!(acc[i], base[i] ^ gf_mul(src[i], coeff));
            }

            let mut in_place = src.clone();
            gf_scale_in_place(&mut in_place, coeff);
            assert_eq!(in_place, out);
        }
    }
}

fn fill_deterministic_symbols(k: usize, sym_len: usize, seed: u8) -> Vec<Vec<u8>> {
    (0..k)
        .map(|j| {
            (0..sym_len)
                .map(|i| {
                    let v = (j as u32)
                        .wrapping_mul(131)
                        .wrapping_add((i as u32).wrapping_mul(17))
                        .wrapping_add(u32::from(seed).wrapping_mul(29));
                    (v ^ (v >> 8)) as u8
                })
                .collect()
        })
        .collect()
}

fn verify_fec_roundtrip(
    k: usize,
    m: usize,
    sym_len: usize,
    erased_data: &[usize],
    erased_parity: &[usize],
) {
    let original = fill_deterministic_symbols(k, sym_len, (k ^ m) as u8);
    let mut parity = vec![vec![0x5Au8; sym_len]; m];

    let mut enc = FecEncoder::new(MAX_DATA_K, MAX_PARITY_M).unwrap();
    enc.encode_parity(&original, &mut parity).unwrap();

    // Also verify contiguous encoder produces bit-identical parity.
    let stride = (sym_len + 63) & !63;
    let mut flat_block = vec![0u8; (k + m) * stride];
    for (j, sym) in original.iter().enumerate() {
        flat_block[j * stride..j * stride + sym_len].copy_from_slice(sym);
    }
    let (flat_data, flat_parity) = flat_block.split_at_mut(k * stride);
    enc.encode_parity_contiguous(flat_data, flat_parity, k, m, sym_len, stride)
        .unwrap();
    for (p, p_sym) in parity.iter().enumerate() {
        assert_eq!(
            &flat_parity[p * stride..p * stride + sym_len],
            p_sym.as_slice()
        );
    }

    // Corrupt erased data slots in both slice-of-slices and contiguous representations.
    let mut rx_data = original.clone();
    let mut data_present = vec![true; k];
    let mut parity_present = vec![true; m];
    let mut flat_present = vec![true; k + m];

    for &e in erased_data {
        rx_data[e].fill(0xEE);
        data_present[e] = false;
        flat_block[e * stride..e * stride + sym_len].fill(0xDD);
        flat_present[e] = false;
    }
    for &p in erased_parity {
        parity_present[p] = false;
        flat_present[k + p] = false;
    }

    let mut dec = FecDecoder::new(MAX_DATA_K, MAX_PARITY_M, stride.max(sym_len)).unwrap();
    let rec1 = dec
        .recover_missing(&mut rx_data, &mut data_present, &parity, &parity_present)
        .unwrap();
    assert_eq!(rec1, erased_data.len());
    assert!(data_present.iter().all(|&p| p));
    assert_eq!(rx_data, original);

    let rec2 = dec
        .recover_missing_contiguous(&mut flat_block, k, m, sym_len, stride, &mut flat_present)
        .unwrap();
    assert_eq!(rec2, erased_data.len());
    for (j, orig) in original.iter().enumerate() {
        assert!(flat_present[j]);
        assert_eq!(
            &flat_block[j * stride..j * stride + sym_len],
            orig.as_slice()
        );
    }
}

#[test]
fn cauchy_fec_single_burst_all_parity_and_edge_cases() {
    // 1. Single erasures across parity 0 (pure XOR) and non-zero parity rows.
    for e in 0..16 {
        verify_fec_roundtrip(16, 4, 1200, &[e], &[]);
        verify_fec_roundtrip(16, 4, 1200, &[e], &[0]); // forces parity row 1!
        verify_fec_roundtrip(16, 4, 1200, &[e], &[0, 1, 2]); // forces parity row 3!
    }

    // 2. Burst erasures (front, middle, tail) across varied M (1, 2, 3, 4, 5, 6, 7, 8, 16).
    for m in [1, 2, 3, 4, 5, 6, 7, 8, 16] {
        let k = 32;
        let front: Vec<usize> = (0..m).collect();
        let middle: Vec<usize> = (8..8 + m).collect();
        let tail: Vec<usize> = (k - m..k).collect();
        verify_fec_roundtrip(k, m, 1451, &front, &[]);
        verify_fec_roundtrip(k, m, 1451, &middle, &[]);
        verify_fec_roundtrip(k, m, 1451, &tail, &[]);
    }

    // 3. Extreme all-parity recovery: K=64, M=64 -> erase ALL 64 data symbols!
    let all_64: Vec<usize> = (0..64).collect();
    verify_fec_roundtrip(64, 64, 257, &all_64, &[]);

    // 4. Maximum geometry: K=128, M=64 -> erase 64 data symbols (front, tail, alternating).
    let alt_64: Vec<usize> = (0..128).step_by(2).collect();
    let tail_64: Vec<usize> = (64..128).collect();
    verify_fec_roundtrip(128, 64, 128, &alt_64, &[]);
    verify_fec_roundtrip(128, 64, 128, &tail_64, &[]);

    // 5. Edge K/M and unaligned / zero symbol sizes.
    verify_fec_roundtrip(1, 0, 100, &[], &[]);
    verify_fec_roundtrip(1, 1, 0, &[0], &[]);
    verify_fec_roundtrip(1, 1, 1, &[0], &[]);
    verify_fec_roundtrip(1, 1, 33, &[0], &[]);
    verify_fec_roundtrip(1, 64, 17, &[0], &(0..63).collect::<Vec<_>>());
    verify_fec_roundtrip(17, 7, 31, &[0, 3, 5, 9, 11, 14, 16], &[]);
}

#[test]
fn cauchy_fec_rejects_insufficient_symbols_and_invalid_geometry() {
    let mut enc = FecEncoder::new(16, 4).unwrap();
    let mut dec = FecDecoder::new(16, 4, 64).unwrap();

    assert!(matches!(
        FecEncoder::new(0, 4),
        Err(FecError::InvalidDataK(0))
    ));
    assert!(matches!(
        FecEncoder::new(MAX_DATA_K + 1, 4),
        Err(FecError::InvalidDataK(_))
    ));
    assert!(matches!(
        FecEncoder::new(16, MAX_PARITY_M + 1),
        Err(FecError::InvalidParityM(_))
    ));

    let mut data = fill_deterministic_symbols(8, 64, 3);
    let mut parity = vec![vec![0u8; 64]; 2];
    enc.encode_parity(&data, &mut parity).unwrap();

    // Drop 3 data symbols with only 2 parity -> InsufficientSymbols.
    let mut data_present = vec![true; 8];
    data_present[0] = false;
    data_present[3] = false;
    data_present[7] = false;
    let parity_present = vec![true; 2];
    let err = dec
        .recover_missing(&mut data, &mut data_present, &parity, &parity_present)
        .unwrap_err();
    assert_eq!(
        err,
        FecError::InsufficientSymbols {
            received: 7,
            required: 8
        }
    );
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 96,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn proptest_cauchy_fec_recovers_any_valid_erasure_pattern(
        k in 1usize..=48,
        m in 1usize..=24,
        sym_len in 0usize..=193,
        seed in any::<u64>(),
    ) {
        let mut rng = unbezel_stream_core::XorShift64Star::new(seed);
        let original: Vec<Vec<u8>> = (0..k)
            .map(|_| (0..sym_len).map(|_| rng.next_u64() as u8).collect())
            .collect();
        let mut parity = vec![vec![0u8; sym_len]; m];

        let mut enc = FecEncoder::new(MAX_DATA_K, MAX_PARITY_M).unwrap();
        enc.encode_parity(&original, &mut parity).unwrap();

        let max_erasures = k.min(m);
        let num_data_erased = (rng.next_u64() as usize) % (max_erasures + 1);
        let max_parity_erased = m - num_data_erased;
        let num_parity_erased = (rng.next_u64() as usize) % (max_parity_erased + 1);

        // Fisher-Yates pick random data erasures.
        let mut data_indices: Vec<usize> = (0..k).collect();
        for i in (1..k).rev() {
            let j = (rng.next_u64() as usize) % (i + 1);
            data_indices.swap(i, j);
        }
        let mut parity_indices: Vec<usize> = (0..m).collect();
        for i in (1..m).rev() {
            let j = (rng.next_u64() as usize) % (i + 1);
            parity_indices.swap(i, j);
        }

        let mut rx_data = original.clone();
        let mut data_present = vec![true; k];
        for &idx in &data_indices[..num_data_erased] {
            rx_data[idx].fill(0xAA);
            data_present[idx] = false;
        }
        let mut parity_present = vec![true; m];
        for &idx in &parity_indices[..num_parity_erased] {
            parity_present[idx] = false;
        }

        let mut dec = FecDecoder::new(MAX_DATA_K, MAX_PARITY_M, sym_len.max(1)).unwrap();
        let recovered = dec
            .recover_missing(&mut rx_data, &mut data_present, &parity, &parity_present)
            .unwrap();
        prop_assert_eq!(recovered, num_data_erased);
        prop_assert_eq!(rx_data, original);
    }

    #[test]
    fn proptest_reassembler_out_of_order_with_fec_and_duplicates(
        k in 2usize..=24,
        m in 1usize..=12,
        sym_len in 16usize..=256,
        start_fid in 0x00FF_FFF0u32..=0x00FF_FFFFu32,
        seed in any::<u64>(),
    ) {
        let mut rng = unbezel_stream_core::XorShift64Star::new(seed);
        let mut enc = FecEncoder::new(MAX_DATA_K, MAX_PARITY_M).unwrap();
        let mut reasm = FrameRingReassembler::new(ReassemblerConfig {
            slot_count: 8,
            max_data_k: 32,
            max_parity_m: 16,
            max_symbol_bytes: 512,
        }).unwrap();

        let original: Vec<Vec<u8>> = (0..k)
            .map(|_| (0..sym_len).map(|_| rng.next_u64() as u8).collect())
            .collect();
        let mut parity = vec![vec![0u8; sym_len]; m];
        enc.encode_parity(&original, &mut parity).unwrap();

        // Build all K + M packets, drop up to min(k, m), shuffle, inject duplicates.
        let mut syms: Vec<(usize, Vec<u8>)> = Vec::with_capacity(k + m);
        for (j, d) in original.iter().enumerate() {
            syms.push((j, d.clone()));
        }
        for (p, par) in parity.iter().enumerate() {
            syms.push((k + p, par.clone()));
        }
        // Shuffle all K + M symbols.
        for i in (1..syms.len()).rev() {
            let j = (rng.next_u64() as usize) % (i + 1);
            syms.swap(i, j);
        }
        // Keep K + extra surviving symbols (dropping up to M arbitrary symbols).
        let drop_cnt = (rng.next_u64() as usize) % (m + 1);
        let keep_cnt = k + m - drop_cnt;
        syms.truncate(keep_cnt);

        // Duplicate one packet in the middle to test duplicate suppression.
        if !syms.is_empty() {
            let dup = syms[0].clone();
            syms.insert(syms.len() / 2, dup);
        }

        let mut completed = None;
        for (step, (sym_idx, payload)) in syms.iter().enumerate() {
            let meta = PacketMeta {
                frame_id: start_fid,
                slice_id: 0,
                sym_idx: *sym_idx as u8,
                data_k: k as u8,
                parity_m: m as u8,
                packet_seq: step as u16,
                capture_ts_us: 1_000,
                flags: if *sym_idx + 1 == k { FLAG_END_OF_FRAME } else { 0 },
            };
            let ev = reasm.ingest_packet(meta, payload, 2_000 + step as u64 * 10).unwrap();
            if let IngestEvent::FrameReady(frame) = ev {
                prop_assert!(completed.is_none());
                completed = Some(frame);
            }
        }

        let frame = completed.expect("frame must complete once K unique symbols arrive");
        prop_assert_eq!(frame.frame_id, start_fid & 0x00FF_FFFF);
        let mut flat = vec![0u8; k * sym_len];
        let written = reasm.copy_frame_into(frame.slot_idx, &mut flat).unwrap();
        prop_assert_eq!(written, k * sym_len);
        for (j, orig) in original.iter().enumerate() {
            prop_assert_eq!(&flat[j * sym_len..(j + 1) * sym_len], orig.as_slice());
        }
    }
}
