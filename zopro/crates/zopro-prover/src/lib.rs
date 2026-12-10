//! A Groth16 prover over BN254 for gnark circuits, without gnark: a zopro
//! key (`zopro_core::artifact`, built offline from gnark's constraint
//! system and keys by `tools/gnark`) and the circuit's inputs by gnark's
//! names give a proof in gnark's formats, verified with the key's verifying
//! key before it is returned.
//!
//! **Experimental.** New and unaudited: checked against gnark and arkworks
//! on the devices we have, every proof verified before it is returned, no
//! independent review yet. Do not rely on it where a wrong or leaked proof
//! would cost anything.
//!
//! ```ignore
//! let mut prover = Prover::load(&std::fs::read("cubic.zopro")?)?;
//! let mut assignment = Assignment::default();
//! assignment.set("X".into(), Fr::from(3u64));
//! assignment.set("Y".into(), Fr::from(35u64));
//! let proved = prover.prove(&prover.witness(&assignment)?)?;
//! let (proof, public) = (proved.proof.to_gnark(), proved.public_witness());
//! ```
use zopro_bn254::Fr;
use zopro_core::{
    Key, Points, SolveError,
    artifact::Artifact,
    groth16::{self, FixedPoints},
    verify::{Proof, VerifyingKey, public_witness},
};

pub mod raw;
pub mod witness;

pub use witness::Assignment;
/// The kernel, for hosts that read key files and cache solver images.
pub use zopro_core;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The assignment does not give the key's inputs.
    Witness(String),
    /// The witness does not satisfy the circuit's constraint `constraint`.
    Unsatisfied { constraint: usize },
    /// The kernel could not prove (a failed GPU, a damaged key).
    Prove(String),
    /// The proof did not verify with the key's verifying key.
    Unverified,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Witness(message) | Self::Prove(message) => f.write_str(message),
            Self::Unsatisfied { constraint } => {
                write!(f, "constraint #{constraint} is not satisfied")
            }
            Self::Unverified => f.write_str("the proof did not verify"),
        }
    }
}

impl std::error::Error for Error {}

/// A verified proof.
#[derive(Clone, Debug)]
pub struct Proved {
    pub proof: Proof,
    /// The public inputs it proves, the constant one apart.
    pub public: Vec<Fr>,
    /// Solving, the MSMs and the assembly.
    pub prove_ms: u64,
    /// Checking the proof.
    pub verify_ms: u64,
}

impl Proved {
    /// gnark's binary public witness.
    pub fn public_witness(&self) -> Vec<u8> {
        public_witness(&self.public)
    }
}

/// A loaded zopro key.
pub struct Prover {
    key: Key,
    verifying_key: VerifyingKey,
    fixed: FixedPoints,
    name: String,
    metadata: Vec<u8>,
    /// The inputs' names in the key's order, public then secret, the
    /// constant one apart.
    names: Vec<String>,
    public: usize,
}

impl Prover {
    /// From a zopro key file.
    pub fn load(bytes: &[u8]) -> Result<Self, String> {
        let artifact = Artifact::parse(bytes)?;
        Self::from_artifact(&artifact, artifact.points(), None)
    }

    /// From a parsed key, its points (`Artifact::points`, or a host's
    /// cache of them decompressed) and a cached solver image when the host
    /// kept one (`solver_image`).
    pub fn from_artifact(
        artifact: &Artifact,
        points: Points,
        solver_image: Option<&[u8]>,
    ) -> Result<Self, String> {
        let names: Vec<String> = artifact
            .input_names()
            .iter()
            .map(|n| (*n).to_owned())
            .collect();
        let public = artifact.public as usize - 1;
        let verifying_key = artifact.verifying_key()?;
        if verifying_key.public_inputs() != public
            || names.len() != public + artifact.secret as usize
        {
            return Err("the key's inputs do not match its verifying key".into());
        }
        Ok(Self {
            key: artifact.key(points, solver_image)?,
            verifying_key,
            fixed: artifact.fixed_points()?,
            name: artifact.name.to_owned(),
            metadata: artifact.metadata.to_vec(),
            names,
            public,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// What the application that built the key keeps in it.
    pub fn metadata(&self) -> &[u8] {
        &self.metadata
    }

    /// The inputs' names in the key's order: the public ones
    /// (`public_inputs` of them), then the secret ones.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn public_inputs(&self) -> usize {
        self.public
    }

    /// The kernel's solver image, for a host to cache beside the key.
    pub fn solver_image(&self) -> Option<Vec<u8>> {
        self.key.solver_image()
    }

    /// Whether proofs run on a GPU.
    pub fn has_gpu(&self) -> bool {
        self.key.has_gpu()
    }

    /// Proves on the CPU from now on, with the points in the key's image
    /// (`load_image`), or in a browser with the CPU's own copy. Natively a
    /// key loaded from bytes has its points on the GPU alone: it keeps its
    /// GPU and fails, and `drop_gpu_with` gives it the points again.
    pub fn drop_gpu(&mut self) -> Result<(), String> {
        self.key.drop_gpu().map_err(str::to_owned)
    }

    /// `drop_gpu` with the points the key was loaded from
    /// (`Artifact::points` of its key file, or its raw form's vectors), for
    /// a key loaded from bytes. On an error the prover is as it was.
    pub fn drop_gpu_with(&mut self, points: Points) -> Result<(), String> {
        self.key.drop_gpu_with(points).map_err(str::to_owned)
    }

    /// The witness vector of `assignment`, in the key's order.
    pub fn witness(&self, assignment: &Assignment) -> Result<Vec<Fr>, Error> {
        witness::order(assignment, &self.names)
    }

    /// Proves `witness` (the key's order): the proof is verified before it
    /// is returned; a GPU proof that fails, or fails to verify, is proved
    /// again on the CPU, and the GPU is let go (`drop_gpu`). A key whose
    /// points are on the GPU alone keeps it, and the proof fails.
    pub fn prove(&mut self, witness: &[Fr]) -> Result<Proved, Error> {
        let encoded = self.encode(witness)?;
        loop {
            let started = zopro_core::time::Instant::now();
            let parts = match self.key.solve(&encoded) {
                Ok(parts) => parts,
                // The CPU solves on every path, so no GPU can change this.
                Err(SolveError::Unsatisfied { constraint }) => {
                    return Err(Error::Unsatisfied { constraint });
                }
                Err(error) if self.key.has_gpu() => {
                    self.fall_back(&format!("the GPU failed ({error})"))?;
                    continue;
                }
                Err(error) => return Err(Error::Prove(error.to_string())),
            };
            let prove_ms = started.elapsed().as_millis() as u64;
            match finish(
                &parts,
                witness,
                self.public,
                &self.fixed,
                &self.verifying_key,
                prove_ms,
            ) {
                Err(_) if self.key.has_gpu() => self.fall_back("a GPU proof did not verify")?,
                result => return result,
            }
        }
    }

    /// Lets a GPU that failed go, for the CPU to prove, or says why the CPU
    /// cannot.
    fn fall_back(&mut self, failure: &str) -> Result<(), Error> {
        match self.key.drop_gpu() {
            Ok(()) => {
                log::warn!("zopro: {failure}; proving on the CPU from now on");
                Ok(())
            }
            Err(error) => {
                log::warn!("zopro: {failure}; {error}");
                Err(Error::Prove(format!("{failure}; {error}")))
            }
        }
    }

    /// `prove` in a browser: the GPU's work is awaited. A proof that does
    /// not verify is `Error::Unverified`, the GPU kept: the caller lets it
    /// go (`drop_gpu`) and proves again.
    #[cfg(target_arch = "wasm32")]
    pub fn prove_async(
        &self,
        witness: &[Fr],
    ) -> Result<std::pin::Pin<Box<dyn std::future::Future<Output = Result<Proved, Error>>>>, Error>
    {
        let encoded = self.encode(witness)?;
        let started = zopro_core::time::Instant::now();
        #[cfg(feature = "wgpu")]
        if self.key.has_gpu() {
            let parts = self
                .key
                .solve_parts_gpu(&encoded)
                .map_err(|_| Error::Prove("the GPU could not start".into()))?;
            let (witness, public, fixed) = (witness.to_vec(), self.public, self.fixed);
            let verifying_key = self.verifying_key.clone();
            return Ok(Box::pin(async move {
                let parts = wasm_bindgen_futures::JsFuture::from(parts)
                    .await
                    .map_err(|e| Error::Prove(format!("the GPU failed: {e:?}")))?;
                let parts = js_sys::Uint8Array::new(&parts).to_vec();
                let prove_ms = started.elapsed().as_millis() as u64;
                finish(&parts, &witness, public, &fixed, &verifying_key, prove_ms)
            }));
        }
        let parts = self.key.solve(&encoded).map_err(|error| match error {
            SolveError::Unsatisfied { constraint } => Error::Unsatisfied { constraint },
            SolveError::Failed(message) => Error::Prove(message),
        })?;
        let prove_ms = started.elapsed().as_millis() as u64;
        let result = finish(
            &parts,
            witness,
            self.public,
            &self.fixed,
            &self.verifying_key,
            prove_ms,
        );
        Ok(Box::pin(async move { result }))
    }

    /// Delta in G2 of the key's verifying key, as gnark encodes it
    /// (`RawBytes`: x.c1, x.c0, y.c1, y.c0, each 32 bytes big-endian).
    pub fn vk_delta_g2(&self) -> &[u8; 128] {
        self.verifying_key.delta2_raw()
    }

    /// Whether `proof` proves `public` (the constant one apart).
    pub fn verify(&self, proof: &Proof, public: &[Fr]) -> bool {
        self.verifying_key.verify(proof, public)
    }

    fn encode(&self, witness: &[Fr]) -> Result<Vec<u8>, Error> {
        if witness.len() != self.names.len() {
            return Err(Error::Witness(format!(
                "the key takes {} inputs, not {}",
                self.names.len(),
                witness.len()
            )));
        }
        Ok(witness::encode(witness))
    }
}

/// The proof from the kernel's parts, verified.
fn finish(
    parts: &[u8],
    witness: &[Fr],
    public: usize,
    fixed: &FixedPoints,
    verifying_key: &VerifyingKey,
    prove_ms: u64,
) -> Result<Proved, Error> {
    let started = zopro_core::time::Instant::now();
    let public = witness[..public].to_vec();
    let proof = Proof::from_raw(&groth16::assemble(parts, fixed)).map_err(|_| Error::Unverified)?;
    if !verifying_key.verify(&proof, &public) {
        return Err(Error::Unverified);
    }
    Ok(Proved {
        proof,
        public,
        prove_ms,
        verify_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(target_arch = "wasm32")]
pub mod web;
