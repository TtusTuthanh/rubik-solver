# ZB Method (Zborowski–Bruchem) — Stages, Implementation, Coverage

Added 2027-01-02 by approved amendment (ADR-0002). Sources (accessed 2027-01-02; the fully
sourced study — group-theory derivations, case-count reconciliation, prior-art survey — is
`.orch/results/zb-research.md`):

- SpeedSolving Wiki: [ZB method](https://www.speedsolving.com/wiki/index.php/ZB_method),
  [ZBLS](https://www.speedsolving.com/wiki/index.php/ZBLS),
  [ZBLL](https://www.speedsolving.com/wiki/index.php/ZBLL)
- Lars Vandenbergh, [cubezone.be/zbf2l.html](http://www.cubezone.be/zbf2l.html) (ZBF2L case breakdown)
- [cuberoot.me/math/lsll/](https://cuberoot.me/math/lsll/) (brute-force-verified Burnside math:
  LL group 62,208, ZBLL space 7,776, F2L-1 stage space 9,331,200)

ZB was proposed in 2002 by Zbigniew Zborowski and Ron van Bruchem: solve F2L minus one
corner-edge pair, insert that last pair while simultaneously orienting all last-layer edges
(ZBLS, historically "ZBF2L"), then solve the entire last layer in one step (ZBLL). The human
method is an algorithm catalog (~798 algs: ZBLS 305, ZBLL 472, +21 PLL). This repo implements
the step contracts by **search**, not the catalogs — no algorithm case databases, no imported
algorithms; every table is generated from the frozen core and simulation-verified.

## Stages (this project)

One reported stage each; a goal predicate is asserted after every stage and the emitted
tokens are checked against the stage move set. Pairs are indexed in frozen-core order:
0..3 = FR(DFR+FR), FL(DLF+FL), BL(DBL+BL), BR(DRB+BR).

1. **`f2l_minus_1`** — cross (DR/DF/DL/DB) plus F2L pairs 0..2 (FR, FL, BL) solved in place
   and oriented. Free: the canonical last pair (pair 3 = DRB+BR) and the whole U layer; edge
   orientation is free (ZB does not assume EO before ZBLS). Input state space: 9,331,200
   (verified: (5!·5!/2)·3⁴·2⁴). Internally the CFOP-style cumulative sub-searches (cross,
   then pairs 0, 1, 2 — shared cross/pair PDB machinery) are concatenated into the one
   reported stage, over all 18 face moves.
2. **`zbls`** — from the F2L-1 state to **F2L fully solved AND all four U edges oriented**
   (the ZBLL precondition). LL corners and U-edge permutation stay free. One reported stage;
   internally two concatenated sub-searches: the last-pair insertion (CFOP f2l_4 shape, all
   18 moves) then the EO correction (the 15 non-D moves — CFOP OLL's move set, ~2,048-entry
   orientation PDB).
3. **`zbll`** — from the F2L+EO state to the solved cube (full identity, no trailing AUF),
   one contiguous stage over all 18 moves. Hybrid, see below.

## The zbll hybrid

A one-phase IDA* to full identity with the MAX of three 18-move-metric pattern databases
(U-corner position+orientation ~136k entries, U-edge permutation ~11,880, edge-orientation
projection) gets a wall-time box of 200 ms (`ZBLL_IDA_BOX_MS` / `kZbllIdaBoxMs`), clamped to
the remaining solve deadline; a spent total deadline is `Timeout`. When the box is not hit,
the emitted path is stage-optimal (admissible heuristic, iterative deepening). On box expiry
the stage finishes over the **generated macro table**:

- A fixed candidate pool of known-shape face-move sequences (AUF turns, edge-flip OLLs, OCLL
  and PLL shapes) is checked against the frozen core: a candidate is a macro iff, applied to
  the SOLVED cube, it leaves all eight lower cubies (cross + F2L pairs) home and oriented.
  U-edge flips are allowed — that widens the space from the 7,776 ZBLL states to the full
  62,208-state LL group, |L| = (4!·4!/2)·3³·2³. Nothing is imported; every macro is
  simulation-verified, and the Rust cache re-verifies every macro on every load.
- Kept macros are selected greedily (a candidate stays only if it grows the BFS frontier);
  the final table is a BFS closure over the kept macros from the solved LL state.
  **Completeness proof: the closure reaches exactly 62,208 states** — asserted by tests in
  both languages — and its EO-zero subset is exactly the 7,776 ZBLL states.
- The macro path is reconstructed by walking the BFS tree from the current state to the root
  and concatenating each tree edge's macro (or its inverse); its length is optimal in MACRO
  count, not in move count. The Rust reference's kept-macro list is 3 entries (table build
  74 ms, cache payload ~536 KB, cached as `zb/tables.bin`); the C++ port mirrors the same
  construction with in-memory tables (no C++ persistence convention).

## Coverage / supported cases

- Every valid cube state is solvable by `--method zb` under the documented limits (default
  30 s deadline). ZBLL coverage is exhaustive **by construction** — the 62,208-state LL group
  table covers every F2L-solved LL state — and an exhaustive test solves + core-replays all
  7,776 ZBLL states in both languages.
- Case-count conventions (context only, NOT implemented databases): ZBLS is counted 306
  orbits incl. solved / 305 excl. solved / 302 in the community catalog grid; ZBLL is counted
  493 cases (incl. PLL, excl. solved) / 494 incl. solved = 7,776 mod two-sided AUF. This
  solver implements the stage state spaces and exposes no case IDs.

## Performance (measured 2027-01-02, verification runs)

| stage | moves | time |
|---|---|---|
| `f2l_minus_1` | avg ~23–25 | p50 0–8 ms |
| `zbls` | avg ~10–13 | p50 2–13 ms |
| `zbll` | avg ~33 (typically ~31–44; IDA* path ≤ 20 HTM when the box is not hit) | 200 ms box; the macro fallback walk is microseconds |

Total solutions: min 38 / median ~71 / max 84 moves over the 30-seed Rust verification run.
Tables: C++ rebuilds in memory every process — ~0.66 s per CLI run measured; Rust caches
(`zb/tables.bin`), warm randomized solves averaged ~0.39 s, cold rebuild bounded ≲1 s by the
regeneration test. Randomized evidence: 400 solves (200 Rust + 200 C++), 0 timeouts,
0 verify-fails.

## Limitations (deliberate, documented)

- Macro-path `zbll` solutions are LONGER than human ZBLL algorithms (the fallback is optimal
  in macro count only); `zbll` counts of 40+ are expected fallback behavior.
- No optimality is claimed at method level: the IDA* path is stage-optimal only when the
  200 ms box is not hit; the macro path is optimal only within the macro decomposition.
- The `zbll` solution is timing-dependent: identical inputs may produce different (both
  verified) `zbll` solutions across machines or under load. Tests assert solve + replay +
  stage contracts, never exact `zbll` strings.
- Invalid-state error kind differs per language (deliberate; each matches its own language's
  other solvers, per ADR-0001): Rust returns `InvalidInput`, C++ returns `Unsolvable`
  (`src/solvers/zb/solver.hpp:78-81`).
- A set stop flag / mid-search cancellation surfaces as `Timeout` in zb in BOTH languages
  (uniform; C++'s other methods use `Cancelled` — zb deviates deliberately, tested).
- The 200 ms box is a constant; tuning it changes solution shapes, not correctness. Rust
  clamps the zbll IDA* depth at 20 while C++ honours `SolveOptions.max_depth` — identical at
  the defaults.
- C++ tables are in-memory per process; only Rust persists a cache.

## Verification

Same three-layer invariant as the other methods: per-stage goal predicates + allowed-token
checks, full replay through the frozen core (CLI `verified: yes`), and the independent
reference simulator in tests. Independent (writer-independent) verification evidence:
400 randomized solves with 0 timeouts / 0 verify-fails (200 per language), the exhaustive
7,776-state ZBLL test in both languages, and C++↔Rust differential runs (16/16 + 6/6
`verified: yes`, identical stage names; `zbll` counts differ freely as documented).

## Usage

```sh
rubik-solver --method zb --random-depth 20 --seed 1     # both CLIs
```

Stages are printed as `f2l_minus_1`, `zbls`, `zbll` (Rust) / `zb stage <name>: N moves`
(C++), followed by the per-stage solutions, total move count (each token counts as 1),
elapsed time, and `verified: yes/no`.
