//! gnark's Groth16 verifying key and proof formats, and the verification:
//! the client checks every proof it hands out, and encodes it as gnark's
//! verifier and the chain read it.
use zopro_bn254::{
    pairing::{
        final_exponentiation_with_packing, multi_miller_loop, pairing, pairing_product_is_one,
        G2Prepared,
    },
    Fq, Fq12, Fq2, Fr, G1Affine, G1Projective, G2Affine,
};

#[cfg(test)]
use zopro_bn254::pairing::final_exponentiation;

use crate::{
    bsb22,
    decompress::{coordinate, largest, largest2},
};

/// gnark's point flags in a compressed encoding's first byte.
const SMALLEST: u8 = 0b10 << 6;
const LARGEST: u8 = 0b11 << 6;
const INFINITY: u8 = 0b01 << 6;

/// A G1 point from gnark's raw (uncompressed) encoding: x then y, big
/// endian; all zero for the point at infinity.
fn raw_g1(bytes: &[u8]) -> Result<G1Affine, &'static str> {
    if bytes.iter().all(|&b| b == 0) {
        return Ok(G1Affine::IDENTITY);
    }
    let point = G1Affine::new(coordinate(&bytes[..32])?, coordinate(&bytes[32..64])?);
    // G1 has cofactor one: on the curve is in the group.
    if !point.is_on_curve() {
        return Err("G1 point not on the curve");
    }
    Ok(point)
}

/// A G2 point from gnark's raw encoding: x.c1, x.c0, y.c1, y.c0.
fn raw_g2(bytes: &[u8]) -> Result<G2Affine, &'static str> {
    if bytes.iter().all(|&b| b == 0) {
        return Ok(G2Affine::IDENTITY);
    }
    let fq2 = |at: usize| -> Result<Fq2, &'static str> {
        Ok(Fq2::new(
            coordinate(&bytes[at + 32..at + 64])?,
            coordinate(&bytes[at..at + 32])?,
        ))
    };
    let point = G2Affine::new(fq2(0)?, fq2(64)?);
    if !point.is_on_curve() || !point.is_in_subgroup() {
        return Err("G2 point not on the curve");
    }
    Ok(point)
}

fn be(value: &Fq, out: &mut Vec<u8>) {
    out.extend_from_slice(&value.to_be_bytes());
}

/// gnark's compressed G1 encoding: x big endian, the first byte's top
/// bits `10` or `11` by whether y is the larger of the two roots, `01`
/// (and zeros) for the point at infinity.
pub fn compress_g1(point: &G1Affine) -> [u8; 32] {
    let mut out = [0u8; 32];
    if point.is_identity() {
        out[0] = INFINITY;
    } else {
        out.copy_from_slice(&point.x.to_be_bytes());
        out[0] |= if largest(&point.y) { LARGEST } else { SMALLEST };
    }
    out
}

/// gnark's compressed G2 encoding: x.c1 then x.c0, the flags as for G1
/// with gnark's order on Fq2.
pub fn compress_g2(point: &G2Affine) -> [u8; 64] {
    let mut out = [0u8; 64];
    if point.is_identity() {
        out[0] = INFINITY;
    } else {
        out[..32].copy_from_slice(&point.x.c1.to_be_bytes());
        out[32..].copy_from_slice(&point.x.c0.to_be_bytes());
        out[0] |= if largest2(&point.y) { LARGEST } else { SMALLEST };
    }
    out
}

/// One Pedersen commitment verifying key (`pedersen.VerifyingKey`), prepared.
#[derive(Clone)]
struct CommitmentVerifyingKey {
    g: G2Prepared,
    g_sigma_neg: G2Prepared,
}

/// A Groth16 verifying key as gnark serializes it (`WriteRawTo`, points
/// uncompressed), with the pairings of its fixed points prepared.
#[derive(Clone)]
pub struct VerifyingKey {
    /// The fixed pairing e(-alpha, beta), prepared once with the key.
    negative_alpha_beta: Fq12,
    gamma2: G2Prepared,
    delta2: G2Prepared,
    /// Delta in G2 as the key encodes it: x.c1, x.c0, y.c1, y.c0, each 32
    /// bytes big-endian (gnark's `RawBytes`).
    delta2_raw: [u8; 128],
    /// The public inputs' points (ONE first), followed by any BSB22
    /// commitment wires' points.
    k: Vec<G1Affine>,
    /// Fixed-base windows, excluding the constant input (only when no
    /// commitments are present).
    k_windows: Option<Vec<G1Affine>>,
    /// Public / earlier-commitment wire indices hashed into each commitment
    /// challenge (`PublicAndCommitmentCommitted`, 1-based into public witness).
    public_committed: Vec<Vec<usize>>,
    /// One Pedersen verifying key per BSB22 commitment.
    commitment_keys: Vec<CommitmentVerifyingKey>,
    packed_final_exponentiation: bool,
}

/// A raw verifying key's alpha, beta and delta, which a proving key's
/// fixed points must be.
pub fn fixed_points(bytes: &[u8]) -> Result<crate::groth16::FixedPoints, &'static str> {
    let short = "verifying key too short";
    let g1 = |at: usize| bytes.get(at..at + 64).ok_or(short).and_then(raw_g1);
    let g2 = |at: usize| bytes.get(at..at + 128).ok_or(short).and_then(raw_g2);
    Ok(crate::groth16::FixedPoints {
        alpha: g1(0)?,
        beta: g1(64)?,
        delta: g1(384)?,
        beta2: g2(128)?,
        delta2: g2(448)?,
    })
}

impl VerifyingKey {
    /// From gnark's raw encoding: alpha, beta (G1), beta, gamma (G2), delta
    /// (G1), delta (G2), the K points (a big-endian count),
    /// `PublicAndCommitmentCommitted` (`[][]uint64`), and the Pedersen
    /// commitment verifying keys.
    pub fn decode_raw(bytes: &[u8]) -> Result<Self, &'static str> {
        let short = "verifying key too short";
        let g1 = |at: usize| bytes.get(at..at + 64).ok_or(short).and_then(raw_g1);
        let g2 = |at: usize| bytes.get(at..at + 128).ok_or(short).and_then(raw_g2);
        let read_u32 = |at: &mut usize| -> Result<usize, &'static str> {
            let v = u32::from_be_bytes(
                bytes.get(*at..*at + 4).ok_or(short)?.try_into().unwrap(),
            ) as usize;
            *at += 4;
            Ok(v)
        };
        let read_u64 = |at: &mut usize| -> Result<usize, &'static str> {
            let v = u64::from_be_bytes(
                bytes.get(*at..*at + 8).ok_or(short)?.try_into().unwrap(),
            );
            *at += 8;
            usize::try_from(v).map_err(|_| "verifying key wire index overflow")
        };

        let alpha = g1(0)?;
        let _beta = g1(64)?;
        let beta2 = g2(128)?;
        let gamma2 = g2(256)?;
        let _delta = g1(384)?;
        let delta2 = g2(448)?;
        let delta2_raw: [u8; 128] = bytes.get(448..576).ok_or(short)?.try_into().unwrap();
        let mut at = 576;
        let count = read_u32(&mut at)?;
        let mut k = Vec::with_capacity(count);
        for _ in 0..count {
            k.push(g1(at)?);
            at += 64;
        }
        let n_committed = read_u32(&mut at)?;
        let mut public_committed = Vec::with_capacity(n_committed);
        for _ in 0..n_committed {
            let inner = read_u32(&mut at)?;
            let mut list = Vec::with_capacity(inner);
            for _ in 0..inner {
                list.push(read_u64(&mut at)?);
            }
            public_committed.push(list);
        }
        let n_commitment_keys = read_u32(&mut at)?;
        if n_commitment_keys != n_committed {
            return Err("verifying key commitment count mismatch");
        }
        let mut commitment_keys = Vec::with_capacity(n_commitment_keys);
        let mut first_g: Option<G2Affine> = None;
        for _ in 0..n_commitment_keys {
            let g = g2(at)?;
            at += 128;
            let g_sigma_neg = g2(at)?;
            at += 128;
            if let Some(expected) = first_g {
                if g != expected {
                    return Err("verifying key commitment G2 mismatch");
                }
            } else {
                first_g = Some(g);
            }
            commitment_keys.push(CommitmentVerifyingKey {
                g: G2Prepared::new(&g),
                g_sigma_neg: G2Prepared::new(&g_sigma_neg),
            });
        }
        if at != bytes.len() {
            return Err("verifying key with trailing bytes");
        }
        if k.len() <= n_commitment_keys {
            return Err("verifying key without public inputs");
        }
        let nb_public_vars = k.len() - n_commitment_keys;
        for (i, list) in public_committed.iter().enumerate() {
            for &idx in list {
                if idx == 0 || idx >= nb_public_vars + i {
                    return Err("verifying key committed wire out of range");
                }
            }
        }
        let k_windows = (commitment_keys.is_empty()
            && k.len() <= 17
            && crate::simd::cpu_option("ZOPRO_CPU_PREPARE_PUBLIC"))
        .then(|| prepare_public_windows(&k[1..]));
        Ok(Self {
            k_windows,
            public_committed,
            commitment_keys,
            packed_final_exponentiation: false,
            negative_alpha_beta: pairing(&-alpha, &beta2),
            gamma2: G2Prepared::new(&gamma2),
            delta2: G2Prepared::new(&delta2),
            delta2_raw,
            k,
        })
    }

    /// Delta in G2, as the key encodes it (gnark's `RawBytes`).
    pub fn delta2_raw(&self) -> &[u8; 128] {
        &self.delta2_raw
    }

    /// The public inputs the key expects, the constant one and commitment
    /// wires apart.
    pub fn public_inputs(&self) -> usize {
        self.k.len() - 1 - self.commitment_keys.len()
    }

    /// The number of BSB22 Pedersen commitments this key expects.
    pub fn commitments(&self) -> usize {
        self.commitment_keys.len()
    }

    fn public_point(&self, public: &[Fr]) -> G1Affine {
        if let Some(windows) = &self.k_windows {
            public_inputs_prepared(self.k[0], windows, public)
        } else {
            let mut scalars = Vec::with_capacity(self.k.len());
            scalars.push(Fr::ONE);
            scalars.extend_from_slice(public);
            zopro_bn254::curve::msm(&self.k, &scalars).to_affine()
        }
    }

    /// Opt into packed cyclotomic squaring for verification on native IFMA builds.
    #[doc(hidden)]
    pub fn set_packed_final_exponentiation(&mut self, enabled: bool) {
        self.packed_final_exponentiation = enabled;
    }

    /// Verify a freshly produced proof while its public input is available.
    /// The prepared term belongs to this invocation and verifying key.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn verify_during_generation<E: Send>(
        &self,
        public: &[Fr],
        generate: impl FnOnce() -> Result<Proof, E> + Send,
    ) -> Result<Option<Proof>, E> {
        if public.len() != self.public_inputs() {
            return Ok(None);
        }
        if !self.commitment_keys.is_empty() {
            let proof = generate()?;
            return Ok(self.verify(&proof, public).then_some(proof));
        }
        let public_term = || multi_miller_loop(&[(self.public_point(public), &self.gamma2)]);
        let proof_terms = |proof: Proof| {
            let (ab, cd) = rayon::join(
                || {
                    let bs = G2Prepared::new(&proof.bs);
                    multi_miller_loop(&[(-proof.ar, &bs)])
                },
                || multi_miller_loop(&[(proof.krs, &self.delta2)]),
            );
            (proof, ab * cd)
        };
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let (proved, public_value) = {
            // Keep generation on the caller. Metal waits for scoped threads
            // that need the Rayon pool to prepare its work.
            let mut public_value = Fq12::ONE;
            let proved = rayon::in_place_scope(|scope| {
                scope.spawn(|_| public_value = public_term());
                generate().map(proof_terms)
            });
            (proved, public_value)
        };
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let (proved, public_value) = rayon::join(|| generate().map(proof_terms), public_term);
        let (proof, abcd) = proved?;
        let pairing = final_exponentiation_with_packing(
            abcd * public_value,
            self.packed_final_exponentiation,
        );
        Ok((pairing == Some(self.negative_alpha_beta)).then_some(proof))
    }

    /// Whether `proof` proves `public`: e(Ar, Bs) = e(alpha, beta)
    /// e(sum of the inputs' K + commitments, gamma) e(Krs, delta), plus the
    /// BSB22 Pedersen proof-of-knowledge pairing check when the key has
    /// commitments.
    pub fn verify(&self, proof: &Proof, public: &[Fr]) -> bool {
        if public.len() != self.public_inputs()
            || proof.commitments.len() != self.commitment_keys.len()
        {
            return false;
        }
        let g1_valid = |p: &G1Affine| p.is_identity() || p.is_on_curve();
        if !g1_valid(&proof.ar)
            || !g1_valid(&proof.krs)
            || !(proof.bs.is_identity() || (proof.bs.is_on_curve() && proof.bs.is_in_subgroup()))
        {
            return false;
        }
        let inputs = if self.commitment_keys.is_empty() {
            self.public_point(public)
        } else {
            for c in &proof.commitments {
                if !g1_valid(c) {
                    return false;
                }
            }
            if !g1_valid(&proof.commitment_pok) {
                return false;
            }
            let mut all_public = Vec::with_capacity(public.len() + self.commitment_keys.len());
            all_public.extend_from_slice(public);
            let mut commitments_serialized = Vec::with_capacity(32 * self.commitment_keys.len());
            for (i, committed_public) in self.public_committed.iter().enumerate() {
                let mut preimage = Vec::with_capacity(64 + 32 * committed_public.len());
                preimage.extend_from_slice(&bsb22::raw_g1_bytes(&proof.commitments[i]));
                for &idx in committed_public {
                    let Some(val) = all_public.get(idx - 1) else {
                        return false;
                    };
                    preimage.extend_from_slice(&val.to_be_bytes());
                }
                let res = bsb22::hash_to_fr(&preimage, bsb22::COMMITMENT_DST);
                all_public.push(res);
                commitments_serialized.extend_from_slice(&res.to_be_bytes());
            }
            let pok_ok = if self.commitment_keys.len() == 1 {
                pairing_product_is_one(&[
                    (proof.commitments[0], &self.commitment_keys[0].g_sigma_neg),
                    (proof.commitment_pok, &self.commitment_keys[0].g),
                ])
            } else {
                let challenge = bsb22::hash_to_fr(&commitments_serialized, bsb22::FOLD_DST);
                let mut pairs: Vec<(G1Affine, &G2Prepared)> =
                    Vec::with_capacity(self.commitment_keys.len() + 1);
                let mut power = Fr::ONE;
                for (i, (c, ck)) in proof
                    .commitments
                    .iter()
                    .zip(&self.commitment_keys)
                    .enumerate()
                {
                    let scaled = if i == 0 {
                        *c
                    } else {
                        c.mul(&power).to_affine()
                    };
                    pairs.push((scaled, &ck.g_sigma_neg));
                    power *= challenge;
                }
                pairs.push((proof.commitment_pok, &self.commitment_keys[0].g));
                pairing_product_is_one(&pairs)
            };
            if !pok_ok {
                return false;
            }
            let mut scalars = Vec::with_capacity(self.k.len());
            scalars.push(Fr::ONE);
            scalars.extend_from_slice(&all_public);
            let mut acc = zopro_bn254::curve::msm(&self.k, &scalars);
            for c in &proof.commitments {
                acc += c.to_projective();
            }
            acc.to_affine()
        };
        let bs = G2Prepared::new(&proof.bs);
        let pairs = [
            (-proof.ar, &bs),
            (inputs, &self.gamma2),
            (proof.krs, &self.delta2),
        ];
        let product =
            proof_miller_product(&pairs, crate::simd::cpu_option("ZOPRO_CPU_VERIFY_PARALLEL"));
        final_exponentiation_with_packing(product, self.packed_final_exponentiation)
            == Some(self.negative_alpha_beta)
    }
}

// The product of independent Miller loops equals their shared recurrence.
// Use available native workers after proving; one worker retains the shared
// loop, which does less total squaring. Final exponentiation is unchanged.
fn proof_miller_product(pairs: &[(G1Affine, &G2Prepared); 3], parallel: bool) -> Fq12 {
    #[cfg(not(target_arch = "wasm32"))]
    if parallel && rayon::current_num_threads() >= 3 {
        let (a, (b, c)) = rayon::join(
            || multi_miller_loop(&pairs[..1]),
            || {
                rayon::join(
                    || multi_miller_loop(&pairs[1..2]),
                    || multi_miller_loop(&pairs[2..]),
                )
            },
        );
        return a * b * c;
    }
    let _ = parallel;
    multi_miller_loop(pairs)
}

// Four-bit fixed-base windows: 64 * 15 points per public input. The
// preparation cap above bounds this table to 960 KiB per verifying key.
fn prepare_public_windows(bases: &[G1Affine]) -> Vec<G1Affine> {
    let mut points = Vec::with_capacity(bases.len() * 64 * 15);
    for base in bases {
        let mut shifted = base.to_projective();
        for _ in 0..64 {
            let mut multiple = shifted;
            for _ in 1..16 {
                points.push(multiple);
                multiple += shifted;
            }
            for _ in 0..4 {
                shifted = shifted.double();
            }
        }
    }
    G1Projective::batch_to_affine(&points)
}

fn public_inputs_prepared(constant: G1Affine, windows: &[G1Affine], public: &[Fr]) -> G1Affine {
    let mut result = constant.to_projective();
    for (table, scalar) in windows.chunks_exact(64 * 15).zip(public) {
        let words = scalar.to_canonical();
        for window in 0..64 {
            let digit = ((words[window / 16] >> (4 * (window % 16))) & 15) as usize;
            if digit != 0 {
                result += table[window * 15 + digit - 1];
            }
        }
    }
    result.to_affine()
}

/// A Groth16 proof's three points, plus optional BSB22 Pedersen commitments
/// and their batched proof of knowledge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proof {
    pub ar: G1Affine,
    pub bs: G2Affine,
    pub krs: G1Affine,
    pub commitments: Vec<G1Affine>,
    pub commitment_pok: G1Affine,
}

impl Proof {
    /// From `groth16::assemble`: 256 bytes (Ar, Krs, Bs) when there are no
    /// commitments, or `256 + 64 * (m + 1)` bytes with `m >= 1` commitments
    /// and the commitment proof of knowledge appended in big-endian `x || y`.
    pub fn from_raw(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() < 256 || !(bytes.len() - 256).is_multiple_of(64) {
            return Err("invalid raw proof length");
        }
        let extra = (bytes.len() - 256) / 64;
        if extra == 1 {
            return Err("raw proof with commitment missing pok");
        }
        let ar = raw_g1(&bytes[..64])?;
        let krs = raw_g1(&bytes[64..128])?;
        let bs = raw_g2(&bytes[128..256])?;
        let (commitments, commitment_pok) = if extra == 0 {
            (Vec::new(), G1Affine::IDENTITY)
        } else {
            let n = extra - 1;
            let mut commitments = Vec::with_capacity(n);
            for i in 0..n {
                commitments.push(raw_g1(&bytes[256 + 64 * i..256 + 64 * (i + 1)])?);
            }
            let pok = raw_g1(&bytes[256 + 64 * n..256 + 64 * (n + 1)])?;
            (commitments, pok)
        };
        Ok(Self {
            ar,
            bs,
            krs,
            commitments,
            commitment_pok,
        })
    }

    /// `from_raw`'s bytes: 256 bytes without commitments, or
    /// `256 + 64 * (commitments.len() + 1)` bytes with them.
    pub fn to_raw(&self) -> Vec<u8> {
        let extra = if self.commitments.is_empty() {
            0
        } else {
            64 * (self.commitments.len() + 1)
        };
        let mut out = Vec::with_capacity(256 + extra);
        for v in [&self.ar.x, &self.ar.y, &self.krs.x, &self.krs.y] {
            be(v, &mut out);
        }
        for v in [&self.bs.x.c1, &self.bs.x.c0, &self.bs.y.c1, &self.bs.y.c0] {
            be(v, &mut out);
        }
        if !self.commitments.is_empty() {
            for c in &self.commitments {
                be(&c.x, &mut out);
                be(&c.y, &mut out);
            }
            be(&self.commitment_pok.x, &mut out);
            be(&self.commitment_pok.y, &mut out);
        }
        out
    }

    /// gnark's compressed proof (`Proof.WriteTo`): Ar, Bs, Krs compressed,
    /// the commitment count and compressed commitments, and the commitment
    /// proof of knowledge (infinity when there are no commitments):
    /// `164 + 32 * commitments.len()` bytes.
    pub fn to_gnark(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(164 + 32 * self.commitments.len());
        out.extend_from_slice(&compress_g1(&self.ar));
        out.extend_from_slice(&compress_g2(&self.bs));
        out.extend_from_slice(&compress_g1(&self.krs));
        out.extend_from_slice(&(self.commitments.len() as u32).to_be_bytes());
        for c in &self.commitments {
            out.extend_from_slice(&compress_g1(c));
        }
        let pok = if self.commitments.is_empty() {
            G1Affine::IDENTITY
        } else {
            self.commitment_pok
        };
        out.extend_from_slice(&compress_g1(&pok));
        out
    }
}

/// gnark's binary public witness (`witness.MarshalBinary` of `Public()`):
/// big-endian counts of public and secret values, the vector's length, then
/// the values big endian.
pub fn public_witness(values: &[Fr]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + 32 * values.len());
    out.extend_from_slice(&(values.len() as u32).to_be_bytes());
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(&(values.len() as u32).to_be_bytes());
    for value in values {
        out.extend_from_slice(&value.to_be_bytes());
    }
    out
}

pub fn hex_of(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parallel_miller_product_matches_shared_loop() {
        use zopro_bn254::{G2Affine, G2Projective};
        let mut rng = crate::testing::Seeded::new(0x1234568ab);
        for threads in [1, 3, 8] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            pool.install(|| {
                for _ in 0..8 {
                    let p: [_; 3] = core::array::from_fn(|_| {
                        (G1Projective::generator() * rng.fr()).to_affine()
                    });
                    let q: [_; 3] = core::array::from_fn(|_| {
                        (G2Projective::generator() * rng.fr()).to_affine()
                    });
                    let qs = q.map(|q| G2Prepared::new(&q));
                    let identity = G2Prepared::new(&G2Affine::IDENTITY);
                    for mask in 0..64 {
                        let pairs = core::array::from_fn(|i| {
                            (
                                if mask >> i & 1 == 0 {
                                    p[i]
                                } else {
                                    G1Affine::IDENTITY
                                },
                                if mask >> (i + 3) & 1 == 0 {
                                    &qs[i]
                                } else {
                                    &identity
                                },
                            )
                        });
                        let expected = multi_miller_loop(&pairs);
                        let actual = proof_miller_product(&pairs, true);
                        assert_eq!(actual, expected);
                        assert_eq!(final_exponentiation(actual), final_exponentiation(expected));
                    }
                }
            });
        }
    }

    #[test]
    fn prepared_public_inputs_match_reference() {
        let g = G1Affine::GENERATOR;
        for bases in [
            vec![],
            vec![g],
            vec![g, G1Affine::IDENTITY, (g * Fr::from(7u64)).to_affine()],
        ] {
            let windows = prepare_public_windows(&bases);
            let all: Vec<_> = std::iter::once(g).chain(bases.iter().copied()).collect();
            for value in [
                Fr::ZERO,
                Fr::ONE,
                -Fr::ONE,
                Fr::from(15u64),
                Fr::from(16u64),
                crate::random_fr(),
            ] {
                let public: Vec<_> = (0..bases.len())
                    .map(|i| value + Fr::from(i as u64))
                    .collect();
                let scalars: Vec<_> = std::iter::once(Fr::ONE)
                    .chain(public.iter().copied())
                    .collect();
                assert_eq!(
                    public_inputs_prepared(g, &windows, &public),
                    zopro_bn254::curve::msm(&all, &scalars).to_affine()
                );
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod overlap_tests {
    use super::*;
    #[test]
    fn public_term_stays_bound_to_the_request_and_key() {
        let key =
            VerifyingKey::decode_raw(include_bytes!("../tests/fixtures/transfer-2x2.vk")).unwrap();
        let proof =
            Proof::from_raw(include_bytes!("../tests/fixtures/transfer-2x2.proof")).unwrap();
        let input = crate::decode_frs(include_bytes!("../tests/fixtures/transfer-2x2.public"))[0];
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            let caller = std::thread::current().id();
            let result = key.verify_during_generation(&[input], || {
                assert_eq!(std::thread::current().id(), caller);
                Ok::<_, ()>(proof.clone())
            });
            assert_eq!(result, Ok(Some(proof.clone())));
        }
        for (workers, packed) in [(1, false), (4, false), (1, true), (4, true)] {
            let mut key = key.clone();
            key.set_packed_final_exponentiation(packed);
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .build()
                .unwrap();
            pool.install(|| {
                let run = |inputs: &[Fr], p: Proof| {
                    key.verify_during_generation(inputs, || Ok::<_, ()>(p))
                        .unwrap()
                };
                let (correct, altered) = rayon::join(
                    || run(&[input], proof.clone()),
                    || run(&[input + Fr::ONE], proof.clone()),
                );
                assert_eq!(correct, Some(proof.clone()));
                assert_eq!(altered, None);
                assert!(key.verify(&proof, &[input]));
                assert!(!key.verify(&proof, &[input + Fr::ONE]));
                assert_eq!(run(&[], proof.clone()), None);
                for p in [
                    Proof {
                        ar: (proof.ar.to_projective() + G1Affine::GENERATOR).to_affine(),
                        ..proof.clone()
                    },
                    Proof {
                        bs: (proof.bs.to_projective() + G2Affine::GENERATOR).to_affine(),
                        ..proof.clone()
                    },
                    Proof {
                        krs: (proof.krs.to_projective() + G1Affine::GENERATOR).to_affine(),
                        ..proof.clone()
                    },
                ] {
                    assert_eq!(run(&[input], p), None);
                }
                assert_eq!(
                    key.verify_during_generation(&[input], || Err("generation failed")),
                    Err("generation failed")
                );
            });
        }
    }
}
