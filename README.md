# rubik-solver

3×3 Rubik's cube solver with five methods — **CFOP, Roux, ZZ, Heise, and Kociemba two-phase** — implemented twice in this repo: a C++23 core (CMake, GoogleTest as the only dependency) and an equivalent std-only Rust crate with zero dependencies. Every returned solution is re-checked by an independent reference simulator.

## Methods

- **CFOP:** Cross → F2L (4 pairs) → OLL → PLL
- **Roux:** first block (1×2×3) → second block → CMLL → LSE (M + U only)
- **ZZ:** EOLine → ZZF2L (R/L/U only) → COLL → EPLL (ZBLL optional)
- **Heise:** squares → F2L-1 → corner-edge pairs → final corners (see `docs/methods/heise.md`)
- **Twophase:** phase1 (any face move) → G1 → phase2 (G1-preserving moves) → solved, using HTM heuristics (admissible per phase); missing tables fall back to an h=0 search, on timeout → `Timeout` error.

## Prerequisites

| Tool | Version | Notes |
|---|---|---|
| CMake | ≥ 3.24 | measured with 4.4.3 |
| C++ compiler | C++23 | measured with g++ 16.2.0 (MSYS2 UCRT64); `std::print` does not link on MinGW, so the code uses `std::format` + `std::cout` |
| Rust | stable (edition 2021) | zero dependencies |

## Build & test

C++:

```sh
cmake -S . -B build -DCMAKE_BUILD_TYPE=Release
cmake --build build -j
ctest --test-dir build --output-on-failure
```

Rust (heavy suites are `#[cfg_attr(debug_assertions, ignore)]`-gated in debug builds, so run release):

```sh
cargo build --release
cargo test --release
```

## CLI

Both binaries share the same flag surface (deliberate difference: the Rust RNG is xorshift64, so the same `--seed` does not reproduce the C++ scramble):

```
rubik-solver --method cfop --random-depth 20 --seed 1 --timeout-ms 5000
```

```
--method <cfop|roux|zz|heise|twophase> [--scramble "R U R' ..."] [--facelets <54 chars>]
[--random-depth N] [--seed N] [--data-dir DIR] [--tables-dir DIR] [--timeout-ms N]
```

Output: scramble, per-stage moves, total move count (each token counts as 1), elapsed time, and `verified: yes/no`.

Tables:

- **C++ twophase** uses the external `tables\` set (see [External tables](#external-tables-gitignored)); discovery order (first match wins): explicit `--tables-dir`/`--data-dir`/env > `./tables/` > `build/tables/` > executable dir > legacy paths. Missing tables fall back to h=0 (timeout → `Timeout`, never an error).
- **Rust** self-generates its pattern tables — cached under `%TEMP%\rubik-solver`, `--tables-dir` overrides — so `twophase` works without any download.

## Repository layout

```
rubik-solver/
├── CMakeLists.txt    # single-file C++23 build (GoogleTest via FetchContent)
├── Cargo.toml/.lock  # Rust crate manifest + lockfile
├── AGENTS.md         # agent-workflow conventions (issue tracker, domain docs)
├── src/
│   ├── core/         # C++: cubie model, moves, validation, searcher, heuristics
│   ├── solvers/      # C++: cfop/ roux/ zz/ heise/ twophase/ backends
│   ├── tables/       # C++: stage-PDB / pattern-table machinery
│   ├── main.cpp      # C++ CLI
│   └── *.rs          # Rust: lib.rs + cube/moves/search + one module per method + main.rs CLI
├── tests/
│   ├── cfop|core|heise|integration|roux|tables|zz/  # C++ GoogleTest suites
│   └── *_integration.rs, integration_core.rs        # Rust integration tests
├── benchmarks/       # fuzz.cpp harness + recorded runs (results.txt, results_full.txt, tables_bench.txt, baseline/scrambles.txt)
├── docs/             # SPEC.md, tables.md, methods/, adr/, rust-rewrite.md
└── design/           # DESIGN.md (stage-PDB design)
```

## Benchmarks (this machine, real runs)

`benchmarks/fuzz.cpp` (single process, `seed_base=20261108`, depth 25, timeout 30 s, warmup excluded). Full 1000-trial C++ run, 2026-11-08 (`benchmarks/results_full.txt`, 4577 s wall):

| method | success | avg moves (min–max) | avg ms | median ms | p95 ms | max ms |
|---|---|---|---|---|---|---|
| cfop | 100% (1000/1000) | 54.2 (36–63) | 300 | 125 | 896 | 14170 |
| roux | 98.9% (989/1000, 11 timeouts) | 36.6 (27–45) | 1954 | 322 | 8541 | 26908 |
| zz | 100% (1000/1000) | 48.3 (29–59) | 206 | 35 | 942 | 12299 |
| heise | 99.9% (999/1000, 1 timeout) | 75.5 (33–98) | 1753 | 237 | 8828 | 28697 |

Verify failures = 0 (every solution re-checked by the reference simulator). Roux/heise have heavy tails; timeouts are the 30 s limit, not wrong solutions. Warmup (excluded): cfop 13.3 s, roux 0.5 s, zz 0.9 s, heise 6.4 s. The earlier 200-trial spot-check is in `benchmarks/results.txt`. Rust numbers (cold/warm table caches; twophase 0/2 → 12/12 vs C++) are in [docs/rust-rewrite.md](docs/rust-rewrite.md).

## Tests

`ctest` — 6 suites (core, cfop, roux, zz, heise, solver_replay). Table admissibility (BFS ≤ depth 6 pattern space / ≤ 5 full cube, ~700k states) is exercised via `tests/tables/tables_verifier` (standalone, not part of ctest); its recorded outputs live in `tests/tables/`. Invalid facelets (twist/flip/parity) rejected with specific errors. `git ls-files` shows no `*.db`.

## External tables (`tables\`, gitignored)

Supplied pattern tables from the James Cameron solver (https://jamescameron.me/rubiks-cube-solver/tables), licence **unknown** — see `docs/tables.md` for the SHA-256 manifest + format. Do not redistribute. A tables-assisted benchmark over 500 scrambles is recorded in `benchmarks/tables_bench.txt`.

## Docs

`docs/rust-rewrite.md` (Rust architecture, the Roux-tail root-cause story, C++↔Rust bench table, full divergence list), `docs/adr/` (decision records), `docs/SPEC.md` (phases, interface freeze), `docs/methods/heise.md`, `docs/tables.md`, `design/DESIGN.md` (stage-PDB design). Issue tracker: local markdown under `.scratch/`.

## License

[MIT](LICENSE). Algorithm/database design inspired by crux (https://github.com/aravinth-kanesh/crux); **no code copied** (crux shows no license). All implementations are original on the frozen core cubie model.
