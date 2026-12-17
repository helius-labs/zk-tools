//! A small gnark circuit with a BSB22 Pedersen commitment, `Randomize`, and
//! `BlueprintBatchInverse` (`tools/gnark`'s `TestDumpsACommittedCircuit`
//! writes the dump in `tests/fixtures/committed`): X * Z + X = Y with
//! Commit(X, Z) and BatchInvert(X + ch, Z + ch). Exercises Format 3 packing,
//! BSB22 proving and verification, fresh blinding of both Groth16 and Pedersen
//! commitments, raw image caching (`zopro-raw-4`), in-place mapped loading,
//! GPU-to-CPU fallback, and unsatisfied witness detection.
use std::path::Path;

use zopro_bn254::{Fr, G1Projective};
use zopro_prover::{
    Assignment, Error, Prover,
    zopro_core::{artifact::Artifact, dump::Dump},
};

fn key() -> Vec<u8> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/committed");
    Dump::read(&dir)
        .expect("the committed dump")
        .pack("committed")
        .expect("pack")
}

fn assignment(x: u64, z: u64, y: u64) -> Assignment {
    let mut assignment = Assignment::default();
    assignment.set("X".into(), Fr::from(x));
    assignment.set("Z".into(), Fr::from(z));
    assignment.set("Y".into(), Fr::from(y));
    assignment
}

#[test]
fn proves_committed_circuit_end_to_end() {
    let mut prover = Prover::load(&key()).expect("load");
    assert_eq!(prover.name(), "committed");
    assert_eq!(prover.metadata(), b"committed");
    assert_eq!(prover.public_inputs(), 1);

    let witness = prover.witness(&assignment(3, 5, 18)).expect("witness");
    let first = prover.prove(&witness).expect("first prove");
    let second = prover.prove(&witness).expect("second prove");
    assert_eq!(first.public, [Fr::from(18u64)]);
    assert_eq!(first.proof.commitments.len(), 1);
    assert_eq!(first.proof.to_gnark().len(), 196);
    assert_eq!(first.proof.to_raw().len(), 384);
    assert_eq!(first.public_witness().len(), 44);

    // Fresh blinding: Groth16 (r, s) AND Pedersen (Randomize) both differ.
    assert_ne!(first.proof.ar, second.proof.ar);
    assert_ne!(first.proof.bs, second.proof.bs);
    assert_ne!(first.proof.krs, second.proof.krs);
    assert_ne!(first.proof.commitments[0], second.proof.commitments[0]);
    assert_ne!(first.proof.commitment_pok, second.proof.commitment_pok);

    // Both verify, and tampered commitments/PoK/public inputs are rejected.
    assert!(prover.verify(&first.proof, &[Fr::from(18u64)]));
    assert!(prover.verify(&second.proof, &[Fr::from(18u64)]));
    assert!(!prover.verify(&first.proof, &[Fr::from(19u64)]));

    let mut bad_c = first.proof.clone();
    bad_c.commitments[0] =
        (bad_c.commitments[0].to_projective() + G1Projective::generator()).to_affine();
    assert!(!prover.verify(&bad_c, &[Fr::from(18u64)]));

    let mut bad_pok = first.proof.clone();
    bad_pok.commitment_pok =
        (bad_pok.commitment_pok.to_projective() + G1Projective::generator()).to_affine();
    assert!(!prover.verify(&bad_pok, &[Fr::from(18u64)]));

    let wrong = prover.witness(&assignment(3, 5, 19)).expect("witness");
    assert!(matches!(prover.prove(&wrong), Err(Error::Unsatisfied { .. })));
}

#[test]
fn committed_key_round_trips_raw_and_mapped_image() {
    let key = key();
    let (prover, source) = Prover::load_cacheable(&key).expect("load");
    let raw = source.expect("raw source").export(&prover);

    let mut image = Vec::new();
    Prover::write_image(&key, &mut image).expect("write image");
    assert_eq!(image, raw, "raw form and image match byte for byte");

    let (mut from_raw, source) = Prover::load_cacheable(&raw).expect("load raw");
    assert!(source.is_none());
    let witness = from_raw.witness(&assignment(3, 5, 18)).expect("witness");
    assert!(from_raw.prove(&witness).is_ok());

    let mut mapped = Prover::load_image(std::sync::Arc::new(image)).expect("load mapped");
    assert!(mapped.prove(&witness).is_ok());
    if mapped.has_gpu() {
        mapped.drop_gpu().expect("drop gpu on mapped image");
        assert!(!mapped.has_gpu());
        assert!(mapped.prove(&witness).is_ok());
    }

    let mut direct = Prover::load(&key).expect("load key");
    if direct.has_gpu() {
        let artifact = Artifact::parse(&key).expect("parse");
        direct
            .drop_gpu_with(artifact.points())
            .expect("drop gpu with points");
        assert!(!direct.has_gpu());
        assert!(direct.prove(&witness).is_ok());
    }
}
