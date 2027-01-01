# ADR 0001 — Rewrite the solver as a std-only Rust crate

- Status: Accepted (2027-01-02)
- Context docs: `docs/rust-rewrite.md`; assessment `.scratch/rust-rewrite/ASSESSMENT.md`

## Context

The C++23 tree has three classes of standing problems, surfaced by the milestone-A assessment and the measured baseline (`results/04-baseline.md`):

1. **Roux tail.** ~2% of depth-20 scrambles hard-timeout (49/50 at the 5 s budget, deterministic repro via `--facelets`). Root cause (measured, not guessed): the CMLL stage's `max(fb, sb, cmll)` heuristic is admissible but not exact for the joint "solve U corners ∧ preserve blocks" problem; the suspected incomplete LSE PDB was refuted — 184,320/737,280 is the complete reachable component, not a truncated BFS.
2. **twophase licence hole.** C++ twophase is unusable in a clean checkout: it requires the external, gitignored `tables\` set (~11.8 GB, licence UNKNOWN) or falls back to an h=0 stub → `Timeout` (0/2 in the baseline).
3. **Silent-failure surface.** `apply()`/`compose()` no-op on invalid input, programmatic states bypass validation (out-of-bounds UB), rotated centre frames misreport as `Unsolvable`, and library code logs to stdout.

## Decision

Re-implement all five methods (cfop, roux, zz, heise, twophase) as a single **std-only Rust crate** (lib + CLI bin) at the repository root:

- **cubie-primary** state with validated constructors; 54-char facelets kept as an interchange format.
- **single move-id space** (0..18 public; Roux's M pseudo-ids stay solver-internal).
- **typed errors** (`InvalidInput` / `Unsolvable` / `Timeout`) — no silent no-ops, no library stdout.
- **self-generated tables**: pattern databases derived from the core at runtime, cached as magic+version+length blobs under `<temp>/rubik-solver` (`--tables-dir` override). The upstream ~11.8 GB table set is never copied (licence UNKNOWN); a semantic table change must bump `FORMAT_VERSION`.
- **CLI flag-compatible** with C++ `main.cpp`; RNG deliberately differs (`xorshift64(seed | 1)` vs `std::mt19937`).

## Consequences

- Zero dependencies (GoogleTest was C++'s only dep; Rust tests are in-crate).
- Cold-cache performance ≈ C++ (both generation-bound); warm-cache runs are 8–33× faster and eliminate the timeout class (heise 10/10, twophase 12/12 vs C++ 0/2; 2027-01-01 desktop pass, medians of 10 seeds).
- The defects are fixed structurally, not patched: Roux CMLL {R,L,U} fast path + exact-restricted PDB with full-search fallback; Heise joint-orientation PDB + 15-move OLL fast path. Same per-stage depth cap (20) as C++.
- C++ remains in the tree as the oracle/comparison baseline for now; removing it is a separate, later decision.
- Same `--seed` does not reproduce the C++ scramble (documented RNG divergence); move counts differ by design.
- No optimality contract on the non-optimal solvers — fast paths can be a few moves longer on some inputs; every solution is re-verified (per-stage + full-identity + independent refsim replay).

## Alternatives considered

- **Fix C++ in place.** Keeps the twophase licence hole and the silent no-op surface; the Roux fix would patch one heuristic among several fragile ones and gain no caching layer. Rejected.
- **C bindings from Rust.** Preserves the C++ core but imports its unsafe FFI surface, build complexity, and the same licence hole for the twophase tables. Rejected for this goal; a binding over the Rust crate remains possible later.
