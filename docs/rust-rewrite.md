# Rust rewrite

An equivalent implementation of the five solvers (CFOP, Roux, ZZ, Heise, twophase) as a single std-only Rust crate at the repository root (`Cargo.toml`, `src/`, `tests/`, CLI bin `rubik-solver`). Zero dependencies: cube model, search, pattern-database generation, caching, and CLI are all in-crate. The C++ tree remains untouched and still serves as the reference oracle. Deep-dive reports (root-cause traces, per-seed rows, gate outputs) live under `.scratch/rust-rewrite/results/` — scratch, not part of the tracked docs.

## Build / test / run

```powershell
cargo build --release
cargo test             # debug-safe suites
cargo test --release   # includes the release-gated 5 s budget suites
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
target\release\rubik-solver.exe --method cfop --scramble "R U R' U'"
```

The tight-budget (5 s per solve) integration suites are `#[ignore]`-gated in debug builds (~20× slower), so `cargo test --release` is the run that exercises the CLI-budget contract. The release profile uses `lto = "thin"`, `codegen-units = 1`.

## CLI

Flag-compatible with the C++ `main.cpp`: `--method <cfop|roux|zz|heise|twophase>`, `--scramble`, `--facelets`, `--random-depth`, `--seed`, `--data-dir`, `--tables-dir`, `--timeout-ms`, `--help`. Output shape (`method:` / `scramble:` / `facelets:` / `solution:` with two-space-indented stages / `total_moves:` / `elapsed_ms:` / `verified:`) and exit codes (0 solved, 1 error, 2 usage) mirror C++.

One example per method, all with `--scramble "R U R' U' F2 D B2 L' U2"`, captured warm from `target\release\rubik-solver.exe` (all `verified: yes`):

```text
$ rubik-solver --method cfop --scramble "R U R' U' F2 D B2 L' U2"
solution:
  cross: U2 L B2 D' F2
  f2l_1: R' F R F'
  f2l_2:
  f2l_3:
  f2l_4:
  oll: R' F R F' U' F' U F
  pll: U' R U R' U' R' F R2 U' R' U' R U R' F'
total_moves: 32        elapsed_ms: 24        verified: yes

$ rubik-solver --method roux --scramble "R U R' U' F2 D B2 L' U2"
solution:
  first_block: U2 L B2 D' F2
  second_block: U2 L F2 L'
  cmll: R U2 R' U' R U' R'
  lse: U M U2 M U' M' U2 M'
total_moves: 24        elapsed_ms: 9         verified: yes

$ rubik-solver --method zz --scramble "R U R' U' F2 D B2 L' U2"
solution:
  eoline: U R2 L D'
  zzf2l_left: R U R2 U L2 U L' U2 R' U L2
  zzf2l_right: L U2 L' U2 R' U L U' R' L'
  coll: U2 L U R' L' U2 L U L' U2 R
  eppl: R2 U2 R U2 R2 U2 R2 U2 R U2 R2
total_moves: 47        elapsed_ms: 29        verified: yes

$ rubik-solver --method heise --scramble "R U R' U' F2 D B2 L' U2"
solution:
  squares: U2 L D' F2 U R2
  f2l_minus_1: R U' R' D L U' L' D'
  corner_edge_pairs: R' U' F' U2 F U2 R F R U R' U' R U R' U' F' U' R B' R F2 R' B R F2 R2 U'
  final_corners: U2 R2 F2 R' B' R F2 R' B R' U2
total_moves: 53        elapsed_ms: 68        verified: yes

$ rubik-solver --method twophase --scramble "R U R' U' F2 D B2 L' U2"
solution:
  phase1: U R L2 B2 D' R' D' L
  phase2: U2 F2 R2 U B2 U' R2 F2 L2 F2 D R2 D'
total_moves: 21        elapsed_ms: 9         verified: yes
```

Empty stages print as `  <stage>: ` (trailing space), as C++ does. Solved input prints no stage lines (`(solved)`); the facelets path echoes `(facelets input)`. Usage/input errors go to stderr as `Error: …` (exit 2); solver errors print `error: <Name>` (exit 1) — `InvalidInput` / `Unsolvable` / `Timeout` names match the C++ ones.

## Tables and caching

- Every method self-generates its pattern tables at first use (BFS derived from the core cubie model) and caches them as one blob per method under the cache root: `<temp>/rubik-solver/<method>/tables.bin` by default. Measured blob sizes: cfop 25 MB, zz 31 MB, heise 30 MB, roux 12 MB, twophase 5.8 MB.
- Cache-root resolution (first match wins): `--tables-dir` > `--data-dir` > env `RUBIK_TABLES_DIR` / `RUBIK_DATA_DIR` > default `<temp>/rubik-solver`. A run against a cold directory regenerates that method's tables (seconds), never a fallback.
- **There is no h=0 mode.** The C++ external `tables\` set (~11.8 GB, licence UNKNOWN) is never copied or read; the Rust twophase replaces it with 5.8 MB of runtime-generated tables (5,815,261 bytes measured), so `twophase` works in a clean checkout.
- **Cache key = magic + version + length.** Content hashes are NOT used. Any semantic change to a table's layout or meaning without a `FORMAT_VERSION` bump (see `src/tempcache.rs`) would silently load a stale blob with matching magic/version/length — bump the version whenever table semantics change.
- Solved-input time and table-generation time are not deadline-bounded (the C++ deadline behaved equivalently for table loading).

## Verification invariant

Three independent layers, in every solver and every test suite:

1. **Per-stage:** each stage's move path is re-applied through the core move tables and the stage predicate re-checked (stage move-set contract + goal predicate).
2. **Final:** full-identity check of the solved state, including centres.
3. **Test-side:** the whole solution is replayed by an independent, hand-written reference simulator (refsim).

Measured record: 0 invalid solutions across the 137-run P-1 comparison and every seed suite; timeout runs emit `error: Timeout`, never a wrong solution.

## The Roux tail, root-caused

The C++ Roux solver timed out on ~2% of depth-20 scrambles (deterministic repro via `--facelets`). The suspicious `roux pdb lse: 184320/737280 visited` line looked like a truncated BFS, but 184,320 is exactly one quarter of the naive abstract space — the complete reachable component, characterized by two invariants (even eo parity over the 6 LSE edges; edge-perm parity ≡ (centreRot + cornerRot) mod 2). The real tail driver was the CMLL stage: `h = max(fb, sb, cmll)` is admissible but not exact for the joint "solve U corners ∧ restore the right block" problem, and at 18-move branching the last IDA* iterations explode (seeds 4 and 33 hard-timeout). The Rust fix searches CMLL first over the 9-move subset {R, L, U} guided by a PDB exact in that restricted metric (136,080/136,080 pattern states covered), entered only when the input projects onto a visited fast-table entry, with the full all-18 C++ search as exhaustion fallback and the same per-stage depth cap (20) as C++. Result: 50/50 seeds at the 5 s budget, CMLL stage max 4984 ms → 465 ms. Full evidence: `.scratch/rust-rewrite/results/09-roux-report.md` (trace: `03-roux-trace.md`).

Heise got the same treatment for its OLL tail: a joint corner+edge orientation PDB plus a 15-move OLL fast path (all-18 exhaustion fallback) took the worst seed's Oll substep from 10.7 s to 2.1 s; C++ solved 9/10 at 5 s, Rust 10/10.

## Benchmarks

Protocol: seeds 1–10, `--random-depth 20`, 5000 ms timeout, release builds, both CLIs, harness `.scratch/rust-rewrite/bench.py`. Cold = cache wiped before every run (Rust pays full table generation each run, like C++'s in-process PDB builds); warm = one shared cache dir. Single desktop pass, medians of 10 seeds, p95 in parentheses, solved/10. 2027-01-01.

| method | C++ baseline (04) | C++ re-run | Rust cold | Rust warm |
|---|---|---|---|---|
| cfop | 3181 (3590) 10/10 | 3237 (3616) 10/10 | 3263.5 (3736) 10/10 | **97** (518) 10/10 |
| roux | 593.5 (2904) 10/10 | 571 (2808) 10/10 | 1264.5 (1583) 10/10 | **70** (689) 10/10 |
| zz | 575 (658) 10/10 | 536 (654) 10/10 | 843 (1448) 10/10 | **62** (143) 10/10 |
| heise | 2630 (4679) 9/10 | 2041.5 (3535) **8/10** | 3498 (3820) 9/10 | **93** (330) **10/10** |
| twophase | 0/2 Timeout | 0/2 Timeout | 331 (345) 2/2 | **17.5** (35) 10/10 |

- Rust cold ≈ C++ (both generation-bound). Warm is 8–33× faster and eliminates every timeout (heise 10/10, twophase 12/12 across cold+warm).
- 137 total runs, zero invalid solutions on either side. The C++ heise re-run had 2 timeouts (seeds 4, 8) vs 1 in the baseline — borderline seed under load, not a solver change.
- Estimated per-method generation cost (cold − warm): cfop ≈ 3.1 s, heise ≈ 3.4 s, roux ≈ 1.2 s, zz ≈ 0.8 s, twophase ≈ 0.31 s.
- Caveat: single desktop pass, medians — not a controlled benchmark farm. Move counts differ between CLIs by design (different RNG, below).

## Deliberate divergences from C++

- **Typed errors, no silent no-ops.** `Result`-based API with `InvalidInput` / `Unsolvable` / `Timeout`; invalid states are rejected up front (structurally unconstructable through the public API); `apply`/`compose` no-ops and library stdout logging are gone. A rotated-but-numerically-valid centre frame is `InvalidInput` (C++ returned `Unsolvable`).
- **Result-based refsim.** Verification runs through an independent reference simulator returning `Result`; replay failures surface as errors instead of a boolean.
- **RNG.** Scrambles come from `xorshift64(seed | 1)`, not C++ `std::mt19937` — the same `--seed` does NOT produce the same scramble across the two CLIs (deliberate; each CLI is deterministic across its own runs, and seeds 0/1 alias via `| 1`).
- **Caching.** Generated tables persist in the temp blob cache: cold ≈ C++ parity, warm ≫ faster. C++ rebuilds its PDBs in every process.
- **Engine.** Single-threaded IDA* (C++ used 4 search threads), compensated by opposite-face consecutive-pair pruning and strengthened heuristics; per-stage depth cap = 20 everywhere.
- **No optimality contract on non-optimal solvers.** Fast paths (Roux CMLL {R,L,U}, Heise OLL 15-move) can produce solutions a few moves longer than C++ on some inputs (restricted metric); every solution is re-verified, and no solver claims optimal length.
