//! The proof as Zolana's prover server returns it: `ar` [x, y], `bs`
//! [[x.c1, x.c0], [y.c1, y.c0]], `krs` [x, y], optional `proofCommitment`
//! [x, y] and `proofCommitmentPok` [x, y] (for BSB22-committed circuits),
//! each coordinate `0x` and 64 hex digits, and `provingKeySha256`, the
//! gnark key's sha256.
use serde_json::Value;
use zopro_prover::zopro_core::verify::{Proof, hex_of};

/// The coordinates in `Proof::to_raw`'s order: Ar x, y; Krs x, y; Bs x.c1,
/// x.c0, y.c1, y.c0; and when a BSB22 commitment is present, commitment x, y
/// and commitment PoK x, y.
pub fn to_json(proof: &Proof, proving_key_sha256: Option<&str>) -> Value {
    let raw = proof.to_raw();
    let hex = |i: usize| Value::String(format!("0x{}", hex_of(&raw[32 * i..32 * i + 32])));
    let mut json = serde_json::json!({
        "ar": [hex(0), hex(1)],
        "bs": [[hex(4), hex(5)], [hex(6), hex(7)]],
        "krs": [hex(2), hex(3)],
    });
    if proof.commitments.len() == 1 {
        json["proofCommitment"] = serde_json::json!([hex(8), hex(9)]);
        json["proofCommitmentPok"] = serde_json::json!([hex(10), hex(11)]);
    }
    if let Some(digest) = proving_key_sha256 {
        json["provingKeySha256"] = Value::String(digest.into());
    }
    json
}

fn push_coordinate(value: &Value, raw: &mut Vec<u8>) -> Result<(), &'static str> {
    let text = value.as_str().ok_or("a coordinate is a string")?;
    let text = text
        .strip_prefix("0x")
        .ok_or("a coordinate starts with 0x")?;
    if text.len() != 64 {
        return Err("a coordinate is 64 hex digits");
    }
    for i in 0..32 {
        raw.push(u8::from_str_radix(&text[2 * i..2 * i + 2], 16).map_err(|_| "not hex")?);
    }
    Ok(())
}

/// From `to_json`'s coordinates; the points are checked to be on the curve.
pub fn from_json(json: &Value) -> Result<Proof, &'static str> {
    let coordinates = [
        &json["ar"][0],
        &json["ar"][1],
        &json["krs"][0],
        &json["krs"][1],
        &json["bs"][0][0],
        &json["bs"][0][1],
        &json["bs"][1][0],
        &json["bs"][1][1],
    ];
    let mut raw = Vec::with_capacity(384);
    for value in coordinates {
        push_coordinate(value, &mut raw)?;
    }
    let commitment = json.get("proofCommitment").filter(|v| !v.is_null());
    let pok = json.get("proofCommitmentPok").filter(|v| !v.is_null());
    match (commitment, pok) {
        (None, None) => {}
        (Some(c), Some(p)) => {
            let c = c
                .as_array()
                .filter(|a| a.len() == 2)
                .ok_or("proofCommitment must contain 2 coordinates")?;
            let p = p
                .as_array()
                .filter(|a| a.len() == 2)
                .ok_or("proofCommitmentPok must contain 2 coordinates")?;
            push_coordinate(&c[0], &mut raw)?;
            push_coordinate(&c[1], &mut raw)?;
            push_coordinate(&p[0], &mut raw)?;
            push_coordinate(&p[1], &mut raw)?;
        }
        _ => return Err("proofCommitment and proofCommitmentPok must both be present"),
    }
    Proof::from_raw(&raw)
}
