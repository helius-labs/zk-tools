package zoprognark

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/consensys/gnark-crypto/ecc"
	"github.com/consensys/gnark-crypto/ecc/bn254/fr"
	"github.com/consensys/gnark/backend/groth16"
	native "github.com/consensys/gnark/backend/groth16/bn254"
	cs "github.com/consensys/gnark/constraint/bn254"
	"github.com/consensys/gnark/frontend"
	"github.com/consensys/gnark/frontend/cs/r1cs"
)

// cubic proves knowledge of X with X³ + X + 5 = Y, and that X is not zero
// (gnark's IsZero, which the kernel solves with its InvZeroHint).
type cubic struct {
	X frontend.Variable
	Y frontend.Variable `gnark:",public"`
}

func (c *cubic) Define(api frontend.API) error {
	x3 := api.Mul(c.X, c.X, c.X)
	api.AssertIsEqual(api.Add(x3, c.X, 5), c.Y)
	api.AssertIsEqual(api.IsZero(c.X), 0)
	return nil
}

// The cubic circuit's dump, with the witness of X = 3 and its public input:
// into ZOPRO_CUBIC when set (zopro-prover's test fixture), else a
// temporary directory.
func TestDumpsACircuit(t *testing.T) {
	ccs, err := frontend.Compile(ecc.BN254.ScalarField(), r1cs.NewBuilder, &cubic{})
	if err != nil {
		t.Fatal(err)
	}
	pk, vk, err := groth16.Setup(ccs)
	if err != nil {
		t.Fatal(err)
	}
	dir := os.Getenv("ZOPRO_CUBIC")
	if dir == "" {
		dir = t.TempDir()
	}
	if err := Dump(dir, ccs.(*cs.R1CS), pk.(*native.ProvingKey), vk.(*native.VerifyingKey), []byte("cubic")); err != nil {
		t.Fatal(err)
	}
	w, err := frontend.NewWitness(&cubic{X: 3, Y: 35}, ecc.BN254.ScalarField())
	if err != nil {
		t.Fatal(err)
	}
	public, err := w.Public()
	if err != nil {
		t.Fatal(err)
	}
	for name, data := range map[string][]byte{
		"witness": EncodeFields(w.Vector().(fr.Vector)),
		"public":  EncodeFields(public.Vector().(fr.Vector)),
	} {
		if err := os.WriteFile(filepath.Join(dir, name), data, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	names, err := os.ReadFile(filepath.Join(dir, "secret-names"))
	if err != nil || string(names) != "X\n" {
		t.Fatalf("secret names %q, %v", names, err)
	}
}

// committed exercises BSB22 commitments and BlueprintBatchInverse.
type committed struct {
	X, Z frontend.Variable
	Y    frontend.Variable `gnark:",public"`
}

func (c *committed) Define(api frontend.API) error {
	committer := api.(frontend.Committer)
	ch, err := committer.Commit(c.X, c.Z)
	if err != nil {
		return err
	}
	inv := api.(frontend.BatchInverter).BatchInvert([]frontend.Variable{api.Add(c.X, ch), api.Add(c.Z, ch)})
	api.AssertIsEqual(api.Mul(inv[0], api.Add(c.X, ch)), 1)
	api.AssertIsEqual(api.Mul(inv[1], api.Add(c.Z, ch)), 1)
	api.AssertIsEqual(api.Add(api.Mul(c.X, c.Z), c.X), c.Y)
	return nil
}

func TestDumpsACommittedCircuit(t *testing.T) {
	ccs, err := frontend.Compile(ecc.BN254.ScalarField(), r1cs.NewBuilder, &committed{})
	if err != nil {
		t.Fatal(err)
	}
	pk, vk, err := groth16.Setup(ccs)
	if err != nil {
		t.Fatal(err)
	}
	dir := os.Getenv("ZOPRO_COMMITTED")
	if dir == "" {
		dir = t.TempDir()
	}
	if err := Dump(dir, ccs.(*cs.R1CS), pk.(*native.ProvingKey), vk.(*native.VerifyingKey), []byte("committed")); err != nil {
		t.Fatal(err)
	}
	w, err := frontend.NewWitness(&committed{X: 3, Z: 5, Y: 18}, ecc.BN254.ScalarField())
	if err != nil {
		t.Fatal(err)
	}
	public, err := w.Public()
	if err != nil {
		t.Fatal(err)
	}
	for name, data := range map[string][]byte{
		"witness": EncodeFields(w.Vector().(fr.Vector)),
		"public":  EncodeFields(public.Vector().(fr.Vector)),
	} {
		if err := os.WriteFile(filepath.Join(dir, name), data, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	for _, name := range []string{"head", "program", "commitment-0-basis", "commitment-0-sigma"} {
		info, err := os.Stat(filepath.Join(dir, name))
		if err != nil || info.Size() == 0 {
			t.Fatalf("%s missing or empty: %v", name, err)
		}
	}
}
