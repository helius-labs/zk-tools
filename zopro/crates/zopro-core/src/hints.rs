//! Circuit witness hints solved directly by the kernel: gnark's
//! `InvZeroHint`, `bits.nBits` and `Randomize`, plus the nonnative, SHA-512,
//! lookup, Curve25519 and Ed25519 hints used by Zolana's in-circuit EdDSA
//! signature verifier.
//!
//! Hints are untrusted witness proposals whose outputs are constrained by the
//! circuit's R1C equations. Every implementation here matches the host
//! semantics of its Go counterpart in `zolana/prover/server/circuits/crypto/`.
use std::sync::OnceLock;

use num_bigint::{BigInt, Sign};
use num_integer::Integer;
use num_traits::{One, Signed, ToPrimitive, Zero};
use zopro_bn254::Fr;

/// The hints evaluated through the generic `Op::Hint` dispatch (kinds
/// `Bsb22Commitment` = 2 and `RowLookup` = 5 have dedicated ops).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum HintKind {
    InvZero = 0,
    Bits = 1,
    Randomize = 3,
    PackedNonzero = 4,
    RowCount = 6,
    RangeCount = 7,
    DecomposeHigh = 8,
    Balance = 9,
    PlainCheck = 10,
    ModulusGap = 11,
    Sha512Chunks = 12,
    Sha512Slices = 13,
    LowSplit = 14,
    ByteLimbs = 15,
    Decompress = 16,
    EdAdd = 17,
    EdDouble = 18,
    MontFromEd = 19,
    EdFromMont = 20,
    MontTangent = 21,
    MontSlope = 22,
    MontSecond = 23,
    OddRecode = 24,
    ShortRecode = 25,
    ShortScalars = 26,
    TorsionIndex = 27,
    TorsionRoot = 28,
    Offset = 29,
}

impl HintKind {
    pub(crate) fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::InvZero,
            1 => Self::Bits,
            3 => Self::Randomize,
            4 => Self::PackedNonzero,
            6 => Self::RowCount,
            7 => Self::RangeCount,
            8 => Self::DecomposeHigh,
            9 => Self::Balance,
            10 => Self::PlainCheck,
            11 => Self::ModulusGap,
            12 => Self::Sha512Chunks,
            13 => Self::Sha512Slices,
            14 => Self::LowSplit,
            15 => Self::ByteLimbs,
            16 => Self::Decompress,
            17 => Self::EdAdd,
            18 => Self::EdDouble,
            19 => Self::MontFromEd,
            20 => Self::EdFromMont,
            21 => Self::MontTangent,
            22 => Self::MontSlope,
            23 => Self::MontSecond,
            24 => Self::OddRecode,
            25 => Self::ShortRecode,
            26 => Self::ShortScalars,
            27 => Self::TorsionIndex,
            28 => Self::TorsionRoot,
            29 => Self::Offset,
            _ => return None,
        })
    }
}

/// Evaluates `kind` on `inputs`, writing its outputs into `outputs`.
pub(crate) fn eval(kind: HintKind, inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    match kind {
        HintKind::InvZero => {
            if inputs.len() != 1 || outputs.len() != 1 {
                return Err("InvZeroHint shape".into());
            }
            outputs[0] = inputs[0].inverse().unwrap_or(Fr::ZERO);
            Ok(())
        }
        HintKind::Bits => {
            if inputs.len() != 1 || outputs.len() > 256 {
                return Err("bits.nBits shape".into());
            }
            let bits = inputs[0].to_canonical();
            for (i, out) in outputs.iter_mut().enumerate() {
                *out = if (bits[i / 64] >> (i % 64)) & 1 == 1 {
                    Fr::ONE
                } else {
                    Fr::ZERO
                };
            }
            Ok(())
        }
        HintKind::Randomize => {
            if !inputs.is_empty() {
                return Err("Randomize takes no input".into());
            }
            for out in outputs.iter_mut() {
                *out = crate::random_fr();
            }
            Ok(())
        }
        HintKind::PackedNonzero => {
            if inputs.len() != 2 || outputs.len() != 2 {
                return Err("PackedNonzero shape".into());
            }
            outputs[0] = Fr::ZERO;
            outputs[1] = Fr::ZERO;
            if !inputs[0].is_zero() {
                outputs[0] = inputs[0].inverse().unwrap();
            } else if !inputs[1].is_zero() {
                outputs[1] = inputs[1].inverse().unwrap();
            }
            Ok(())
        }
        HintKind::RowCount | HintKind::RangeCount => count_hint(inputs, outputs),
        HintKind::DecomposeHigh => decompose_high_hint(inputs, outputs),
        HintKind::Balance => balance_hint(inputs, outputs),
        HintKind::PlainCheck => plain_check_hint(inputs, outputs),
        HintKind::ModulusGap => modulus_gap_hint(inputs, outputs),
        HintKind::Sha512Chunks => sha512_chunks_hint(inputs, outputs),
        HintKind::Sha512Slices => sha512_slices_hint(inputs, outputs),
        HintKind::LowSplit => low_split_hint(inputs, outputs),
        HintKind::ByteLimbs => byte_limbs_hint(inputs, outputs),
        HintKind::Decompress => decompress_hint(inputs, outputs),
        HintKind::EdAdd => add_hint(inputs, outputs),
        HintKind::EdDouble => double_hint(inputs, outputs),
        HintKind::MontFromEd => mont_from_ed_hint(inputs, outputs),
        HintKind::EdFromMont => ed_from_mont_hint(inputs, outputs),
        HintKind::MontTangent => mont_tangent_hint(inputs, outputs),
        HintKind::MontSlope => mont_slope_hint(inputs, outputs),
        HintKind::MontSecond => mont_second_hint(inputs, outputs),
        HintKind::OddRecode => odd_recode_hint(inputs, outputs),
        HintKind::ShortRecode => short_recode_hint(inputs, outputs),
        HintKind::ShortScalars => short_scalars_hint(inputs, outputs),
        HintKind::TorsionIndex => torsion_index_hint(inputs, outputs),
        HintKind::TorsionRoot => torsion_root_hint(inputs, outputs),
        HintKind::Offset => offset_hint(inputs, outputs),
    }
}

// ---------------------------------------------------------------------------
// Fast native Fr helpers (u64 / [u64; 4] bit extraction, no heap allocation)
// ---------------------------------------------------------------------------

#[inline]
fn fr_to_u64(v: &Fr) -> Option<u64> {
    let limbs = v.to_canonical();
    if limbs[1] == 0 && limbs[2] == 0 && limbs[3] == 0 {
        Some(limbs[0])
    } else {
        None
    }
}

#[inline]
fn fr_to_usize(v: &Fr) -> Option<usize> {
    fr_to_u64(v).and_then(|x| usize::try_from(x).ok())
}

/// Extracts `width` bits (1..=64) starting at bit offset `bit_offset` from a
/// 256-bit little-endian limb array.
#[inline]
fn extract_bits_256(limbs: &[u64; 4], bit_offset: usize, width: usize) -> u64 {
    if width == 0 || bit_offset >= 256 {
        return 0;
    }
    let word = bit_offset / 64;
    let shift = bit_offset % 64;
    let mut v = limbs[word] >> shift;
    if shift + width > 64 && word + 1 < 4 {
        v |= limbs[word + 1] << (64 - shift);
    }
    if width == 64 {
        v
    } else {
        v & ((1u64 << width) - 1)
    }
}

/// Right-shifts a 256-bit little-endian limb array by `shift` bits.
#[inline]
fn shr_256(limbs: &[u64; 4], shift: usize) -> [u64; 4] {
    if shift >= 256 {
        return [0; 4];
    }
    let word_shift = shift / 64;
    let bit_shift = shift % 64;
    let mut out = [0u64; 4];
    for i in 0..4 - word_shift {
        let mut v = limbs[i + word_shift] >> bit_shift;
        if bit_shift > 0 && i + word_shift + 1 < 4 {
            v |= limbs[i + word_shift + 1] << (64 - bit_shift);
        }
        out[i] = v;
    }
    out
}

/// Low `bits` bits (0..=128) of a 256-bit little-endian limb array.
#[inline]
fn mask_low_256(limbs: &[u64; 4], bits: usize) -> [u64; 4] {
    let mut out = [0u64; 4];
    for i in 0..4 {
        let lo = i * 64;
        if bits <= lo {
            break;
        }
        let take = (bits - lo).min(64);
        out[i] = if take == 64 {
            limbs[i]
        } else {
            limbs[i] & ((1u64 << take) - 1)
        };
    }
    out
}

fn count_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if inputs.is_empty() || fr_to_usize(&inputs[0]) != Some(outputs.len()) {
        return Err("count hint table length mismatch".into());
    }
    let mut counts = vec![0u64; outputs.len()];
    let n = outputs.len();
    for q in &inputs[1..] {
        if let Some(idx) = fr_to_usize(q) {
            if idx < n {
                counts[idx] += 1;
            }
        }
    }
    for (out, count) in outputs.iter_mut().zip(counts) {
        *out = Fr::from_u64(count);
    }
    Ok(())
}

fn decompose_high_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if inputs.len() != 3 {
        return Err("decomposeHighHint expects width, piece width and value".into());
    }
    let width = fr_to_usize(&inputs[0]).ok_or("decomposeHighHint width")?;
    let piece_bits = fr_to_usize(&inputs[1]).ok_or("decomposeHighHint pieceBits")?;
    if piece_bits == 0 || piece_bits > 64 {
        return Err("decomposeHighHint pieceBits out of range".into());
    }
    let total_pieces = width.div_ceil(piece_bits);
    if total_pieces != outputs.len() + 1 {
        return Err("decomposeHighHint output count mismatch".into());
    }
    let limbs = inputs[2].to_canonical();
    for (i, out) in outputs.iter_mut().enumerate() {
        let piece = extract_bits_256(&limbs, (i + 1) * piece_bits, piece_bits);
        *out = Fr::from_u64(piece);
    }
    Ok(())
}

fn sha512_chunks_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if inputs.len() != 2 {
        return Err("sha512ChunksHint shape".into());
    }
    let width = fr_to_usize(&inputs[0]).ok_or("sha512ChunksHint width")?;
    if !(1..=16).contains(&width) {
        return Err("sha512ChunksHint invalid width".into());
    }
    let limbs = inputs[1].to_canonical();
    for (i, out) in outputs.iter_mut().enumerate() {
        *out = Fr::from_u64(extract_bits_256(&limbs, i * width, width));
    }
    Ok(())
}

fn sha512_slices_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if inputs.len() != outputs.len() + 1 {
        return Err("sha512SlicesHint shape".into());
    }
    let limbs = inputs[0].to_canonical();
    let mut bit_offset = 0usize;
    for (i, out) in outputs.iter_mut().enumerate() {
        let width = fr_to_usize(&inputs[i + 1]).ok_or("sha512SlicesHint width")?;
        if !(1..=8).contains(&width) {
            return Err("sha512SlicesHint invalid width".into());
        }
        *out = Fr::from_u64(extract_bits_256(&limbs, bit_offset, width));
        bit_offset += width;
    }
    if bit_offset != 64 {
        return Err("sha512SlicesHint invalid total width".into());
    }
    Ok(())
}

fn low_split_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if inputs.len() != 2 || outputs.len() != 2 {
        return Err("lowSplitHint shape".into());
    }
    let n = fr_to_usize(&inputs[1]).ok_or("lowSplitHint n")?;
    if n > 128 {
        return Err("lowSplitHint n > 128".into());
    }
    let limbs = inputs[0].to_canonical();
    let lo = mask_low_256(&limbs, n);
    let hi = shr_256(&limbs, n);
    outputs[0] = Fr::from_canonical(lo).ok_or("lowSplitHint lo")?;
    outputs[1] = Fr::from_canonical(hi).ok_or("lowSplitHint hi")?;
    Ok(())
}

// ---------------------------------------------------------------------------
// BigInt & nonnative arithmetic helpers
// ---------------------------------------------------------------------------

fn fr_modulus() -> &'static BigInt {
    static MOD: OnceLock<BigInt> = OnceLock::new();
    MOD.get_or_init(|| {
        let mut bytes = [0u8; 32];
        for (i, &w) in Fr::MODULUS.iter().enumerate() {
            bytes[8 * i..8 * i + 8].copy_from_slice(&w.to_le_bytes());
        }
        BigInt::from_bytes_le(Sign::Plus, &bytes)
    })
}

fn fr_half() -> &'static BigInt {
    static HALF: OnceLock<BigInt> = OnceLock::new();
    HALF.get_or_init(|| fr_modulus() >> 1)
}

fn fr_to_bigint(v: &Fr) -> BigInt {
    BigInt::from_bytes_be(Sign::Plus, &v.to_be_bytes())
}

fn fr_to_signed(v: &Fr) -> BigInt {
    let b = fr_to_bigint(v);
    if &b > fr_half() {
        b - fr_modulus()
    } else {
        b
    }
}

fn fr_from_bigint(v: &BigInt) -> Fr {
    let m = v.mod_floor(fr_modulus());
    let (_, bytes) = m.to_bytes_be();
    Fr::from_be_bytes_mod_order(&bytes)
}

fn pow2(n: usize) -> BigInt {
    BigInt::one() << n
}

fn mask_bits(n: usize) -> BigInt {
    pow2(n) - BigInt::one()
}

fn bigint_bit(v: &BigInt, bit: usize) -> u64 {
    if v.bit(bit as u64) { 1 } else { 0 }
}

/// Extended Euclidean modular inverse matching Go's `big.Int.ModInverse(g, n)`.
/// Returns `None` when `gcd(g, n) != 1` (including `g == 0 mod n`).
fn mod_inverse(g: &BigInt, n: &BigInt) -> Option<BigInt> {
    if !n.is_positive() {
        return None;
    }
    let a = g.mod_floor(n);
    if a.is_zero() {
        return None;
    }
    let egcd = a.extended_gcd(n);
    if !egcd.gcd.is_one() {
        return None;
    }
    Some(egcd.x.mod_floor(n))
}

/// Modular quotient `num / den mod p`, returning 0 when `den == 0 mod p`
/// (matching `curve25519.ModRatio`).
fn mod_ratio(p: &BigInt, num: &BigInt, den: &BigInt) -> BigInt {
    let Some(inv) = mod_inverse(den, p) else {
        return BigInt::zero();
    };
    (num * inv).mod_floor(p)
}

/// Square root modulo `p = 2^255 - 19` (`p == 5 mod 8`), or Tonelli-Shanks for
/// any odd prime. Returns `None` when `a` is a quadratic non-residue mod `p`.
fn mod_sqrt(a: &BigInt, p: &BigInt) -> Option<BigInt> {
    let a = a.mod_floor(p);
    if a.is_zero() {
        return Some(BigInt::zero());
    }
    let eight = BigInt::from(8u32);
    if p.mod_floor(&eight) == BigInt::from(5u32) {
        // RFC 8032 / p == 5 mod 8: v = a^((p+3)/8), check v^2 == a or (v * 2^((p-1)/4))^2 == a.
        let exp = (p + BigInt::from(3u32)) >> 3;
        let v = a.modpow(&exp, p);
        if (&v * &v).mod_floor(p) == a {
            return Some(v);
        }
        let sqrt_m1 = BigInt::from(2u32).modpow(&((p - BigInt::one()) >> 2), p);
        let v2 = (&v * &sqrt_m1).mod_floor(p);
        if (&v2 * &v2).mod_floor(p) == a {
            return Some(v2);
        }
        return None;
    }
    // General Tonelli-Shanks fallback for other odd primes.
    let p_minus_1 = p - BigInt::one();
    if a.modpow(&(&p_minus_1 >> 1), p) != BigInt::one() {
        return None;
    }
    let mut s = 0usize;
    let mut q = p_minus_1.clone();
    while q.is_even() {
        q >>= 1;
        s += 1;
    }
    let mut z = BigInt::from(2u32);
    while z.modpow(&(&p_minus_1 >> 1), p) != p_minus_1 {
        z += BigInt::one();
    }
    let mut m = s;
    let mut c = z.modpow(&q, p);
    let mut t = a.modpow(&q, p);
    let mut r = a.modpow(&((&q + BigInt::one()) >> 1), p);
    while !t.is_one() {
        let mut i = 1usize;
        let mut tt = (&t * &t).mod_floor(p);
        while !tt.is_one() {
            tt = (&tt * &tt).mod_floor(p);
            i += 1;
            if i == m {
                return None;
            }
        }
        let b = c.modpow(&(BigInt::one() << (m - i - 1)), p);
        m = i;
        c = (&b * &b).mod_floor(p);
        t = (&t * &c).mod_floor(p);
        r = (&r * &b).mod_floor(p);
    }
    Some(r)
}

#[derive(Clone, Copy)]
struct Layout {
    nb_limbs: usize,
    limb_bits: usize,
    piece_bits: usize,
}

impl Layout {
    fn from_inputs(inputs: &[Fr]) -> Result<Self, String> {
        if inputs.len() < 3 {
            return Err("missing layout header".into());
        }
        let parse = |v: &Fr| -> Result<usize, String> {
            let n = fr_to_usize(v).ok_or("layout mismatch")?;
            if n == 0 || n > 512 {
                return Err("layout mismatch".into());
            }
            Ok(n)
        };
        let nb_limbs = parse(&inputs[0])?;
        let limb_bits = parse(&inputs[1])?;
        let piece_bits = parse(&inputs[2])?;
        if piece_bits > limb_bits || nb_limbs * limb_bits > 512 {
            return Err("layout mismatch".into());
        }
        Ok(Self {
            nb_limbs,
            limb_bits,
            piece_bits,
        })
    }

    fn reduced_widths(&self, modulus_bits: usize) -> Result<Vec<usize>, String> {
        let mut widths = vec![0usize; self.nb_limbs];
        let mut rem = modulus_bits;
        for w in &mut widths {
            *w = self.limb_bits.min(rem);
            rem -= *w;
        }
        if rem > 0 {
            return Err("limbs too narrow for the modulus".into());
        }
        Ok(widths)
    }

    fn split_widths(&self, mut total: usize) -> Vec<usize> {
        let mut widths = Vec::new();
        while total > 0 {
            let w = self.limb_bits.min(total);
            widths.push(w);
            total -= w;
        }
        widths
    }

    fn nb_pieces(&self, width: usize) -> usize {
        width.div_ceil(self.piece_bits)
    }

    fn nb_pieces_all(&self, widths: &[usize]) -> usize {
        widths.iter().map(|&w| self.nb_pieces(w)).sum()
    }

    fn recompose(&self, limbs: &[BigInt]) -> BigInt {
        let mut v = BigInt::zero();
        for limb in limbs.iter().rev() {
            v = (v << self.limb_bits) + limb;
        }
        v
    }

    fn recompose_unsigned_frs(&self, limbs: &[Fr]) -> BigInt {
        let mut v = BigInt::zero();
        for limb in limbs.iter().rev() {
            v = (v << self.limb_bits) + fr_to_bigint(limb);
        }
        v
    }

    fn recompose_pieces(&self, pieces: &[Fr], widths: &[usize]) -> BigInt {
        let mut v = BigInt::zero();
        let mut shift = 0usize;
        let mut pos = 0usize;
        for &w in widths {
            for k in 0..self.nb_pieces(w) {
                v += fr_to_bigint(&pieces[pos]) << (shift + k * self.piece_bits);
                pos += 1;
            }
            shift += self.limb_bits;
        }
        v
    }

    fn write_pieces(&self, outputs: &mut [Fr], value: &BigInt, widths: &[usize]) -> usize {
        let mut rem = value.clone();
        let piece_mask = mask_bits(self.piece_bits);
        let mut pos = 0usize;
        for &w in widths {
            let limb_mask = mask_bits(w);
            let mut limb = &rem & &limb_mask;
            rem >>= w;
            for _ in 0..self.nb_pieces(w) {
                outputs[pos] = fr_from_bigint(&(&limb & &piece_mask));
                limb >>= self.piece_bits;
                pos += 1;
            }
        }
        pos
    }
}

fn unwrap_nonnative<F>(inputs: &[Fr], outputs: &mut [Fr], f: F) -> Result<(), String>
where
    F: FnOnce(&BigInt, &[Fr], &[BigInt], &mut [BigInt]) -> Result<(), String>,
{
    let layout = Layout::from_inputs(inputs)?;
    let mut pos = 3usize;
    if inputs.len() < pos + layout.nb_limbs + 1 {
        return Err("missing hint header".into());
    }
    let modulus = layout.recompose_unsigned_frs(&inputs[pos..pos + layout.nb_limbs]);
    pos += layout.nb_limbs;
    let native_count = fr_to_usize(&inputs[pos]).ok_or("native count")?;
    pos += 1;
    if pos + native_count > inputs.len() {
        return Err("native inputs truncated".into());
    }
    let natives = &inputs[pos..pos + native_count];
    pos += native_count;

    let mut elements = Vec::new();
    while pos < inputs.len() {
        let elem_limbs = fr_to_usize(&inputs[pos]).ok_or("element limb count")?;
        pos += 1;
        if pos + elem_limbs > inputs.len() {
            return Err("element limbs truncated".into());
        }
        let limbs: Vec<BigInt> = inputs[pos..pos + elem_limbs]
            .iter()
            .map(fr_to_signed)
            .collect();
        pos += elem_limbs;
        elements.push(layout.recompose(&limbs));
    }

    let widths = layout.reduced_widths(modulus.bits() as usize)?;
    let per = layout.nb_pieces_all(&widths);
    if per == 0 || !outputs.len().is_multiple_of(per) {
        return Err("output count is not a multiple of the element size".into());
    }
    let mut elem_outputs = vec![BigInt::zero(); outputs.len() / per];
    f(&modulus, natives, &elements, &mut elem_outputs)?;
    for (i, val) in elem_outputs.iter().enumerate() {
        layout.write_pieces(
            &mut outputs[i * per..(i + 1) * per],
            &val.mod_floor(&modulus),
            &widths,
        );
    }
    Ok(())
}

fn balance_offset(layout: Layout, widths: &[usize]) -> BigInt {
    let mut s = BigInt::zero();
    for (i, &w) in widths.iter().enumerate() {
        s += pow2(w - 1) << (layout.limb_bits * i);
    }
    s
}

fn balance_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    let layout = Layout::from_inputs(inputs)?;
    let n = layout.nb_limbs;
    if inputs.len() < 3 + n {
        return Err("balance: missing modulus".into());
    }
    let modulus = layout.recompose_unsigned_frs(&inputs[3..3 + n]);
    let raw = &inputs[3 + n..];
    let widths = layout.reduced_widths(modulus.bits() as usize)?;
    let per = layout.nb_pieces_all(&widths);
    if raw.len() != outputs.len() || per == 0 || !raw.len().is_multiple_of(per) {
        return Err("balance: output count mismatch".into());
    }
    let offset = balance_offset(layout, &widths);
    for i in (0..raw.len()).step_by(per) {
        let v = (layout.recompose_pieces(&raw[i..i + per], &widths) + &offset).mod_floor(&modulus);
        layout.write_pieces(&mut outputs[i..i + per], &v, &widths);
    }
    Ok(())
}

fn plain_check_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    let layout = Layout::from_inputs(inputs)?;
    let mut pos = 3usize;
    let next = |pos: &mut usize| -> Result<Fr, String> {
        let v = *inputs.get(*pos).ok_or("plainCheckHint truncated")?;
        *pos += 1;
        Ok(v)
    };
    let next_usize = |pos: &mut usize| -> Result<usize, String> {
        fr_to_usize(&next(pos)?).ok_or_else(|| "plainCheckHint int".into())
    };
    if pos + layout.nb_limbs > inputs.len() {
        return Err("plainCheckHint modulus truncated".into());
    }
    let modulus = layout.recompose_unsigned_frs(&inputs[pos..pos + layout.nb_limbs]);
    pos += layout.nb_limbs;

    let has_remainder = next_usize(&mut pos)?;
    let has_quotient = next_usize(&mut pos)?;
    let quotient_bits = next_usize(&mut pos)?;
    let quotient_widths = if has_quotient == 1 {
        layout.split_widths(quotient_bits)
    } else {
        Vec::new()
    };
    let mut offset_limbs = Vec::new();
    if has_quotient == 1 {
        for _ in 0..quotient_widths.len() {
            offset_limbs.push(fr_to_bigint(&next(&mut pos)?));
        }
    } else {
        let _ = next(&mut pos)?;
    }

    let term_count = next_usize(&mut pos)?;
    let mut terms = Vec::with_capacity(term_count);
    for _ in 0..term_count {
        let coef = fr_to_signed(&next(&mut pos)?);
        let factor_count = next_usize(&mut pos)?;
        let mut factors = Vec::with_capacity(factor_count);
        for _ in 0..factor_count {
            factors.push(next_usize(&mut pos)?);
        }
        terms.push((coef, factors));
    }

    let element_count = next_usize(&mut pos)?;
    let mut element_values = Vec::with_capacity(element_count);
    for _ in 0..element_count {
        let elem_limb_count = next_usize(&mut pos)?;
        if pos + elem_limb_count > inputs.len() {
            return Err("plainCheckHint element truncated".into());
        }
        let limbs: Vec<BigInt> = inputs[pos..pos + elem_limb_count]
            .iter()
            .map(fr_to_signed)
            .collect();
        pos += elem_limb_count;
        element_values.push(layout.recompose(&limbs));
    }
    if pos != inputs.len() {
        return Err("plainCheckHint inputs not exhausted".into());
    }

    let mut expr_val = BigInt::zero();
    for (coef, factors) in terms {
        let mut v = coef;
        for idx in factors {
            let elem = element_values
                .get(idx)
                .ok_or("plainCheckHint factor index")?;
            v *= elem;
        }
        expr_val += v;
    }

    let mut remainder = BigInt::zero();
    let mut out_pos = 0usize;
    if has_remainder == 1 {
        remainder = expr_val.mod_floor(&modulus);
        let widths = layout.reduced_widths(modulus.bits() as usize)?;
        let need = layout.nb_pieces_all(&widths);
        if out_pos + need > outputs.len() {
            return Err("plainCheckHint remainder output mismatch".into());
        }
        out_pos += layout.write_pieces(&mut outputs[out_pos..out_pos + need], &remainder, &widths);
    }
    if has_quotient == 1 {
        let quotient = (&expr_val - &remainder).div_floor(&modulus);
        let mut offset = BigInt::zero();
        let mut shift = 0usize;
        for (o, &w) in offset_limbs.iter().zip(&quotient_widths) {
            offset += o << shift;
            shift += w;
        }
        let mut shifted = quotient + offset;
        if shifted.is_negative() || shifted.bits() as usize > quotient_bits {
            shifted = BigInt::zero();
        }
        let need = layout.nb_pieces_all(&quotient_widths);
        if out_pos + need > outputs.len() {
            return Err("plainCheckHint quotient output mismatch".into());
        }
        out_pos += layout.write_pieces(
            &mut outputs[out_pos..out_pos + need],
            &shifted,
            &quotient_widths,
        );
    }
    if out_pos != outputs.len() {
        return Err("plainCheckHint output count mismatch".into());
    }
    Ok(())
}

fn modulus_gap_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if outputs.is_empty() {
        return Err("modulusGapHint missing outputs".into());
    }
    let last = outputs.len() - 1;
    let mut saved = None;
    unwrap_nonnative(inputs, &mut outputs[..last], |m, _, elems, outs| {
        if elems.len() != 1 || outs.len() != 1 {
            return Err("modulusGapHint expecting one element".into());
        }
        let mut gap = m - BigInt::one() - &elems[0];
        if gap.is_negative() {
            gap = BigInt::zero();
        }
        outs[0] = gap.clone();
        saved = Some((elems[0].clone(), gap));
        Ok(())
    })?;
    let (value, gap) = saved.unwrap();
    let layout = Layout::from_inputs(inputs)?;
    let split = layout.nb_limbs.div_ceil(2) * layout.limb_bits;
    let mask = mask_bits(split);
    let low_sum = (&value & &mask) + (&gap & &mask);
    outputs[last] = fr_from_bigint(&(low_sum >> split));
    Ok(())
}

// ---------------------------------------------------------------------------
// Curve25519 / Ed25519 constants and host curve arithmetic
// ---------------------------------------------------------------------------

struct EdConsts {
    p: BigInt,
    l: BigInt,
    d: BigInt,
    mont_offset: BigInt,
    mont_a: BigInt,
    mont_scale: BigInt,
    gen_x: BigInt,
    gen_y: BigInt,
    torsion: [(BigInt, BigInt); 8],
    inv_8_mod_l: BigInt,
}

fn ed_consts() -> &'static EdConsts {
    static CONSTS: OnceLock<EdConsts> = OnceLock::new();
    CONSTS.get_or_init(|| {
        let p = pow2(255) - BigInt::from(19u32);
        let l = pow2(252)
            + BigInt::parse_bytes(b"27742317777372353535851937790883648493", 10).unwrap();
        let d = (mod_inverse(&BigInt::from(121666u32), &p).unwrap() * BigInt::from(-121665i32))
            .mod_floor(&p);
        let a = BigInt::from(486662u32);
        let inv3 = mod_inverse(&BigInt::from(3u32), &p).unwrap();
        let mont_offset = (&a * &inv3).mod_floor(&p);
        let mont_a = (BigInt::one() - &a * &a * &inv3).mod_floor(&p);
        // Pinned to Go's big.Int.ModSqrt(p - (A + 2), p) which is baked into
        // the compiled R1CS constants.
        let mont_scale = BigInt::parse_bytes(
            b"51042569399160536130206135233146329284152202253034631822681833788666877215207",
            10,
        )
        .unwrap();
        debug_assert_eq!(
            (&mont_scale * &mont_scale).mod_floor(&p),
            (&p - BigInt::from(486662u32 + 2)).mod_floor(&p)
        );
        let gen_x = BigInt::parse_bytes(
            b"15112221349535400772501151409588531511454012693041857206046113283949847762202",
            10,
        )
        .unwrap();
        let gen_y = BigInt::parse_bytes(
            b"46316835694926478169428394003475163141307993866256225615783033603165251855960",
            10,
        )
        .unwrap();
        let tx = BigInt::parse_bytes(
            b"14399317868200118260347934320527232580618823971194345261214217575416788799818",
            10,
        )
        .unwrap();
        let ty = BigInt::parse_bytes(
            b"2707385501144840649318225287225658788936804267575313519463743609750303402022",
            10,
        )
        .unwrap();
        let g = (tx, ty);
        let mut torsion_vec = Vec::with_capacity(8);
        torsion_vec.push((BigInt::zero(), BigInt::one()));
        for i in 1..8 {
            let next = ed_add_raw(&p, &d, &torsion_vec[i - 1], &g);
            torsion_vec.push(next);
        }
        let torsion: [(BigInt, BigInt); 8] = torsion_vec.try_into().unwrap();
        let inv_8_mod_l = mod_inverse(&BigInt::from(8u32), &l).unwrap();
        EdConsts {
            p,
            l,
            d,
            mont_offset,
            mont_a,
            mont_scale,
            gen_x,
            gen_y,
            torsion,
            inv_8_mod_l,
        }
    })
}

fn ed_add_raw(
    p: &BigInt,
    d: &BigInt,
    a: &(BigInt, BigInt),
    b: &(BigInt, BigInt),
) -> (BigInt, BigInt) {
    let prod = (&a.0 * &b.0 * &a.1 * &b.1 * d).mod_floor(p);
    let nx = &a.0 * &b.1 + &a.1 * &b.0;
    let ny = &a.1 * &b.1 + &a.0 * &b.0;
    let dx = BigInt::one() + &prod;
    let dy = BigInt::one() - &prod;
    let inv = mod_inverse(&(&dx * &dy), p);
    match inv {
        None => (mod_ratio(p, &nx, &dx), mod_ratio(p, &ny, &dy)),
        Some(inv) => (
            (&nx * &dy * &inv).mod_floor(p),
            (&ny * &dx * &inv).mod_floor(p),
        ),
    }
}

fn ed_add(a: &(BigInt, BigInt), b: &(BigInt, BigInt)) -> (BigInt, BigInt) {
    let c = ed_consts();
    ed_add_raw(&c.p, &c.d, a, b)
}

fn ed_neg(a: &(BigInt, BigInt)) -> (BigInt, BigInt) {
    let c = ed_consts();
    ((-&a.0).mod_floor(&c.p), a.1.clone())
}

fn ed_is_identity(a: &(BigInt, BigInt)) -> bool {
    a.0.is_zero() && a.1.is_one()
}

fn ed_mul(pt: &(BigInt, BigInt), scalar: &BigInt) -> (BigInt, BigInt) {
    let c = ed_consts();
    let p = &c.p;
    let base_minus = (&pt.1 - &pt.0).mod_floor(p);
    let base_plus = (&pt.1 + &pt.0).mod_floor(p);
    let base_d2t = ((&pt.0 * &pt.1 * &c.d) << 1usize).mod_floor(p);

    let (mut ax, mut ay, mut az) = (BigInt::zero(), BigInt::one(), BigInt::one());
    let bit_len = scalar.bits();
    for i in (0..bit_len).rev() {
        let a = (&ax * &ax).mod_floor(p);
        let b = (&ay * &ay).mod_floor(p);
        let cc = ((&az * &az) << 1usize).mod_floor(p);
        let dd = (-&a).mod_floor(p);
        let xpy = &ax + &ay;
        let e = (&xpy * &xpy - &a - &b).mod_floor(p);
        let g = (&dd + &b).mod_floor(p);
        let h = (&dd - &b).mod_floor(p);
        let f = (&g - &cc).mod_floor(p);
        ax = (&e * &f).mod_floor(p);
        ay = (&g * &h).mod_floor(p);
        az = (&f * &g).mod_floor(p);
        let at = (&e * &h).mod_floor(p);
        if scalar.bit(i) {
            let a = ((&ay - &ax) * &base_minus).mod_floor(p);
            let b = ((&ay + &ax) * &base_plus).mod_floor(p);
            let cc = (&at * &base_d2t).mod_floor(p);
            let dd = (&az << 1usize).mod_floor(p);
            let e = (&b - &a).mod_floor(p);
            let f = (&dd - &cc).mod_floor(p);
            let g = (&dd + &cc).mod_floor(p);
            let h = (&b + &a).mod_floor(p);
            ax = (&e * &f).mod_floor(p);
            ay = (&g * &h).mod_floor(p);
            az = (&f * &g).mod_floor(p);
        }
    }
    let Some(inv) = mod_inverse(&az, p) else {
        return (BigInt::zero(), BigInt::zero());
    };
    ((&ax * &inv).mod_floor(p), (&ay * &inv).mod_floor(p))
}

fn host_mont(pt: &(BigInt, BigInt)) -> (BigInt, BigInt) {
    let c = ed_consts();
    let u = mod_ratio(&c.p, &(BigInt::one() + &pt.1), &(BigInt::one() - &pt.1));
    let y = mod_ratio(&c.p, &(&u * &c.mont_scale), &pt.0);
    ((&u + &c.mont_offset).mod_floor(&c.p), y)
}

fn mont_numerator(x: &BigInt) -> BigInt {
    let c = ed_consts();
    BigInt::from(3u32) * x * x + &c.mont_a
}

fn recompose_unsigned_limbs(limbs: &[Fr], bits: usize) -> BigInt {
    let mut out = BigInt::zero();
    for limb in limbs.iter().rev() {
        out = (out << bits) + fr_to_bigint(limb);
    }
    out
}

fn recompose_balanced_limbs(limbs: &[Fr], bits: usize) -> BigInt {
    let mut out = BigInt::zero();
    for limb in limbs.iter().rev() {
        out = (out << bits) + fr_to_signed(limb);
    }
    out
}

// ---------------------------------------------------------------------------
// Ed25519 hints
// ---------------------------------------------------------------------------

fn byte_limbs_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if inputs.len() < 2 {
        return Err("byteLimbsHint header".into());
    }
    let bits = fr_to_usize(&inputs[0]).ok_or("byteLimbsHint bits")?;
    let total = fr_to_usize(&inputs[1]).ok_or("byteLimbsHint total")?;
    if !(1..=128).contains(&bits) || !(1..=512).contains(&total) || inputs.len() != 2 + total.div_ceil(8) {
        return Err("byteLimbsHint shape".into());
    }
    let n = total.div_ceil(bits);
    if outputs.len() != n + n.div_ceil(2) {
        return Err("byteLimbsHint outputs".into());
    }
    let mut v = BigInt::zero();
    for byte in inputs[2..].iter().rev() {
        v = (v << 8) + fr_to_bigint(byte);
    }
    for (i, out) in outputs.iter_mut().take(n).enumerate() {
        let w = bits.min(total - i * bits);
        let piece = (&v >> (i * bits)) & mask_bits(w);
        *out = fr_from_bigint(&piece);
    }
    for (g, start) in (0..n).step_by(2).enumerate() {
        let end = ((start + 2) * bits).min(total);
        let extra = end.div_ceil(8) * 8 - end;
        let carry = (&v >> end) & mask_bits(extra);
        outputs[n + g] = fr_from_bigint(&carry);
    }
    Ok(())
}

fn decompress_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    unwrap_nonnative(inputs, outputs, |p, natives, values, outs| {
        if natives.len() != 1 || values.len() != 1 || outs.len() != 1 {
            return Err("ed25519 decompression shape".into());
        }
        let c = ed_consts();
        let y2 = (&values[0] * &values[0]).mod_floor(p);
        let num = &y2 - BigInt::one();
        let den = (&c.d * &y2 + BigInt::one()).mod_floor(p);
        let Some(den_inv) = mod_inverse(&den, p) else {
            return Ok(());
        };
        let rad = (num * den_inv).mod_floor(p);
        let Some(mut x) = mod_sqrt(&rad, p) else {
            return Ok(());
        };
        let sign_bit = natives[0].to_canonical()[0] & 1;
        if bigint_bit(&x, 0) != sign_bit {
            x = p - x;
        }
        outs[0] = x;
        Ok(())
    })
}

fn add_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    unwrap_nonnative(inputs, outputs, |_, _, values, outs| {
        if values.len() != 4 || outs.len() != 2 {
            return Err("ed25519 addition shape".into());
        }
        let (rx, ry) = ed_add(
            &(values[0].clone(), values[1].clone()),
            &(values[2].clone(), values[3].clone()),
        );
        outs[0] = rx;
        outs[1] = ry;
        Ok(())
    })
}

fn double_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    unwrap_nonnative(inputs, outputs, |_, _, values, outs| {
        if values.len() != 2 || outs.len() != 2 {
            return Err("ed25519 doubling shape".into());
        }
        let pt = (values[0].clone(), values[1].clone());
        let (rx, ry) = ed_add(&pt, &pt);
        outs[0] = rx;
        outs[1] = ry;
        Ok(())
    })
}

fn mont_from_ed_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    unwrap_nonnative(inputs, outputs, |_, _, v, o| {
        if v.len() != 2 || o.len() != 2 {
            return Err("montgomery map shape".into());
        }
        let (mx, my) = host_mont(&(v[0].clone(), v[1].clone()));
        o[0] = mx;
        o[1] = my;
        Ok(())
    })
}

fn ed_from_mont_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    unwrap_nonnative(inputs, outputs, |p, _, v, o| {
        if v.len() != 2 || o.len() != 2 {
            return Err("edwards map shape".into());
        }
        let c = ed_consts();
        let u = &v[0] - &c.mont_offset;
        o[0] = mod_ratio(p, &(&c.mont_scale * &u), &v[1]);
        o[1] = mod_ratio(p, &(&u - BigInt::one()), &(&u + BigInt::one()));
        Ok(())
    })
}

fn mont_tangent_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    unwrap_nonnative(inputs, outputs, |p, _, v, o| {
        if v.len() != 2 || o.len() != 1 {
            return Err("montgomery tangent shape".into());
        }
        o[0] = mod_ratio(p, &mont_numerator(&v[0]), &(&v[1] << 1));
        Ok(())
    })
}

fn mont_slope_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    unwrap_nonnative(inputs, outputs, |p, n, v, o| {
        if n.len() != 1 || v.len() != 4 || o.len() != 1 {
            return Err("montgomery slope shape".into());
        }
        let same = (&v[2] - &v[0]).mod_floor(p).is_zero() && (&v[3] - &v[1]).mod_floor(p).is_zero();
        if !n[0].is_zero() || same {
            o[0] = mod_ratio(p, &mont_numerator(&v[0]), &(&v[1] << 1));
        } else {
            o[0] = mod_ratio(p, &(&v[3] - &v[1]), &(&v[2] - &v[0]));
        }
        Ok(())
    })
}

fn mont_second_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    unwrap_nonnative(inputs, outputs, |p, _, v, o| {
        if v.len() != 3 || o.len() != 1 {
            return Err("montgomery second slope shape".into());
        }
        o[0] = mod_ratio(p, &(&v[1] << 1), &(&v[2] - &v[0]));
        Ok(())
    })
}

fn odd_recode_bits(inputs: &[Fr], nbits: usize) -> Result<Vec<u64>, String> {
    if inputs.len() < 3 || fr_to_usize(&inputs[0]) != Some(nbits) {
        return Err("odd recoding shape".into());
    }
    let limb_bits = fr_to_usize(&inputs[1]).ok_or("odd recoding limbBits")?;
    let mut s = recompose_unsigned_limbs(&inputs[2..], limb_bits);
    if s.is_zero() {
        s = BigInt::one();
    } else if !s.bit(0) {
        s -= BigInt::one();
    }
    s = (s + mask_bits(nbits)) >> 1;
    Ok((0..nbits).map(|i| bigint_bit(&s, i)).collect())
}

fn odd_recode_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    let bits = odd_recode_bits(inputs, outputs.len())?;
    for (out, b) in outputs.iter_mut().zip(bits) {
        *out = Fr::from_u64(b);
    }
    Ok(())
}

const SHORT_BITS: usize = 127;
const ED_NB_LIMBS: usize = 6;
const ED_LIMB_BITS: usize = 43;
const ED_PIECE_BITS: usize = 11;

fn short_recode_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if outputs.len() != 1 + (SHORT_BITS - 1) / 2 {
        return Err("short recoding shape".into());
    }
    let bits = odd_recode_bits(inputs, SHORT_BITS)?;
    let limb_bits = fr_to_usize(&inputs[1]).ok_or("short recoding limbBits")?;
    let v = recompose_balanced_limbs(&inputs[2..], limb_bits);
    outputs[0] = Fr::from_u64(bigint_bit(&v, 0));
    for i in 0..(SHORT_BITS - 1) / 2 {
        outputs[1 + i] = Fr::from_u64(bits[2 * i] + (bits[2 * i + 1] << 1));
    }
    Ok(())
}

fn short_scalars_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if inputs.len() < 2 {
        return Err("short scalars shape".into());
    }
    let c = ed_consts();
    let limb_bits = fr_to_usize(&inputs[0]).ok_or("short scalars limbBits")?;
    let h = recompose_balanced_limbs(&inputs[1..], limb_bits).mod_floor(&c.l);
    let mut r0 = c.l.clone();
    let mut r1 = h;
    let mut t0 = BigInt::zero();
    let mut t1 = BigInt::one();
    let threshold = pow2(126);
    while r1 > threshold {
        let quot = r0.div_floor(&r1);
        let nr = &r0 - &quot * &r1;
        let nt = &t0 - &quot * &t1;
        r0 = r1;
        r1 = nr;
        t0 = t1;
        t1 = nt;
    }
    let sign = if t1.is_negative() { 1u64 } else { 0u64 };
    let u = t1.abs();
    let v = r1;
    if u.is_zero() || u.bits() as usize > SHORT_BITS || v.bits() as usize > SHORT_BITS {
        return Err("short relation exceeded bound".into());
    }
    let mut pos = 0usize;
    if outputs.is_empty() {
        return Err("short scalars output mismatch".into());
    }
    outputs[pos] = Fr::from_u64(sign);
    pos += 1;
    let piece_mask = (1u64 << ED_PIECE_BITS) - 1;
    for scalar in [&u, &v] {
        let mut s = scalar.clone();
        let mut rem = SHORT_BITS;
        while rem > 0 {
            let w = ED_LIMB_BITS.min(rem);
            let mut limb = (&s & mask_bits(w)).to_u64().unwrap();
            s >>= w;
            let mut done = 0usize;
            while done < w {
                if pos >= outputs.len() {
                    return Err("short scalars output overflow".into());
                }
                outputs[pos] = Fr::from_u64(limb & piece_mask);
                pos += 1;
                limb >>= ED_PIECE_BITS;
                done += ED_PIECE_BITS;
            }
            rem -= w;
        }
    }
    if pos != outputs.len() {
        return Err("short scalars output count mismatch".into());
    }
    Ok(())
}

fn torsion_index_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if inputs.len() != 1 + 2 * ED_NB_LIMBS || outputs.len() != 1 {
        return Err("torsion index shape".into());
    }
    let c = ed_consts();
    let bits = fr_to_usize(&inputs[0]).ok_or("torsion index bits")?;
    let px = recompose_balanced_limbs(&inputs[1..1 + ED_NB_LIMBS], bits).mod_floor(&c.p);
    let py = recompose_balanced_limbs(&inputs[1 + ED_NB_LIMBS..], bits).mod_floor(&c.p);
    let t = ed_mul(&ed_mul(&(px, py), &c.l), &BigInt::from(5u32));
    for (i, v) in c.torsion.iter().enumerate() {
        if t.0 == v.0 && t.1 == v.1 {
            outputs[0] = Fr::from_u64(i as u64);
            return Ok(());
        }
    }
    Err("point has no torsion split".into())
}

fn torsion_root_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    unwrap_nonnative(inputs, outputs, |_, n, v, o| {
        if n.len() != 1 || v.len() != 2 || o.len() != 2 {
            return Err("torsion root shape".into());
        }
        let idx = fr_to_usize(&n[0]).ok_or("torsion root index")?;
        if idx >= 8 {
            return Err("torsion root index out of range".into());
        }
        let c = ed_consts();
        let t = &c.torsion[idx];
        let pt = ed_add(&(v[0].clone(), v[1].clone()), &ed_neg(t));
        let root = ed_mul(&pt, &c.inv_8_mod_l);
        o[0] = root.0;
        o[1] = root.1;
        Ok(())
    })
}

fn adjusted_scalar(v: &BigInt) -> BigInt {
    if v.is_zero() {
        BigInt::one()
    } else if !v.bit(0) {
        v - BigInt::one()
    } else {
        v.clone()
    }
}

fn offset_hint(inputs: &[Fr], outputs: &mut [Fr]) -> Result<(), String> {
    if inputs.len() < 4 || outputs.len() != 1 {
        return Err("offset shape".into());
    }
    let bits = fr_to_usize(&inputs[0]).ok_or("offset bits")?;
    let nu = fr_to_usize(&inputs[1]).ok_or("offset nu")?;
    let nv = fr_to_usize(&inputs[2]).ok_or("offset nv")?;
    let n = fr_to_usize(&inputs[3]).ok_or("offset n")?;
    if inputs.len() != 4 + nu + nv + 4 * n {
        return Err("offset length".into());
    }
    let c = ed_consts();
    let mut pos = 4usize;
    let mut take = |count: usize| {
        let v = recompose_balanced_limbs(&inputs[pos..pos + count], bits);
        pos += count;
        v
    };
    let u = adjusted_scalar(&take(nu));
    let v = adjusted_scalar(&take(nv));
    let a = (take(n).mod_floor(&c.p), take(n).mod_floor(&c.p));
    let b = (take(n).mod_floor(&c.p), take(n).mod_floor(&c.p));
    let ua = (&u + mask_bits(SHORT_BITS)) >> 1;
    let vb = (&v + mask_bits(SHORT_BITS)) >> 1;
    let multiples = |pt: &(BigInt, BigInt)| -> [(BigInt, BigInt); 4] {
        let dbl = ed_add(pt, pt);
        let three = ed_add(&dbl, pt);
        [ed_neg(&three), ed_neg(pt), pt.clone(), three]
    };
    let aa = multiples(&a);
    let bb = multiples(&b);
    let ta = ed_add(&a, &a);
    let tb = ed_add(&b, &b);
    let g = (c.gen_x.clone(), c.gen_y.clone());
    let mut j = g.clone();
    for candidate in 0..256u64 {
        let j_plus_a = ed_add(&j, &a);
        let mut good = !ed_is_identity(&j_plus_a) && j.1 != a.1 && j_plus_a.1 != b.1;
        let mut grid: Vec<Vec<(BigInt, BigInt)>> = Vec::with_capacity(4);
        for a_mul in &aa {
            let mut r = Vec::with_capacity(4);
            let j_a = ed_add(&j, a_mul);
            for b_mul in &bb {
                let pt = ed_add(&j_a, b_mul);
                if ed_is_identity(&pt) {
                    good = false;
                }
                r.push(pt);
            }
            grid.push(r);
        }
        if grid[2][2].1 == tb.1 || grid[2][1].1 == tb.1 {
            good = false;
        }
        if grid[2].iter().any(|p| p.1 == ta.1) || grid[1].iter().any(|p| p.1 == ta.1) {
            good = false;
        }
        if good {
            let mut acc = grid[2][2].clone();
            let mut start = (SHORT_BITS - 3) as isize;
            while start >= 0 {
                let s = start as usize;
                let i = (bigint_bit(&ua, s) + 2 * bigint_bit(&ua, s + 1)) as usize;
                let k = (bigint_bit(&vb, s) + 2 * bigint_bit(&vb, s + 1)) as usize;
                let t = &grid[i][k];
                let d = ed_add(&acc, &acc);
                if d.1 == t.1 && d.0 != t.0 {
                    good = false;
                    break;
                }
                acc = ed_add(&ed_add(&d, &d), t);
                if ed_is_identity(&acc) {
                    good = false;
                    break;
                }
                start -= 2;
            }
        }
        if good {
            outputs[0] = Fr::from_u64(candidate);
            return Ok(());
        }
        j = ed_add(&j, &g);
    }
    Err("no valid bounded offset".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ed_constants_match_curve25519() {
        let c = ed_consts();
        // Generator lies on -x^2 + y^2 = 1 + d*x^2*y^2 mod p.
        let x2 = (&c.gen_x * &c.gen_x).mod_floor(&c.p);
        let y2 = (&c.gen_y * &c.gen_y).mod_floor(&c.p);
        let lhs = (&y2 - &x2).mod_floor(&c.p);
        let rhs = (BigInt::one() + &c.d * &x2 * &y2).mod_floor(&c.p);
        assert_eq!(lhs, rhs);
        // [L]G = identity.
        let lg = ed_mul(&(c.gen_x.clone(), c.gen_y.clone()), &c.l);
        assert!(ed_is_identity(&lg));
        // Torsion table has order 8: [8]T[1] = identity and T[4] = (0, -1).
        assert!(ed_is_identity(&ed_mul(&c.torsion[1], &BigInt::from(8u32))));
        assert_eq!(c.torsion[4].0, BigInt::zero());
        assert_eq!(c.torsion[4].1, &c.p - BigInt::one());
    }

    #[test]
    fn fast_hints_behave_as_specified() {
        // PackedNonzero
        let mut out = [Fr::ZERO; 2];
        eval(HintKind::PackedNonzero, &[Fr::from_u64(7), Fr::from_u64(11)], &mut out).unwrap();
        assert_eq!(out[0] * Fr::from_u64(7), Fr::ONE);
        assert_eq!(out[1], Fr::ZERO);
        eval(HintKind::PackedNonzero, &[Fr::ZERO, Fr::from_u64(11)], &mut out).unwrap();
        assert_eq!(out[0], Fr::ZERO);
        assert_eq!(out[1] * Fr::from_u64(11), Fr::ONE);
        eval(HintKind::PackedNonzero, &[Fr::ZERO, Fr::ZERO], &mut out).unwrap();
        assert_eq!(out, [Fr::ZERO, Fr::ZERO]);

        // LowSplit
        eval(HintKind::LowSplit, &[Fr::from_u64(0x1ab), Fr::from_u64(7)], &mut out).unwrap();
        assert_eq!(out, [Fr::from_u64(0x2b), Fr::from_u64(3)]);

        // DecomposeHigh
        let mut high = [Fr::ZERO; 2];
        let val = 5u64 | (13u64 << 11) | (7u64 << 22);
        eval(
            HintKind::DecomposeHigh,
            &[Fr::from_u64(30), Fr::from_u64(11), Fr::from_u64(val)],
            &mut high,
        )
        .unwrap();
        assert_eq!(high, [Fr::from_u64(13), Fr::from_u64(7)]);

        // CountHint
        let mut counts = [Fr::ZERO; 4];
        eval(
            HintKind::RowCount,
            &[Fr::from_u64(4), Fr::from_u64(1), Fr::from_u64(3), Fr::from_u64(1), Fr::from_u64(99)],
            &mut counts,
        )
        .unwrap();
        assert_eq!(counts, [Fr::ZERO, Fr::from_u64(2), Fr::ZERO, Fr::ONE]);
    }
}
