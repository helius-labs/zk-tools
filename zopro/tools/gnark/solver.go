package zoprognark

import (
	"encoding/binary"
	"math"
	"math/big"

	"github.com/consensys/gnark-crypto/ecc/bn254/fr"
	native "github.com/consensys/gnark/backend/groth16/bn254"
	"github.com/consensys/gnark/constraint"
	cs "github.com/consensys/gnark/constraint/bn254"
	"github.com/consensys/gnark/constraint/solver"
)

const (
	hintInvZero         uint32 = 0
	hintBits            uint32 = 1
	hintBsb22Commitment uint32 = 2
	hintRandomize       uint32 = 3
	hintPackedNonzero   uint32 = 4
	hintRowLookup       uint32 = 5
	hintRowCount        uint32 = 6
	hintRangeCount      uint32 = 7
	hintDecomposeHigh   uint32 = 8
	hintBalance         uint32 = 9
	hintPlainCheck      uint32 = 10
	hintModulusGap      uint32 = 11
	hintSha512Chunks    uint32 = 12
	hintSha512Slices    uint32 = 13
	hintLowSplit        uint32 = 14
	hintByteLimbs       uint32 = 15
	hintDecompress      uint32 = 16
	hintEdAdd           uint32 = 17
	hintEdDouble        uint32 = 18
	hintMontFromEd      uint32 = 19
	hintEdFromMont      uint32 = 20
	hintMontTangent     uint32 = 21
	hintMontSlope       uint32 = 22
	hintMontSecond      uint32 = 23
	hintOddRecode       uint32 = 24
	hintShortRecode     uint32 = 25
	hintShortScalars    uint32 = 26
	hintTorsionIndex    uint32 = 27
	hintTorsionRoot     uint32 = 28
	hintOffset          uint32 = 29

	batchInverseRecord uint32 = math.MaxUint32 - 1
	hintRecord         uint32 = math.MaxUint32
)

const zolanaCrypto = "github.com/helius-labs/zolana/prover/server/circuits/crypto/"

// The hints the kernel solves itself, by the kind its plan names them with.
var kernelHints = map[string]uint32{
	solver.GetHintName(solver.InvZeroHint):                                 hintInvZero,
	"github.com/consensys/gnark/std/math/bits.nBits":                       hintBits,
	"github.com/consensys/gnark/frontend/cs.Bsb22CommitmentComputePlaceholder": hintBsb22Commitment,
	"github.com/consensys/gnark/internal/hints.Randomize":                  hintRandomize,
	zolanaCrypto + "curve25519.PackedNonzero":                              hintPackedNonzero,
	zolanaCrypto + "lookup.RowLookupHint":                                  hintRowLookup,
	zolanaCrypto + "lookup.RowCountHint":                                   hintRowCount,
	zolanaCrypto + "nonnative.countHint":                                   hintRangeCount,
	zolanaCrypto + "nonnative.decomposeHighHint":                           hintDecomposeHigh,
	zolanaCrypto + "nonnative.BalanceHint":                                 hintBalance,
	zolanaCrypto + "nonnative.PlainCheckHint":                              hintPlainCheck,
	zolanaCrypto + "nonnative.modulusGapHint":                              hintModulusGap,
	zolanaCrypto + "sha512.sha512ChunksHint":                               hintSha512Chunks,
	zolanaCrypto + "sha512.sha512SlicesHint":                               hintSha512Slices,
	zolanaCrypto + "ed25519.lowSplitHint":                                  hintLowSplit,
	zolanaCrypto + "ed25519.byteLimbsHint":                                 hintByteLimbs,
	zolanaCrypto + "ed25519.decompressHint":                                hintDecompress,
	zolanaCrypto + "ed25519.addHint":                                       hintEdAdd,
	zolanaCrypto + "ed25519.doubleHint":                                    hintEdDouble,
	zolanaCrypto + "ed25519.montFromEdHint":                                hintMontFromEd,
	zolanaCrypto + "ed25519.edFromMontHint":                                hintEdFromMont,
	zolanaCrypto + "ed25519.montTangentHint":                               hintMontTangent,
	zolanaCrypto + "ed25519.montSlopeHint":                                 hintMontSlope,
	zolanaCrypto + "ed25519.montSecondHint":                                hintMontSecond,
	zolanaCrypto + "ed25519.oddRecodeHint":                                 hintOddRecode,
	zolanaCrypto + "ed25519.shortRecodeHint":                               hintShortRecode,
	zolanaCrypto + "ed25519.shortScalarsHint":                              hintShortScalars,
	zolanaCrypto + "ed25519.torsionIndexHint":                              hintTorsionIndex,
	zolanaCrypto + "ed25519.torsionRootHint":                               hintTorsionRoot,
	zolanaCrypto + "ed25519.offsetHint":                                    hintOffset,
}

func termWire(t constraint.Term) uint32 {
	if t.IsConstant() {
		return 0
	}
	return t.VID
}

// constantUint32 evaluates a linear expression that consists only of constant
// terms (wire 0 or marked constant) and returns it if it fits in uint32.
func constantUint32(r1cs *cs.R1CS, expr constraint.LinearExpression) (uint32, bool) {
	var sum fr.Element
	for _, t := range expr {
		if !t.IsConstant() && t.VID != 0 {
			return 0, false
		}
		if int(t.CID) >= len(r1cs.Coefficients) {
			return 0, false
		}
		sum.Add(&sum, &r1cs.Coefficients[t.CID])
	}
	var bi big.Int
	sum.BigInt(&bi)
	if !bi.IsUint64() || bi.Uint64() > math.MaxUint32 {
		return 0, false
	}
	return uint32(bi.Uint64()), true
}

// kernelSolverProgram is the kernel's solver program for a constraint
// system: its R1Cs, BatchInverse blueprints and the hints of kernelHints,
// in gnark's dependency order; nil for a system the kernel cannot solve
// (other hints, unsupported blueprints, Println). Emits v2 when the circuit
// has no commitments, no BatchInverse and only InvZeroHint / bits.nBits,
// and v3 otherwise.
func kernelSolverProgram(r1cs *cs.R1CS, pk *native.ProvingKey) []uint32 {
	commitments, ok := r1cs.CommitmentInfo.(constraint.Groth16Commitments)
	if !ok || len(r1cs.Logs) != 0 || r1cs.Type != constraint.SystemR1CS {
		return nil
	}
	if len(commitments) != len(pk.CommitmentKeys) {
		return nil
	}
	hints := make(map[solver.HintID]uint32, len(r1cs.MHintsDependencies))
	needsV3 := len(commitments) > 0
	for id, name := range r1cs.MHintsDependencies {
		kind, ok := kernelHints[name]
		if !ok {
			return nil
		}
		if kind > hintBits {
			needsV3 = true
		}
		hints[id] = kind
	}
	nInputs := len(r1cs.Public) + len(r1cs.Secret)
	nWires := nInputs + r1cs.NbInternalVariables
	if len(r1cs.Public) == 0 || len(pk.InfinityA) != nWires || len(pk.InfinityB) != nWires {
		return nil
	}
	nHints := 0
	nBatchInverses := 0
	for _, instruction := range r1cs.Instructions {
		if int(instruction.BlueprintID) >= len(r1cs.Blueprints) {
			return nil
		}
		switch r1cs.Blueprints[instruction.BlueprintID].(type) {
		case *constraint.BlueprintGenericR1C:
		case *constraint.BlueprintGenericHint:
			nHints++
		case *constraint.BlueprintBatchInverse[constraint.U64]:
			nBatchInverses++
			needsV3 = true
		default:
			return nil
		}
	}
	if len(r1cs.Instructions) != r1cs.GetNbConstraints()+nHints+nBatchInverses {
		return nil
	}
	indices := func(infinity []bool) []uint32 {
		out := make([]uint32, 0, len(infinity))
		for i, isInfinity := range infinity {
			if !isInfinity {
				out = append(out, uint32(i))
			}
		}
		return out
	}
	a, b := indices(pk.InfinityA), indices(pk.InfinityB)

	if !needsV3 {
		return buildV2(r1cs, hints, nWires, nInputs, nHints, a, b)
	}
	return buildV3(r1cs, pk, commitments, hints, nWires, nInputs, nHints, nBatchInverses, a, b)
}

func buildV2(
	r1cs *cs.R1CS,
	hints map[solver.HintID]uint32,
	nWires, nInputs, nHints int,
	a, b []uint32,
) []uint32 {
	program := []uint32{2, uint32(nWires), uint32(nInputs), uint32(len(r1cs.Public)),
		uint32(r1cs.GetNbConstraints()), uint32(nHints), uint32(len(a)), uint32(len(b))}
	program = append(program, a...)
	program = append(program, b...)
	var r constraint.R1C
	var h constraint.HintMapping
	count := 0
	for _, level := range r1cs.Levels {
		for _, id := range level {
			if int(id) >= len(r1cs.Instructions) {
				return nil
			}
			instruction := r1cs.Instructions[id]
			if hint, ok := r1cs.Blueprints[instruction.BlueprintID].(*constraint.BlueprintGenericHint); ok {
				hint.DecompressHint(&h, instruction.Unpack(&r1cs.System))
				kind, ok := hints[h.HintID]
				if !ok || len(h.Inputs) != 1 {
					return nil
				}
				program = append(program, hintRecord, kind, 1, uint32(len(h.Inputs[0])))
				for _, term := range h.Inputs[0] {
					program = append(program, term.CID, termWire(term))
				}
				program = append(program, h.OutputRange.Start, h.OutputRange.End)
				continue
			}
			blueprint := r1cs.Blueprints[instruction.BlueprintID].(*constraint.BlueprintGenericR1C)
			blueprint.DecompressR1C(&r, instruction.Unpack(&r1cs.System))
			program = append(program, instruction.ConstraintOffset, uint32(len(r.L)), uint32(len(r.R)), uint32(len(r.O)))
			for _, expression := range []constraint.LinearExpression{r.L, r.R, r.O} {
				for _, term := range expression {
					program = append(program, term.CID, termWire(term))
				}
			}
			count++
		}
	}
	if count != r1cs.GetNbConstraints() {
		return nil
	}
	return program
}

func buildV3(
	r1cs *cs.R1CS,
	pk *native.ProvingKey,
	commitments constraint.Groth16Commitments,
	hints map[solver.HintID]uint32,
	nWires, nInputs, nHints, nBatchInverses int,
	a, b []uint32,
) []uint32 {
	// Validate commitments and compute K wire indices (private/internal wires
	// excluding PrivateCommitted and CommitmentIndex wires, matching gnark's
	// filterHeap).
	excluded := make([]bool, nWires)
	for i, c := range commitments {
		if c.CommitmentIndex < len(r1cs.Public) || c.CommitmentIndex >= nWires {
			return nil
		}
		if len(c.PrivateCommitted) != len(pk.CommitmentKeys[i].Basis) ||
			len(c.PrivateCommitted) != len(pk.CommitmentKeys[i].BasisExpSigma) {
			return nil
		}
		excluded[c.CommitmentIndex] = true
		for _, w := range c.PrivateCommitted {
			if w < len(r1cs.Public) || w >= nWires || excluded[w] {
				return nil
			}
			excluded[w] = true
		}
		for _, w := range c.PublicAndCommitmentCommitted {
			if w <= 0 || w >= nWires {
				return nil
			}
		}
	}
	kIndices := make([]uint32, 0, len(pk.G1.K))
	for i := len(r1cs.Public); i < nWires; i++ {
		if !excluded[i] {
			kIndices = append(kIndices, uint32(i))
		}
	}
	if len(kIndices) != len(pk.G1.K) {
		return nil
	}

	// Build op records and deduplicated RowLookup tables in one pass over levels.
	var tables [][]uint32
	tableIDs := make(map[string]uint32)
	internTable := func(nbRows, nbCols uint32, exprs []constraint.LinearExpression) uint32 {
		words := make([]uint32, 0, 2+len(exprs)*3)
		words = append(words, nbRows, nbCols)
		for _, expr := range exprs {
			words = append(words, uint32(len(expr)))
			for _, term := range expr {
				words = append(words, term.CID, termWire(term))
			}
		}
		key := make([]byte, len(words)*4)
		for i, w := range words {
			binary.LittleEndian.PutUint32(key[4*i:], w)
		}
		if id, ok := tableIDs[string(key)]; ok {
			return id
		}
		id := uint32(len(tables))
		tableIDs[string(key)] = id
		tables = append(tables, words)
		return id
	}

	var ops []uint32
	var r constraint.R1C
	var h constraint.HintMapping
	count := 0
	for _, level := range r1cs.Levels {
		for _, id := range level {
			if int(id) >= len(r1cs.Instructions) {
				return nil
			}
			instruction := r1cs.Instructions[id]
			switch bp := r1cs.Blueprints[instruction.BlueprintID].(type) {
			case *constraint.BlueprintGenericHint:
				bp.DecompressHint(&h, instruction.Unpack(&r1cs.System))
				kind, ok := hints[h.HintID]
				if !ok {
					return nil
				}
				switch kind {
				case hintBsb22Commitment:
					if len(h.Inputs) < 1 {
						return nil
					}
					idx, ok := constantUint32(r1cs, h.Inputs[0])
					if !ok || int(idx) >= len(commitments) {
						return nil
					}
					c := commitments[idx]
					if h.OutputRange.Start != uint32(c.CommitmentIndex) ||
						h.OutputRange.End != h.OutputRange.Start+1 {
						return nil
					}
					if len(h.Inputs) != 1+len(c.PublicAndCommitmentCommitted)+len(c.PrivateCommitted) {
						return nil
					}
					expected := append(append([]int{}, c.PublicAndCommitmentCommitted...), c.PrivateCommitted...)
					for j, wantWire := range expected {
						expr := h.Inputs[1+j]
						if len(expr) != 1 || expr[0].CID != constraint.CoeffIdOne || int(termWire(expr[0])) != wantWire {
							return nil
						}
					}
					ops = append(ops, hintRecord, hintBsb22Commitment, idx, h.OutputRange.Start, h.OutputRange.End)

				case hintRowLookup:
					if len(h.Inputs) < 3 {
						return nil
					}
					nbRows, ok1 := constantUint32(r1cs, h.Inputs[1])
					nbCols, ok2 := constantUint32(r1cs, h.Inputs[2])
					if !ok1 || !ok2 || uint64(nbRows)*uint64(nbCols) != uint64(len(h.Inputs)-3) {
						return nil
					}
					if h.OutputRange.End-h.OutputRange.Start != nbCols {
						return nil
					}
					tableID := internTable(nbRows, nbCols, h.Inputs[3:])
					ops = append(ops, hintRecord, hintRowLookup, tableID, uint32(len(h.Inputs[0])))
					for _, term := range h.Inputs[0] {
						ops = append(ops, term.CID, termWire(term))
					}
					ops = append(ops, h.OutputRange.Start, h.OutputRange.End)

				default:
					ops = append(ops, hintRecord, kind, uint32(len(h.Inputs)))
					for _, input := range h.Inputs {
						ops = append(ops, uint32(len(input)))
						for _, term := range input {
							ops = append(ops, term.CID, termWire(term))
						}
					}
					ops = append(ops, h.OutputRange.Start, h.OutputRange.End)
				}

			case *constraint.BlueprintBatchInverse[constraint.U64]:
				inst := instruction.Unpack(&r1cs.System)
				cd := inst.Calldata
				if len(cd) < 2 || int(cd[0]) != len(cd) {
					return nil
				}
				nVars := cd[1]
				ops = append(ops, batchInverseRecord, nVars)
				j := 2
				for i := uint32(0); i < nVars; i++ {
					if j >= len(cd) {
						return nil
					}
					nTerms := int(cd[j])
					j++
					if j+2*nTerms > len(cd) {
						return nil
					}
					ops = append(ops, uint32(nTerms))
					for t := 0; t < nTerms; t++ {
						cid := cd[j]
						vid := cd[j+1]
						if vid == math.MaxUint32 {
							vid = 0
						}
						ops = append(ops, cid, vid)
						j += 2
					}
				}
				if j != len(cd) {
					return nil
				}
				outStart := instruction.WireOffset
				ops = append(ops, outStart, outStart+nVars)

			case *constraint.BlueprintGenericR1C:
				bp.DecompressR1C(&r, instruction.Unpack(&r1cs.System))
				ops = append(ops, instruction.ConstraintOffset, uint32(len(r.L)), uint32(len(r.R)), uint32(len(r.O)))
				for _, expression := range []constraint.LinearExpression{r.L, r.R, r.O} {
					for _, term := range expression {
						ops = append(ops, term.CID, termWire(term))
					}
				}
				count++

			default:
				return nil
			}
		}
	}
	if count != r1cs.GetNbConstraints() {
		return nil
	}

	program := []uint32{
		3,
		uint32(nWires),
		uint32(nInputs),
		uint32(len(r1cs.Public)),
		uint32(r1cs.GetNbConstraints()),
		uint32(nHints),
		uint32(nBatchInverses),
		uint32(len(a)),
		uint32(len(b)),
		uint32(len(kIndices)),
		uint32(len(commitments)),
		uint32(len(tables)),
	}
	program = append(program, a...)
	program = append(program, b...)
	program = append(program, kIndices...)
	for _, c := range commitments {
		program = append(program, uint32(c.CommitmentIndex), uint32(len(c.PublicAndCommitmentCommitted)))
		for _, w := range c.PublicAndCommitmentCommitted {
			program = append(program, uint32(w))
		}
		program = append(program, uint32(len(c.PrivateCommitted)))
		for _, w := range c.PrivateCommitted {
			program = append(program, uint32(w))
		}
	}
	for _, table := range tables {
		program = append(program, table...)
	}
	program = append(program, ops...)
	return program
}
