//! The prover server's proof JSON against the mobile SDK's response
//! fixture and the 2 -> 2 key's verifying key (gnark's raw encoding).
use zopro_bn254::Fr;
use zopro_spr::{proof_json, zopro_core::verify::VerifyingKey};

const VK: &[u8] = include_bytes!("fixtures/transfer-2x2.vk");
const RESPONSE: &str = include_str!("fixtures/transfer-2x2.response.json");
const EDDSA_VK: &[u8] = include_bytes!("fixtures/confidential-eddsa-2x8.vk");
const EDDSA_RESPONSE: &str = include_str!("fixtures/confidential-eddsa-2x8.response.json");

fn public_fr(hash: &str) -> Fr {
    let bytes: Vec<u8> = (0..32)
        .map(|i| u8::from_str_radix(&hash[2 + 2 * i..4 + 2 * i], 16).unwrap())
        .collect();
    Fr::from_be_bytes_mod_order(&bytes)
}

#[test]
fn verifies_the_sdks_response() {
    let response: serde_json::Value = serde_json::from_str(RESPONSE).unwrap();
    let proof = proof_json::from_json(&response["proof"]).unwrap();
    let public = public_fr(response["publicInputHash"].as_str().unwrap());
    let key = VerifyingKey::decode_raw(VK).unwrap();
    assert!(key.verify(&proof, &[public]));
    assert!(!key.verify(&proof, &[public + Fr::from(1u64)]));
    // The JSON round trip is exact.
    assert_eq!(proof_json::to_json(&proof, None), response["proof"]);
}

#[test]
fn verifies_confidential_eddsa_response_with_commitment() {
    let response: serde_json::Value = serde_json::from_str(EDDSA_RESPONSE).unwrap();
    let proof = proof_json::from_json(&response["proof"]).unwrap();
    assert_eq!(proof.commitments.len(), 1);
    assert_eq!(proof.to_gnark().len(), 196);
    assert_eq!(proof.to_raw().len(), 384);
    let public = public_fr(response["publicInputHash"].as_str().unwrap());
    let key = VerifyingKey::decode_raw(EDDSA_VK).unwrap();
    assert_eq!(key.public_inputs(), 1);
    assert_eq!(key.commitments(), 1);
    assert!(key.verify(&proof, &[public]));
    assert!(!key.verify(&proof, &[public + Fr::from(1u64)]));
    assert_eq!(proof_json::to_json(&proof, None), response["proof"]);

    // Rejects missing partner field or tampered commitment/PoK.
    let mut no_pok = response["proof"].clone();
    no_pok.as_object_mut().unwrap().remove("proofCommitmentPok");
    assert!(proof_json::from_json(&no_pok).is_err());

    let mut swapped = proof.clone();
    swapped.commitment_pok = proof.commitments[0];
    assert!(!key.verify(&swapped, &[public]));
}

#[test]
fn reads_the_keys_metadata() {
    let metadata = zopro_spr::Metadata {
        inputs: 2,
        outputs: 2,
        key_sha256: "ab".repeat(32),
    };
    assert_eq!(
        zopro_spr::Metadata::parse(metadata.to_json().as_bytes()),
        Ok(metadata)
    );
    assert!(zopro_spr::Metadata::parse(br#"{"inputs":2,"outputs":2,"keySha256":"00"}"#).is_err());
    assert!(zopro_spr::Metadata::parse(b"").is_err());
}
