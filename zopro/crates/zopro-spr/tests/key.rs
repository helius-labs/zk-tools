//! What a server reads from a loaded key besides its proofs: the verifying
//! key's delta in G2, which the attester's digest commits to, and an
//! unsatisfied request told apart from every other failure. The key is the
//! key set's 2 → 2 transfer key (`ZOPRO_KEYS_DIR=<dir>` holding
//! `transfer_confidential_2_2.zopro`). Skipped without it.
use std::path::Path;

use zopro_spr::{Error, Prover, zopro_core::artifact::Artifact};

const REQUEST: &str = include_str!("fixtures/transfer-2x2.request.json");

fn key_named(name: &str) -> Option<Vec<u8>> {
    let Ok(keys) = std::env::var("ZOPRO_KEYS_DIR") else {
        eprintln!("set ZOPRO_KEYS_DIR: skipped");
        return None;
    };
    let path = Path::new(&keys).join(format!("{name}.zopro"));
    if !path.exists() {
        eprintln!("no {}: skipped", path.display());
        return None;
    }
    Some(std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())))
}

fn key() -> Option<Vec<u8>> {
    key_named("transfer_confidential_2_2")
}

#[test]
fn gives_the_verifying_keys_delta_in_g2() {
    let Some(bytes) = key() else { return };
    let prover = Prover::load(&bytes).expect("load");
    // The key's raw verifying key: alpha, beta (G1), beta, gamma (G2),
    // delta (G1), then delta in G2 at byte 448.
    let artifact = Artifact::parse(&bytes).expect("a zopro key");
    let expected = artifact
        .verifying_key
        .get(448..576)
        .expect("a raw verifying key");
    assert_eq!(prover.vk_delta_g2().as_slice(), expected);
}

#[test]
fn tells_an_unsatisfied_request_apart() {
    let Some(bytes) = key() else { return };
    let mut prover = Prover::load(&bytes).expect("load");
    let mut request: serde_json::Value = serde_json::from_str(REQUEST).expect("request");
    request["publicInputHash"] = serde_json::Value::String(format!("0x{:064x}", 1));
    let error = prover
        .prove(&request.to_string())
        .expect_err("a wrong public input hash does not prove");
    assert!(
        matches!(error, Error::Unsatisfied { .. }),
        "unsatisfied, not {error:?}"
    );
}

#[test]
fn confidential_eddsa_gives_vk_delta_g2_and_unsatisfied() {
    let Some(bytes) = key_named("transfer_confidential_eddsa_2_8") else {
        return;
    };
    let mut prover = Prover::load(&bytes).expect("load");
    let artifact = Artifact::parse(&bytes).expect("a zopro key");
    let expected = artifact
        .verifying_key
        .get(448..576)
        .expect("a raw verifying key");
    assert_eq!(prover.vk_delta_g2().as_slice(), expected);

    let mut request: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/confidential-eddsa-2x8.request.json"))
            .expect("request");
    request["publicInputHash"] = serde_json::Value::String(format!("0x{:064x}", 1));
    let error = prover
        .prove(&request.to_string())
        .expect_err("a wrong public input hash does not prove");
    assert!(
        matches!(error, Error::Unsatisfied { .. }),
        "unsatisfied, not {error:?}"
    );
}
