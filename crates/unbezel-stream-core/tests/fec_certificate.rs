//! Finite certificates for the Cauchy FEC argument in formal/usp/README.md.
//! Check the actual Rust field operations, coefficients and decoder layouts.
use unbezel_stream_core::{
    FecDecoder, FecEncoder, FecError, MAX_DATA_K, MAX_PARITY_M,
    fec::{cauchy_coeff, gf_inv, gf_mul},
};

#[test]
fn all_field_triples_and_cauchy_pivots() {
    // XOR supplies the additive group. fec_and_proptest checks the
    // independent polynomial product, inverses and nibble tables.
    for a in 0..=u8::MAX {
        for b in 0..=u8::MAX {
            let ab = gf_mul(a, b);
            for c in 0..=u8::MAX {
                assert_eq!(gf_mul(ab, c), gf_mul(a, gf_mul(b, c)));
                assert_eq!(gf_mul(a, b ^ c), ab ^ gf_mul(a, c));
            }
        }
    }

    // Every square minor is a nonzero row/column scaling of 1/(x+y).
    // Translate the pivot row coordinate to 0. The pivot column is t,
    // the surviving row u and column v. After eliminating the pivot, the
    // residual entry is 1/(u+v) scaled by a row and a column factor. This
    // exhausts the induction step independently of minor size and order.
    let mut cases = 0;
    for t in 1..=u8::MAX {
        for u in 1..=u8::MAX {
            if u == t {
                continue;
            }
            let ri = gf_mul(u, gf_inv(u ^ t));
            assert_ne!(ri, 0);
            let elim = gf_mul(gf_inv(u ^ t), t);
            for v in 1..=u8::MAX {
                if v == t || v == u {
                    continue;
                }
                let cj = gf_mul(v ^ t, gf_inv(v));
                assert_ne!(cj, 0);
                let entry = gf_inv(u ^ v);
                let residual = entry ^ gf_mul(elim, gf_inv(v));
                assert_eq!(residual, gf_mul(ri, gf_mul(cj, entry)));
                assert_ne!(residual, 0);
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 255 * 254 * 253);
    println!("Checked all 256^3 field triples and {cases} translated Cauchy pivot cases");
}

#[test]
fn full_matrix_matches_the_certificate_and_encoder() {
    // Each input row sends an independent unit vector. Parity rows must
    // expose the exact coefficients used by the elimination argument.
    let mut encoder = FecEncoder::new(MAX_DATA_K, MAX_PARITY_M).unwrap();
    let mut basis = vec![[0; MAX_DATA_K]; MAX_DATA_K];
    for (j, data) in basis.iter_mut().enumerate() {
        data[j] = 1;
    }
    let mut rows = vec![[0; MAX_DATA_K]; MAX_PARITY_M];
    encoder.encode_parity(&basis, &mut rows).unwrap();
    for (i, row) in rows.iter().enumerate() {
        for (j, &value) in row.iter().enumerate() {
            let x = (128 + i) as u8;
            let y = j as u8;
            assert!(x >= 128 && y < 128);
            assert_eq!(value, cauchy_coeff(i, j));
            assert_eq!(gf_mul(value, x ^ y), 128 ^ y);
        }
    }
}

#[test]
fn every_small_erasure_mask_in_both_layouts() {
    // A nonzero marker past each valid byte also checks stride boundaries.
    const STRIDE: usize = 9;
    let mut count = 0;
    for k in 1..=8 {
        for m in 0..=4 {
            let mut encoder = FecEncoder::new(k, m).unwrap();
            let mut decoder = FecDecoder::new(k, m, k).unwrap();
            let mut data = vec![vec![0; k]; k];
            for (j, row) in data.iter_mut().enumerate() {
                row[j] = 1;
            }
            let mut parity = vec![vec![0; k]; m];
            encoder.encode_parity(&data, &mut parity).unwrap();

            for mask in 0_u32..(1 << (k + m)) {
                let mut present: Vec<bool> = (0..k + m).map(|i| mask & (1 << i) != 0).collect();
                let mut sources = data.clone();
                let mut flat = vec![0xDE; (k + m) * STRIDE];
                for (i, row) in data.iter().chain(&parity).enumerate() {
                    if present[i] {
                        flat[i * STRIDE..i * STRIDE + k].copy_from_slice(row);
                    } else if i < k {
                        sources[i].fill(0xDE);
                    }
                }
                let mut flags = present[..k].to_vec();
                let received = mask.count_ones() as usize;
                let expect = if received >= k {
                    Ok(flags.iter().filter(|&&b| !b).count())
                } else {
                    Err(FecError::InsufficientSymbols {
                        received,
                        required: k,
                    })
                };
                let before = flat.clone();
                let got = decoder.recover_missing(&mut sources, &mut flags, &parity, &present[k..]);
                assert_eq!(got, expect, "k={k} m={m} mask={mask:b}");
                let got =
                    decoder.recover_missing_contiguous(&mut flat, k, m, k, STRIDE, &mut present);
                assert_eq!(got, expect, "k={k} m={m} mask={mask:b}");
                for i in 0..k {
                    let start = i * STRIDE;
                    let recovered = received >= k || mask & (1 << i) != 0;
                    let bytes = if recovered {
                        &data[i][..]
                    } else {
                        &before[start..start + k]
                    };
                    assert_eq!(flags[i], recovered);
                    assert_eq!(present[i], recovered);
                    assert_eq!(sources[i], bytes);
                    assert_eq!(&flat[start..start + k], bytes);
                    assert_eq!(
                        flat[start + k..start + STRIDE],
                        before[start + k..start + STRIDE]
                    );
                }
                assert_eq!(flat[k * STRIDE..], before[k * STRIDE..]);
                count += 1;
            }
        }
    }
    assert_eq!(count, 510 * 31);
    println!("Checked {count} erasure masks in both Rust decoder layouts");
}
