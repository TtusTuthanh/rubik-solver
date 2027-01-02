# rubik-solver

3×3 Rubik's cube solver with six methods — **CFOP, Roux, ZZ, Heise, ZB (Zborowski–Bruchem), and Kociemba two-phase** — implemented as a std-only Rust crate with zero dependencies. Every returned solution is re-checked by an independent reference simulator.

## Methods

- **CFOP:** Cross → F2L (4 pairs) → OLL → PLL
- **Roux:** first block (1×2×3) → second block → CMLL → LSE (M + U only)
- **ZZ:** EOLine → ZZF2L (R/L/U only) → COLL → EPLL (ZBLL optional)
- **Heise:** squares → F2L-1 → corner-edge pairs → final corners (see `docs/methods/heise.md`)
- **ZB (Zborowski–Bruchem):** F2L-1 → ZBLS (last pair + edge orientation) → ZBLL (see `docs/methods/zb.md`)
- **Twophase:** phase1 (any face move) → G1 → phase2 (G1-preserving moves) → solved, using HTM heuristics (admissible per phase); missing tables fall back to an h=0 search, on timeout → `Timeout` error.

## ZB method (Zborowski–Bruchem)

Added 2027-01-02 by approved amendment ([ADR-0002](docs/adr/0002-zb-method.md); full stage contracts, coverage math and limitations in [`docs/methods/zb.md`](docs/methods/zb.md)). ZB was proposed in 2002 by Zbigniew Zborowski and Ron van Bruchem: solve F2L minus one corner-edge pair, insert that pair while orienting all last-layer edges (ZBLS), then solve the whole last layer in one step (ZBLL). The human method is an algorithm catalog (~798 algs); this repo implements the step contracts by search.

| stage | goal (invariant after the stage) |
|---|---|
| `f2l_minus_1` | cross (DR/DF/DL/DB) + F2L pairs 0–2 (FR/FL/BL) solved; the last pair (DRB+BR) and the U layer stay free |
| `zbls` | F2L fully solved **and** all four U edges oriented (the ZBLL precondition); LL corners and U-edge permutation still free |
| `zbll` | the whole last layer solved from the EO state (full identity, no trailing AUF) |

**Implementation:** search-based like the other methods — per-stage IDA* with admissible pattern-database heuristics over the shared frozen core, each PDB built over its own stage's move set; **no algorithm case databases** (the 306/305/302-ZBLS and 493/494-ZBLL numbers are community classification conventions; the solver implements the stage state spaces, not a named-case catalog). The `zbll` stage is a hybrid: a 200 ms time-boxed one-phase IDA* (stage-optimal when the box is not hit) falls back to a generated macro table — a BFS closure over the exact 62,208-state last-layer group whose edges are simulation-verified macros. |BFS| == 62,208 is the completeness proof; its EO-zero subset is exactly the 7,776 ZBLL states, and an exhaustive test solves + replays all 7,776.

**Usage:** `--method zb`; stages printed as `f2l_minus_1`, `zbls`, `zbll`.

**Performance** (measured verification runs, 2027-01-02): `f2l_minus_1` avg ~23–25 moves (p50 0–8 ms), `zbls` avg ~10–13 moves (p50 2–13 ms), `zbll` avg ~33 moves (~31–44 typical; 200 ms box, macro fallback after expiry); total solutions median ~71 moves (38–84 measured). Rust caches its table blob (`zb/tables.bin`; warm solves ~0.4 s, cold rebuild ≲1 s). Randomized evidence: 400 solves, 0 timeouts, 0 verify-fails.

**Limitations (honest):** macro-path `zbll` solutions are longer than human ZBLL algorithms (the fallback is optimal in macro count, not moves); no optimality is claimed at method level (IDA* paths are stage-optimal only when the 200 ms box is not hit); the `zbll` output is timing-dependent — identical inputs may produce different (both verified) `zbll` solutions across machines/load.

## Prerequisites

| Tool | Version | Notes |
|---|---|---|
| Rust | stable (edition 2021) | zero dependencies |

## Build & test

Heavy suites are `#[cfg_attr(debug_assertions, ignore)]`-gated in debug builds, so run release:

```sh
cargo build --release
cargo test --release
```

## CLI

The CLI:

```
rubik-solver --method cfop --random-depth 20 --seed 1 --timeout-ms 5000
```

```
--method <cfop|roux|zz|heise|twophase|zb> [--scramble "R U R' ..."] [--facelets <54 chars>]
[--random-depth N] [--seed N] [--data-dir DIR] [--tables-dir DIR] [--timeout-ms N]
```

Output: scramble, per-stage moves, total move count (each token counts as 1), elapsed time, and `verified: yes/no`.

Tables: Rust self-generates its pattern tables — cached under `%TEMP%\rubik-solver`, `--tables-dir` overrides — so `twophase` works without any download.

## Repository layout

```
rubik-solver/
├── Cargo.toml/.lock  # Rust crate manifest + lockfile
├── src/              # lib.rs + cube/moves/search + one module per method + main.rs CLI
├── tests/            # *_integration.rs, integration_core.rs
├── benchmarks/       # recorded runs (results.txt, results_full.txt, tables_bench.txt, baseline/scrambles.txt)
├── docs/             # SPEC.md, tables.md, methods/, adr/, rust-rewrite.md
└── design/           # DESIGN.md (stage-PDB design)
```

## Benchmarks (this machine, real runs)

Historical 1000-trial run recorded 2026-11-08 (`benchmarks/results_full.txt`, 4577 s wall; single process, `seed_base=20261108`, depth 25, timeout 30 s, warmup excluded) using the C++ harness that was removed when the project went Rust-only — numbers kept as the recorded baseline:

| method | success | avg moves (min–max) | avg ms | median ms | p95 ms | max ms |
|---|---|---|---|---|---|---|
| cfop | 100% (1000/1000) | 54.2 (36–63) | 300 | 125 | 896 | 14170 |
| roux | 98.9% (989/1000, 11 timeouts) | 36.6 (27–45) | 1954 | 322 | 8541 | 26908 |
| zz | 100% (1000/1000) | 48.3 (29–59) | 206 | 35 | 942 | 12299 |
| heise | 99.9% (999/1000, 1 timeout) | 75.5 (33–98) | 1753 | 237 | 8828 | 28697 |

Verify failures = 0 (every solution re-checked by the reference simulator). Roux/heise have heavy tails; timeouts are the 30 s limit, not wrong solutions. Warmup (excluded): cfop 13.3 s, roux 0.5 s, zz 0.9 s, heise 6.4 s. The earlier 200-trial spot-check is in `benchmarks/results.txt`. Rust numbers (cold/warm table caches) are in [docs/rust-rewrite.md](docs/rust-rewrite.md).

## Tests

`cargo test --release` — unit tests in the crate plus integration suites (core, cfop, roux, zz, heise, zb, twophase). Invalid facelets (twist/flip/parity) rejected with specific errors.

## Docs

`docs/rust-rewrite.md` (Rust architecture, the Roux-tail root-cause story, C++↔Rust bench table, full divergence list), `docs/adr/` (decision records), `docs/SPEC.md` (phases, interface freeze), `docs/methods/heise.md`, `docs/methods/zb.md`, `docs/tables.md`, `design/DESIGN.md` (stage-PDB design). Issue tracker: local markdown under `.scratch/`.

## License

[MIT](LICENSE). Algorithm/database design inspired by crux (https://github.com/aravinth-kanesh/crux); **no code copied** (crux shows no license). All implementations are original on the frozen core cubie model.
