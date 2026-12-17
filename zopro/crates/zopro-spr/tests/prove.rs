//! Proofs of the dump requests through a zopro key packed from a dump
//! (`ZOPRO_DUMP=<dir>` with `2x2`, `merge-24x1`, `confidential-eddsa-2x8`,
//! `eddsa-ring-2x2` shapes, as `tools/spr` writes them from the same
//! requests): the witness vector is the dump's byte for byte, the proof
//! verifies and reports the gnark key's sha256, and a raw proof is left in
//! the dump for gnark's own verifier to referee. Skipped without a dump.
use std::path::Path;

use zopro_spr::{
    Error, Metadata, Prover, proof_json, zopro_core::dump::Dump, zopro_prover::witness,
};

fn check(shape: &str, key_name: &str, request: &str, committed: bool) {
    let Ok(dump) = std::env::var("ZOPRO_DUMP") else {
        eprintln!("set ZOPRO_DUMP: skipped");
        return;
    };
    let dir = Path::new(&dump).join(shape);
    if !dir.exists() {
        eprintln!("no {shape} dump: skipped");
        return;
    }
    let dump = Dump::read(&dir).expect("dump");
    let bytes = dump.pack(key_name).expect("pack");
    let mut prover = Prover::load(&bytes).expect("load");
    assert_eq!(prover.name(), key_name);
    let metadata = Metadata::parse(&dump.metadata).expect("Zolana metadata");
    assert_eq!(prover.key_sha256(), metadata.key_sha256);
    let values = prover.witness(request).expect("witness");
    assert_eq!(
        witness::encode(&values),
        std::fs::read(dir.join("witness")).expect("the dump's witness"),
        "the witness vector"
    );
    let result = prover.prove(request).expect("prove");
    assert_eq!(result.proof.len(), if committed { 196 } else { 164 });
    assert_eq!(result.public_inputs.len(), 44);
    assert_eq!(
        result.proof_json.get("proofCommitment").is_some(),
        committed
    );
    assert_eq!(
        result.proof_json.get("proofCommitmentPok").is_some(),
        committed
    );
    // The gnark key's sha256, which the SDKs check against their pins.
    assert_eq!(
        result.proof_json["provingKeySha256"].as_str(),
        Some(metadata.key_sha256.as_str())
    );
    let proof = proof_json::from_json(&result.proof_json).expect("proof json");
    assert!(prover.verify(&proof, &values[..1]));

    if committed {
        // Fresh blinding across proofs: Groth16 and BSB22 commitment points differ.
        let second = prover.prove(request).expect("second prove");
        for field in [
            "ar",
            "bs",
            "krs",
            "proofCommitment",
            "proofCommitmentPok",
        ] {
            assert_ne!(
                result.proof_json[field], second.proof_json[field],
                "{shape}: {field} is blinded afresh"
            );
        }
        // A tampered signature S scalar is rejected as Unsatisfied, and an
        // off-curve R point fails solving without dropping the GPU.
        let had_gpu = prover.prover().has_gpu();
        let mut bad_s: serde_json::Value = serde_json::from_str(request).expect("json");
        let sig = bad_s["ownerSignature"].as_str().unwrap().to_owned();
        let flipped_s = format!(
            "{}{:02x}{}",
            &sig[..66],
            u8::from_str_radix(&sig[66..68], 16).unwrap() ^ 1,
            &sig[68..]
        );
        bad_s["ownerSignature"] = flipped_s.into();
        let err = prover.prove(&bad_s.to_string()).expect_err("bad signature S");
        assert!(matches!(err, Error::Unsatisfied { .. }), "{shape}: {err:?}");
        assert_eq!(prover.prover().has_gpu(), had_gpu, "{shape}: GPU kept after bad S");

        let mut bad_r: serde_json::Value = serde_json::from_str(request).expect("json");
        let flipped_r = format!(
            "0x{:02x}{}",
            u8::from_str_radix(&sig[2..4], 16).unwrap() ^ 1,
            &sig[4..]
        );
        bad_r["ownerSignature"] = flipped_r.into();
        let err = prover.prove(&bad_r.to_string()).expect_err("bad signature R");
        assert!(
            matches!(err, Error::Unsatisfied { .. } | Error::Prove(_)),
            "{shape}: {err:?}"
        );
        assert_eq!(prover.prover().has_gpu(), had_gpu, "{shape}: GPU kept after bad R");
    }

    // For gnark's verifier: the raw proof beside the dump.
    std::fs::write(dir.join("proof"), proof.to_raw()).expect("write the proof");
    eprintln!("{shape}: proved in {} ms", result.prove_ms);
}

#[test]
fn transfer_2x2() {
    check(
        "2x2",
        "transfer_confidential_2_2",
        include_str!("fixtures/transfer-2x2.request.json"),
        false,
    );
}

#[test]
fn merge_24x1() {
    check(
        "merge-24x1",
        "merge_24_1",
        include_str!("fixtures/merge-24x1.request.json"),
        false,
    );
}

#[test]
fn transfer_confidential_eddsa_2x8() {
    check(
        "confidential-eddsa-2x8",
        "transfer_confidential_eddsa_2_8",
        include_str!("fixtures/confidential-eddsa-2x8.request.json"),
        true,
    );
}

#[test]
fn transfer_eddsa_ring_2x2() {
    check(
        "eddsa-ring-2x2",
        "transfer_eddsa_ring_2_2",
        include_str!("fixtures/eddsa-ring-2x2.request.json"),
        true,
    );
}
