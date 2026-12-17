// Copyright 2020-2025 Consensys Software Inc.
// Licensed under Apache-2.0; see LICENSE-APACHE.
// Modified for Mopro: prepare a validated execution plan for gnark R1CS
// systems whose only hints are InvZeroHint and bits.nBits, and solve it using
// arkworks field arithmetic. The arithmetic follows constraint/bn254/solver.go's
// solveR1C and solveHintGeneric semantics.

#[cfg(zopro_bounded_schedule)]
mod bounded;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::ops::Range;
use zopro_bn254::{Fr, G1Affine};

use crate::hints::{self, HintKind};
use crate::CommitmentKey;

// Interning a wide circuit's prefixes hashes millions of small keys; the
// standard map's SipHash is most of that time. Keys here are not chosen by
// an adversary: they come from the proving key the caller trusts.
#[derive(Default)]
struct FxHasher(u64);
impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }
    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}
type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

// The plan's indices are u32, as its image stores them: a wide key's plan
// holds millions of them (16 -> 2: 3.1 M sums, 0.37 M ops), and usize
// doubled its memory. The accessors read them as usize.
#[repr(C)]
#[derive(Clone, Copy)]
struct Term {
    coefficient: u32,
    wire: u32,
}
impl Term {
    fn new(coefficient: usize, wire: usize) -> Self {
        Self {
            coefficient: coefficient as u32,
            wire: wire as u32,
        }
    }
    fn coefficient(&self) -> usize {
        self.coefficient as usize
    }
    fn wire(&self) -> usize {
        self.wire as usize
    }
}

// Required inverse payloads replace the old inline Fr in each assignment.
// Encode the common +/-1 directly. Other values keep their exact image bits;
// fixed-size chunks bound slack without a circuit-sized hash/dedup table.
const INVERSE_ONE: u32 = u32::MAX;
const INVERSE_MINUS_ONE: u32 = u32::MAX - 1;
const INVERSE_CHUNK: usize = 128;
#[derive(Default)]
struct Inverses {
    chunks: Vec<Box<[Fr; INVERSE_CHUNK]>>,
    len: usize,
}
impl Inverses {
    fn insert(&mut self, value: Fr) -> Result<u32, &'static str> {
        if value == Fr::ONE {
            return Ok(INVERSE_ONE);
        }
        if value == -Fr::ONE {
            return Ok(INVERSE_MINUS_ONE);
        }
        let index = u32::try_from(self.len)
            .ok()
            .filter(|&i| i < INVERSE_MINUS_ONE)
            .ok_or("too many solver inverses")?;
        let offset = self.len % INVERSE_CHUNK;
        if offset == 0 {
            self.chunks.push(Box::new([Fr::ZERO; INVERSE_CHUNK]));
        }
        self.chunks[self.len / INVERSE_CHUNK][offset] = value;
        self.len += 1;
        Ok(index)
    }
    fn bytes(&self) -> usize {
        self.chunks.len() * core::mem::size_of::<[Fr; INVERSE_CHUNK]>()
            + self.chunks.capacity() * core::mem::size_of::<Box<[Fr; INVERSE_CHUNK]>>()
    }
    fn get(&self, index: u32) -> Fr {
        match index {
            INVERSE_ONE => Fr::ONE,
            INVERSE_MINUS_ONE => -Fr::ONE,
            _ => self.chunks[index as usize / INVERSE_CHUNK][index as usize % INVERSE_CHUNK],
        }
    }
}

struct Assignment {
    side: u8,
    wire: u32,
    coefficient: u32,
    inverse: u32,
}
impl Assignment {
    fn side(&self) -> usize {
        self.side as usize
    }
    fn wire(&self) -> usize {
        self.wire as usize
    }
    fn coefficient(&self) -> usize {
        self.coefficient as usize
    }
}
enum Expression {
    Zero,
    Wire(u32),
    Constant(u32),
    Term(u32),
    Sum(u32, u32),
}
struct Step {
    constraint: u32,
    sums: (u32, u32),
    /// Where the step's first stored sum goes in the solution's vector.
    first_slot: u32,
    expressions: [Expression; 3],
    assignment: Option<Assignment>,
}
impl Step {
    fn constraint(&self) -> usize {
        self.constraint as usize
    }
    fn sums(&self) -> Range<usize> {
        self.sums.0 as usize..self.sums.1 as usize
    }
    fn first_slot(&self) -> usize {
        self.first_slot as usize
    }
}
/// A prefix of a linear expression: an earlier sum plus a term. Most sums
/// (2.7 M of 16 -> 2's 3.1 M) are read once, by the next sum of their own
/// chain, so a solve carries them in a running value and stores only the
/// others, each in a slot of the solution's vector after the wires (0.45 M
/// at 16 -> 2: 14 MB rather than 100). `previous` holds STORED for a stored
/// sum, and below it CHAIN (the running value), NONE, or the slot it adds
/// its term to; while the plan is built, the sum's id or u32::MAX.
#[repr(C)]
#[derive(Clone, Copy)]
struct Sum {
    previous: u32,
    term: Term,
}
impl super::InPlace for Sum {
    const SIZE: usize = 12;
}
const _: () = assert!(std::mem::size_of::<Sum>() == 12);

const STORED: u32 = 1 << 31;
const NONE: u32 = STORED - 1;
const CHAIN: u32 = STORED - 2;
enum Previous {
    None,
    Chain,
    Slot(usize),
}
impl Sum {
    fn previous(&self) -> Previous {
        match self.previous & !STORED {
            NONE => Previous::None,
            CHAIN => Previous::Chain,
            slot => Previous::Slot(slot as usize),
        }
    }
    fn stored(&self) -> bool {
        self.previous & STORED != 0
    }
}
/// A deflated stream inflated a block at a time, read as bytes counted or
/// as little-endian u32 words.
struct Deflated<'a> {
    state: Box<miniz_oxide::inflate::stream::InflateState>,
    input: &'a [u8],
    buffer: Vec<u8>,
    start: usize,
    end: usize,
    done: bool,
    failed: bool,
}
impl<'a> Deflated<'a> {
    fn new(input: &'a [u8]) -> Self {
        Self {
            state: miniz_oxide::inflate::stream::InflateState::new_boxed(miniz_oxide::DataFormat::Raw),
            input,
            buffer: vec![0; 1 << 16],
            start: 0,
            end: 0,
            done: false,
            failed: false,
        }
    }
    /// Inflates more after the bytes not yet read; false at the end.
    fn fill(&mut self) -> bool {
        if self.done {
            return false;
        }
        self.buffer.copy_within(self.start..self.end, 0);
        self.end -= self.start;
        self.start = 0;
        let result = miniz_oxide::inflate::stream::inflate(
            &mut self.state,
            self.input,
            &mut self.buffer[self.end..],
            miniz_oxide::MZFlush::None,
        );
        self.input = &self.input[result.bytes_consumed..];
        self.end += result.bytes_written;
        match result.status {
            Ok(miniz_oxide::MZStatus::StreamEnd) => self.done = true,
            Ok(_) if result.bytes_written > 0 || result.bytes_consumed > 0 => {}
            // No progress, or an error: a stream that ends before its end.
            _ => {
                self.failed = true;
                self.done = true;
            }
        }
        true
    }
    /// How many bytes the next block holds, `None` at the end.
    fn block(&mut self) -> Option<usize> {
        self.start = self.end;
        while self.start == self.end {
            if !self.fill() {
                return None;
            }
        }
        Some(self.end - self.start)
    }
    fn word(&mut self) -> Option<u32> {
        while self.end - self.start < 4 {
            if !self.fill() {
                return None;
            }
        }
        let word = u32::from_le_bytes(self.buffer[self.start..self.start + 4].try_into().unwrap());
        self.start += 4;
        Some(word)
    }
}

/// Gives the sums that need one a slot, in order, and rewrites the built
/// plan's sum ids (n_wires + index, u32::MAX for none) into slots, CHAIN
/// and NONE (see Sum). A sum needs no slot when an expression does not read
/// it and its only reader is the next sum of its own step. The steps' sums
/// are consecutive and in order, as the build appends them.
fn assign_slots(n_wires: usize, sums: &mut [Sum], ops: &mut [Op]) -> usize {
    let id = |previous: u32| (previous != u32::MAX).then(|| previous as usize - n_wires);
    // Readers per sum, two meaning more than one or an expression.
    let mut readers = vec![0u8; sums.len()];
    for sum in sums.iter() {
        if let Some(previous) = id(sum.previous) {
            readers[previous] = readers[previous].saturating_add(1).min(2);
        }
    }
    for op in ops.iter() {
        if let Op::Constraint(step) = op {
            for expression in &step.expressions {
                if let Expression::Wire(wire) = expression {
                    if *wire as usize >= n_wires {
                        readers[*wire as usize - n_wires] = 2;
                    }
                }
            }
        }
    }
    let mut slot_of = vec![u32::MAX; sums.len()];
    let mut n_slots = 0;
    for op in ops.iter_mut() {
        let Op::Constraint(step) = op else { continue };
        step.first_slot = n_slots as u32;
        let range = step.sums();
        for index in range.clone() {
            let chained = readers[index] == 1
                && index + 1 < range.end
                && id(sums[index + 1].previous) == Some(index);
            if !chained {
                slot_of[index] = (n_wires + n_slots) as u32;
                n_slots += 1;
            }
        }
    }
    for (index, sum) in sums.iter_mut().enumerate() {
        let previous = match id(sum.previous) {
            None => NONE,
            Some(previous) if slot_of[previous] == u32::MAX => CHAIN,
            Some(previous) => slot_of[previous],
        };
        let stored = if slot_of[index] == u32::MAX { 0 } else { STORED };
        sum.previous = previous | stored;
    }
    for op in ops.iter_mut() {
        if let Op::Constraint(step) = op {
            for expression in &mut step.expressions {
                if let Expression::Wire(wire) = expression {
                    if *wire as usize >= n_wires {
                        *wire = slot_of[*wire as usize - n_wires];
                    }
                }
            }
        }
    }
    n_slots
}

/// A u32 range of a plan's list, as usize.
fn range32(range: Range<usize>) -> (u32, u32) {
    (range.start as u32, range.end as u32)
}
fn range_of((start, end): (u32, u32)) -> Range<usize> {
    start as usize..end as usize
}
// "ZSP1" and the solver image's version: a kernel reads the images its own
// version wrote.
const IMAGE_MAGIC: usize = 0x3150_535a;
pub(crate) const IMAGE_VERSION: usize = 2;
const IMAGE_VERSION_V3: usize = 3;
const DAMAGED_IMAGE: &str = "damaged solver image";

// A cursor over a solver image's little-endian words.
struct Reader<'a> {
    image: &'a [u8],
    at: usize,
}
impl Reader<'_> {
    fn bytes(&mut self, n: usize) -> Result<&[u8], &'static str> {
        let end = self.at.checked_add(n).ok_or(DAMAGED_IMAGE)?;
        let bytes = self.image.get(self.at..end).ok_or(DAMAGED_IMAGE)?;
        self.at = end;
        Ok(bytes)
    }
    fn word(&mut self) -> Result<usize, &'static str> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()) as usize)
    }
    fn words<const N: usize>(&mut self) -> Result<[usize; N], &'static str> {
        let mut out = [0; N];
        for v in &mut out {
            *v = self.word()?;
        }
        Ok(out)
    }
}
// Sentinel first words of non-constraint records in a solver program.
const BATCH_INVERSE_RECORD: usize = (u32::MAX - 1) as usize;
const HINT_RECORD: usize = u32::MAX as usize;
const KIND_BSB22_COMMITMENT: usize = 2;
const KIND_ROW_LOOKUP: usize = 5;

pub(crate) struct CommitmentPlan {
    pub(crate) commitment_wire: u32,
    pub(crate) public_committed: Vec<u32>,
    pub(crate) private_committed: Vec<u32>,
}

enum LookupTable {
    Const {
        nb_rows: u32,
        nb_cols: u32,
        values: Vec<Fr>,
    },
    Dynamic {
        nb_rows: u32,
        nb_cols: u32,
        exprs: Vec<(u32, u32)>,
        wires: Vec<u32>,
    },
}

impl LookupTable {
    fn nb_cols(&self) -> usize {
        match self {
            Self::Const { nb_cols, .. } | Self::Dynamic { nb_cols, .. } => *nb_cols as usize,
        }
    }
}

struct Hint {
    kind: HintKind,
    /// Range into `Plan::hint_inputs`.
    inputs: (u32, u32),
    outputs: (u32, u32),
}
impl Hint {
    fn inputs(&self) -> Range<usize> {
        range_of(self.inputs)
    }
    fn outputs(&self) -> Range<usize> {
        range_of(self.outputs)
    }
}

struct RowLookup {
    table: u32,
    index: (u32, u32),
    outputs: (u32, u32),
}
impl RowLookup {
    fn index(&self) -> Range<usize> {
        range_of(self.index)
    }
    fn outputs(&self) -> Range<usize> {
        range_of(self.outputs)
    }
}

struct BatchInverse {
    inputs: (u32, u32),
    outputs: (u32, u32),
}
impl BatchInverse {
    fn inputs(&self) -> Range<usize> {
        range_of(self.inputs)
    }
    fn outputs(&self) -> Range<usize> {
        range_of(self.outputs)
    }
}

struct Bsb22Commit {
    index: u32,
    output_wire: u32,
}

enum Op {
    Constraint(Step),
    Hint(Hint),
    RowLookup(RowLookup),
    BatchInverse(BatchInverse),
    Bsb22Commit(Bsb22Commit),
}
pub(crate) struct Plan {
    n_wires: usize,
    n_inputs: usize,
    pub(crate) n_public: usize,
    pub(crate) a_indices: Vec<u32>,
    pub(crate) b_indices: Vec<u32>,
    /// Explicit K wire indices (v3), or `None` (v2: `n_public..n_wires`).
    pub(crate) k_indices: Option<Vec<u32>>,
    pub(crate) commitments: Vec<CommitmentPlan>,
    tables: Vec<LookupTable>,
    coefficients: Vec<Fr>,
    inverses: Inverses,
    terms: Vec<Term>,
    /// Ranges into `terms`, referenced by multi-input hints and batch inverses.
    hint_inputs: Vec<(u32, u32)>,
    sums: super::Store<Sum>,
    /// The stored sums' slots, after the wires in the solution's vector.
    n_slots: usize,
    pub(crate) n_constraints: usize,
    ops: Vec<Op>,
    /// Native dot-product grouping: zero, pairs, or eight lanes.
    fuse_sums: u8,
    /// The ops in epochs of parallel tasks, built at the first solve.
    schedule: std::sync::OnceLock<Schedule>,
    #[cfg(zopro_resource_schedule)]
    b2_origins: std::sync::OnceLock<Option<B2Origins>>,
    definite: std::sync::OnceLock<bool>,
}

/// Bands of dependency depth (epochs), each a list of tasks: the connected
/// components of the epoch's ops, whose inputs earlier epochs or earlier
/// ops of the same task produce. Tasks of an epoch run in parallel, each in
/// program order, which is a topological order. gnark's own levels are too
/// narrow for this (a median of 16 ops at 8 -> 2 over 8036 levels), but
/// the circuits' notes and hashes are largely independent until late.
#[derive(Default)]
struct Schedule {
    epochs: Vec<Vec<Vec<u32>>>,
    #[cfg(all(target_os = "ios", zopro_sparse_poseidon))]
    poseidon_leaves: bool,
    // A replacement for one oversized serial component. Local waves join
    // before advancing; the component's external inputs are already ready.
    refined: FxMap<usize, Vec<Vec<Vec<u32>>>>,
    _reservation: Option<crate::preparation::Reservation>,
}

/// Raw access to the solution's vectors for the parallel solve: every op
/// writes only its own output wires, its own sums and its own constraint's
/// row, and reads only what earlier epochs or its task wrote.
#[derive(Clone, Copy)]
struct View {
    w: *mut Fr,
    a: *mut Fr,
    b: *mut Fr,
    c: *mut Fr,
    commitments: *mut G1Affine,
}
// SAFETY: see View; the schedule keeps every write disjoint and ordered
// before its reads.
unsafe impl Send for View {}
unsafe impl Sync for View {}
fn fused_sums_mode() -> u8 {
    std::env::var("ZOPRO_CPU_FUSE_SUMS")
        .ok()
        .and_then(|v| v.parse::<u8>().ok())
        .unwrap_or(if crate::simd::cpu_option("ZOPRO_CPU_FUSE_SUMS") {
            2
        } else {
            0
        })
        .min(2)
}

#[derive(Clone, Copy)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
enum SolverTaskClaims {
    Rayon,
    Dynamic,
    Seeded,
}

fn solver_task_claims() -> SolverTaskClaims {
    #[cfg(target_arch = "wasm32")]
    {
        SolverTaskClaims::Rayon
    }
    #[cfg(not(target_arch = "wasm32"))]
    match std::env::var("ZOPRO_SOLVE_TASK_CLAIMS").as_deref() {
        Ok("1") => SolverTaskClaims::Dynamic,
        Ok("seed") => SolverTaskClaims::Seeded,
        _ => SolverTaskClaims::Rayon,
    }
}

/// Visit the tasks in one dependency wave. Each task's writes are disjoint.
/// Prepared waves store the longest tasks first. Seeded claimants each take
/// one of those tasks before taking the longest available remaining task.
fn visit_solver_tasks(
    jobs: &[Vec<u32>],
    claims: SolverTaskClaims,
    run: impl Fn(&Vec<u32>) -> Result<(), SolveError> + Sync + Send,
) -> Result<(), SolveError> {
    use rayon::prelude::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    if matches!(claims, SolverTaskClaims::Rayon) || jobs.len() < 4 {
        return jobs.par_iter().try_for_each(run);
    }
    let (work, longest) = jobs.iter().fold((0usize, 1usize), |(sum, longest), job| {
        (sum.saturating_add(job.len()), longest.max(job.len()))
    });
    let workers = rayon::current_num_threads().min(jobs.len());
    let claimants = work.div_ceil(longest).saturating_mul(2).clamp(1, workers);
    let seeded = matches!(claims, SolverTaskClaims::Seeded);
    let next = AtomicUsize::new(if seeded { claimants } else { 0 });
    (0..claimants)
        .into_par_iter()
        .with_max_len(1)
        .try_for_each(|slot| {
            if seeded {
                run(&jobs[slot])?;
            }
            while let Some(job) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                run(job)?;
            }
            Ok(())
        })
}

/// Epochs of the parallel solve (ZOPRO_SOLVE_EPOCHS; 0 solves on one
/// thread).
fn solve_epochs() -> usize {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(epochs) = std::env::var("ZOPRO_SOLVE_EPOCHS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return epochs;
    }
    SOLVE_EPOCHS
}
/// Measured best: 64 in Chrome on an M5 Pro at four threads (8 -> 2 57 ->
/// 22 ms, 24 -> 2 163 -> 59), 16 natively, where a phone's little cores
/// hold up each epoch's last tasks (a Seeker at 64 solved 2 -> 2 in 71 ms
/// against 28 on one thread; at 16 in 17, 8 -> 2 93 -> 59, 24 -> 2 269 ->
/// 160).
const SOLVE_EPOCHS: usize = if cfg!(target_arch = "wasm32") { 64 } else { 16 };

/// The op before `op` that writes `wire`, if one does. `producer` holds the
/// last writer, and wires are written once.
fn producer_before(producer: &[u32], wire: usize, op: usize) -> Option<usize> {
    let p = producer[wire];
    (p != u32::MAX && (p as usize) < op).then_some(p as usize)
}

/// Why a witness did not solve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SolveError {
    /// The witness does not satisfy the circuit's constraint `constraint`.
    Unsatisfied { constraint: usize },
    /// The witness or a hint failed on the CPU before any GPU work ran.
    Witness(String),
    /// Anything else: a failed kernel or GPU compute error.
    Failed(String),
}

impl std::fmt::Display for SolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsatisfied { constraint } => {
                write!(f, "constraint #{constraint} is not satisfied")
            }
            Self::Witness(message) | Self::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SolveError {}

impl From<String> for SolveError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for SolveError {
    fn from(message: &str) -> Self {
        Self::Failed(message.to_owned())
    }
}

impl Plan {
    /// The plan's sizes in memory, for the trace build.
    #[allow(dead_code)]
    pub(crate) fn footprint(&self) -> String {
        use std::mem::size_of;
        let bytes = [
            (
                "indices",
                (self.a_indices.len() + self.b_indices.len()) * size_of::<u32>(),
            ),
            ("coefficients", self.coefficients.len() * size_of::<Fr>()),
            ("terms", self.terms.len() * size_of::<Term>()),
            ("sums owned", self.sums.owned_bytes().unwrap()),
            ("ops", self.ops.len() * size_of::<Op>()),
            ("inverse values", self.inverses.bytes()),
        ];
        let parts: Vec<String> = bytes
            .iter()
            .map(|(name, b)| format!("{name} {} MB", b >> 20))
            .collect();
        format!(
            "{} (terms {}, sums {}, ops {} of {} B, coefficients {})",
            parts.join(", "),
            self.terms.len(),
            self.sums.len(),
            self.ops.len(),
            size_of::<Op>(),
            self.coefficients.len()
        )
    }
}

pub(crate) struct Solution {
    pub(crate) w: Vec<Fr>,
    pub(crate) a: Vec<Fr>,
    pub(crate) b: Vec<Fr>,
    pub(crate) c: Vec<Fr>,
    pub(crate) commitments: Vec<G1Affine>,
    pub(crate) commitment_pok: G1Affine,
}

impl Plan {
    /// Gathers the K MSM scalars from `w`.
    pub(crate) fn k_scalars(&self, w: &[Fr]) -> Vec<Fr> {
        match &self.k_indices {
            None => w[self.n_public..].to_vec(),
            Some(indices) => indices.iter().map(|&i| w[i as usize]).collect(),
        }
    }

    /// True when this plan uses only legacy v2 image features (so `image()`
    /// writes the compact v2 layout with zero commitments and tables).
    fn is_v2_image(&self) -> bool {
        self.k_indices.is_none()
            && self.commitments.is_empty()
            && self.tables.is_empty()
            && self.ops.iter().all(|op| match op {
                Op::Constraint(_) => true,
                Op::Hint(h) => {
                    matches!(h.kind, HintKind::InvZero | HintKind::Bits) && h.inputs().len() == 1
                }
                Op::RowLookup(_) | Op::BatchInverse(_) | Op::Bsb22Commit(_) => false,
            })
    }
}

#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) struct LinearCTerm {
    pub row: usize,
    pub wire: usize,
    pub coefficient: Fr,
}
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) struct LinearC {
    pub n_wires: usize,
    pub n_public: usize,
    pub n_values: usize,
    pub terms: Vec<LinearCTerm>,
}

impl Plan {
    // Images from older builds may contain many copies of a fixed constant.
    // Preserve the first five special coefficients and rewrite every direct
    // coefficient reference; sum slots and wire identities do not change.
    fn compact_coefficients(&mut self) {
        let copy = if matches!(self.sums, super::Store::Mapped { .. }) {
            self.sums.len().checked_mul(core::mem::size_of::<Sum>())
        } else {
            Some(0)
        };
        let peak = self
            .coefficients
            .len()
            .checked_mul(256)
            .and_then(|bytes| bytes.checked_add(copy?));
        let reservation = crate::preparation::Reservation::acquire(self.n_constraints, peak);
        if reservation.is_none() || !crate::simd::cpu_option("ZOPRO_CPU_COMPACT_COEFFS") {
            return;
        }
        let mut ids: FxMap<Fr, u32> = FxMap::default();
        let mut values = Vec::with_capacity(self.coefficients.len().min(8192));
        let mut remap = Vec::with_capacity(self.coefficients.len());
        for &value in &self.coefficients {
            let index = *ids.entry(value).or_insert_with(|| {
                let index = values.len() as u32;
                values.push(value);
                index
            });
            remap.push(index);
        }
        if values.len() == self.coefficients.len() {
            return;
        }
        debug_assert_eq!(&values[..5], &self.coefficients[..5]);
        for term in &mut self.terms {
            term.coefficient = remap[term.coefficient()];
        }
        for sum in self.sums.make_mut() {
            sum.term.coefficient = remap[sum.term.coefficient()];
        }
        for op in &mut self.ops {
            if let Op::Constraint(step) = op {
                for expression in &mut step.expressions {
                    if let Expression::Constant(index) = expression {
                        *index = remap[*index as usize];
                    }
                }
                if let Some(assignment) = &mut step.assignment {
                    assignment.coefficient = remap[assignment.coefficient()];
                }
            }
        }
        self.coefficients = values;
    }

    // Header: version, wires, inputs (including ONE), public (including ONE),
    // constraints, hints, A index count, B index count; followed by both index
    // lists, constraint records [ID, len(L), len(R), len(O), (coefficient,
    // wire)...] and hint records [HINT_RECORD, kind, 1, len(input),
    // (coefficient, wire)..., first output, end of outputs]. Records arrive in
    // gnark's level order, while a constraint's ID selects the FFT row.
    pub(crate) fn new(program: &[u8], coefficients: &[u8]) -> Result<Self, &'static str> {
        if !program.len().is_multiple_of(4) {
            return Err("invalid solver encoding");
        }
        let words = program.as_chunks::<4>().0.iter().map(|v| u32::from_le_bytes(*v));
        Self::build(program.len(), words, coefficients)
    }

    /// From the program deflated, as a key file keeps it, inflated a block
    /// at a time rather than whole (80 MB at 16 -> 2): once to measure it,
    /// for the bounds `build` checks, then into the plan.
    pub(crate) fn from_deflated(program: &[u8], coefficients: &[u8]) -> Result<Self, &'static str> {
        let mut measured = Deflated::new(program);
        let mut len = 0;
        while let Some(block) = measured.block() {
            len += block;
        }
        if measured.failed || !len.is_multiple_of(4) {
            return Err("the key's program is damaged");
        }
        let mut words = Deflated::new(program);
        let plan = Self::build(len, std::iter::from_fn(|| words.word()), coefficients)?;
        if words.failed {
            return Err("the key's program is damaged");
        }
        Ok(plan)
    }

    /// The plan from the program's `len` bytes as `words`. Supports v2
    /// (existing non-commitment keys) and v3 (BSB22 commitments,
    /// BlueprintBatchInverse, deduplicated lookup tables, multi-input hints).
    fn build(
        len: usize,
        words: impl Iterator<Item = u32>,
        coefficients: &[u8],
    ) -> Result<Self, &'static str> {
        if !coefficients.len().is_multiple_of(32) {
            return Err("invalid solver encoding");
        }
        let program_len = len;
        let mut words = words.map(|v| v as usize);
        let mut read = || words.next().ok_or("truncated solver program");
        let version = read()?;
        if version != 2 && version != 3 {
            return Err("unsupported solver program version");
        }
        let n_wires = read()?;
        let n_inputs = read()?;
        let n_public = read()?;
        let n_constraints = read()?;
        let n_hints = read()?;
        let (n_batch_inverses, n_a, n_b, n_k, n_commitments, n_tables) = if version == 2 {
            (0, read()?, read()?, 0, 0, 0)
        } else {
            (read()?, read()?, read()?, read()?, read()?, read()?)
        };
        if n_public == 0
            || n_public > n_inputs
            || n_inputs > n_wires
            || n_constraints > program_len / 16
            || n_hints > program_len / 16
            || n_batch_inverses > program_len / 16
            || n_inputs > program_len / 4
            || n_commitments > program_len / 12
            || n_tables > program_len / 8
        {
            return Err("invalid solver dimensions");
        }
        if version == 2 && n_wires - n_inputs > n_constraints {
            return Err("invalid solver dimensions");
        }
        let read_sorted_indices = |read: &mut dyn FnMut() -> Result<usize, &'static str>,
                                   n: usize,
                                   min: usize|
         -> Result<Vec<u32>, &'static str> {
            if n > n_wires || n > program_len / 4 {
                return Err("invalid solver index count");
            }
            let mut out = Vec::with_capacity(n);
            for _ in 0..n {
                let index = read()?;
                if index < min
                    || index >= n_wires
                    || out
                        .last()
                        .is_some_and(|previous| *previous as usize >= index)
                {
                    return Err("invalid solver wire index");
                }
                out.push(index as u32);
            }
            Ok(out)
        };
        let a_indices = read_sorted_indices(&mut read, n_a, 0)?;
        let b_indices = read_sorted_indices(&mut read, n_b, 0)?;
        let k_indices = if version == 3 {
            Some(read_sorted_indices(&mut read, n_k, n_public)?)
        } else {
            None
        };

        let mut commitments = Vec::with_capacity(n_commitments);
        let mut excluded = if version == 3 {
            vec![false; n_wires]
        } else {
            Vec::new()
        };
        for _ in 0..n_commitments {
            let commitment_wire = read()?;
            if commitment_wire < n_public || commitment_wire >= n_wires || excluded[commitment_wire]
            {
                return Err("invalid commitment wire");
            }
            excluded[commitment_wire] = true;
            let n_pub = read()?;
            if n_pub > n_wires || n_pub > program_len / 4 {
                return Err("invalid public committed count");
            }
            let mut public_committed = Vec::with_capacity(n_pub);
            for _ in 0..n_pub {
                let w = read()?;
                if w == 0 || w >= n_wires {
                    return Err("invalid public committed wire");
                }
                public_committed.push(w as u32);
            }
            let n_priv = read()?;
            let private_committed = read_sorted_indices(&mut read, n_priv, n_public)?;
            for &w in &private_committed {
                if excluded[w as usize] {
                    return Err("duplicate committed wire");
                }
                excluded[w as usize] = true;
            }
            commitments.push(CommitmentPlan {
                commitment_wire: commitment_wire as u32,
                public_committed,
                private_committed,
            });
        }
        if let Some(k) = &k_indices {
            let mut k_seen = 0usize;
            for &w in k {
                if excluded[w as usize] {
                    return Err("K index overlaps committed wire");
                }
                excluded[w as usize] = true;
                k_seen += 1;
            }
            if k_seen != k.len() || excluded[n_public..].contains(&false) {
                return Err("K indices do not partition private wires");
            }
        }

        let mut coefficients = super::frs(coefficients);
        if coefficients.len() < 5
            || coefficients[..5] != [Fr::ZERO, Fr::ONE, Fr::from(2u64), -Fr::ONE, -Fr::from(2u64)]
            || coefficients.iter().any(|c| !c.is_reduced())
        {
            return Err("invalid solver coefficients");
        }
        let n_coefficients = coefficients.len();
        let compact_reservation = crate::preparation::Reservation::acquire(
            n_constraints,
            n_constraints
                .checked_mul(4)
                .and_then(|n| n.checked_add(n_coefficients))
                .and_then(|n| n.checked_mul(256)),
        );
        let compact =
            compact_reservation.is_some() && crate::simd::cpu_option("ZOPRO_CPU_COMPACT_COEFFS");
        let mut constant_ids: FxMap<Fr, u32> = FxMap::default();
        if compact {
            for (i, &value) in coefficients.iter().enumerate() {
                constant_ids.entry(value).or_insert(i as u32);
            }
        }
        let constant_index = |value: Fr,
                              original: Option<usize>,
                              coefficients: &mut Vec<Fr>,
                              ids: &mut FxMap<Fr, u32>|
         -> usize {
            if compact {
                *ids.entry(value).or_insert_with(|| {
                    let index = coefficients.len() as u32;
                    coefficients.push(value);
                    index
                }) as usize
            } else if let Some(index) = original {
                index
            } else if coefficients.last() == Some(&value) {
                coefficients.len() - 1
            } else {
                let index = coefficients.len();
                coefficients.push(value);
                index
            }
        };

        let mut terms = Vec::new();
        let mut hint_inputs = Vec::new();

        // Read deduplicated lookup tables (v3).
        let mut tables = Vec::with_capacity(n_tables);
        for _ in 0..n_tables {
            let nb_rows = read()?;
            let nb_cols = read()?;
            let total = nb_rows
                .checked_mul(nb_cols)
                .ok_or("lookup table overflow")?;
            if nb_rows == 0 || nb_cols == 0 || total > program_len / 4 {
                return Err("invalid lookup table dimensions");
            }
            let mut all_const = true;
            let mut const_vals = Vec::with_capacity(total);
            let mut exprs = Vec::with_capacity(total);
            let mut wire_set = HashSet::new();
            let mut dyn_wires = Vec::new();
            for _ in 0..total {
                let n_terms = read()?;
                let start = terms.len();
                let mut constant = Fr::ZERO;
                let mut constant_terms = 0usize;
                let mut original_constant = 0usize;
                for _ in 0..n_terms {
                    let coefficient = read()?;
                    let wire = read()?;
                    if coefficient >= n_coefficients || wire >= n_wires {
                        return Err("invalid lookup table term");
                    }
                    if wire == 0 {
                        constant += coefficients[coefficient];
                        constant_terms += 1;
                        original_constant = coefficient;
                    } else if coefficient != 0 {
                        all_const = false;
                        terms.push(Term::new(coefficient, wire));
                        if wire_set.insert(wire as u32) {
                            dyn_wires.push(wire as u32);
                        }
                    }
                }
                if all_const {
                    const_vals.push(constant);
                } else {
                    if constant != Fr::ZERO {
                        let index = constant_index(
                            constant,
                            (constant_terms == 1).then_some(original_constant),
                            &mut coefficients,
                            &mut constant_ids,
                        );
                        terms.push(Term::new(index, 0));
                    }
                    exprs.push(range32(start..terms.len()));
                }
            }
            if all_const {
                tables.push(LookupTable::Const {
                    nb_rows: nb_rows as u32,
                    nb_cols: nb_cols as u32,
                    values: const_vals,
                });
            } else {
                if exprs.len() < total {
                    let prefix_count = total - exprs.len();
                    let mut full_exprs = Vec::with_capacity(total);
                    for val in const_vals.into_iter().take(prefix_count) {
                        let start = terms.len();
                        if val != Fr::ZERO {
                            let index =
                                constant_index(val, None, &mut coefficients, &mut constant_ids);
                            terms.push(Term::new(index, 0));
                        }
                        full_exprs.push(range32(start..terms.len()));
                    }
                    full_exprs.extend(exprs);
                    exprs = full_exprs;
                }
                tables.push(LookupTable::Dynamic {
                    nb_rows: nb_rows as u32,
                    nb_cols: nb_cols as u32,
                    exprs,
                    wires: dyn_wires,
                });
            }
        }

        let mut solved = vec![false; n_wires];
        solved[..n_inputs].fill(true);
        let mut seen = vec![false; n_constraints];
        let mut seen_commit = vec![false; n_commitments];
        let mut sums = Vec::new();
        let mut prefixes: FxMap<(u32, u32, u32), u32> = FxMap::default();
        let mut inverses = Inverses::default();
        let total_ops = n_constraints
            .checked_add(n_hints)
            .and_then(|v| v.checked_add(n_batch_inverses))
            .ok_or("op count overflow")?;
        let mut ops = Vec::with_capacity(total_ops);
        for _ in 0..total_ops {
            let record = read()?;
            if record == HINT_RECORD {
                let kind_word = read()?;
                if version == 3 && kind_word == KIND_BSB22_COMMITMENT {
                    let idx = read()?;
                    let out_start = read()?;
                    let out_end = read()?;
                    if idx >= n_commitments || seen_commit[idx] {
                        return Err("duplicate or invalid commitment hint");
                    }
                    let c = &commitments[idx];
                    if out_start != c.commitment_wire as usize
                        || out_end != out_start + 1
                        || solved[out_start]
                    {
                        return Err("invalid commitment output wire");
                    }
                    for &w in c.public_committed.iter().chain(&c.private_committed) {
                        if !solved[w as usize] {
                            return Err("commitment reads unsolved wire");
                        }
                    }
                    seen_commit[idx] = true;
                    solved[out_start] = true;
                    ops.push(Op::Bsb22Commit(Bsb22Commit {
                        index: idx as u32,
                        output_wire: out_start as u32,
                    }));
                    continue;
                }
                if version == 3 && kind_word == KIND_ROW_LOOKUP {
                    let table_id = read()?;
                    let table = tables.get(table_id).ok_or("invalid lookup table id")?;
                    if let LookupTable::Dynamic { wires, .. } = table {
                        for &w in wires {
                            if !solved[w as usize] {
                                return Err("lookup table reads unsolved wire");
                            }
                        }
                    }
                    let start = terms.len();
                    let mut constant = Fr::ZERO;
                    let mut constant_terms = 0usize;
                    let mut original_constant = 0usize;
                    for _ in 0..read()? {
                        let coefficient = read()?;
                        let wire = read()?;
                        if coefficient >= n_coefficients || wire >= n_wires || !solved[wire] {
                            return Err("invalid lookup index term");
                        }
                        if wire == 0 {
                            constant += coefficients[coefficient];
                            constant_terms += 1;
                            original_constant = coefficient;
                        } else if coefficient != 0 {
                            terms.push(Term::new(coefficient, wire));
                        }
                    }
                    if constant != Fr::ZERO {
                        let index = constant_index(
                            constant,
                            (constant_terms == 1).then_some(original_constant),
                            &mut coefficients,
                            &mut constant_ids,
                        );
                        terms.push(Term::new(index, 0));
                    }
                    let outputs = read()?..read()?;
                    if outputs.len() != table.nb_cols()
                        || outputs.end > n_wires
                        || solved[outputs.clone()].contains(&true)
                    {
                        return Err("invalid lookup outputs");
                    }
                    solved[outputs.clone()].fill(true);
                    ops.push(Op::RowLookup(RowLookup {
                        table: table_id as u32,
                        index: range32(start..terms.len()),
                        outputs: range32(outputs),
                    }));
                    continue;
                }

                let kind = HintKind::from_u32(kind_word as u32).ok_or("unsupported hint")?;
                if version == 2 && !matches!(kind, HintKind::InvZero | HintKind::Bits) {
                    return Err("unsupported hint");
                }
                let n_in = read()?;
                if version == 2 && n_in != 1 {
                    return Err("hint takes one input");
                }
                if n_in > program_len / 4 {
                    return Err("invalid hint input count");
                }
                let inputs_start = hint_inputs.len();
                for _ in 0..n_in {
                    let start = terms.len();
                    let mut constant = Fr::ZERO;
                    let mut constant_terms = 0usize;
                    let mut original_constant = 0usize;
                    for _ in 0..read()? {
                        let coefficient = read()?;
                        let wire = read()?;
                        if coefficient >= n_coefficients || wire >= n_wires || !solved[wire] {
                            return Err("invalid hint input");
                        }
                        if wire == 0 {
                            constant += coefficients[coefficient];
                            constant_terms += 1;
                            original_constant = coefficient;
                        } else if coefficient != 0 {
                            terms.push(Term::new(coefficient, wire));
                        }
                    }
                    if constant != Fr::ZERO {
                        let index = constant_index(
                            constant,
                            (constant_terms == 1).then_some(original_constant),
                            &mut coefficients,
                            &mut constant_ids,
                        );
                        terms.push(Term::new(index, 0));
                    }
                    hint_inputs.push(range32(start..terms.len()));
                }
                let outputs = read()?..read()?;
                if outputs.is_empty()
                    || outputs.end > n_wires
                    || solved[outputs.clone()].contains(&true)
                    || (matches!(kind, HintKind::InvZero) && outputs.len() != 1)
                    || (matches!(kind, HintKind::Bits) && outputs.len() > 256)
                {
                    return Err("invalid hint outputs");
                }
                solved[outputs.clone()].fill(true);
                ops.push(Op::Hint(Hint {
                    kind,
                    inputs: range32(inputs_start..hint_inputs.len()),
                    outputs: range32(outputs),
                }));
                continue;
            }
            if version == 3 && record == BATCH_INVERSE_RECORD {
                let n = read()?;
                if n == 0 || n > program_len / 4 {
                    return Err("invalid batch inverse count");
                }
                let inputs_start = hint_inputs.len();
                for _ in 0..n {
                    let start = terms.len();
                    let mut constant = Fr::ZERO;
                    let mut constant_terms = 0usize;
                    let mut original_constant = 0usize;
                    for _ in 0..read()? {
                        let coefficient = read()?;
                        let wire = read()?;
                        if coefficient >= n_coefficients || wire >= n_wires || !solved[wire] {
                            return Err("invalid batch inverse input");
                        }
                        if wire == 0 {
                            constant += coefficients[coefficient];
                            constant_terms += 1;
                            original_constant = coefficient;
                        } else if coefficient != 0 {
                            terms.push(Term::new(coefficient, wire));
                        }
                    }
                    if constant != Fr::ZERO {
                        let index = constant_index(
                            constant,
                            (constant_terms == 1).then_some(original_constant),
                            &mut coefficients,
                            &mut constant_ids,
                        );
                        terms.push(Term::new(index, 0));
                    }
                    hint_inputs.push(range32(start..terms.len()));
                }
                let outputs = read()?..read()?;
                if outputs.len() != n
                    || outputs.end > n_wires
                    || solved[outputs.clone()].contains(&true)
                {
                    return Err("invalid batch inverse outputs");
                }
                solved[outputs.clone()].fill(true);
                ops.push(Op::BatchInverse(BatchInverse {
                    inputs: range32(inputs_start..hint_inputs.len()),
                    outputs: range32(outputs),
                }));
                continue;
            }
            let constraint = record;
            if constraint >= n_constraints || seen[constraint] {
                return Err("duplicate or out-of-range constraint");
            }
            seen[constraint] = true;
            let lengths = [read()?, read()?, read()?];
            let sum_start = sums.len();
            let mut expressions = [Expression::Zero, Expression::Zero, Expression::Zero];
            let mut assignment = None;
            for (side, len) in lengths.into_iter().enumerate() {
                let start = terms.len();
                let mut constant = Fr::ZERO;
                let mut constant_terms = 0usize;
                let mut original_constant = 0usize;
                for _ in 0..len {
                    let coefficient = read()?;
                    let wire = read()?;
                    if coefficient >= n_coefficients || wire >= n_wires {
                        return Err("invalid solver term");
                    }
                    if solved[wire] {
                        if wire == 0 {
                            constant += coefficients[coefficient];
                            constant_terms += 1;
                            original_constant = coefficient;
                        } else if coefficient != 0 {
                            terms.push(Term::new(coefficient, wire));
                        }
                    } else {
                        if assignment.is_some() {
                            return Err("constraint has multiple unsolved terms");
                        }
                        let inverse = match coefficient {
                            1 => Fr::ONE,
                            3 => -Fr::ONE,
                            _ => coefficients[coefficient]
                                .inverse()
                                .ok_or("unsolved term has zero coefficient")?,
                        };
                        assignment = Some(Assignment {
                            side: side as u8,
                            wire: wire as u32,
                            inverse: inverses.insert(inverse)?,
                            coefficient: coefficient as u32,
                        });
                    }
                }
                if constant != Fr::ZERO {
                    let index = constant_index(
                        constant, (constant_terms == 1).then_some(original_constant),
                        &mut coefficients, &mut constant_ids,
                    );
                    terms.push(Term::new(index, 0));
                }
                expressions[side] = match &terms[start..] {
                    [] => Expression::Zero,
                    [term] if term.wire() == 0 => Expression::Constant(term.coefficient),
                    [term] if term.coefficient() == 1 => Expression::Wire(term.wire),
                    [_] => Expression::Term(start as u32),
                    _ if terms.len() - start <= 2 => {
                        Expression::Sum(start as u32, terms.len() as u32)
                    }
                    _ => {
                        // Immutable wires let later expressions reuse sums from
                        // earlier constraints. Intern prefixes so long common
                        // linear expressions are evaluated only once per proof.
                        // Every new sum is scheduled at its first use, after
                        // all of its circuit wires have been solved.
                        let mut previous = u32::MAX;
                        for term in &terms[start..] {
                            if n_wires + sums.len() >= CHAIN as usize {
                                return Err("a solver program with too many sums");
                            }
                            previous = *prefixes
                                .entry((previous, term.coefficient, term.wire))
                                .or_insert_with(|| {
                                    let id = (n_wires + sums.len()) as u32;
                                    sums.push(Sum {
                                        previous,
                                        term: *term,
                                    });
                                    id
                                });
                        }
                        // The DAG owns its terms; repeated source expressions
                        // need not occupy the prepared key's memory.
                        terms.truncate(start);
                        Expression::Wire(previous)
                    }
                };
            }
            if let Some(assignment) = &assignment {
                solved[assignment.wire()] = true;
            }
            ops.push(Op::Constraint(Step {
                constraint: constraint as u32,
                sums: range32(sum_start..sums.len()),
                first_slot: 0,
                expressions,
                assignment,
            }));
        }
        if words.next().is_some()
            || solved.contains(&false)
            || seen.contains(&false)
            || seen_commit.contains(&false)
        {
            return Err("incomplete solver program");
        }
        drop(prefixes);
        let n_slots = assign_slots(n_wires, &mut sums, &mut ops);
        let mut plan = Self {
            n_wires,
            n_inputs,
            n_public,
            a_indices,
            b_indices,
            k_indices,
            commitments,
            tables,
            coefficients,
            inverses,
            terms,
            hint_inputs,
            sums: crate::Store::Owned(sums),
            n_slots,
            n_constraints,
            ops,
            fuse_sums: fused_sums_mode(),
            schedule: std::sync::OnceLock::new(),
            #[cfg(zopro_resource_schedule)]
            b2_origins: std::sync::OnceLock::new(),
            definite: std::sync::OnceLock::new(),
        };
        plan.compact_coefficients();
        Ok(plan)
    }

    // The plan as an image: v2 for legacy non-commitment plans (preserving
    // the exact byte offsets of existing images), v3 for plans with
    // commitments, lookup tables, BatchInverse or extended hints.
    pub(crate) fn image(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            usize::try_from(self.image_len()).expect("solver image fits address space"),
        );
        self.write_image(&mut out)
            .expect("a valid solver image fits its encoding");
        out
    }

    pub(crate) fn image_len(&self) -> u64 {
        let ops_bytes: u64 = self
            .ops
            .iter()
            .map(|op| match op {
                Op::Constraint(step) => {
                    if step.assignment.is_some() {
                        104u64
                    } else {
                        60
                    }
                }
                Op::Hint(_) | Op::RowLookup(_) => 24,
                Op::BatchInverse(_) => 20,
                Op::Bsb22Commit(_) => 12,
            })
            .sum();
        if self.is_v2_image() {
            return 52
                + 4 * (self.a_indices.len() as u64 + self.b_indices.len() as u64)
                + 32 * self.coefficients.len() as u64
                + 8 * self.terms.len() as u64
                + 12 * self.sums.len() as u64
                + ops_bytes;
        }
        let k_len = self.k_indices.as_ref().map_or(0, Vec::len) as u64;
        let commitments_bytes: u64 = self
            .commitments
            .iter()
            .map(|c| 12 + 4 * (c.public_committed.len() as u64 + c.private_committed.len() as u64))
            .sum();
        let tables_bytes: u64 = self
            .tables
            .iter()
            .map(|t| match t {
                LookupTable::Const { values, .. } => 12 + 32 * values.len() as u64,
                LookupTable::Dynamic { exprs, wires, .. } => {
                    12 + 8 * exprs.len() as u64 + 4 + 4 * wires.len() as u64
                }
            })
            .sum();
        72 + 4 * (self.a_indices.len() as u64 + self.b_indices.len() as u64 + k_len)
            + commitments_bytes
            + tables_bytes
            + 32 * self.coefficients.len() as u64
            + 8 * self.terms.len() as u64
            + 8 * self.hint_inputs.len() as u64
            + 12 * self.sums.len() as u64
            + ops_bytes
    }

    pub(crate) fn write_image(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        fn word(out: &mut impl std::io::Write, value: usize) -> std::io::Result<()> {
            let value = u32::try_from(value).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "solver index exceeds u32")
            })?;
            out.write_all(&value.to_le_bytes())
        }
        fn field(out: &mut impl std::io::Write, value: &Fr) -> std::io::Result<()> {
            for word in value.0 {
                out.write_all(&word.to_le_bytes())?;
            }
            Ok(())
        }
        let v2 = self.is_v2_image();
        if v2 {
            for v in [
                IMAGE_MAGIC,
                IMAGE_VERSION,
                self.n_wires,
                self.n_inputs,
                self.n_public,
                self.n_constraints,
                self.a_indices.len(),
                self.b_indices.len(),
                self.coefficients.len(),
                self.terms.len(),
                self.sums.len(),
                self.n_slots,
                self.ops.len(),
            ] {
                word(out, v)?;
            }
            for v in self.a_indices.iter().chain(&self.b_indices) {
                word(out, *v as usize)?;
            }
        } else {
            let has_k = usize::from(self.k_indices.is_some());
            let k_len = self.k_indices.as_ref().map_or(0, Vec::len);
            for v in [
                IMAGE_MAGIC,
                IMAGE_VERSION_V3,
                self.n_wires,
                self.n_inputs,
                self.n_public,
                self.n_constraints,
                self.a_indices.len(),
                self.b_indices.len(),
                has_k,
                k_len,
                self.commitments.len(),
                self.tables.len(),
                self.coefficients.len(),
                self.terms.len(),
                self.hint_inputs.len(),
                self.sums.len(),
                self.n_slots,
                self.ops.len(),
            ] {
                word(out, v)?;
            }
            for v in self.a_indices.iter().chain(&self.b_indices) {
                word(out, *v as usize)?;
            }
            if let Some(k) = &self.k_indices {
                for &v in k {
                    word(out, v as usize)?;
                }
            }
            for c in &self.commitments {
                word(out, c.commitment_wire as usize)?;
                word(out, c.public_committed.len())?;
                for &w in &c.public_committed {
                    word(out, w as usize)?;
                }
                word(out, c.private_committed.len())?;
                for &w in &c.private_committed {
                    word(out, w as usize)?;
                }
            }
            for table in &self.tables {
                match table {
                    LookupTable::Const {
                        nb_rows,
                        nb_cols,
                        values,
                    } => {
                        word(out, 0)?;
                        word(out, *nb_rows as usize)?;
                        word(out, *nb_cols as usize)?;
                        for v in values {
                            field(out, v)?;
                        }
                    }
                    LookupTable::Dynamic {
                        nb_rows,
                        nb_cols,
                        exprs,
                        wires,
                    } => {
                        word(out, 1)?;
                        word(out, *nb_rows as usize)?;
                        word(out, *nb_cols as usize)?;
                        for &(start, end) in exprs {
                            word(out, start as usize)?;
                            word(out, end as usize)?;
                        }
                        word(out, wires.len())?;
                        for &w in wires {
                            word(out, w as usize)?;
                        }
                    }
                }
            }
        }
        for v in &self.coefficients {
            field(out, v)?;
        }
        for term in &self.terms {
            word(out, term.coefficient())?;
            word(out, term.wire())?;
        }
        if !v2 {
            for &(start, end) in &self.hint_inputs {
                word(out, start as usize)?;
                word(out, end as usize)?;
            }
        }
        for sum in self.sums.iter() {
            word(out, sum.previous as usize)?;
            word(out, sum.term.coefficient())?;
            word(out, sum.term.wire())?;
        }
        for op in &self.ops {
            match op {
                Op::Hint(hint) => {
                    let (a, b) = if v2 {
                        let range = range_of(self.hint_inputs[hint.inputs().start]);
                        (range.start, range.end)
                    } else {
                        (hint.inputs().start, hint.inputs().end)
                    };
                    for v in [
                        1,
                        hint.kind as usize,
                        a,
                        b,
                        hint.outputs().start,
                        hint.outputs().end,
                    ] {
                        word(out, v)?;
                    }
                }
                Op::RowLookup(rl) => {
                    for v in [
                        2,
                        rl.table as usize,
                        rl.index().start,
                        rl.index().end,
                        rl.outputs().start,
                        rl.outputs().end,
                    ] {
                        word(out, v)?;
                    }
                }
                Op::BatchInverse(bi) => {
                    for v in [
                        3,
                        bi.inputs().start,
                        bi.inputs().end,
                        bi.outputs().start,
                        bi.outputs().end,
                    ] {
                        word(out, v)?;
                    }
                }
                Op::Bsb22Commit(c) => {
                    for v in [4, c.index as usize, c.output_wire as usize] {
                        word(out, v)?;
                    }
                }
                Op::Constraint(step) => {
                    let sums = step.sums();
                    for v in [0, step.constraint(), sums.start, sums.end, step.first_slot()] {
                        word(out, v)?;
                    }
                    for expression in &step.expressions {
                        let (tag, a, b) = match expression {
                            Expression::Zero => (0, 0, 0),
                            Expression::Wire(v) => (1, *v as usize, 0),
                            Expression::Constant(v) => (2, *v as usize, 0),
                            Expression::Term(v) => (3, *v as usize, 0),
                            Expression::Sum(start, end) => (4, *start as usize, *end as usize),
                        };
                        for v in [tag, a, b] {
                            word(out, v)?;
                        }
                    }
                    match &step.assignment {
                        None => word(out, 0)?,
                        Some(assignment) => {
                            for v in [
                                1,
                                assignment.side(),
                                assignment.wire(),
                                assignment.coefficient(),
                            ] {
                                word(out, v)?;
                            }
                            field(out, &self.inverses.get(assignment.inverse))?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    // A plan from `image`, with every index bounded by its list, so that a
    // damaged image is an error rather than a fault while solving. Supports
    // both v2 and v3 solver images and maps `sums` zero-copy when aligned.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn from_image(image: &[u8]) -> Result<Self, &'static str> {
        Self::from_image_with_owner(image, None)
    }

    pub(crate) fn from_image_with_owner(
        image: &[u8],
        owner: Option<&super::Image>,
    ) -> Result<Self, &'static str> {
        let mut r = Reader { image, at: 0 };
        if r.word()? != IMAGE_MAGIC {
            return Err("unsupported solver image");
        }
        let version = r.word()?;
        if version != IMAGE_VERSION && version != IMAGE_VERSION_V3 {
            return Err("unsupported solver image");
        }
        let (
            n_wires,
            n_inputs,
            n_public,
            n_constraints,
            n_a,
            n_b,
            has_k,
            n_k,
            n_commitments,
            n_tables,
            n_coefficients,
            n_terms,
            n_hint_inputs,
            n_sums,
            n_slots,
            n_ops,
        ) = if version == IMAGE_VERSION {
            let [
                n_wires,
                n_inputs,
                n_public,
                n_constraints,
                n_a,
                n_b,
                n_coefficients,
                n_terms,
                n_sums,
                n_slots,
                n_ops,
            ] = r.words::<11>()?;
            (
                n_wires,
                n_inputs,
                n_public,
                n_constraints,
                n_a,
                n_b,
                0,
                0,
                0,
                0,
                n_coefficients,
                n_terms,
                0,
                n_sums,
                n_slots,
                n_ops,
            )
        } else {
            let [
                n_wires,
                n_inputs,
                n_public,
                n_constraints,
                n_a,
                n_b,
                has_k,
                n_k,
                n_commitments,
                n_tables,
                n_coefficients,
                n_terms,
                n_hint_inputs,
                n_sums,
                n_slots,
                n_ops,
            ] = r.words::<16>()?;
            (
                n_wires,
                n_inputs,
                n_public,
                n_constraints,
                n_a,
                n_b,
                has_k,
                n_k,
                n_commitments,
                n_tables,
                n_coefficients,
                n_terms,
                n_hint_inputs,
                n_sums,
                n_slots,
                n_ops,
            )
        };
        let needed = 4 * (n_a as u64 + n_b as u64 + n_k as u64)
            + 32 * n_coefficients as u64
            + 8 * n_terms as u64
            + 8 * n_hint_inputs as u64
            + 12 * n_sums as u64
            + 12 * n_ops as u64;
        if n_public == 0
            || n_public > n_inputs
            || n_inputs > n_wires
            || has_k > 1
            || (has_k == 0 && n_k != 0)
            || n_slots > n_sums
            || n_wires + n_slots >= CHAIN as usize
            || needed > (image.len() - r.at) as u64
        {
            return Err(DAMAGED_IMAGE);
        }
        let indices = |r: &mut Reader, n: usize, min: usize| -> Result<Vec<u32>, &'static str> {
            let mut out = Vec::with_capacity(n);
            for _ in 0..n {
                let index = r.word()?;
                if index < min
                    || index >= n_wires
                    || out
                        .last()
                        .is_some_and(|previous| *previous as usize >= index)
                {
                    return Err(DAMAGED_IMAGE);
                }
                out.push(index as u32);
            }
            Ok(out)
        };
        let a_indices = indices(&mut r, n_a, 0)?;
        let b_indices = indices(&mut r, n_b, 0)?;
        let k_indices = if has_k == 1 {
            Some(indices(&mut r, n_k, n_public)?)
        } else {
            None
        };

        let mut commitments = Vec::with_capacity(n_commitments);
        for _ in 0..n_commitments {
            let commitment_wire = r.word()?;
            if commitment_wire < n_public || commitment_wire >= n_wires {
                return Err(DAMAGED_IMAGE);
            }
            let n_pub = r.word()?;
            if (n_pub as u64) * 4 > (image.len() - r.at) as u64 {
                return Err(DAMAGED_IMAGE);
            }
            let mut public_committed = Vec::with_capacity(n_pub);
            for _ in 0..n_pub {
                let w = r.word()?;
                if w == 0 || w >= n_wires {
                    return Err(DAMAGED_IMAGE);
                }
                public_committed.push(w as u32);
            }
            let n_priv = r.word()?;
            if (n_priv as u64) * 4 > (image.len() - r.at) as u64 {
                return Err(DAMAGED_IMAGE);
            }
            let private_committed = indices(&mut r, n_priv, n_public)?;
            commitments.push(CommitmentPlan {
                commitment_wire: commitment_wire as u32,
                public_committed,
                private_committed,
            });
        }

        let range = |start: usize, end: usize, len: usize| {
            if start <= end && end <= len {
                Ok(start..end)
            } else {
                Err(DAMAGED_IMAGE)
            }
        };

        let mut tables = Vec::with_capacity(n_tables);
        for _ in 0..n_tables {
            let [kind, nb_rows, nb_cols] = r.words::<3>()?;
            let total = nb_rows.checked_mul(nb_cols).ok_or(DAMAGED_IMAGE)?;
            if nb_rows == 0 || nb_cols == 0 {
                return Err(DAMAGED_IMAGE);
            }
            match kind {
                0 => {
                    let values = super::frs(r.bytes(total.checked_mul(32).ok_or(DAMAGED_IMAGE)?)?);
                    if values.iter().any(|v| !v.is_reduced()) {
                        return Err(DAMAGED_IMAGE);
                    }
                    tables.push(LookupTable::Const {
                        nb_rows: nb_rows as u32,
                        nb_cols: nb_cols as u32,
                        values,
                    });
                }
                1 => {
                    if (total as u64) * 8 > (image.len() - r.at) as u64 {
                        return Err(DAMAGED_IMAGE);
                    }
                    let mut exprs = Vec::with_capacity(total);
                    for _ in 0..total {
                        let [s, e] = r.words::<2>()?;
                        exprs.push(range32(range(s, e, n_terms)?));
                    }
                    let n_dw = r.word()?;
                    if (n_dw as u64) * 4 > (image.len() - r.at) as u64 {
                        return Err(DAMAGED_IMAGE);
                    }
                    let mut wires = Vec::with_capacity(n_dw);
                    for _ in 0..n_dw {
                        let w = r.word()?;
                        if w >= n_wires {
                            return Err(DAMAGED_IMAGE);
                        }
                        wires.push(w as u32);
                    }
                    tables.push(LookupTable::Dynamic {
                        nb_rows: nb_rows as u32,
                        nb_cols: nb_cols as u32,
                        exprs,
                        wires,
                    });
                }
                _ => return Err(DAMAGED_IMAGE),
            }
        }

        let coefficients = super::frs(r.bytes(32 * n_coefficients)?);
        if coefficients.len() < 5
            || coefficients[..5] != [Fr::ZERO, Fr::ONE, Fr::from(2u64), -Fr::ONE, -Fr::from(2u64)]
            || coefficients.iter().any(|c| !c.is_reduced())
        {
            return Err(DAMAGED_IMAGE);
        }
        let term = |r: &mut Reader| -> Result<Term, &'static str> {
            let [coefficient, wire] = r.words::<2>()?;
            if coefficient >= n_coefficients || wire >= n_wires {
                return Err(DAMAGED_IMAGE);
            }
            Ok(Term::new(coefficient, wire))
        };
        let mut terms = Vec::with_capacity(n_terms);
        for _ in 0..n_terms {
            terms.push(term(&mut r)?);
        }
        let mut hint_inputs = Vec::with_capacity(n_hint_inputs);
        for _ in 0..n_hint_inputs {
            let [s, e] = r.words::<2>()?;
            hint_inputs.push(range32(range(s, e, n_terms)?));
        }
        let mapped_sums = owner.and_then(|owner| {
            let bytes = (**owner).as_ref();
            let offset = (image.as_ptr() as usize).checked_sub(bytes.as_ptr() as usize)?;
            if offset.checked_add(image.len())? > bytes.len() {
                return None;
            }
            super::Store::<Sum>::mapped(owner, offset.checked_add(r.at)?, n_sums.checked_mul(12)?)
                .ok()
        });
        let mut sums = Vec::with_capacity(if mapped_sums.is_some() { 0 } else { n_sums });
        let mut stored = 0;
        for _ in 0..n_sums {
            let previous = r.word()? as u32;
            let filled = n_wires..n_wires + stored;
            match previous & !STORED {
                NONE | CHAIN => {}
                slot if filled.contains(&(slot as usize)) => {}
                _ => return Err(DAMAGED_IMAGE),
            }
            stored += (previous & STORED != 0) as usize;
            let sum = Sum {
                previous,
                term: term(&mut r)?,
            };
            if mapped_sums.is_none() {
                sums.push(sum);
            }
        }
        if stored != n_slots {
            return Err(DAMAGED_IMAGE);
        }
        let sums = mapped_sums.unwrap_or(super::Store::Owned(sums));
        let mut inverses = Inverses::default();
        let mut seen_commit = vec![false; n_commitments];
        let mut ops = Vec::with_capacity(n_ops);
        for _ in 0..n_ops {
            match r.word()? {
                0 => {
                    let [constraint, sums_start, sums_end, first_slot] = r.words::<4>()?;
                    if constraint >= n_constraints {
                        return Err(DAMAGED_IMAGE);
                    }
                    let step_sums = range(sums_start, sums_end, n_sums)?;
                    let step_stored = sums[step_sums.clone()]
                        .iter()
                        .filter(|s| s.stored())
                        .count();
                    if first_slot + step_stored > n_slots {
                        return Err(DAMAGED_IMAGE);
                    }
                    let mut expressions = [Expression::Zero, Expression::Zero, Expression::Zero];
                    for expression in &mut expressions {
                        let [tag, a, b] = r.words::<3>()?;
                        *expression = match tag {
                            0 => Expression::Zero,
                            1 if a < n_wires + n_slots => Expression::Wire(a as u32),
                            2 if a < n_coefficients => Expression::Constant(a as u32),
                            3 if a < n_terms => Expression::Term(a as u32),
                            4 => {
                                let (start, end) = range32(range(a, b, n_terms)?);
                                Expression::Sum(start, end)
                            }
                            _ => return Err(DAMAGED_IMAGE),
                        };
                    }
                    let assignment = match r.word()? {
                        0 => None,
                        1 => {
                            let [side, wire, coefficient] = r.words::<3>()?;
                            let inverse = super::frs(r.bytes(32)?)[0];
                            if side > 2
                                || wire >= n_wires
                                || coefficient >= n_coefficients
                                || !inverse.is_reduced()
                            {
                                return Err(DAMAGED_IMAGE);
                            }
                            Some(Assignment {
                                side: side as u8,
                                wire: wire as u32,
                                inverse: inverses.insert(inverse)?,
                                coefficient: coefficient as u32,
                            })
                        }
                        _ => return Err(DAMAGED_IMAGE),
                    };
                    ops.push(Op::Constraint(Step {
                        constraint: constraint as u32,
                        sums: range32(step_sums),
                        first_slot: first_slot as u32,
                        expressions,
                        assignment,
                    }));
                }
                1 => {
                    let [kind, a, b, outputs_start, outputs_end] = r.words::<5>()?;
                    let kind = HintKind::from_u32(kind as u32).ok_or(DAMAGED_IMAGE)?;
                    let outputs = range(outputs_start, outputs_end, n_wires)?;
                    let inputs = if version == IMAGE_VERSION {
                        if !matches!(kind, HintKind::InvZero | HintKind::Bits) {
                            return Err(DAMAGED_IMAGE);
                        }
                        let expr = range32(range(a, b, n_terms)?);
                        let at = hint_inputs.len();
                        hint_inputs.push(expr);
                        range32(at..at + 1)
                    } else {
                        range32(range(a, b, n_hint_inputs)?)
                    };
                    if outputs.is_empty()
                        || (matches!(kind, HintKind::InvZero) && outputs.len() != 1)
                        || (matches!(kind, HintKind::Bits) && outputs.len() > 256)
                    {
                        return Err(DAMAGED_IMAGE);
                    }
                    ops.push(Op::Hint(Hint {
                        kind,
                        inputs,
                        outputs: range32(outputs),
                    }));
                }
                2 if version == IMAGE_VERSION_V3 => {
                    let [table, idx_start, idx_end, out_start, out_end] = r.words::<5>()?;
                    let t = tables.get(table).ok_or(DAMAGED_IMAGE)?;
                    let index = range(idx_start, idx_end, n_terms)?;
                    let outputs = range(out_start, out_end, n_wires)?;
                    if outputs.len() != t.nb_cols() {
                        return Err(DAMAGED_IMAGE);
                    }
                    ops.push(Op::RowLookup(RowLookup {
                        table: table as u32,
                        index: range32(index),
                        outputs: range32(outputs),
                    }));
                }
                3 if version == IMAGE_VERSION_V3 => {
                    let [in_start, in_end, out_start, out_end] = r.words::<4>()?;
                    let inputs = range(in_start, in_end, n_hint_inputs)?;
                    let outputs = range(out_start, out_end, n_wires)?;
                    if inputs.is_empty() || inputs.len() != outputs.len() {
                        return Err(DAMAGED_IMAGE);
                    }
                    ops.push(Op::BatchInverse(BatchInverse {
                        inputs: range32(inputs),
                        outputs: range32(outputs),
                    }));
                }
                4 if version == IMAGE_VERSION_V3 => {
                    let [index, output_wire] = r.words::<2>()?;
                    if index >= n_commitments
                        || seen_commit[index]
                        || output_wire != commitments[index].commitment_wire as usize
                    {
                        return Err(DAMAGED_IMAGE);
                    }
                    seen_commit[index] = true;
                    ops.push(Op::Bsb22Commit(Bsb22Commit {
                        index: index as u32,
                        output_wire: output_wire as u32,
                    }));
                }
                _ => return Err(DAMAGED_IMAGE),
            }
        }
        if r.at != image.len() || seen_commit.contains(&false) {
            return Err(DAMAGED_IMAGE);
        }
        let mut plan = Self {
            n_wires,
            n_inputs,
            n_public,
            a_indices,
            b_indices,
            k_indices,
            commitments,
            tables,
            coefficients,
            inverses,
            terms,
            hint_inputs,
            sums,
            n_slots,
            n_constraints,
            ops,
            fuse_sums: fused_sums_mode(),
            schedule: std::sync::OnceLock::new(),
            #[cfg(zopro_resource_schedule)]
            b2_origins: std::sync::OnceLock::new(),
            definite: std::sync::OnceLock::new(),
        };
        plan.compact_coefficients();
        Ok(plan)
    }

    pub(crate) fn matches(
        &self,
        a: usize,
        b: usize,
        k: usize,
        domain: usize,
        commitment_lens: &[usize],
    ) -> bool {
        let expected_k = match &self.k_indices {
            None => self.n_wires - self.n_public,
            Some(indices) => indices.len(),
        };
        self.a_indices.len() == a
            && self.b_indices.len() == b
            && expected_k == k
            && self.n_constraints <= domain
            && self.commitments.len() == commitment_lens.len()
            && self
                .commitments
                .iter()
                .zip(commitment_lens)
                .all(|(c, &len)| c.private_committed.len() == len)
    }

    #[cfg(test)]
    pub(crate) fn solve(&self, witness: &[Fr]) -> Result<Solution, SolveError> {
        self.solve_in(witness, self.n_constraints, &[])
    }

    /// `solve`, with room in a, b and c for `domain` elements: the quotient
    /// pads them to the domain in place rather than reallocating them.
    pub(crate) fn solve_in(
        &self,
        witness: &[Fr],
        domain: usize,
        commitment_keys: &[CommitmentKey],
    ) -> Result<Solution, SolveError> {
        self.solve_with_pool(witness, domain, &[], true, None, commitment_keys)
    }

    #[allow(dead_code)]
    pub(crate) fn solve_in_with_slots(
        &self,
        witness: &[Fr],
        domain: usize,
        slots: &[usize],
        materialize_c: bool,
    ) -> Result<Solution, SolveError> {
        self.solve_with_pool(witness, domain, slots, materialize_c, None, &[])
    }

    pub(crate) fn solve_with_pool(
        &self,
        witness: &[Fr],
        domain: usize,
        slots: &[usize],
        materialize_c: bool,
        pool: Option<&rayon::ThreadPool>,
        commitment_keys: &[CommitmentKey],
    ) -> Result<Solution, SolveError> {
        self.solve_with_storage(witness, domain, slots, materialize_c, pool, None, commitment_keys)
    }

    #[cfg(gpu)]
    pub(crate) fn solve_with_metal_rows(
        &self,
        witness: &[Fr],
        domain: usize,
        slots: &[usize],
        materialize_c: bool,
        rows: [&mut [core::mem::MaybeUninit<Fr>]; 3],
        commitment_keys: &[CommitmentKey],
    ) -> Result<Solution, SolveError> {
        let c_valid = rows[2].len() == domain || (!materialize_c && rows[2].is_empty());
        let ab_valid = rows[0].len() == rows[1].len()
            && (rows[0].len() == domain || rows[0].len() == self.n_constraints);
        if domain < self.n_constraints || !ab_valid || !c_valid {
            return Err("invalid Metal evaluation workspace".into());
        }
        self.solve_with_storage(
            witness,
            domain,
            slots,
            materialize_c,
            None,
            Some(rows),
            commitment_keys,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn solve_with_storage(
        &self,
        witness: &[Fr],
        domain: usize,
        slots: &[usize],
        materialize_c: bool,
        pool: Option<&rayon::ThreadPool>,
        mut rows: Option<[&mut [core::mem::MaybeUninit<Fr>]; 3]>,
        commitment_keys: &[CommitmentKey],
    ) -> Result<Solution, SolveError> {
        if witness.len() != self.n_inputs - 1 {
            return Err(SolveError::Witness("invalid witness size".into()));
        }
        if commitment_keys.len() != self.commitments.len() {
            return Err(SolveError::Failed("commitment key count mismatch".into()));
        }
        let started = crate::time::Instant::now();
        let uninitialized =
            self.use_uninitialized() && *self.definite.get_or_init(|| self.definitely_writes_all());
        let row = || {
            if uninitialized {
                Vec::with_capacity(domain.max(self.n_constraints))
            } else {
                crate::zero_frs(self.n_constraints, domain)
            }
        };
        let (mut w, (mut a, (mut b, mut c))) = rayon::join(
            || {
                if uninitialized {
                    Vec::with_capacity(self.n_wires + self.n_slots)
                } else {
                    crate::zero_frs(self.n_wires + self.n_slots, 0)
                }
            },
            || {
                if let Some([a, b, c]) = rows.as_mut() {
                    let from = if uninitialized { self.n_constraints } else { 0 };
                    let zero = core::mem::MaybeUninit::new(Fr::ZERO);
                    rayon::join(
                        || a[from..].fill(zero),
                        || rayon::join(
                            || b[from..].fill(zero),
                            || {
                                if materialize_c {
                                    c[from..].fill(zero);
                                }
                            },
                        ),
                    );
                    (Vec::new(), (Vec::new(), Vec::new()))
                } else {
                    rayon::join(row, || {
                        rayon::join(row, || if materialize_c { row() } else { Vec::new() })
                    })
                }
            },
        );
        let started = crate::trace("solve-allocate", started);
        if uninitialized {
            let spare = w.spare_capacity_mut();
            spare[0].write(Fr::ONE);
            for (out, value) in spare[1..self.n_inputs].iter_mut().zip(witness) {
                out.write(*value);
            }
        } else {
            w[0] = Fr::ONE;
            w[1..self.n_inputs].copy_from_slice(witness);
        }
        let (row_a, row_b, row_c) = match rows.as_mut() {
            Some([a, b, c]) => (a.as_mut_ptr().cast(), b.as_mut_ptr().cast(), c.as_mut_ptr().cast()),
            None => (a.as_mut_ptr(), b.as_mut_ptr(), c.as_mut_ptr()),
        };
        let mut commitments = vec![G1Affine::IDENTITY; self.commitments.len()];
        let view = View {
            w: w.as_mut_ptr(),
            a: row_a,
            b: row_b,
            c: if materialize_c { row_c } else { core::ptr::null_mut() },
            commitments: commitments.as_mut_ptr(),
        };
        // The instruction executor joins every worker before these buffers are used again.
        let execute = || unsafe { self.execute_instructions(view, commitment_keys) };
        match pool {
            Some(pool) => pool.install(execute)?,
            None => execute()?,
        }
        if uninitialized {
            // SAFETY: the cached data-flow check establishes that all reads
            // follow initialization and every slot/row has exactly one writer.
            // On an error above, vector lengths remain zero and no uninitialized
            // field can be observed or dropped. All scheduled writes completed.
            unsafe {
                w.set_len(self.n_wires + self.n_slots);
                if rows.is_none() {
                    a.set_len(self.n_constraints);
                    b.set_len(self.n_constraints);
                    if materialize_c {
                        c.set_len(self.n_constraints);
                    }
                }
            }
        }
        let commitment_pok = if self.commitments.is_empty() {
            G1Affine::IDENTITY
        } else {
            let poks: Vec<G1Affine> = self
                .commitments
                .iter()
                .zip(commitment_keys)
                .map(|(c_plan, ck)| {
                    let priv_vals: Vec<Fr> = c_plan
                        .private_committed
                        .iter()
                        .map(|&wire| w[wire as usize])
                        .collect();
                    crate::msm_g1(&ck.sigma, &priv_vals).to_affine()
                })
                .collect();
            if poks.len() == 1 {
                poks[0]
            } else {
                let mut serialized = Vec::with_capacity(32 * self.commitments.len());
                for c_plan in &self.commitments {
                    serialized
                        .extend_from_slice(&w[c_plan.commitment_wire as usize].to_be_bytes());
                }
                let challenge = crate::bsb22::hash_to_fr(&serialized, crate::bsb22::FOLD_DST);
                crate::bsb22::fold_g1(&poks, challenge)
            }
        };
        // Retain this proof's allocation until its MSMs finish instead of
        // copying the wires into another allocation.
        let started = crate::trace("solve-execute", started);
        let selected: Vec<_> = slots.iter().map(|&slot| w[slot]).collect();
        w.truncate(self.n_wires);
        w.extend(selected);
        crate::trace("solve-copy", started);
        Ok(Solution {
            w,
            a,
            b,
            c,
            commitments,
            commitment_pok,
        })
    }

    /// The caller owns all four buffers until the instruction workers have joined.
    unsafe fn execute_instructions(
        &self,
        view: View,
        commitment_keys: &[CommitmentKey],
    ) -> Result<(), SolveError> {
        let epochs = solve_epochs();
        if epochs == 0 || self.ops.len() < 4096 {
            for op in &self.ops {
                // SAFETY: one thread, in program order.
                unsafe { self.run(op, view, commitment_keys)? };
            }
        } else {
            let schedule = self.schedule.get_or_init(|| self.build_schedule(epochs));
            if schedule.epochs.is_empty() {
                for op in &self.ops {
                    // SAFETY: original program order with initialized inputs.
                    unsafe { self.run(op, view, commitment_keys)? };
                }
            } else if schedule.refined.is_empty() {
                #[cfg(all(target_os = "ios", zopro_sparse_poseidon))]
                // SAFETY: the schedule orders all writes and the audit records tagged leaves.
                unsafe {
                    if schedule.poseidon_leaves {
                        self.execute_leaf_epochs::<true>(schedule, view, commitment_keys)?;
                    } else {
                        self.execute_leaf_epochs::<false>(schedule, view, commitment_keys)?;
                    }
                }
                #[cfg(not(all(target_os = "ios", zopro_sparse_poseidon)))]
                // SAFETY: the normal platform schedule orders all initialized reads.
                unsafe {
                    self.execute_leaf_epochs::<{ cfg!(zopro_sparse_poseidon) }>(
                        schedule,
                        view,
                        commitment_keys,
                    )?;
                }
            } else {
                // SAFETY: both levels preserve the schedule's dependency
                // ordering and disjoint writes; all jobs join before return.
                unsafe {
                    self.execute_schedule(schedule, view, commitment_keys)?;
                }
            }
        }
        Ok(())
    }

    /// Tasks in each epoch own disjoint outputs and join before the next epoch.
    #[inline]
    unsafe fn execute_leaf_epochs<const POSEIDON: bool>(
        &self,
        schedule: &Schedule,
        view: View,
        commitment_keys: &[CommitmentKey],
    ) -> Result<(), SolveError> {
        let claims = solver_task_claims();
        for epoch in &schedule.epochs {
            visit_solver_tasks(epoch, claims, |task| {
                #[cfg(zopro_sparse_poseidon)]
                if POSEIDON && self.poseidon_task(task) {
                    // SAFETY: only prepared, encoding-eligible leaves carry tags.
                    return unsafe { self.run_poseidon_task(task, view, commitment_keys) };
                }
                task.iter().try_for_each(|&op| {
                    // SAFETY: untagged leaves retain their original raw indices.
                    unsafe { self.run(&self.ops[op as usize], view, commitment_keys) }
                })
            })?;
        }
        Ok(())
    }

    /// Conservative peak for optional linear-C/equality/scheduling metadata.
    /// Count repeated expression ranges without materializing a second circuit.
    pub(crate) fn preparation_peak(&self) -> Option<usize> {
        if self.n_constraints > crate::preparation::MAX_DOMAIN {
            return None;
        }
        let terms = self.ops.iter().try_fold(0usize, |n, op| {
            let count = if let Op::Constraint(step) = op {
                (match step.expressions[2] {
                    Expression::Zero => 0,
                    Expression::Sum(start, end) => (end - start) as usize,
                    _ => 1,
                }) + usize::from(step.assignment.as_ref().is_some_and(|a| a.side() == 2))
            } else {
                0
            };
            n.checked_add(count)
        })?;
        terms
            .checked_mul(128)?
            .checked_add(self.terms.len().checked_mul(16)?)?
            .checked_add(self.n_wires.checked_add(self.n_slots)?.checked_mul(1024)?)?
            .checked_add(self.ops.len().checked_mul(512)?)?
            .checked_add(self.n_public.checked_mul(256 * 1024)?)
    }

    /// C rows are linear in wires and retained expression-prefix slots.
    /// Include the unknown term removed from a C-side assignment.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn for_each_c(&self, mut visit: impl FnMut(usize, usize, Fr)) {
        for op in &self.ops {
            let Op::Constraint(step) = op else { continue };
            let mut emit = |wire, coefficient| {
                if coefficient != Fr::ZERO {
                    visit(step.constraint(), wire, coefficient);
                }
            };
            match &step.expressions[2] {
                Expression::Zero => (),
                Expression::Wire(wire) => emit(*wire as usize, Fr::ONE),
                Expression::Constant(coefficient) => {
                    emit(0, self.coefficients[*coefficient as usize])
                }
                Expression::Term(term) => {
                    let term = &self.terms[*term as usize];
                    emit(term.wire(), self.coefficients[term.coefficient()]);
                }
                Expression::Sum(start, end) => {
                    for term in &self.terms[range_of((*start, *end))] {
                        emit(term.wire(), self.coefficients[term.coefficient()]);
                    }
                }
            }
            if let Some(assignment) = &step.assignment {
                if assignment.side() == 2 {
                    emit(
                        assignment.wire(),
                        self.coefficients[assignment.coefficient()],
                    );
                }
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn linear_c(&self) -> LinearC {
        let mut terms = Vec::new();
        self.for_each_c(|row, wire, coefficient| {
            terms.push(LinearCTerm {
                row,
                wire,
                coefficient,
            })
        });
        LinearC {
            n_wires: self.n_wires,
            n_public: self.n_public,
            n_values: self.n_wires + self.n_slots,
            terms,
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn basis_wires(&self) -> usize {
        self.n_wires
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn basis_c_private(&self, private: &[Fr]) -> Vec<Fr> {
        assert_eq!(private.len(), self.n_wires - self.n_public);
        let mut values = vec![Fr::ZERO; self.n_constraints];
        self.for_each_c(|row, wire, c| {
            if (self.n_public..self.n_wires).contains(&wire) {
                values[row] += private[wire - self.n_public] * c;
            }
        });
        values
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn basis_c_digest(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        for x in [
            self.n_wires,
            self.n_public,
            self.n_slots,
            self.n_constraints,
        ] {
            h.update((x as u64).to_le_bytes());
        }
        self.for_each_c(|row, wire, c| {
            h.update((row as u64).to_le_bytes());
            h.update((wire as u64).to_le_bytes());
            for x in c.0 {
                h.update(x.to_le_bytes());
            }
        });
        h.finalize().into()
    }

    fn use_uninitialized(&self) -> bool {
        std::env::var("ZOPRO_CPU_UNINIT_SOLVER")
            .map(|v| v == "1")
            .unwrap_or_else(|_| {
                self.n_constraints >= (1 << 18)
                    && crate::simd::cpu_option("ZOPRO_CPU_UNINIT_SOLVER")
            })
    }

    /// Establish definite assignment independently of the image parser.
    /// Old or incomplete images keep the initialized-buffer path.
    fn definitely_writes_all(&self) -> bool {
        let peak = self
            .n_wires
            .checked_add(self.n_slots)
            .and_then(|n| n.checked_add(self.n_constraints));
        #[cfg(zopro_resource_schedule)]
        let reservation = if cfg!(all(
            zopro_bounded_schedule,
            feature = "ifma8",
            target_arch = "x86_64",
            target_feature = "avx512ifma",
            target_feature = "avx512vl",
            target_feature = "avx512dq",
            not(no_ifma)
        )) && std::env::var("ZOPRO_CPU_RESOURCE_SCHEDULE").as_deref()
            == Ok("1")
            && std::env::var("ZOPRO_CPU_BOUNDED_SCHEDULE").as_deref() == Ok("1")
        {
            crate::preparation::Reservation::analysis(peak.and_then(|bytes| bytes.checked_add(128)))
        } else {
            crate::preparation::Reservation::acquire(self.n_constraints, peak)
        };
        #[cfg(all(not(zopro_resource_schedule), zopro_bounded_schedule))]
        let reservation =
            crate::preparation::Reservation::acquire_solver_schedule(self.n_constraints, peak);
        #[cfg(not(any(zopro_resource_schedule, zopro_bounded_schedule)))]
        let reservation = crate::preparation::Reservation::acquire(self.n_constraints, peak);
        let Some(_reservation) = reservation else {
            return false;
        };
        fn write(ready: &mut [bool], index: usize) -> bool {
            let Some(slot) = ready.get_mut(index) else {
                return false;
            };
            if *slot {
                return false;
            }
            *slot = true;
            true
        }
        let mut ready = vec![false; self.n_wires + self.n_slots];
        ready[..self.n_inputs].fill(true);
        let mut rows = vec![false; self.n_constraints];
        for op in &self.ops {
            match op {
                Op::Hint(hint) => {
                    for &expr in &self.hint_inputs[hint.inputs()] {
                        if self.terms[range_of(expr)].iter().any(|t| !ready[t.wire()]) {
                            return false;
                        }
                    }
                    for wire in hint.outputs() {
                        if !write(&mut ready, wire) {
                            return false;
                        }
                    }
                }
                Op::RowLookup(rl) => {
                    if self.terms[rl.index()].iter().any(|t| !ready[t.wire()]) {
                        return false;
                    }
                    if let LookupTable::Dynamic { wires, .. } = &self.tables[rl.table as usize] {
                        if wires.iter().any(|&w| !ready[w as usize]) {
                            return false;
                        }
                    }
                    for wire in rl.outputs() {
                        if !write(&mut ready, wire) {
                            return false;
                        }
                    }
                }
                Op::BatchInverse(bi) => {
                    for &expr in &self.hint_inputs[bi.inputs()] {
                        if self.terms[range_of(expr)].iter().any(|t| !ready[t.wire()]) {
                            return false;
                        }
                    }
                    for wire in bi.outputs() {
                        if !write(&mut ready, wire) {
                            return false;
                        }
                    }
                }
                Op::Bsb22Commit(c) => {
                    let cp = &self.commitments[c.index as usize];
                    if cp
                        .public_committed
                        .iter()
                        .chain(&cp.private_committed)
                        .any(|&w| !ready[w as usize])
                    {
                        return false;
                    }
                    if !write(&mut ready, c.output_wire as usize) {
                        return false;
                    }
                }
                Op::Constraint(step) => {
                    let mut slot = self.n_wires + step.first_slot();
                    for sum in &self.sums[step.sums()] {
                        if !ready[sum.term.wire()] {
                            return false;
                        }
                        if let Previous::Slot(previous) = sum.previous() {
                            if !ready[previous] {
                                return false;
                            }
                        }
                        if sum.stored() {
                            if !write(&mut ready, slot) {
                                return false;
                            }
                            slot += 1;
                        }
                    }
                    for expression in &step.expressions {
                        let initialized = match expression {
                            Expression::Zero | Expression::Constant(_) => true,
                            Expression::Wire(wire) => ready[*wire as usize],
                            Expression::Term(term) => ready[self.terms[*term as usize].wire()],
                            Expression::Sum(start, end) => self.terms[range_of((*start, *end))]
                                .iter()
                                .all(|t| ready[t.wire()]),
                        };
                        if !initialized {
                            return false;
                        }
                    }
                    if let Some(assignment) = &step.assignment {
                        if !write(&mut ready, assignment.wire()) {
                            return false;
                        }
                    }
                    if !write(&mut rows, step.constraint()) {
                        return false;
                    }
                }
            }
        }
        ready.iter().all(|&v| v) && rows.iter().all(|&v| v)
    }

    /// Builds the parallel solve's schedule now, at the key's load, rather
    /// than at its first proof (140 ms for 24 -> 2 on a Seeker).
    #[allow(dead_code)]
    pub(crate) fn prepare(&self) {
        self.prepare_with_workspace(None, false);
    }
    pub(crate) fn prepare_with_workspace(&self, workspace: Option<usize>, exact: bool) {
        if self.use_uninitialized() {
            let started = crate::time::Instant::now();
            let eligible = self.definite.get_or_init(|| self.definitely_writes_all());
            log::info!("ZOPRO_TRACE solver-definite={eligible}");
            crate::trace("solver-definite", started);
        }
        let epochs = solve_epochs();
        if epochs > 0 && self.ops.len() >= 4096 {
            self.schedule.get_or_init(|| self.build_schedule_with_workspace(epochs,workspace,exact));
        }
    }

    /// Prepare a bounded schedule while the key still owns the plan exclusively.
    #[cfg(all(
        gpu,
        target_os = "ios",
        target_arch = "aarch64",
        zopro_bounded_schedule,
        zopro_sparse_poseidon
    ))]
    pub(crate) fn prepare_ios_poseidon(&mut self) -> bool {
        if self.schedule.get().is_some() {
            return true;
        }
        let epochs = if std::env::var_os("ZOPRO_SOLVE_EPOCHS").is_some() {
            solve_epochs()
        } else {
            6
        };
        let Some(mut schedule) = bounded::build(self, epochs, 0, 0) else {
            return false;
        };
        if !self.tag_poseidon(&mut schedule) {
            return false;
        }
        schedule.poseidon_leaves = true;
        self.schedule.set(schedule).is_ok()
    }

    /// The epochs and their tasks (see Schedule).
    fn build_schedule(&self, epochs: usize) -> Schedule {
        #[cfg(all(zopro_sparse_poseidon, target_os = "macos", target_arch = "aarch64"))]
        {
            // The shared lazy initializer cannot wait on parallel recognition
            // while other proof workers wait for the same schedule.
            self.build_schedule_before_poseidon(epochs, None, false)
        }
        #[cfg(not(all(zopro_sparse_poseidon, target_os = "macos", target_arch = "aarch64")))]
        self.build_schedule_with_workspace(epochs, None, false)
    }
    fn build_schedule_with_workspace(
        &self,
        epochs: usize,
        workspace: Option<usize>,
        exact: bool,
    ) -> Schedule {
        #[cfg(all(zopro_sparse_poseidon, target_os = "macos", target_arch = "aarch64"))]
        {
            if let Some(preferred) = self.apple_poseidon_epochs() {
                let automatic = epochs == SOLVE_EPOCHS
                    && std::env::var_os("ZOPRO_SOLVE_EPOCHS").is_none();
                let mut schedule = self.build_schedule_before_poseidon(
                    if automatic { preferred } else { epochs },
                    workspace,
                    exact,
                );
                if self.tag_poseidon(&mut schedule) || !automatic || schedule.epochs.is_empty() {
                    return schedule;
                }
                // A key without recognized spans keeps the general schedule.
            }
            return self.build_schedule_before_poseidon(epochs, workspace, exact);
        }
        #[cfg(not(all(zopro_sparse_poseidon, target_os = "macos", target_arch = "aarch64")))]
        {
            #[allow(unused_mut)]
            let mut schedule = self.build_schedule_before_poseidon(epochs, workspace, exact);
            #[cfg(all(zopro_sparse_poseidon, not(target_os = "ios")))]
            self.tag_poseidon(&mut schedule);
            schedule
        }
    }
    #[allow(unused_variables)]
    fn build_schedule_before_poseidon(
        &self,
        epochs: usize,
        workspace: Option<usize>,
        exact: bool,
    ) -> Schedule {
        #[cfg(all(target_os = "macos", target_arch = "aarch64", zopro_bounded_schedule))]
        if std::env::var("ZOPRO_CPU_BOUNDED_SCHEDULE").as_deref() != Ok("0") {
            return bounded::build(self, epochs, 0, 0).unwrap_or_default();
        }
        #[cfg(all(
            zopro_bounded_schedule,
            feature = "ifma8",
            target_arch = "x86_64",
            target_feature = "avx512ifma",
            target_feature = "avx512vl",
            target_feature = "avx512dq",
            not(no_ifma)
        ))]
        if std::env::var("ZOPRO_CPU_BOUNDED_SCHEDULE").as_deref() == Ok("1") {
            let local = std::env::var("ZOPRO_SOLVE_LOCAL_BANDS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(if crate::simd::cpu_option("ZOPRO_SOLVE_LOCAL") {
                    8
                } else {
                    0
                })
                .min(1024);
            let minimum = std::env::var("ZOPRO_SOLVE_LOCAL_MIN_OPS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(4096)
                .max(32);
            if local != 1 {
                return (if exact {
                    bounded::build_with_workspace(self, epochs, local, minimum, workspace)
                } else {
                    bounded::build(self, epochs, local, minimum)
                })
                .unwrap_or(Schedule {
                    epochs: Vec::new(),
                    refined: FxMap::default(),
                    _reservation: None,
                });
            }
        }
        let Some(reservation) =
            crate::preparation::Reservation::acquire(self.n_constraints, self.preparation_peak())
        else {
            return Schedule::default();
        };
        let local = std::env::var("ZOPRO_SOLVE_LOCAL_BANDS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(if crate::simd::cpu_option("ZOPRO_SOLVE_LOCAL") {
                8
            } else {
                0
            })
            .min(1024);
        let minimum = std::env::var("ZOPRO_SOLVE_LOCAL_MIN_OPS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(4096)
            .max(32);
        let penalty = std::env::var("ZOPRO_SOLVE_LOCAL_PENALTY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(128)
            .min(65536);
        let mut schedule = self.build_schedule_with_refinement(epochs, local, minimum, penalty);
        schedule._reservation = Some(reservation);
        schedule
    }

    fn build_schedule_with_refinement(
        &self,
        epochs: usize,
        local: usize,
        minimum: usize,
        penalty: usize,
    ) -> Schedule {
        let n = self.ops.len();
        // Which op writes each wire and sum.
        let mut producer = vec![u32::MAX; self.n_wires + self.n_slots];
        let mut depth = vec![0u32; n];
        let mut reads = Vec::new();
        for (i, op) in self.ops.iter().enumerate() {
            self.reads(op, &mut reads);
            depth[i] = reads
                .iter()
                .filter_map(|&wire| {
                    (producer[wire] != u32::MAX).then(|| depth[producer[wire] as usize] + 1)
                })
                .max()
                .unwrap_or(0);
            for wire in self.writes(op) {
                producer[wire] = i as u32;
            }
        }
        let deepest = depth.iter().copied().max().unwrap_or(0) as usize + 1;
        let epoch_of = |op: usize| depth[op] as usize * epochs / deepest;
        // Components of each epoch's ops, by union-find over reads of wires
        // the same epoch produces.
        let mut parent: Vec<u32> = (0..n as u32).collect();
        fn find(parent: &mut [u32], mut x: u32) -> u32 {
            while parent[x as usize] != x {
                parent[x as usize] = parent[parent[x as usize] as usize];
                x = parent[x as usize];
            }
            x
        }
        for (i, op) in self.ops.iter().enumerate() {
            self.reads(op, &mut reads);
            for &wire in &reads {
                let p = producer_before(&producer, wire, i);
                if let Some(p) = p {
                    if epoch_of(p) == epoch_of(i) {
                        let (x, y) = (find(&mut parent, i as u32), find(&mut parent, p as u32));
                        parent[x as usize] = y;
                    }
                }
            }
        }
        let mut tasks: Vec<std::collections::HashMap<u32, Vec<u32>>> = (0..epochs)
            .map(|_| std::collections::HashMap::new())
            .collect();
        for i in 0..n {
            let root = find(&mut parent, i as u32);
            tasks[epoch_of(i)].entry(root).or_default().push(i as u32);
        }
        let epochs: Vec<Vec<Vec<u32>>> = tasks
            .into_iter()
            .map(|tasks| {
                let mut tasks: Vec<Vec<u32>> = tasks.into_values().collect();
                tasks.sort_unstable_by_key(|task| std::cmp::Reverse(task.len()));
                tasks
            })
            .filter(|tasks| !tasks.is_empty())
            .collect();
        let mut refined = FxMap::default();
        if local > 0 {
            for task in epochs.iter().flatten().filter(|t| t.len() >= minimum) {
                let candidates: &[usize] = if local == 1 {
                    &[4, 8, 16, 32, 64, 128]
                } else {
                    std::slice::from_ref(&local)
                };
                let mut best = None;
                let mut best_score = task.len();
                for &bands in candidates {
                    let waves = self.refine_task(task, bands);
                    let workers = rayon::current_num_threads().div_ceil(2).max(1);
                    let score: usize = waves
                        .iter()
                        .map(|tasks| {
                            let largest = tasks.iter().map(Vec::len).max().unwrap_or(0);
                            let total: usize = tasks.iter().map(Vec::len).sum();
                            largest.max(total.div_ceil(workers)) + penalty
                        })
                        .sum();
                    if local != 1 || score < best_score {
                        best_score = score;
                        best = Some(waves);
                    }
                }
                if let Some(waves) = best {
                    if local != 1 || best_score <= task.len() - task.len() / 5 {
                        refined.insert(task[0] as usize, waves);
                    }
                }
            }
        }
        Schedule {
            _reservation: None,
            #[cfg(all(target_os = "ios", zopro_sparse_poseidon))]
            poseidon_leaves: false,
            epochs,
            refined,
        }
    }

    /// Split a component into local dependency bands. Parent components
    /// have no dependencies on another component in the same outer epoch.
    fn refine_task(&self, task: &[u32], bands: usize) -> Vec<Vec<Vec<u32>>> {
        debug_assert!(!task.is_empty() && bands > 0);
        let n = task.len();
        let mut producer = vec![u32::MAX; self.n_wires + self.n_slots];
        let mut depth = vec![0usize; n];
        let mut reads = Vec::new();
        for (i, &op) in task.iter().enumerate() {
            self.reads(&self.ops[op as usize], &mut reads);
            depth[i] = reads
                .iter()
                .filter_map(|&w| (producer[w] != u32::MAX).then(|| depth[producer[w] as usize] + 1))
                .max()
                .unwrap_or(0);
            for wire in self.writes(&self.ops[op as usize]) {
                producer[wire] = i as u32;
            }
        }
        let deepest = depth.iter().copied().max().unwrap_or(0) + 1;
        let bands = bands.min(deepest);
        let band = |i: usize| depth[i] * bands / deepest;
        let mut parent: Vec<usize> = (0..n).collect();
        fn find(parent: &mut [usize], mut x: usize) -> usize {
            while parent[x] != x {
                parent[x] = parent[parent[x]];
                x = parent[x];
            }
            x
        }
        for (i, &op) in task.iter().enumerate() {
            self.reads(&self.ops[op as usize], &mut reads);
            for &wire in &reads {
                let p = producer[wire] as usize;
                // Ignore external inputs and slots written/read by this op.
                if p < i && band(p) == band(i) {
                    let x = find(&mut parent, i);
                    let y = find(&mut parent, p);
                    parent[x] = y;
                }
            }
        }
        let mut tasks: Vec<FxMap<usize, Vec<u32>>> = (0..bands).map(|_| FxMap::default()).collect();
        for (i, &op) in task.iter().enumerate() {
            tasks[band(i)]
                .entry(find(&mut parent, i))
                .or_default()
                .push(op);
        }
        tasks
            .into_iter()
            .map(|tasks| {
                let mut tasks: Vec<_> = tasks.into_values().collect();
                tasks.sort_unstable_by_key(|t| std::cmp::Reverse(t.len()));
                tasks
            })
            .filter(|t| !t.is_empty())
            .collect()
    }

    /// # Safety
    /// Every read is initialized, and the schedule orders all writers
    /// before readers. Distinct tasks write disjoint wires, slots and rows.
    unsafe fn execute_schedule(
        &self,
        schedule: &Schedule,
        v: View,
        commitment_keys: &[CommitmentKey],
    ) -> Result<(), SolveError> {
        let claims = solver_task_claims();
        let serial = |task: &[u32]| -> Result<(), SolveError> {
            #[cfg(all(zopro_sparse_poseidon, not(target_os = "ios")))]
            if self.poseidon_task(task) {
                // SAFETY: only prepared, encoding-eligible leaves carry tags.
                return unsafe { self.run_poseidon_task(task, v, commitment_keys) };
            }
            for &op in task {
                // SAFETY: operations retain program order within a task.
                unsafe {
                    self.run(&self.ops[op as usize], v, commitment_keys)?;
                }
            }
            Ok(())
        };
        for epoch in &schedule.epochs {
            visit_solver_tasks(epoch, claims, |task| {
                if let Some(waves) = schedule.refined.get(&(task[0] as usize)) {
                    for wave in waves {
                        visit_solver_tasks(wave, claims, |part| serial(part))?;
                    }
                    Ok(())
                } else {
                    serial(task)
                }
            })?;
        }
        Ok(())
    }

    /// The wires and sums an op reads.
    fn reads(&self, op: &Op, out: &mut Vec<usize>) {
        out.clear();
        match op {
            Op::Hint(hint) => {
                for &expr in &self.hint_inputs[hint.inputs()] {
                    out.extend(self.terms[range_of(expr)].iter().map(|t| t.wire()));
                }
            }
            Op::RowLookup(rl) => {
                out.extend(self.terms[rl.index()].iter().map(|t| t.wire()));
                if let LookupTable::Dynamic { wires, .. } = &self.tables[rl.table as usize] {
                    out.extend(wires.iter().map(|&w| w as usize));
                }
            }
            Op::BatchInverse(bi) => {
                for &expr in &self.hint_inputs[bi.inputs()] {
                    out.extend(self.terms[range_of(expr)].iter().map(|t| t.wire()));
                }
            }
            Op::Bsb22Commit(c) => {
                let cp = &self.commitments[c.index as usize];
                out.extend(cp.public_committed.iter().map(|&w| w as usize));
                out.extend(cp.private_committed.iter().map(|&w| w as usize));
            }
            Op::Constraint(step) => {
                for sum in &self.sums[step.sums()] {
                    out.push(sum.term.wire());
                    if let Previous::Slot(slot) = sum.previous() {
                        out.push(slot);
                    }
                }
                for expression in &step.expressions {
                    match expression {
                        Expression::Wire(wire) => out.push(*wire as usize),
                        Expression::Term(term) => out.push(self.terms[*term as usize].wire()),
                        Expression::Sum(start, end) => out.extend(
                            self.terms[range_of((*start, *end))].iter().map(|t| t.wire()),
                        ),
                        Expression::Zero | Expression::Constant(_) => {}
                    }
                }
            }
        }
    }

    /// How many of a step's sums are stored.
    fn stored(&self, step: &Step) -> usize {
        self.sums[step.sums()].iter().filter(|sum| sum.stored()).count()
    }

    /// The wires and sums an op writes.
    fn writes(&self, op: &Op) -> Vec<usize> {
        match op {
            Op::Hint(hint) => hint.outputs().collect(),
            Op::RowLookup(rl) => rl.outputs().collect(),
            Op::BatchInverse(bi) => bi.outputs().collect(),
            Op::Bsb22Commit(c) => vec![c.output_wire as usize],
            Op::Constraint(step) => step
                .assignment
                .iter()
                .map(|assignment| assignment.wire())
                .chain(self.n_wires + step.first_slot()..self.n_wires + step.first_slot() + self.stored(step))
                .collect(),
        }
    }

    /// One op, reading and writing through `v`.
    ///
    /// # Safety
    /// `v` points at the solve's vectors, and every wire the op reads is
    /// written (by an earlier op of the same thread, or before the epoch).
    unsafe fn run(
        &self,
        op: &Op,
        v: View,
        commitment_keys: &[CommitmentKey],
    ) -> Result<(), SolveError> {
        let get = |i: usize| unsafe { *v.w.add(i) };
        let set = |i: usize, value: Fr| unsafe { *v.w.add(i) = value };
        let term_value = |term: &Term| -> Fr {
            if term.wire() == 0 {
                return self.coefficients[term.coefficient()];
            }
            match term.coefficient() {
                1 => get(term.wire()),
                2 => get(term.wire()).double(),
                3 => -get(term.wire()),
                _ => self.coefficients[term.coefficient()] * get(term.wire()),
            }
        };
        let eval_range = |range: Range<usize>| -> Fr {
            let mut value = Fr::ZERO;
            for term in &self.terms[range] {
                value += term_value(term);
            }
            value
        };
        let step = match op {
            Op::Constraint(step) => step,
            Op::Hint(hint) => {
                let exprs = &self.hint_inputs[hint.inputs()];
                let outputs_range = hint.outputs();
                if matches!(hint.kind, HintKind::InvZero) && exprs.len() == 1 {
                    let value = eval_range(range_of(exprs[0]));
                    set(outputs_range.start, value.inverse().unwrap_or(Fr::ZERO));
                    return Ok(());
                }
                if matches!(hint.kind, HintKind::Bits) && exprs.len() == 1 {
                    let bits = eval_range(range_of(exprs[0])).to_canonical();
                    for (i, wire) in outputs_range.enumerate() {
                        set(
                            wire,
                            if (bits[i / 64] >> (i % 64)) & 1 == 1 {
                                Fr::ONE
                            } else {
                                Fr::ZERO
                            },
                        );
                    }
                    return Ok(());
                }
                let inputs: Vec<Fr> = exprs.iter().map(|&r| eval_range(range_of(r))).collect();
                let mut outs = vec![Fr::ZERO; outputs_range.len()];
                hints::eval(hint.kind, &inputs, &mut outs).map_err(SolveError::Witness)?;
                for (wire, val) in outputs_range.zip(outs) {
                    set(wire, val);
                }
                return Ok(());
            }
            Op::RowLookup(rl) => {
                let idx_val = eval_range(rl.index());
                let limbs = idx_val.to_canonical();
                let idx = if limbs[1] == 0 && limbs[2] == 0 && limbs[3] == 0 {
                    usize::try_from(limbs[0]).ok()
                } else {
                    None
                };
                let out_start = rl.outputs().start;
                match &self.tables[rl.table as usize] {
                    LookupTable::Const {
                        nb_rows,
                        nb_cols,
                        values,
                    } => {
                        let nb_cols = *nb_cols as usize;
                        if let Some(i) = idx.filter(|&i| i < *nb_rows as usize) {
                            let row = &values[i * nb_cols..(i + 1) * nb_cols];
                            for (j, &val) in row.iter().enumerate() {
                                set(out_start + j, val);
                            }
                        } else {
                            for j in 0..nb_cols {
                                set(out_start + j, Fr::ZERO);
                            }
                        }
                    }
                    LookupTable::Dynamic {
                        nb_rows,
                        nb_cols,
                        exprs,
                        ..
                    } => {
                        let nb_cols = *nb_cols as usize;
                        if let Some(i) = idx.filter(|&i| i < *nb_rows as usize) {
                            let row = &exprs[i * nb_cols..(i + 1) * nb_cols];
                            for (j, &expr) in row.iter().enumerate() {
                                set(out_start + j, eval_range(range_of(expr)));
                            }
                        } else {
                            for j in 0..nb_cols {
                                set(out_start + j, Fr::ZERO);
                            }
                        }
                    }
                }
                return Ok(());
            }
            Op::BatchInverse(bi) => {
                let exprs = &self.hint_inputs[bi.inputs()];
                let n = exprs.len();
                let out_start = bi.outputs().start;
                let mut vals = Vec::with_capacity(n);
                let mut prefix = Vec::with_capacity(n);
                let mut acc = Fr::ONE;
                for &expr in exprs {
                    let val = eval_range(range_of(expr));
                    vals.push(val);
                    if val.is_zero() {
                        prefix.push(Fr::ZERO);
                    } else {
                        prefix.push(acc);
                        acc *= val;
                    }
                }
                let mut inv_acc = acc.inverse().unwrap_or(Fr::ZERO);
                for i in (0..n).rev() {
                    if prefix[i].is_zero() {
                        set(out_start + i, Fr::ZERO);
                    } else {
                        set(out_start + i, prefix[i] * inv_acc);
                        inv_acc *= vals[i];
                    }
                }
                return Ok(());
            }
            Op::Bsb22Commit(c) => {
                let idx = c.index as usize;
                let cp = &self.commitments[idx];
                let ck = &commitment_keys[idx];
                let priv_vals: Vec<Fr> = cp
                    .private_committed
                    .iter()
                    .map(|&wire| get(wire as usize))
                    .collect();
                let c_point = crate::msm_g1(&ck.basis, &priv_vals).to_affine();
                // SAFETY: each Bsb22Commit has a unique index < self.commitments.len().
                unsafe { *v.commitments.add(idx) = c_point };
                let mut preimage = Vec::with_capacity(64 + 32 * cp.public_committed.len());
                preimage.extend_from_slice(&crate::bsb22::raw_g1_bytes(&c_point));
                for &wire in &cp.public_committed {
                    preimage.extend_from_slice(&get(wire as usize).to_be_bytes());
                }
                let challenge = crate::bsb22::hash_to_fr(&preimage, crate::bsb22::COMMITMENT_DST);
                set(c.output_wire as usize, challenge);
                return Ok(());
            }
        };
        let mut slot = self.n_wires + step.first_slot();
        let mut chain = Fr::ZERO;
        let sums = &self.sums[step.sums()];
        let mut i = 0;
        while i < sums.len() {
            let first = &sums[i];
            let mut last = first;
            let term = if self.fuse_sums >= 2
                && i + 8 <= sums.len()
                && sums[i..i + 8].iter().enumerate().all(|(j, sum)| {
                    (j == 7 || !sum.stored())
                        && (j == 0 || matches!(sum.previous(), Previous::Chain))
                        && sum.term.wire() != 0
                        && sum.term.coefficient() > 4
                }) {
                let coefficients =
                    core::array::from_fn(|j| self.coefficients[sums[i + j].term.coefficient()]);
                let values = core::array::from_fn(|j| get(sums[i + j].term.wire()));
                last = &sums[i + 7];
                i += 7;
                dot8(coefficients, values)
            } else if self.fuse_sums != 0
                && !first.stored()
                && i + 1 < sums.len()
                && matches!(sums[i + 1].previous(), Previous::Chain)
                && first.term.wire() != 0
                && sums[i + 1].term.wire() != 0
                && first.term.coefficient() > 4
                && sums[i + 1].term.coefficient() > 4
            {
                last = &sums[i + 1];
                i += 1;
                Fr::sum_of_products(
                    &self.coefficients[first.term.coefficient()],
                    &get(first.term.wire()),
                    &self.coefficients[last.term.coefficient()],
                    &get(last.term.wire()),
                )
            } else {
                term_value(&first.term)
            };
            chain = match first.previous() {
                Previous::None => term,
                Previous::Chain => chain + term,
                Previous::Slot(previous) => get(previous) + term,
            };
            if last.stored() {
                set(slot, chain);
                slot += 1;
            }
            i += 1;
        }
        let mut values = [Fr::ZERO; 3];
        for (value, expression) in values.iter_mut().zip(&step.expressions) {
            *value = match expression {
                Expression::Zero => Fr::ZERO,
                Expression::Wire(wire) => get(*wire as usize),
                Expression::Constant(coefficient) => self.coefficients[*coefficient as usize],
                Expression::Term(term) => term_value(&self.terms[*term as usize]),
                Expression::Sum(start, end) => {
                    let mut sum = Fr::ZERO;
                    for term in &self.terms[range_of((*start, *end))] {
                        sum += term_value(term);
                    }
                    sum
                }
            };
        }
        let fail = || SolveError::Unsatisfied {
            constraint: step.constraint(),
        };
        if let Some(assignment) = &step.assignment {
            let term = match assignment.side() {
                0 | 1 => {
                    let other = values[1 - assignment.side()];
                    if other == Fr::ZERO {
                        if values[2] != Fr::ZERO {
                            return Err(fail());
                        }
                        Fr::ZERO
                    } else {
                        let quotient = if other == Fr::ONE {
                            values[2]
                        } else {
                            values[2] * other.inverse().unwrap()
                        };
                        let term = quotient - values[assignment.side()];
                        values[assignment.side()] = quotient;
                        term
                    }
                }
                _ => {
                    let product = values[0] * values[1];
                    let term = product - values[2];
                    values[2] = product;
                    term
                }
            };
            set(
                assignment.wire(),
                match assignment.coefficient() {
                    1 => term,
                    3 => -term,
                    _ => term * self.inverses.get(assignment.inverse),
                },
            );
        } else if values[0] * values[1] != values[2] {
            return Err(fail());
        }
        // SAFETY: each constraint's row is written by its own op only.
        unsafe {
            *v.a.add(step.constraint()) = values[0];
            *v.b.add(step.constraint()) = values[1];
            if !v.c.is_null() {
                *v.c.add(step.constraint()) = values[2];
            }
        }
        Ok(())
    }
}

// A linear-expression dot product in the host's R=2^256 representation.
fn dot8(coefficients: [Fr; 8], values: [Fr; 8]) -> Fr {
    #[cfg(all(
        feature = "ifma8",
        target_arch = "x86_64",
        target_feature = "avx512ifma",
        target_feature = "avx512vl",
        target_feature = "avx512dq",
        not(no_ifma)
    ))]
    {
        use zopro_bn254::{ifma8::Ifma8, FrConfig};
        return Ifma8::<FrConfig, true>::new(&coefficients)
            .mul(&Ifma8::new(&values))
            .horizontal_sum();
    }
    #[cfg(not(all(
        feature = "ifma8",
        target_arch = "x86_64",
        target_feature = "avx512ifma",
        target_feature = "avx512vl",
        target_feature = "avx512dq",
        not(no_ifma)
    )))]
    {
        (0..8)
            .step_by(2)
            .map(|i| {
                Fr::sum_of_products(
                    &coefficients[i],
                    &values[i],
                    &coefficients[i + 1],
                    &values[i + 1],
                )
            })
            .fold(Fr::ZERO, |acc, x| acc + x)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Plan {
    pub(crate) fn private_value_indices(&self, slots: &[usize]) -> Vec<u32> {
        match &self.k_indices {
            None => (self.n_public..self.n_wires)
                .chain(slots.iter().copied())
                .map(|i| i as u32)
                .collect(),
            Some(indices) => indices
                .iter()
                .copied()
                .chain(slots.iter().map(|&i| i as u32))
                .collect(),
        }
    }
    pub(crate) fn value_count(&self) -> usize {
        self.n_wires + self.n_slots
    }
    pub(crate) fn equal_wire_groups(&self) -> Vec<[usize; 4]> {
        if !self.commitments.is_empty() || !self.tables.is_empty() {
            return Vec::new();
        }
        // This optional metadata requires unique, initialized producers.
        // Incomplete legacy images retain the original MSM path.
        if !*self.definite.get_or_init(|| self.definitely_writes_all()) {
            return Vec::new();
        }

        fn term(key: &mut Vec<u32>, t: &Term) {
            key.extend([t.coefficient, (t.wire() == 0) as u32]);
        }
        fn expr(key: &mut Vec<u32>, e: &Expression, p: &Plan) {
            match e {
                Expression::Zero => key.push(0),
                Expression::Wire(w) => key.extend([1, (*w == 0) as u32]),
                Expression::Constant(c) => key.extend([2, *c]),
                Expression::Term(t) => {
                    key.push(3);
                    term(key, &p.terms[*t as usize]);
                }
                Expression::Sum(a, b) => {
                    key.extend([4, b - a]);
                    for t in &p.terms[*a as usize..*b as usize] {
                        term(key, t);
                    }
                }
            }
        }
        let schedule = self.build_schedule_with_refinement(16, 0, 4096, 128);
        let mut blocks = Vec::<[usize; 4]>::new();
        let mut seen = vec![false; self.n_wires + self.n_slots];
        for epoch in &schedule.epochs {
            let mut classes: FxMap<Vec<u32>, Vec<&Vec<u32>>> = FxMap::default();
            for task in epoch {
                let mut key = vec![task.len() as u32];
                for &i in task {
                    match &self.ops[i as usize] {
                        Op::Hint(h) => {
                            key.extend([
                                0,
                                h.kind as u32,
                                h.inputs().len() as u32,
                                h.outputs().len() as u32,
                            ]);
                            for &r in &self.hint_inputs[h.inputs()] {
                                key.push(range_of(r).len() as u32);
                                for t in &self.terms[range_of(r)] {
                                    term(&mut key, t);
                                }
                            }
                        }
                        Op::RowLookup(_) | Op::BatchInverse(_) | Op::Bsb22Commit(_) => {
                            return Vec::new();
                        }
                        Op::Constraint(s) => {
                            key.extend([1, s.sums().len() as u32]);
                            for sum in &self.sums[s.sums()] {
                                key.extend([
                                    match sum.previous() {
                                        Previous::None => 0,
                                        Previous::Chain => 1,
                                        Previous::Slot(_) => 2,
                                    },
                                    sum.stored() as u32,
                                ]);
                                term(&mut key, &sum.term);
                            }
                            for e in &s.expressions {
                                expr(&mut key, e, self);
                            }
                            match &s.assignment {
                                None => key.push(0),
                                Some(a) => key.extend([1, a.side as u32, a.coefficient]),
                            }
                        }
                    }
                }
                classes.entry(key).or_default().push(task);
            }
            for mut tasks in classes.into_values() {
                tasks.sort_unstable_by_key(|t| t[0]);
                for group in tasks.chunks_exact(4) {
                    for i in 0..group[0].len() {
                        let wires: [Vec<_>; 4] =
                            core::array::from_fn(|j| self.writes(&self.ops[group[j][i] as usize]));
                        assert!(wires.iter().all(|w| w.len() == wires[0].len()));
                        for k in 0..wires[0].len() {
                            let block = core::array::from_fn(|j| wires[j][k]);
                            for &w in &block {
                                assert!(!seen[w]);
                                seen[w] = true;
                            }
                            blocks.push(block);
                        }
                    }
                }
            }
        }
        blocks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_cover_skewed_waves_and_propagate_errors() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for width in [1, 4, 9] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(width)
                .build()
                .unwrap();
            pool.install(|| {
                for count in [0usize, 1, 4, 19, 160] {
                    let jobs: Vec<_> = (0..count)
                        .map(|i| vec![i as u32; if i == 0 { 37 } else { 1 }])
                        .collect();
                    for claims in [
                        SolverTaskClaims::Rayon,
                        SolverTaskClaims::Dynamic,
                        SolverTaskClaims::Seeded,
                    ] {
                        let hits: Vec<_> = (0..count).map(|_| AtomicUsize::new(0)).collect();
                        visit_solver_tasks(&jobs, claims, |job| {
                            hits[job[0] as usize].fetch_add(1, Ordering::Relaxed);
                            Ok(())
                        })
                        .unwrap();
                        assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
                        let result = visit_solver_tasks(&jobs, claims, |job| {
                            if job[0] == 3 {
                                Err("failed".into())
                            } else {
                                Ok(())
                            }
                        });
                        assert_eq!(result.is_err(), count > 3);
                    }
                }
            });
        }
    }

    #[test]
    fn source_constants_and_accumulated_constants_preserve_solver_images() {
        // Single source constants retain their original index. A sum of two
        // constants still needs the generated-constant path when interning is off.
        for split_seven in [false, true] {
            let mut words = vec![2, 2, 2, 2, 13, 0, 0, 0];
            for row in 0..12 {
                if split_seven {
                    words.extend([row, 2, 1, 1, 2, 0, 7, 0, 5, 0, 6, 0]);
                } else {
                    words.extend([row, 1, 1, 1, 5, 0, 5, 0, 6, 0]);
                }
            }
            words.extend([12, 1, 1, 1, 1, 1, 1, 0, 1, 1]);
            let coefficients = encode_fields(&[
                Fr::ZERO,
                Fr::ONE,
                Fr::from(2u64),
                -Fr::ONE,
                -Fr::from(2u64),
                Fr::from(7u64),
                Fr::from(49u64),
                Fr::from(5u64),
            ]);
            let plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
            assert!(plan.coefficients.len() <= 9);
            if !crate::simd::cpu_option("ZOPRO_CPU_COMPACT_COEFFS") {
                assert_eq!(plan.coefficients.len(), if split_seven { 9 } else { 8 });
            }
            let image = plan.image();
            for plan in [plan, Plan::from_image(&image).unwrap()] {
                assert_eq!(plan.image(), image);
                for y in [0u64, 9, 123] {
                    let y = Fr::from(y);
                    let solution = plan.solve(&[y]).unwrap();
                    assert_eq!(solution.w, [Fr::ONE, y]);
                    assert_eq!(&solution.a[..12], &[Fr::from(7u64); 12]);
                    assert_eq!(&solution.b[..12], &[Fr::from(7u64); 12]);
                    assert_eq!(&solution.c[..12], &[Fr::from(49u64); 12]);
                    assert_eq!(
                        (solution.a[12], solution.b[12], solution.c[12]),
                        (y, Fr::ONE, y)
                    );
                }
            }
        }
    }

    #[test]
    fn source_constants_in_hints_preserve_inverse_witness() {
        for split_seven in [false, true] {
            let mut words = vec![2, 2, 1, 1, 1, 1, 1, 0, 1];
            if split_seven {
                words.extend([u32::MAX, 0, 1, 2, 2, 0, 7, 0, 1, 2]);
            } else {
                words.extend([u32::MAX, 0, 1, 1, 5, 0, 1, 2]);
            }
            // InvZero(7) * 7 = 1, checking the generated hint wire.
            words.extend([0, 1, 1, 1, 1, 1, 5, 0, 1, 0]);
            let coefficients = encode_fields(&[
                Fr::ZERO,
                Fr::ONE,
                Fr::from(2u64),
                -Fr::ONE,
                -Fr::from(2u64),
                Fr::from(7u64),
                Fr::from(49u64),
                Fr::from(5u64),
            ]);
            let plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
            if !crate::simd::cpu_option("ZOPRO_CPU_COMPACT_COEFFS") {
                assert_eq!(plan.coefficients.len(), if split_seven { 9 } else { 8 });
            }
            let image = plan.image();
            for plan in [plan, Plan::from_image(&image).unwrap()] {
                assert_eq!(plan.image(), image);
                let solution = plan.solve(&[]).unwrap();
                let inverse = Fr::from(7u64).inverse().unwrap();
                assert_eq!(solution.w, [Fr::ONE, inverse]);
                assert_eq!(solution.a, [inverse]);
                assert_eq!(solution.b, [Fr::from(7u64)]);
                assert_eq!(solution.c, [Fr::ONE]);
            }
        }
    }

    #[test]
    fn mapped_prefixes_validate_roundtrip_and_keep_the_owner_alive() {
        let (words, coefficients) = with_sums();
        let reference = Plan::new(&encode_words(&words), &coefficients).unwrap();
        let image = reference.image();
        let witness = [Fr::from(5u64), -Fr::from(5u64), Fr::from(25u64)];
        let expected = reference.solve(&witness).unwrap();
        let mut backing = vec![0u8; image.len() + 16];
        let offset = (4 - backing.as_ptr() as usize % 4) % 4;
        backing[offset..offset + image.len()].copy_from_slice(&image);
        let owner: super::super::Image = std::sync::Arc::new(backing);
        let bytes = owner.as_ref().as_ref();
        let mut mapped =
            Plan::from_image_with_owner(&bytes[offset..offset + image.len()], Some(&owner))
                .unwrap();
        assert_eq!(
            matches!(mapped.sums, super::super::Store::Mapped { .. }),
            cfg!(target_endian = "little")
        );
        if cfg!(target_endian = "little") {
            assert_eq!(mapped.sums.owned_bytes(), Some(0));
        }
        assert_eq!(mapped.image(), image);
        let got = mapped.solve(&witness).unwrap();
        assert_eq!(got.w, expected.w);
        assert_eq!(got.a, expected.a);
        assert_eq!(got.b, expected.b);
        assert_eq!(got.c, expected.c);
        // Rewrites get private storage and preserve the immutable image.
        mapped.sums.make_mut();
        assert!(matches!(mapped.sums, super::super::Store::Owned(_)));
        assert_eq!(mapped.image(), image);
        assert_eq!(
            &owner.as_ref().as_ref()[offset..offset + image.len()],
            &image
        );
        let mapped = Plan::from_image_with_owner(
            &owner.as_ref().as_ref()[offset..offset + image.len()],
            Some(&owner),
        )
        .unwrap();
        drop(owner);
        assert_eq!(mapped.solve(&witness).unwrap().w, expected.w);
        assert_eq!(mapped.image(), image);
    }

    #[test]
    fn mapped_prefixes_reject_damage_and_fall_back_for_unaligned_or_unrelated_owners() {
        let (words, coefficients) = with_sums();
        let plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
        let image = plan.image();
        let owner: super::super::Image = std::sync::Arc::new(image.clone());
        for end in 0..image.len() {
            assert!(
                Plan::from_image_with_owner(&owner.as_ref().as_ref()[..end], Some(&owner)).is_err()
            );
        }
        let offset = 52
            + 4 * (plan.a_indices.len() + plan.b_indices.len())
            + 32 * plan.coefficients.len()
            + 8 * plan.terms.len();
        let mut damaged = image.clone();
        damaged[offset + 8..offset + 12].copy_from_slice(&u32::MAX.to_le_bytes());
        let damaged: super::super::Image = std::sync::Arc::new(damaged);
        assert!(Plan::from_image_with_owner(damaged.as_ref().as_ref(), Some(&damaged)).is_err());
        let mut backing = vec![0u8; image.len() + 16];
        let offset = (4 - backing.as_ptr() as usize % 4) % 4 + 1;
        backing[offset..offset + image.len()].copy_from_slice(&image);
        let unaligned: super::super::Image = std::sync::Arc::new(backing);
        let p = Plan::from_image_with_owner(
            &unaligned.as_ref().as_ref()[offset..offset + image.len()],
            Some(&unaligned),
        )
        .unwrap();
        assert!(matches!(p.sums, super::super::Store::Owned(_)));
        assert_eq!(p.image(), image);
        let p = Plan::from_image_with_owner(&image, Some(&owner)).unwrap();
        assert!(matches!(p.sums, super::super::Store::Owned(_)));
        assert_eq!(p.image(), image);
    }

    #[test]
    fn inverse_chunks_preserve_values_and_bound_capacity() {
        let mut pool = Inverses::default();
        assert_eq!(pool.insert(Fr::ONE).unwrap(), INVERSE_ONE);
        assert_eq!(pool.insert(-Fr::ONE).unwrap(), INVERSE_MINUS_ONE);
        assert!(pool.chunks.is_empty());
        let mut expected = vec![Fr::ZERO];
        expected.extend((2..=1025u64).map(Fr::from));
        expected.extend((2..=1025u64).map(|v| -Fr::from(v)));
        for (i, &value) in expected.iter().enumerate() {
            assert_eq!(pool.insert(value).unwrap(), i as u32);
            assert_eq!(pool.len, i + 1);
            assert_eq!(pool.chunks.len(), (i + 1).div_ceil(INVERSE_CHUNK));
            assert!(pool.chunks.capacity() <= (2 * pool.chunks.len()).max(4));
        }
        for (i, &value) in expected.iter().enumerate() {
            assert_eq!(pool.get(i as u32), value);
        }
        assert_eq!(pool.get(INVERSE_ONE), Fr::ONE);
        assert_eq!(pool.get(INVERSE_MINUS_ONE), -Fr::ONE);
        assert_eq!(core::mem::size_of::<Assignment>(), 16);
        if cfg!(target_pointer_width = "64") {
            assert_eq!(core::mem::size_of::<Op>(), 72);
        } else {
            assert!(core::mem::size_of::<Op>() <= 72);
        }
        pool.len = INVERSE_MINUS_ONE as usize;
        assert!(pool.insert(Fr::ZERO).is_err());
    }

    #[test]
    fn arbitrary_assignment_coefficients_solve_and_roundtrip() {
        for k in [
            Fr::from(2u64),
            -Fr::from(7u64),
            Fr::from(999u64),
            Fr::ONE,
            -Fr::ONE,
        ] {
            // (k * internal X) * ONE = public Y.
            let words = [2, 3, 2, 2, 1, 0, 0, 0, 0, 1, 1, 1, 5, 2, 1, 0, 1, 1];
            let coefficients = encode_fields(&[
                Fr::ZERO,
                Fr::ONE,
                Fr::from(2u64),
                -Fr::ONE,
                -Fr::from(2u64),
                k,
            ]);
            let plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
            let image = plan.image();
            for plan in [plan, Plan::from_image(&image).unwrap()] {
                assert_eq!(plan.image(), image);
                for value in [0, 1, 37, 1001u64] {
                    let x = Fr::from(value);
                    let solution = plan.solve(&[k * x]).unwrap();
                    assert_eq!(solution.w, [Fr::ONE, k * x, x]);
                    assert_eq!(solution.a, [k * x]);
                    assert_eq!(solution.b, [Fr::ONE]);
                    assert_eq!(solution.c, [k * x]);
                }
            }
        }
    }

    #[test]
    fn image_preserves_arbitrary_reduced_inverse_payloads() {
        let words = [2, 3, 2, 2, 1, 0, 0, 0, 0, 1, 1, 1, 5, 2, 1, 0, 1, 1];
        let coefficients = encode_fields(&[
            Fr::ZERO,
            Fr::ONE,
            Fr::from(2u64),
            -Fr::ONE,
            -Fr::from(2u64),
            Fr::from(7u64),
        ]);
        for value in [
            Fr::ZERO,
            Fr::ONE,
            -Fr::ONE,
            Fr::from(123u64),
            -Fr::from(456u64),
        ] {
            let mut plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
            let index = plan.inverses.insert(value).unwrap();
            let Op::Constraint(step) = &mut plan.ops[0] else {
                panic!("constraint");
            };
            step.assignment.as_mut().unwrap().inverse = index;
            let image = plan.image();
            let loaded = Plan::from_image(&image).unwrap();
            assert_eq!(loaded.image(), image);
            let Op::Constraint(step) = &loaded.ops[0] else {
                panic!("constraint");
            };
            assert_eq!(
                loaded
                    .inverses
                    .get(step.assignment.as_ref().unwrap().inverse),
                value
            );
        }
    }

    fn encode_words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|v| v.to_le_bytes()).collect()
    }
    fn encode_fields(values: &[Fr]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|v| v.0.iter().flat_map(|w| w.to_le_bytes()))
            .collect()
    }
    fn small() -> (Vec<u32>, Vec<u8>) {
        // ONE, public Y, secret X, internal X²; X² = Y is checked before
        // row zero in storage, but after it in dependency order.
        (
            vec![
                2, 4, 3, 2, 2, 0, 3, 2, 0, 2, 3, 2, 3, 1, 1, 1, 1, 1, 2, 1, 2, 1, 3, 0, 1, 1, 1, 1,
                3, 1, 0, 1, 1,
            ],
            encode_fields(&[Fr::ZERO, Fr::ONE, Fr::from(2u64), -Fr::ONE, -Fr::from(2u64)]),
        )
    }

    #[test]
    fn refined_components_match_sequential_execution() {
        fn plan(branches: usize) -> Plan {
            let n_wires = branches + 5;
            let mut coefficients =
                vec![Fr::ZERO, Fr::ONE, Fr::from(2u64), -Fr::ONE, -Fr::from(2u64)];
            coefficients.extend((0..branches).map(|i| Fr::from(i as u64 + 7)));
            let assignment = |wire| {
                Some(Assignment {
                    side: 2,
                    wire: wire as u32,
                    coefficient: 1,
                    inverse: INVERSE_ONE,
                })
            };
            let mut ops = vec![Op::Constraint(Step {
                constraint: 0,
                sums: (0, 0),
                first_slot: 0,
                expressions: [Expression::Wire(2), Expression::Wire(2), Expression::Zero],
                assignment: assignment(3),
            })];
            let mut sums = Vec::new();
            for i in 0..branches {
                sums.push(Sum {
                    previous: NONE | STORED,
                    term: Term::new(i + 5, 3),
                });
                ops.push(Op::Constraint(Step {
                    constraint: i as u32 + 1,
                    sums: (i as u32, i as u32 + 1),
                    first_slot: i as u32,
                    expressions: [
                        Expression::Wire((n_wires + i) as u32),
                        Expression::Constant(1),
                        Expression::Zero,
                    ],
                    assignment: assignment(i + 4),
                }));
            }
            let terms = (0..branches).map(|i| Term::new(1, i + 4)).collect();
            ops.push(Op::Constraint(Step {
                constraint: branches as u32 + 1,
                sums: (branches as u32, branches as u32),
                first_slot: branches as u32,
                expressions: [
                    Expression::Sum(0, branches as u32),
                    Expression::Constant(1),
                    Expression::Zero,
                ],
                assignment: assignment(branches + 4),
            }));
            ops.push(Op::Constraint(Step {
                constraint: branches as u32 + 2,
                sums: (branches as u32, branches as u32),
                first_slot: branches as u32,
                expressions: [
                    Expression::Wire(branches as u32 + 4),
                    Expression::Constant(1),
                    Expression::Wire(1),
                ],
                assignment: None,
            }));
            Plan {
                n_wires,
                n_inputs: 3,
                n_public: 2,
                a_indices: Vec::new(),
                b_indices: Vec::new(),
                k_indices: None,
                commitments: Vec::new(),
                tables: Vec::new(),
                coefficients,
                inverses: Inverses::default(),
                terms,
                hint_inputs: Vec::new(),
                sums: crate::Store::Owned(sums),
                n_slots: branches,
                n_constraints: branches + 3,
                ops,
                fuse_sums: 2,
                schedule: std::sync::OnceLock::new(),
                #[cfg(zopro_resource_schedule)]
                b2_origins: std::sync::OnceLock::new(),
                definite: std::sync::OnceLock::new(),
            }
        }
        fn verify(plan: &Plan, schedule: &Schedule) {
            for parent in schedule.epochs.iter().flatten() {
                let Some(waves) = schedule.refined.get(&(parent[0] as usize)) else {
                    continue;
                };
                let mut flattened: Vec<_> = waves.iter().flatten().flatten().copied().collect();
                flattened.sort_unstable();
                assert_eq!(&flattened, parent, "each original op occurs exactly once");
                let mut location = std::collections::HashMap::new();
                for (wave, tasks) in waves.iter().enumerate() {
                    for (task, ops) in tasks.iter().enumerate() {
                        for (position, &op) in ops.iter().enumerate() {
                            assert!(location.insert(op, (wave, task, position)).is_none());
                        }
                    }
                }
                let mut producers = std::collections::HashMap::new();
                for &op in parent {
                    for wire in plan.writes(&plan.ops[op as usize]) {
                        assert!(producers.insert(wire, op).is_none());
                    }
                }
                let mut reads = Vec::new();
                for &op in parent {
                    plan.reads(&plan.ops[op as usize], &mut reads);
                    for wire in &reads {
                        let Some(&producer) = producers.get(wire) else {
                            continue;
                        };
                        if producer == op {
                            continue;
                        }
                        let p = location[&producer];
                        let c = location[&op];
                        assert!(
                            p.0 < c.0 || (p.0 == c.0 && p.1 == c.1 && p.2 < c.2),
                            "a producer must complete before its reader"
                        );
                    }
                }
            }
        }
        fn run(
            plan: &Plan,
            schedule: Option<&Schedule>,
            x: Fr,
            bad: bool,
            materialize_c: bool,
        ) -> (Result<(), SolveError>, Vec<Vec<Fr>>) {
            let weight = plan.coefficients[5..]
                .iter()
                .copied()
                .fold(Fr::ZERO, |a, b| a + b);
            let mut w = vec![Fr::ZERO; plan.n_wires + plan.n_slots];
            w[0] = Fr::ONE;
            w[1] = x * x * weight + if bad { Fr::ONE } else { Fr::ZERO };
            w[2] = x;
            let mut a = vec![Fr::ZERO; plan.n_constraints];
            let mut b = a.clone();
            let mut c = if materialize_c { a.clone() } else { Vec::new() };
            let view = View {
                w: w.as_mut_ptr(),
                a: a.as_mut_ptr(),
                b: b.as_mut_ptr(),
                c: if materialize_c {
                    c.as_mut_ptr()
                } else {
                    core::ptr::null_mut()
                },
                commitments: core::ptr::null_mut(),
            };
            let result = if let Some(schedule) = schedule {
                // SAFETY: the checked schedule owns all writes and orders dependencies.
                unsafe { plan.execute_schedule(schedule, view, &[]) }
            } else {
                let mut result = Ok(());
                for op in &plan.ops {
                    // SAFETY: the synthetic plan is in dependency order.
                    if let Err(error) = unsafe { plan.run(op, view, &[]) } {
                        result = Err(error);
                        break;
                    }
                }
                result
            };
            (result, vec![w, a, b, c])
        }
        let plan = plan(128);
        assert!(plan.definitely_writes_all());
        #[cfg(all(target_os = "macos", target_arch = "aarch64", zopro_bounded_schedule))]
        {
            let schedule = bounded::build(&plan, 4, 0, 0).expect("bounded schedule");
            verify(&plan, &schedule);
            let expected = run(&plan, None, Fr::ONE, false, true);
            assert_eq!(run(&plan, Some(&schedule), Fr::ONE, false, true), expected);
        }
        for outer in [1, 2, 4] {
            for local in [0, 1, 2, 4, 8, 64] {
                let schedule = plan.build_schedule_with_refinement(outer, local, 16, 0);
                verify(&plan, &schedule);
                if outer == 1 && local >= 2 {
                    assert!(!schedule.refined.is_empty());
                }
                for threads in [1, 4, 16] {
                    let pool = rayon::ThreadPoolBuilder::new()
                        .num_threads(threads)
                        .build()
                        .unwrap();
                    for x in [Fr::ZERO, Fr::ONE, -Fr::ONE, Fr::from(1234567u64)] {
                        for materialize_c in [false, true] {
                            let expected = run(&plan, None, x, false, materialize_c);
                            assert!(expected.0.is_ok());
                            let actual = pool
                                .install(|| run(&plan, Some(&schedule), x, false, materialize_c));
                            assert_eq!(actual, expected);
                            assert!(pool
                                .install(|| run(&plan, Some(&schedule), x, true, materialize_c))
                                .0
                                .is_err());
                        }
                    }
                }
            }
        }
    }

    /// The parallel solve of a dumped circuit (ZOPRO_DUMP=<dir>, every
    /// shape with a witness) against the one-thread solve, wire for wire.
    #[test]
    fn parallel_solve_matches_the_sequential_one() {
        let Ok(dump) = std::env::var("ZOPRO_DUMP") else {
            return;
        };
        for entry in std::fs::read_dir(dump).unwrap() {
            let dir = entry.unwrap().path();
            let (Ok(program), Ok(coefficients), Ok(witness)) = (
                std::fs::read(dir.join("program")),
                std::fs::read(dir.join("coefficients")),
                std::fs::read(dir.join("witness")),
            ) else {
                continue;
            };
            let plan = Plan::new(&program, &coefficients).unwrap();
            let witness = crate::decode_frs(&witness);
            let view = |solution: &Solution| {
                [
                    solution.w.clone(),
                    solution.a.clone(),
                    solution.b.clone(),
                    solution.c.clone(),
                ]
            };
            let parallel = view(&plan.solve(&witness).unwrap());
            let sequential = {
                let mut w = vec![Fr::ZERO; plan.n_wires + plan.n_slots];
                w[0] = Fr::ONE;
                w[1..plan.n_inputs].copy_from_slice(&witness);
                let (mut a, mut b, mut c) = (
                    vec![Fr::ZERO; plan.n_constraints],
                    vec![Fr::ZERO; plan.n_constraints],
                    vec![Fr::ZERO; plan.n_constraints],
                );
                let v = View {
                    w: w.as_mut_ptr(),
                    a: a.as_mut_ptr(),
                    b: b.as_mut_ptr(),
                    c: c.as_mut_ptr(),
                    commitments: core::ptr::null_mut(),
                };
                for op in &plan.ops {
                    unsafe { plan.run(op, v, &[]).unwrap() };
                }
                w.truncate(plan.n_wires);
                [w, a, b, c]
            };
            assert!(
                parallel == sequential,
                "{}: the parallel solve differs",
                dir.display()
            );
            let schedule = plan.schedule.get().expect("a schedule");
            let widest = schedule
                .epochs
                .iter()
                .map(|tasks| tasks[0].len())
                .sum::<usize>();
            eprintln!(
                "{}: {} ops, critical path {} ops over {} epochs",
                dir.display(),
                plan.ops.len(),
                widest,
                schedule.epochs.len()
            );
        }
    }

    #[test]
    fn shared_instruction_pool_preserves_concurrent_witnesses_and_errors() {
        let (words, coefficients) = small();
        let plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        std::thread::scope(|scope| {
            for value in [3u64, 7, 11, 13] {
                let plan = &plan;
                let pool = &pool;
                scope.spawn(move || {
                    let x = Fr::from(value);
                    let witness = [x * x, x];
                    let solve = |inputs: &[Fr]| {
                        plan.solve_with_pool(inputs, 4, &[], true, Some(pool), &[])
                    };
                    assert_eq!(
                        solve(&[Fr::ZERO, x]).err().unwrap(),
                        SolveError::Unsatisfied { constraint: 0 }
                    );
                    let actual = solve(&witness).unwrap();
                    let expected = plan.solve_in(&witness, 4, &[]).unwrap();
                    assert_eq!(
                        (actual.w, actual.a, actual.b, actual.c),
                        (expected.w, expected.a, expected.b, expected.c)
                    );
                });
            }
        });
    }

    #[test]
    fn solves_and_rejects_invalid_witnesses() {
        let (words, coefficients) = small();
        let plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
        assert!(plan.matches(3, 2, 2, 2, &[]));
        assert!(!plan.matches(3, 2, 1, 2, &[]));
        for x in [Fr::ZERO, Fr::ONE, -Fr::ONE, Fr::from(123456u64)] {
            let solution = plan.solve(&[x * x, x]).unwrap();
            assert_eq!(solution.w, [Fr::ONE, x * x, x, x * x]);
            assert_eq!(solution.a, [x * x, x]);
            assert_eq!(solution.b, [Fr::ONE, x]);
            assert_eq!(solution.c, [x * x, x * x]);
            assert_eq!(
                plan.solve(&[x * x + Fr::ONE, x]).err().unwrap().to_string(),
                "constraint #0 is not satisfied"
            );
            // Failure does not contaminate the next witness.
            assert!(plan.solve(&[x * x, x]).is_ok());
        }
        assert!(plan.solve(&[]).is_err());
        assert!(plan.solve(&[Fr::ZERO; 3]).is_err());
    }

    #[cfg(gpu)]
    #[test]
    fn metal_rows_are_reusable_after_a_failed_witness() {
        use core::mem::MaybeUninit;

        let (words, coefficients) = small();
        let plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
        let mut rows = [[MaybeUninit::new(Fr::from(100u64)); 4]; 3];
        for (x, materialize_c, c_len) in [
            (Fr::from(9u64), true, 4),
            (Fr::from(17u64), false, 4),
            (Fr::from(23u64), false, 0),
            (Fr::ZERO, true, 4),
        ] {
            let [a, b, c] = &mut rows;
            let invalid = [x * x + Fr::ONE, x];
            assert!(plan
                .solve_with_metal_rows(&invalid, 4, &[], materialize_c, [a, b, &mut c[..c_len]], &[])
                .is_err());

            let [a, b, c] = &mut rows;
            let witness = [x * x, x];
            let solved = plan
                .solve_with_metal_rows(&witness, 4, &[], materialize_c, [a, b, &mut c[..c_len]], &[])
                .unwrap();
            let reference = plan.solve(&witness).unwrap();
            assert_eq!(solved.w, reference.w);
            assert!(solved.a.is_empty() && solved.b.is_empty() && solved.c.is_empty());
            let required = if materialize_c { 3 } else { 2 };
            for (row, values) in rows[..required].iter().zip([reference.a, reference.b, reference.c]) {
                // SAFETY: all entries of the requested rows, including
                // padding, were initialized by the successful solve.
                let actual = row.map(|value| unsafe { value.assume_init() });
                assert_eq!(&actual[..2], values);
                assert_eq!(&actual[2..], &[Fr::ZERO; 2]);
            }
        }
    }

    #[test]
    fn unknown_input_with_zero_divisor() {
        let mut coefficients = small().1;
        coefficients.extend(encode_fields(&[Fr::from(7u64)]));
        for side in 0..2 {
            let mut words = vec![2, 4, 3, 1, 1, 0, 4, 4, 0, 1, 2, 3, 0, 1, 2, 3, 0];
            let mut expressions = [vec![1, 0, 5, 3], vec![1, 2], vec![1, 1]];
            if side == 1 {
                expressions.swap(0, 1);
            }
            words.extend(
                expressions
                    .iter()
                    .map(|expression| (expression.len() / 2) as u32),
            );
            for expression in expressions {
                words.extend(expression);
            }
            let plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
            let result = plan.solve(&[Fr::ZERO, Fr::ZERO]).unwrap();
            assert_eq!(result.w[3], Fr::ZERO);
            assert!(plan.solve(&[Fr::ONE, Fr::ZERO]).is_err());
            let result = plan.solve(&[Fr::from(24u64), Fr::from(3u64)]).unwrap();
            assert_eq!(result.w[3], Fr::ONE); // (1 + 7*1) * 3 = 24
        }
    }

    // ONE, X, Y, Z, then U, V and V²: a long linear expression shared by
    // three constraints, interned as sums.
    fn with_sums() -> (Vec<u32>, Vec<u8>) {
        with_linear_base(vec![2, 1, 3, 2, 5, 3])
    }

    fn with_linear_base(base: Vec<u32>) -> (Vec<u32>, Vec<u8>) {
        let mut coefficients = small().1;
        coefficients.extend(encode_fields(&[
            Fr::from(3u64),
            Fr::from(5u64),
            Fr::from(7u64),
        ]));
        let mut program = vec![
            2, 7, 4, 1, 3, 0, 7, 7, 0, 1, 2, 3, 4, 5, 6, 0, 1, 2, 3, 4, 5, 6,
        ];
        let mut first = base.clone();
        first.extend([6, 0]);
        let mut second = base;
        second.extend([1, 4, 7, 0]);
        for (row, expressions) in [
            [first.clone(), first, vec![1, 4]],
            [second.clone(), vec![1, 0], vec![1, 5]],
            [second, vec![1, 5], vec![1, 6]],
        ]
        .into_iter()
        .enumerate()
        {
            program.push(row as u32);
            program.extend(
                expressions
                    .iter()
                    .map(|expression| (expression.len() / 2) as u32),
            );
            for expression in expressions {
                program.extend(expression);
            }
        }
        (program, coefficients)
    }

    #[test]
    fn fused_sums_preserve_stored_prefixes_and_images() {
        for terms in [3, 8, 11] {
            let base: Vec<u32> = (0..terms).flat_map(|i| [5 + i % 3, 1 + i % 3]).collect();
            let (program, coefficients) = with_linear_base(base.clone());
            let mut reference = Plan::new(&encode_words(&program), &coefficients).unwrap();
            reference.fuse_sums = 0;
            assert!(reference.sums.windows(terms as usize).any(|run| {
                run.iter().enumerate().all(|(i, s)| {
                    (i + 1 == run.len() || !s.stored())
                        && (i == 0 || matches!(s.previous(), Previous::Chain))
                        && s.term.wire() != 0
                        && s.term.coefficient() > 4
                })
            }));
            for mode in [1, 2] {
                let mut fused = Plan::from_image(&reference.image()).unwrap();
                fused.fuse_sums = mode;
                for sample in 0..50u64 {
                    let x = Fr::from(sample);
                    let y = -x;
                    let z = x * x;
                    let inputs = [x, y, z];
                    let weights = [Fr::from(3u64), Fr::from(5u64), Fr::from(7u64)];
                    let value: Fr = base
                        .chunks_exact(2)
                        .map(|term| {
                            weights[(term[0] - 5) as usize] * inputs[(term[1] - 1) as usize]
                        })
                        .fold(Fr::ZERO, |acc, x| acc + x);
                    let u = (value + Fr::from(5u64)).square();
                    let v = value + u + Fr::from(7u64);
                    let expected = reference.solve(&inputs).unwrap();
                    let actual = fused.solve(&inputs).unwrap();
                    assert_eq!(actual.w, [Fr::ONE, x, y, z, u, v, v * v]);
                    assert_eq!(actual.w, expected.w);
                    assert_eq!(actual.a, expected.a);
                    assert_eq!(actual.b, expected.b);
                    assert_eq!(actual.c, expected.c);
                }
            }
        }
    }

    #[test]
    fn repeated_linear_expressions_use_fresh_witness_values() {
        let (program, coefficients) = with_sums();
        let plan = Plan::new(&encode_words(&program), &coefficients).unwrap();
        for sample in 0..50u64 {
            let x = Fr::from(sample);
            let y = -x;
            let z = x * x;
            let base = x.double() - y + Fr::from(3u64) * z;
            let u = (base + Fr::from(5u64)).square();
            let v = base + u + Fr::from(7u64);
            let solution = plan.solve(&[x, y, z]).unwrap();
            assert_eq!(solution.w, [Fr::ONE, x, y, z, u, v, v * v]);
            assert_eq!(solution.a, [base + Fr::from(5u64), v, v]);
            assert_eq!(solution.b, [base + Fr::from(5u64), Fr::ONE, v]);
            assert_eq!(solution.c, [u, v, v * v]);
        }
    }

    // ONE, secret X; hints: the two low bits of X (b0, b1) and its inverse.
    // Constraints: b0 and b1 are bits, b0 + 2 b1 = X, X * inverse = 1.
    fn with_hints() -> Vec<u32> {
        vec![
            2,
            5,
            2,
            1,
            4,
            2,
            3,
            4,
            1,
            2,
            3,
            0,
            2,
            3,
            4, // header, A and B wires
            u32::MAX,
            1,
            1,
            1,
            1,
            1,
            2,
            4, // b0, b1 = nBits(X)
            u32::MAX,
            0,
            1,
            1,
            1,
            1,
            4,
            5, // inverse = InvZeroHint(X)
            0,
            1,
            1,
            1,
            1,
            2,
            1,
            2,
            1,
            2, // b0 * b0 = b0
            1,
            1,
            1,
            1,
            1,
            3,
            1,
            3,
            1,
            3, // b1 * b1 = b1
            2,
            2,
            1,
            1,
            1,
            2,
            2,
            3,
            1,
            0,
            1,
            1, // (b0 + 2 b1) * 1 = X
            3,
            1,
            1,
            1,
            1,
            1,
            1,
            4,
            1,
            0, // X * inverse = 1
        ]
    }

    #[test]
    fn solves_bits_and_inverse_hints() {
        let coefficients = small().1;
        let plan = Plan::new(&encode_words(&with_hints()), &coefficients).unwrap();
        assert!(plan.matches(3, 4, 4, 4, &[]));
        for x in 1..4u64 {
            let x = Fr::from(x);
            let bit = |i: u32| Fr::from((x.to_canonical()[0] >> i) & 1);
            let solution = plan.solve(&[x]).unwrap();
            let inverse = x.inverse().unwrap();
            assert_eq!(solution.w, [Fr::ONE, x, bit(0), bit(1), inverse]);
            assert_eq!(solution.a[3], x);
            assert_eq!(solution.b[3], inverse);
            assert_eq!(solution.c[3], Fr::ONE);
        }
        // The inverse of zero is zero, which X * inverse = 1 rejects.
        assert_eq!(
            plan.solve(&[Fr::ZERO]).err().unwrap().to_string(),
            "constraint #3 is not satisfied"
        );
        // Omitting output rows must still reject unsatisfied constraints.
        assert_eq!(
            plan.solve_in_with_slots(&[Fr::ZERO], 4, &[], false).err(),
            Some(SolveError::Unsatisfied { constraint: 3 })
        );
        assert_eq!(
            plan.solve_in_with_slots(&[Fr::from(4u64)], 4, &[], false)
                .err(),
            Some(SolveError::Unsatisfied { constraint: 2 })
        );
        // Two bits do not hold four.
        assert_eq!(
            plan.solve(&[Fr::from(4u64)]).err().unwrap().to_string(),
            "constraint #2 is not satisfied"
        );
    }

    #[test]
    fn rejects_invalid_hints() {
        let coefficients = small().1;
        for (index, value) in [
            (16, 2), // unknown hint kind
            (17, 2), // two inputs
            (20, 2), // input from an unsolved wire
            (21, 1), // outputs over a solved wire
            (22, 2), // no outputs
            (29, 6), // outputs out of order
            (5, 1),  // one hint record more than counted
        ] {
            let mut words = with_hints();
            words[index] = value;
            assert!(
                Plan::new(&encode_words(&words), &coefficients).is_err(),
                "word {index} = {value}"
            );
        }
    }

    #[test]
    fn validates_program_before_solving() {
        let (words, coefficients) = small();
        let bytes = encode_words(&words);
        for len in 0..bytes.len() {
            assert!(
                Plan::new(&bytes[..len], &coefficients).is_err(),
                "length {len}"
            );
        }
        let mut changed = words.clone();
        changed.push(0);
        assert!(Plan::new(&encode_words(&changed), &coefficients).is_err());
        for (index, value) in [
            (0, 1),
            (1, u32::MAX),
            (2, 0),
            (3, 4),
            (4, u32::MAX),
            (5, 1),
            (6, u32::MAX),
            (8, 4),
            (9, 0),
            (13, 0),
            (21, 0),
            (22, 4),
            (23, 1),
            (20, 4),
            (17, 5),
            (18, 3),
            (19, 5),
        ] {
            let mut changed = words.clone();
            changed[index] = value;
            assert!(
                Plan::new(&encode_words(&changed), &coefficients).is_err(),
                "word {index} = {value}"
            );
        }
        let mut changed = coefficients.clone();
        changed[0] = 1;
        assert!(Plan::new(&bytes, &changed).is_err());
        assert!(Plan::new(&bytes, &coefficients[..coefficients.len() - 1]).is_err());
        // Noncanonical table entries cannot enter field arithmetic.
        let mut changed = coefficients.clone();
        changed.extend(Fr::MODULUS.iter().flat_map(|w| w.to_le_bytes()));
        assert!(Plan::new(&bytes, &changed).is_err());
    }

    #[test]
    fn linear_c_metadata_matches_fresh_solver_rows() {
        let (small_words, coefficients) = small();
        let (sums_words, sums_coefficients) = with_sums();
        for (program, coefficients, witness) in [
            (
                small_words,
                coefficients.clone(),
                vec![Fr::from(9u64), Fr::from(3u64)],
            ),
            (
                sums_words,
                sums_coefficients,
                vec![Fr::from(5u64), -Fr::from(5u64), Fr::from(25u64)],
            ),
            (with_hints(), coefficients, vec![Fr::from(3u64)]),
        ] {
            let plan = Plan::new(&encode_words(&program), &coefficients).unwrap();
            for plan in [&plan, &reloaded(&plan)] {
                assert!(plan.definitely_writes_all());
                let slots: Vec<_> = (plan.n_wires..plan.n_wires + plan.n_slots).collect();
                let solution = plan
                    .solve_in_with_slots(&witness, plan.n_constraints, &slots, true)
                    .unwrap();
                let mut c = vec![Fr::ZERO; plan.n_constraints];
                for term in plan.linear_c().terms {
                    c[term.row] += term.coefficient * solution.w[term.wire];
                }
                assert_eq!(c, solution.c);
                let without_c = plan
                    .solve_in_with_slots(&witness, plan.n_constraints, &slots, false)
                    .unwrap();
                assert_eq!(solution.w, without_c.w);
                assert_eq!(solution.a, without_c.a);
                assert_eq!(solution.b, without_c.b);
                assert!(without_c.c.is_empty());
            }
        }
    }

    #[test]
    fn incomplete_images_keep_initialized_storage() {
        let (words, coefficients) = small();
        let mut plan = Plan::new(&encode_words(&words), &coefficients).unwrap();
        assert!(plan.definitely_writes_all());
        plan.ops.pop(); // Missing one output row must retain the safe fallback.
        let plan = reloaded(&plan);
        assert!(!plan.definitely_writes_all());
        assert!(plan.equal_wire_groups().is_empty());
        let solution = plan.solve(&[Fr::from(9u64), Fr::from(3u64)]).unwrap();
        assert!(solution.a.iter().any(|v| *v == Fr::ZERO));
        assert_eq!(solution.w[3], Fr::from(9u64));
    }

    #[test]
    fn an_image_solves_as_its_plan() {
        let (small_words, coefficients) = small();
        let (sums_words, sums_coefficients) = with_sums();
        for (program, coefficients, witness) in [
            (
                small_words,
                coefficients.clone(),
                vec![Fr::from(9u64), Fr::from(3u64)],
            ),
            (
                sums_words,
                sums_coefficients,
                vec![Fr::from(5u64), -Fr::from(5u64), Fr::from(25u64)],
            ),
            (with_hints(), coefficients, vec![Fr::from(3u64)]),
        ] {
            let plan = Plan::new(&encode_words(&program), &coefficients).unwrap();
            let loaded = reloaded(&plan);
            let (expected, actual) = (
                plan.solve(&witness).unwrap(),
                loaded.solve(&witness).unwrap(),
            );
            assert_eq!(
                (expected.w, expected.a, expected.b, expected.c),
                (actual.w, actual.a, actual.b, actual.c)
            );
            assert_eq!(
                (
                    loaded.n_wires,
                    loaded.n_public,
                    &loaded.a_indices,
                    &loaded.b_indices
                ),
                (
                    plan.n_wires,
                    plan.n_public,
                    &plan.a_indices,
                    &plan.b_indices
                )
            );
        }
    }

    #[test]
    fn a_damaged_image_is_an_error() {
        let (program, coefficients) = with_sums();
        let image = Plan::new(&encode_words(&program), &coefficients)
            .unwrap()
            .image();
        let word = |at: usize, value: u32| {
            let mut damaged = image.clone();
            damaged[at..at + 4].copy_from_slice(&value.to_le_bytes());
            Plan::from_image(&damaged).err()
        };
        assert_eq!(word(4, IMAGE_VERSION_V3 as u32 + 1), Some("unsupported solver image"));
        // The wire count, the first A index, and both words of the first
        // term, past the lists they index.
        assert_eq!(word(8, 0), Some(DAMAGED_IMAGE));
        assert_eq!(word(52, u32::MAX), Some(DAMAGED_IMAGE));
        let header = |i: usize| {
            u32::from_le_bytes(image[8 + 4 * i..12 + 4 * i].try_into().unwrap()) as usize
        };
        let terms = 52 + 4 * (header(4) + header(5)) + 32 * header(6);
        assert!(header(7) > 0, "the plan has terms");
        assert_eq!(word(terms, 1000), Some(DAMAGED_IMAGE));
        assert_eq!(word(terms + 4, 1000), Some(DAMAGED_IMAGE));
        // Every prefix and an extension.
        for end in 0..image.len() {
            assert!(Plan::from_image(&image[..end]).is_err(), "{end}");
        }
        assert!(Plan::from_image(&[image.as_slice(), &[0]].concat()).is_err());
    }

    /// From the program deflated, a block at a time, the plan the whole
    /// program builds; a damaged or cut stream is an error.
    #[test]
    fn builds_from_the_deflated_program() {
        let (program, coefficients) = with_sums();
        let program = encode_words(&program);
        let whole = Plan::new(&program, &coefficients).unwrap().image();
        let deflated = miniz_oxide::deflate::compress_to_vec(&program, 6);
        assert_eq!(Plan::from_deflated(&deflated, &coefficients).unwrap().image(), whole);
        // Longer than a block.
        let mut long = program.clone();
        long.extend(std::iter::repeat_n(0u8, 1 << 17));
        assert!(Plan::from_deflated(&miniz_oxide::deflate::compress_to_vec(&long, 6), &coefficients).is_err());
        assert!(Plan::from_deflated(&deflated[..deflated.len() / 2], &coefficients).is_err());
        assert!(Plan::from_deflated(&[0xff; 64], &coefficients).is_err());
    }

    fn reloaded(plan: &Plan) -> Plan {
        let image = plan.image();
        let loaded = Plan::from_image(&image).unwrap();
        assert_eq!(loaded.image(), image);
        loaded
    }

    #[test]
    fn gnark_solver_fixtures() {
        let Some(dir) = std::env::var_os("MOPRO_GNARK_SOLVER_FIXTURES") else {
            eprintln!(
                "set MOPRO_GNARK_SOLVER_FIXTURES to compare with native gnark (enabled in CI)"
            );
            return;
        };
        let mut count = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "case") {
                continue;
            }
            let encoded = std::fs::read(&path).unwrap();
            let mut data = &encoded[..];
            let mut read = || {
                let n = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
                let value = &data[4..4 + n];
                data = &data[4 + n..];
                value
            };
            let program = read();
            let coefficients = read();
            let witness = super::super::frs(read());
            let plan = reloaded(&Plan::new(program, coefficients).unwrap());
            let solution = plan.solve(&witness).unwrap();
            for actual in [&solution.w, &solution.a, &solution.b, &solution.c] {
                assert_eq!(encode_fields(actual), read(), "{}", path.display());
            }
            let invalid = super::super::frs(read());
            assert!(plan.solve(&invalid).is_err(), "{}", path.display());
            assert!(data.is_empty());
            count += 1;
        }
        assert_eq!(
            count, 16,
            "generate fixtures with go test -run TestKernelSolverFixtures first"
        );
    }
}

#[cfg(zopro_resource_schedule)]
impl Plan {
    pub(crate) fn stored_slot_count(&self) -> usize {
        self.n_slots
    }
    pub(crate) fn input_count(&self) -> usize {
        self.n_inputs
    }
}

#[cfg(zopro_sparse_poseidon)]
mod sparse_poseidon;

#[cfg(zopro_resource_schedule)]
pub(crate) use sparse_poseidon::{B2Origins, RuntimeAliases};
