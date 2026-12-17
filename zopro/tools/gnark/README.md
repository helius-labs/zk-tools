# zopro's gnark tools

What zopro needs from gnark, offline, with gnark alone (v0.16.4, the version
that wrote the keys): a Groth16 BN254 constraint system's and its keys' parts
as zopro's kernel takes them (a dump), which `zopro-bench pack` packs into a
zopro key.

```sh
tools/gnark/pack.sh circuit.r1cs circuit.pk circuit.vk my_circuit my_circuit.zopro [metadata]
```

The files are gnark's `WriteTo` (or `WriteRawTo`) of the `R1CS`, the proving
key and the verifying key. `metadata`, when given, is kept in the key as it
is, for the application (`Prover::metadata`). Go callers that hold the
objects call `zoprognark.Dump(dir, r1cs, pk, vk, metadata)` and pack the
directory with `zopro-bench pack <dir> <name> <out>`.

A circuit the kernel cannot prove alone fails here (unsupported blueprints or
unregistered hints). Supports BSB22 Pedersen commitments,
`BlueprintBatchInverse`, gnark's `InvZeroHint`/`bits.nBits`/`Randomize`, and
Zolana's Ed25519/SHA-512/nonnative/lookup hints. `go test .` dumps small
circuits (`cubic` and `committed`); with `ZOPRO_CUBIC=<dir>` or
`ZOPRO_COMMITTED=<dir>` it writes zopro-prover's test fixtures there.
