# ADR 0002 — Add the ZB (Zborowski–Bruchem) method as an independent solver

- Status: Accepted (2027-01-02)
- Context docs: `docs/methods/zb.md`; design + measured gate data `.orch/PLAN.md`; case-count research `.orch/results/zb-research.md`

## Context

ZB (proposed 2002 by Zbigniew Zborowski and Ron van Bruchem) solves F2L minus one
corner-edge pair, then inserts that pair while orienting all last-layer edges (ZBLS), then
solves the whole last layer in one step (ZBLL). None of the five shipped methods implements
it (ZZ's "ZBLL optional" is a spec note only — the code is greenfield). The human method is
an algorithm catalog (~798 algs); the hard, testable contract for a solver is the stage
sequence, not case IDs.

User approval 2027-01-02 (task spec §1–10 + orchestrator Q&A, recorded in `.orch/PLAN.md`):
add `zb` to both implementations. Per ADR-0001 the Rust crate is primary and C++ is the
oracle/comparison baseline; the user directed **Rust first, then the C++23 oracle port +
differential test**, in that order.

## Decision

1. **Independent `zb` method** in Rust (`src/zb.rs` + CLI/registry) and C++23
   (`src/solvers/zb/solver.{hpp,cpp}` + registry/CMake/tests), wired like the other methods
   (`--method zb`); stage names `f2l_minus_1`, `zbls`, `zbll`; the same frozen `SolverFn`
   interface and the same three-layer verification (stage predicates → core replay →
   independent reference simulator).
2. **Search-based, reusing the frozen core**: per-stage IDA* with admissible pattern
   databases built over each stage's own move set (CFOP machinery as the template). **No
   algorithm case databases and no imported or invented algorithm lists** (repo rule;
   self-generated, simulation-verified tables are the precedent). The ZBLS 306/305/302 and
   ZBLL 493/494 numbers are community classification conventions — the stage state spaces
   are implemented, not a named-case database.
3. **ZBLL hybrid** (chosen after the measured gate below): a 200 ms time-boxed one-phase
   IDA* (MAX of three 18-move-metric PDBs: U-corner position+orientation ~136k entries,
   U-edge permutation ~11,880, EO projection), falling back to a GENERATED macro table — a
   BFS closure over the exact 62,208-state LL group (F2L fixed, U-edge flips free; |L| =
   (4!·4!/2)·3³·2³) whose edges are macros admitted only after simulation through the frozen
   core (all 8 lower cubies home and oriented). |BFS| == 62,208 is the completeness proof;
   its EO-zero subset is exactly the 7,776 ZBLL states, and an exhaustive test solves +
   core-replays all 7,776 in both languages.
4. **Error conventions** (deliberate, documented at `src/solvers/zb/solver.hpp:78-81`):
   - Invalid/unreachable states: Rust `InvalidInput` vs C++ `Unsolvable` — each matches its
     own language's other solvers (ADR-0001's typed-error model on the Rust side; the C++
     entry-check convention on the other).
   - Stop flag / mid-search cancellation: `Timeout` in zb in BOTH languages (uniform), even
     though C++'s other methods return `Cancelled` — zb deviates deliberately and is tested
     (`Zb.MidSearchStopSurfacesAsTimeout`, `Zb.StopFlagSurfacesAsTimeout`; Rust `zb.rs:958`).

## Measured gate data (why the hybrid)

All measured 2027-01-02 on randomized ZBLL states, Rust (diagnostics quarantined as
`#[ignore]` tests in `src/zb.rs`):

| Option | Result | Verdict |
|---|---|---|
| One-phase IDA*, 2-PDB heuristic (approved initial design) | 27/30 timeouts @ 30 s | insufficient |
| + joint permutation PDB (19,958,400 entries, 3.65 s build, 19 MiB) | still 4/5 timeouts @ 60 s — blind to corner twists | insufficient |
| Full exact joint PDB | ~1.6 B entries | rejected (cost) |
| Split search (corner perm+ori sub-search → exact edge-perm finish) | 5/5 solved but 27–34 s worst-case outliers | fails the 30 s default deadline |
| OLL+PLL split | perm sub-search 2/5 timeouts @ 120 s | rejected |
| **Hybrid: 200 ms IDA* box → generated 62,208-state macro table** | 30/30 solved, 0 timeouts; table build 74 ms, payload ~536 KB (Rust); exhaustive 7,776-state test green | **chosen** |

The gate fired on the PLAN's original IDA*-only design (its own decision-gate rule); the
user approved the architecture change 2027-01-02.

## Consequences / limitations

- **Complete under documented limits**: every valid state solves at the default 30 s
  deadline; zbll coverage is exhaustive by construction and by the 7,776-state test.
- **No optimality claims**: IDA* paths are stage-optimal only when the 200 ms box is not
  hit; the macro path is optimal in macro count only; the zbll output is timing-dependent
  (identical inputs may give different — both verified — zbll solutions). Tests assert
  stage contracts, never exact zbll strings.
- Macro-path solutions are longer than human ZBLL algorithms; method-level totals median
  ~71 moves (min 38 / max 84 measured).
- Per-language asymmetries: Rust persists `zb/tables.bin` (graceful regeneration; cached
  macros re-verified on load), C++ rebuilds its tables in memory per process (~0.66 s per
  CLI run); Rust clamps the zbll IDA* depth at 20 where C++ honours `SolveOptions.max_depth`
  (identical at the defaults).
- The 200 ms box constant is policy, not correctness; tuning changes solution shapes.
- Docs: README + SPEC §1/§7/§9 updated with a dated "approved addition (2027-01-02)" note;
  SPEC's overall P0 STOPPED status is unchanged and the frozen-interface text is untouched.

## Alternatives considered

- IDA*-only zbll with progressively larger exact PDBs — rejected on measured data (table
  above): the exact joint table is ~1.6 B entries, and the 19.9 M-entry permutation
  approximation cannot see corner twists.
- Named-case algorithm database (493/302 catalogs, imported or transcribed) — rejected:
  import provenance risk (mixed-slot/corrupt-alg problems documented in the research) and
  against the repo's simulation-verify-everything rule; case IDs add no solving power.
- ZZ-style split (OLL then PLL) — rejected: measured 2/5 timeouts @ 120 s.
