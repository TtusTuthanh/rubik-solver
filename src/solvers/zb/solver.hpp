#pragma once
// ZB solver (Zborowski-Bruchem): F2L-1 -> ZBLS -> ZBLL.
// C++23 port of the verified Rust reference (src/zb.rs); docs/SPEC.md Section
// 7 covers the method contract. Per-stage IDA* with pattern-database
// heuristics derived from the frozen core cubie model. Solutions are
// move-optimal per stage (subject to the stage move set) where the search
// completes; the zbll stage additionally falls back to a generated macro
// table (see below), which is optimal in macro count, not in move count.
//
// Cubie order (src/core/cube.hpp): corners 0..7 = URF,UFL,ULB,UBR,DFR,DLF,DBL,DRB;
// edges 0..11 = UR,UF,UL,UB,DR,DF,DL,DB,FR,FL,BL,BR.
//
// Stage definitions (one reported stage each; internal sub-searches are
// concatenated into the stage's move list):
//   f2l_minus_1: cross (DR/DF/DL/DB) plus F2L pairs 0..2 (FR, FL, BL) solved;
//     the canonical last pair (pair 3 = DRB+BR) and the whole U layer stay
//     free. Internally the CFOP-style cumulative sub-searches (cross, then
//     pairs 0, 1, 2), all over the 18 face moves.
//   zbls: from the F2L-1 state to F2L solved AND all four U edges oriented
//     (the ZBLL precondition). Internally two sub-searches: the last-pair
//     insertion (CFOP f2l_4 shape, all 18 moves) then the EO correction
//     (the 15 non-D moves, like CFOP's OLL).
//   zbll: from the F2L+EO state to the solved cube (full identity, no
//     trailing AUF) over all 18 moves. HYBRID: a time-boxed one-phase IDA*
//     (200 ms box, clamped to the remaining solve deadline) with the MAX of
//     three 18-move-metric PDBs (U-corner position+orientation, U-edge
//     permutation, edge-orientation projection); on box expiry the stage
//     finishes over the GENERATED MACRO TABLE — a BFS closure over the exact
//     62,208-state LL group (F2L fixed, U-edge flips free) whose edges are
//     simulation-verified macros. |BFS| == 62,208 is the completeness proof
//     and its EO-zero subset is exactly the 7,776 ZBLL states (both asserted
//     by tests/zb). The fallback is timing-dependent: identical inputs may
//     produce different (both verified) zbll solutions, so tests assert
//     stage contracts, never exact zbll strings.
#include <cstddef>
#include <expected>
#include <optional>
#include <string>
#include <vector>

#include "core/cube.hpp"
#include "core/interface.hpp"

namespace rubik::zb {

// Stage names in solve order.
std::vector<std::string> stage_names();

// Allowed tokens per stage name (see stage_names()). Every ZB stage allows
// exactly the 18 face moves (the zbls stage concatenates an all-18 insertion
// with a 15-non-D EO fix, so its token set is still the face-move set).
// Unknown stage names map to an empty list.
std::vector<std::string> allowed_moves_for_stage(const std::string& stage_name);

// Goal predicates. Each predicate is checked by solve() after its stage and
// can be checked externally by tests on the cubie state.
bool is_cross_solved(const CubeState& state);
// pairIndex 0..3 = FR(DFR+FR), FL(DLF+FL), BL(DBL+BL), BR(DRB+BR).
bool is_f2l_pair_solved(const CubeState& state, int pairIndex);
bool is_f2l_solved(const CubeState& state);
// The f2l_minus_1 stage goal: cross + pairs 0..2 (the canonical last pair
// DRB+BR and the U layer stay free).
bool is_f2l_minus_1_solved(const CubeState& state);
// The zbls stage goal: F2L solved AND the four U edges oriented (with the
// eight lower cubies home this is the ZBLL precondition: EO zero everywhere).
bool is_zbls_solved(const CubeState& state);
// The zbll stage goal: the solved cube (full identity, no trailing AUF).
bool is_zbll_solved(const CubeState& state);

// ZB solver. Returns a Solution with stages in stage_names() order whose
// concatenated moves solve the cube. Respects SolveOptions:
//   - timeout_ms > 0 bounds the whole solve; on expiry returns Timeout.
//   - max_depth is a per-stage bound (each stage's IDA* exceeds it ->
//     Timeout; the zbll box expiry falls back to the macro table while the
//     total budget still has time).
//   - stop_token: a set flag surfaces as Timeout (mirrors the verified Rust
//     reference, which maps a set stop flag to a spent budget).
// Invalid/unreachable cubie states (including rotated centre frames) return
// Unsolvable, consistent with the other C++ solvers' entry checks. (The Rust
// reference returns InvalidInput for the same inputs — a deliberate
// per-language error-enum divergence, see ADR-0001.)
std::expected<Solution, SolveError> solve(const CubeState& state,
                                          const SolveOptions& options);

// ---- Test accessors (not part of the frozen solve() interface). ----
// Admissibility testing of the per-stage heuristic (F-12), mirroring the
// cfop::testStageHeuristic pattern.
enum class TestStageKind { Cross, F2l, EoFix, Zbll };
int testStageHeuristic(TestStageKind kind, int pairIndex, const CubeState& state);

// Macro-table accessors for the zbll hybrid fallback tests. Tables are built
// lazily in memory on first use (no persistence; the cfop PDB convention).
// Number of states in the macro BFS closure (completeness proof: 62,208).
std::size_t macroTableStateCount();
// Number of kept macros.
std::size_t macroTableMacroCount();
// One whitespace-separated token string per kept macro, in BFS build order.
std::vector<std::string> macroTableMacroTokens();
// The EO-zero subset of the macro BFS states: exactly the 7,776-state ZBLL
// space (F2L solved + all edges oriented), as core CubeStates.
std::vector<CubeState> zbllStatesForTest();
// Solve a ZBLL-precondition state through the macro path only (the
// timing-independent fallback path). nullopt when the state is outside the
// macro BFS closure.
std::optional<std::vector<std::string>> macroPathForTest(const CubeState& state);

}  // namespace rubik::zb
