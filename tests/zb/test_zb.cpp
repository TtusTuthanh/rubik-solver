// Tests for rubik::zb (F2L-1 -> ZBLS -> ZBLL), the C++23 port of the
// verified Rust reference (src/zb.rs + tests/zb_integration.rs).
//
// Coverage:
//  - stage names exactly f2l_minus_1, zbls, zbll and the 18-face-move token
//    contract of every stage,
//  - stage predicates on solved and broken states (cross / pairs / F2L /
//    F2L-1 / zbls / zbll),
//  - the zbll stage solves twisted AND permuted LL states in one contiguous
//    stage (F-05, ZBLL-precondition inputs),
//  - the zbls stage fixes EO-broken F2L states in one contiguous stage (F-06),
//  - seeded depth-20 scrambles solved and verified via the frozen core AND
//    the independent reference simulator, with per-stage predicate
//    progression and token contracts (F-07),
//  - macro table (the zbll hybrid fallback): per-macro simulation
//    verification, |BFS| == 62,208 completeness proof, and the exhaustive
//    solve of the 7,776-state ZBLL space through the macro path,
//  - admissibility of the per-stage heuristics (F-12, goal + k moves),
//  - timeout / invalid-input / stop-flag behaviour.
//
// The zbll hybrid fallback is timing-dependent (a 200 ms IDA* box expires on
// hard states): tests assert solve + replay + stage contracts and macro-path
// properties, never exact zbll move strings.
#include <gtest/gtest.h>

#include <chrono>
#include <cstdint>
#include <expected>
#include <iostream>
#include <random>
#include <stop_token>
#include <string>
#include <thread>
#include <vector>

#include "core/cube.hpp"
#include "core/moves.hpp"
#include "solvers/zb/solver.hpp"
#include "../core/reference_sim.hpp"

namespace {

using rubik::CubeState;
using rubik::Move;
using rubik::SolveError;
using rubik::SolveOptions;
using rubik::Solution;
using rubik::zb::TestStageKind;

CubeState scrambleState(const std::vector<std::string>& tokens) {
  std::vector<Move> moves;
  for (const std::string& t : tokens) moves.push_back(Move{t});
  return rubik::apply(CubeState::solved(), moves);
}

CubeState scrambleStateText(const std::string& text) {
  auto parsed = rubik::parse_moves(text);
  if (!parsed) return CubeState::solved();
  return rubik::apply(CubeState::solved(), *parsed);
}

std::vector<std::string> solutionTokens(const Solution& sol) {
  std::vector<std::string> out;
  for (const auto& stage : sol.stages) {
    for (const std::string& t : stage.moves) out.push_back(t);
  }
  return out;
}

std::vector<std::string> allTokens() {
  std::vector<std::string> out;
  for (const Move& m : rubik::all_face_moves()) out.push_back(m.token);
  return out;
}

bool contains(const std::vector<std::string>& v, const std::string& t) {
  for (const std::string& e : v) {
    if (e == t) return true;
  }
  return false;
}

char faceOf(const std::string& tok) { return tok.empty() ? '?' : tok[0]; }

std::vector<std::string> randomScrambleTokens(std::mt19937& rng, int depth) {
  const std::vector<std::string> pool = allTokens();
  std::vector<std::string> out;
  out.reserve(static_cast<std::size_t>(depth));
  for (int i = 0; i < depth; ++i) {
    std::string pick;
    do {
      pick = pool[rng() % pool.size()];
    } while (!out.empty() && faceOf(pick) == faceOf(out.back()));
    out.push_back(pick);
  }
  return out;
}

CubeState randomWalk(const CubeState& start, const std::vector<std::string>& pool,
                     int k, std::mt19937& rng) {
  CubeState s = start;
  std::string lastFace;
  for (int i = 0; i < k; ++i) {
    std::string tok;
    do {
      tok = pool[rng() % pool.size()];
    } while (!lastFace.empty() && !tok.empty() && tok[0] == lastFace[0]);
    lastFace = tok.empty() ? std::string{} : std::string(1, tok[0]);
    s = rubik::apply(s, std::vector<Move>{Move{tok}});
  }
  return s;
}

CubeState applyTokens(const CubeState& start, const std::vector<std::string>& tokens) {
  std::vector<Move> ms;
  for (const std::string& t : tokens) ms.push_back(Move{t});
  return rubik::apply(start, ms);
}

SolveOptions defaultOptions() {
  SolveOptions opts;
  opts.timeout_ms = 120000;
  opts.max_depth = 30;
  opts.thread_count = 1;
  return opts;
}

// Test-side layer 1 (mirrors the Rust assert_zb_stages): exact stage names in
// order, every token inside the stage move set, per-stage core replay onto
// the stage predicate, final solved check.
void assertZbStages(const CubeState& start, const Solution& sol) {
  ASSERT_EQ(sol.stages.size(), 3u);
  static const std::vector<std::string> kNames = {"f2l_minus_1", "zbls", "zbll"};
  CubeState cur = start;
  for (std::size_t i = 0; i < sol.stages.size(); ++i) {
    EXPECT_EQ(sol.stages[i].stage_name, kNames[i])
        << "stage order mismatch at index " << i;
    const std::vector<std::string> allowed =
        rubik::zb::allowed_moves_for_stage(kNames[i]);
    ASSERT_FALSE(allowed.empty()) << "stage " << kNames[i] << " has no move set";
    for (const std::string& tok : sol.stages[i].moves) {
      EXPECT_TRUE(contains(allowed, tok))
          << "token " << tok << " not allowed in stage " << kNames[i];
      EXPECT_TRUE(rubik::is_valid_move_token(tok)) << "invalid token " << tok;
      cur = applyTokens(cur, {tok});
    }
    const bool ok = i == 0   ? rubik::zb::is_f2l_minus_1_solved(cur)
                    : i == 1 ? rubik::zb::is_zbls_solved(cur)
                             : rubik::zb::is_zbll_solved(cur);
    EXPECT_TRUE(ok) << "stage " << kNames[i] << " predicate failed";
  }
  EXPECT_TRUE(is_solved(cur)) << "the last stage must land on the solved cube";
}

// Verify scramble + solution == solved through BOTH the frozen core and the
// independent reference simulator.
void assertRefsimSolves(const std::vector<std::string>& scramble,
                        const Solution& sol) {
  std::vector<std::string> seq = scramble;
  const std::vector<std::string> toks = solutionTokens(sol);
  seq.insert(seq.end(), toks.begin(), toks.end());
  EXPECT_EQ(refsim::apply_sequence(refsim::solved_facelets(), seq),
            refsim::solved_facelets());
}

}  // namespace

// ---------------------------------------------------------------------------
// Stage names, move sets, predicates.
// ---------------------------------------------------------------------------

TEST(Zb, StageNamesAndMoveSets) {
  const std::vector<std::string> names = rubik::zb::stage_names();
  const std::vector<std::string> expected = {"f2l_minus_1", "zbls", "zbll"};
  EXPECT_EQ(names, expected);
  for (const std::string& stage : names) {
    const std::vector<std::string> allowed = rubik::zb::allowed_moves_for_stage(stage);
    // Every ZB stage allows all 18 face moves: the f2l_minus_1/zbll searches
    // and the zbls insertion run over all 18, the zbls EO fix over the 15
    // non-D moves, so the concatenated stage token set is the face-move set.
    EXPECT_EQ(allowed.size(), 18u) << stage;
    for (const std::string& tok : allTokens()) {
      EXPECT_TRUE(contains(allowed, tok)) << stage << " missing " << tok;
    }
    EXPECT_FALSE(contains(allowed, "M")) << "no slice moves in " << stage;
    EXPECT_FALSE(contains(allowed, "x")) << "no rotations in " << stage;
  }
  EXPECT_EQ(rubik::zb::allowed_moves_for_stage("unknown").size(), 0u);
}

TEST(Zb, PredicatesOnSolvedAndBroken) {
  const CubeState solved = CubeState::solved();
  EXPECT_TRUE(rubik::zb::is_cross_solved(solved));
  EXPECT_TRUE(rubik::zb::is_f2l_minus_1_solved(solved));
  EXPECT_TRUE(rubik::zb::is_zbls_solved(solved));
  EXPECT_TRUE(rubik::zb::is_zbll_solved(solved));
  EXPECT_TRUE(rubik::zb::is_f2l_solved(solved));
  // L moves the DL edge (cross + FL pair).
  const CubeState l = scrambleStateText("L");
  EXPECT_FALSE(rubik::zb::is_cross_solved(l));
  EXPECT_FALSE(rubik::zb::is_f2l_pair_solved(l, 1));
  EXPECT_FALSE(rubik::zb::is_f2l_minus_1_solved(l));
  // R breaks the FR pair (inside f2l_minus_1's solved set).
  const CubeState r = scrambleStateText("R");
  EXPECT_FALSE(rubik::zb::is_f2l_minus_1_solved(r));
  // F flips edges: cross broken, EO gone.
  const CubeState f = scrambleStateText("F");
  EXPECT_FALSE(rubik::zb::is_cross_solved(f));
  EXPECT_FALSE(rubik::zb::is_zbls_solved(f));
  // F R U R' U' F' from solved: F2L restored, two U edges flipped.
  const CubeState eoBroken = scrambleStateText("F R U R' U' F'");
  EXPECT_TRUE(rubik::zb::is_f2l_solved(eoBroken));
  EXPECT_TRUE(rubik::zb::is_f2l_minus_1_solved(eoBroken));
  EXPECT_FALSE(rubik::zb::is_zbls_solved(eoBroken));
  // is_zbll_solved is exactly is_solved.
  const CubeState sune = scrambleStateText("R U R' U R U2 R'");
  EXPECT_EQ(rubik::zb::is_zbll_solved(sune), is_solved(sune));
}

TEST(Zb, SolvedCubeSolvesToEmptyAndBadStatesRejected) {
  auto res = rubik::zb::solve(CubeState::solved(), defaultOptions());
  ASSERT_TRUE(res.has_value());
  EXPECT_EQ(res->total_moves(), 0);
  EXPECT_TRUE(res->stages.empty());
  // Rotated centre frame: a valid cubie state no face-move solve can reach.
  CubeState rotated = CubeState::solved();
  rotated.centers = {1, 2, 0, 3, 4, 5};
  auto bad = rubik::zb::solve(rotated, defaultOptions());
  ASSERT_FALSE(bad.has_value());
  EXPECT_EQ(bad.error(), SolveError::Unsolvable);
  // Invalid parity (two corners swapped): rejected like the other solvers.
  CubeState parity = CubeState::solved();
  std::swap(parity.cp[0], parity.cp[1]);
  auto bad2 = rubik::zb::solve(parity, defaultOptions());
  ASSERT_FALSE(bad2.has_value());
  EXPECT_EQ(bad2.error(), SolveError::Unsolvable);
}

TEST(Zb, TimeoutBehavior) {
  const CubeState state =
      scrambleStateText("R U F R' U' F' R U2 R' L' U L");
  SolveOptions opts;
  opts.timeout_ms = 1;
  opts.max_depth = 30;
  opts.thread_count = 1;
  auto res = rubik::zb::solve(state, opts);
  ASSERT_FALSE(res.has_value());
  EXPECT_EQ(res.error(), SolveError::Timeout);
}

TEST(Zb, StopFlagSurfacesAsTimeout) {
  // The verified Rust reference maps a set stop flag to Timeout (a spent
  // budget); the C++ port mirrors that semantic.
  const CubeState state = scrambleStateText("R U");
  std::stop_source src;
  src.request_stop();
  SolveOptions opts;
  opts.stop_token = src.get_token();
  opts.timeout_ms = 120000;
  opts.max_depth = 30;
  opts.thread_count = 1;
  auto res = rubik::zb::solve(state, opts);
  ASSERT_FALSE(res.has_value());
  EXPECT_EQ(res.error(), SolveError::Timeout);
}

TEST(Zb, MidSearchStopSurfacesAsTimeout) {
  // A stop requested while a stage search is running surfaces from the
  // shared searcher as raw Cancelled; like the pre-call stop above it must
  // be normalized to Timeout no matter where the stop lands (the Rust
  // reference maps Stopped -> Timeout uniformly).
  const CubeState state =
      scrambleStateText("R U F R' U' F' R U2 R' L' U L U2 F U R U' B2 L' D2");
  std::stop_source src;
  SolveOptions opts;
  opts.stop_token = src.get_token();
  opts.timeout_ms = 120000;
  opts.max_depth = 30;
  opts.thread_count = 1;
  std::expected<Solution, SolveError> res;
  std::jthread solver([&] { res = rubik::zb::solve(state, opts); });
  // Let the solve pass its entry checks and settle into a stage search.
  std::this_thread::sleep_for(std::chrono::milliseconds(50));
  src.request_stop();
  solver.join();
  ASSERT_FALSE(res.has_value());
  EXPECT_EQ(res.error(), SolveError::Timeout);
}

// ---------------------------------------------------------------------------
// Stage contracts on constructed states.
// ---------------------------------------------------------------------------

// The zbll stage solves twisted AND permuted LL states in one contiguous
// stage: each input is F2L solved with EO intact (the ZBLL precondition),
// the first two stages come out empty, and the zbll stage alone restores the
// cube — fully solved, no trailing AUF.
TEST(Zb, ZbllSolvesTwistedAndPermutedLlStates) {
  const std::vector<std::string> llAlgs = {
      "R U R' U R U2 R'",                                                // Sune
      "R U R' U' R' F R2 U' R' U' R U R' F'",                            // T perm
      "R U' R U R U R U' R' U' R2",                                      // Ua perm
      "R U R' U R U2 R' R U' R U R U R U' R' U' R2",                     // Sune + Ua
      "R U R' U' R' F R2 U' R' U' R U R' F' R U' R U R U R U' R' U' R2", // T perm + Ua
  };
  for (const std::string& alg : llAlgs) {
    // The constructor alg IS the scramble for the refsim replay below.
    auto parsed = rubik::parse_moves(alg);
    ASSERT_TRUE(parsed.has_value()) << alg;
    const CubeState cube = rubik::apply(CubeState::solved(), *parsed);
    ASSERT_TRUE(rubik::zb::is_zbls_solved(cube))
        << alg << ": F2L solved + EO intact is the ZBLL input contract";
    auto res = rubik::zb::solve(cube, defaultOptions());
    ASSERT_TRUE(res.has_value()) << alg << " error: " << static_cast<int>(res.error());
    EXPECT_TRUE(res->stages[0].moves.empty()) << alg << ": f2l_minus_1 empty";
    EXPECT_TRUE(res->stages[1].moves.empty()) << alg << ": zbls empty";
    EXPECT_TRUE(!res->stages[2].moves.empty() || is_solved(cube))
        << alg << ": the zbll stage carries the whole solve";
    assertZbStages(cube, *res);
    std::vector<std::string> seq;
    for (const Move& m : *parsed) seq.push_back(m.token);
    const std::vector<std::string> toks = solutionTokens(*res);
    seq.insert(seq.end(), toks.begin(), toks.end());
    EXPECT_EQ(refsim::apply_sequence(refsim::solved_facelets(), seq),
              refsim::solved_facelets())
        << alg;
  }
}

// The zbls stage fixes an EO-broken F2L state in one contiguous stage: the
// EO-correction part restores the U-edge orientation while keeping F2L.
TEST(Zb, ZblsFixesEoBrokenInputs) {
  // The 6-move OLL alg from the solved cube leaves F2L solved with two U
  // edges flipped — an EO-broken ZBLL input. The alg IS the scramble for the
  // refsim replay below.
  const std::string alg = "F R U R' U' F'";
  auto parsed = rubik::parse_moves(alg);
  ASSERT_TRUE(parsed.has_value());
  const CubeState cube = rubik::apply(CubeState::solved(), *parsed);
  ASSERT_TRUE(rubik::zb::is_f2l_minus_1_solved(cube));
  ASSERT_FALSE(rubik::zb::is_zbls_solved(cube));
  auto res = rubik::zb::solve(cube, defaultOptions());
  ASSERT_TRUE(res.has_value()) << "error: " << static_cast<int>(res.error());
  EXPECT_TRUE(res->stages[0].moves.empty()) << "F2L-1 input: f2l_minus_1 empty";
  EXPECT_TRUE(!res->stages[1].moves.empty()) << "the zbls stage carries the EO fix";
  assertZbStages(cube, *res);
  std::vector<std::string> seq;
  for (const Move& m : *parsed) seq.push_back(m.token);
  const std::vector<std::string> toks = solutionTokens(*res);
  seq.insert(seq.end(), toks.begin(), toks.end());
  EXPECT_EQ(refsim::apply_sequence(refsim::solved_facelets(), seq),
            refsim::solved_facelets());
}

// ---------------------------------------------------------------------------
// Randomized verification (F-07).
// ---------------------------------------------------------------------------

TEST(Zb, SolvesAndVerifiesRandomScrambles) {
  constexpr int kSeeds = 20;
  constexpr int kDepth = 20;
  // Headroom bound over the observed baseline (Rust 30-seed median 71,
  // max 84): the macro fallback is optimal in macro count, not moves, so a
  // generous bound guards regressions without being timing-dependent.
  constexpr int kMaxTotalMoves = 150;
  std::array<std::vector<int>, 3> stageMoves;
  int totalMin = INT32_MAX;
  int totalMax = 0;
  for (int seed = 1; seed <= kSeeds; ++seed) {
    std::mt19937 rng(static_cast<unsigned>(seed * 977 + 13));
    const std::vector<std::string> scramble = randomScrambleTokens(rng, kDepth);
    const CubeState state = scrambleState(scramble);
    SolveOptions opts{60000, 30, 1, std::stop_token{}};
    auto res = rubik::zb::solve(state, opts);
    ASSERT_TRUE(res.has_value())
        << "seed " << seed << " scramble: error " << static_cast<int>(res.error());
    ASSERT_EQ(res->stages.size(), 3u);
    EXPECT_EQ(res->total_moves(),
              static_cast<int>(solutionTokens(*res).size()))
        << "seed " << seed << ": total_moves must equal the concatenated stages";
    assertZbStages(state, *res);
    // Frozen-core replay of the whole solution.
    EXPECT_TRUE(is_solved(applyTokens(state, solutionTokens(*res))))
        << "seed " << seed;
    // Independent refsim replay (scramble + solution == solved).
    assertRefsimSolves(scramble, *res);
    const int total = res->total_moves();
    totalMin = std::min(totalMin, total);
    totalMax = std::max(totalMax, total);
    EXPECT_LE(total, kMaxTotalMoves) << "seed " << seed;
    for (std::size_t s = 0; s < 3; ++s) {
      stageMoves[s].push_back(static_cast<int>(res->stages[s].moves.size()));
    }
  }
  for (std::size_t s = 0; s < 3; ++s) {
    std::vector<int> sorted = stageMoves[s];
    std::sort(sorted.begin(), sorted.end());
    const double avg = std::accumulate(stageMoves[s].begin(), stageMoves[s].end(), 0.0) /
                       static_cast<double>(stageMoves[s].size());
    std::cout << rubik::zb::stage_names()[s] << ": avg " << avg << " p50 "
              << sorted[sorted.size() / 2] << " max " << sorted.back() << " moves\n";
  }
  std::cout << "zb: " << kSeeds << "/" << kSeeds << " solved, total_moves "
            << totalMin << ".." << totalMax << "\n";
}

// ---------------------------------------------------------------------------
// Macro table (the zbll hybrid fallback).
// ---------------------------------------------------------------------------

// Every kept macro is a non-empty face-move sequence inside the zbll stage
// token contract that preserves F2L under core replay from the solved cube
// (the simulation is the ground truth; the composed-effect agreement is
// enforced inside the builder and exercised transitively by the exhaustive
// coverage test below).
TEST(Zb, MacrosAreSimulationVerifiedFaceMoveSequences) {
  const std::vector<std::string> macros = rubik::zb::macroTableMacroTokens();
  ASSERT_FALSE(macros.empty()) << "at least one macro must be kept";
  for (const std::string& alg : macros) {
    auto parsed = rubik::parse_moves(alg);
    ASSERT_TRUE(parsed.has_value()) << alg;
    ASSERT_FALSE(parsed->empty()) << alg;
    for (const Move& m : *parsed) {
      EXPECT_TRUE(contains(rubik::zb::allowed_moves_for_stage("zbll"), m.token))
          << "macro move " << m.token << " outside the face-move set";
    }
    const CubeState after = rubik::apply(CubeState::solved(), *parsed);
    EXPECT_TRUE(rubik::zb::is_f2l_solved(after))
        << alg << ": must preserve F2L from solved (8 lower cubies fixed)";
  }
}

// Completeness proof: the BFS closure IS the enumeration of the LL group
// with F2L fixed and U-edge flips free, |L| = (4!·4!/2)·3³·2³ = 62,208.
TEST(Zb, MacroTableCoversLlGroup) {
  EXPECT_EQ(rubik::zb::macroTableStateCount(), 62208u);
}

// The EO-zero subset of the macro BFS table is exactly the 7,776-state ZBLL
// space, and the macro path solves + core-replays every one of those states.
TEST(Zb, ExhaustiveZbllStatesSolvedByMacroPath) {
  const std::vector<CubeState> states = rubik::zb::zbllStatesForTest();
  ASSERT_EQ(states.size(), 7776u)
      << "the EO-zero subset must be exactly the ZBLL state space";
  for (std::size_t k = 0; k < states.size(); ++k) {
    ASSERT_TRUE(rubik::zb::is_zbls_solved(states[k]))
        << "zbll state " << k << ": ZBLL precondition must hold";
    auto path = rubik::zb::macroPathForTest(states[k]);
    ASSERT_TRUE(path.has_value()) << "zbll state " << k << ": not covered";
    const CubeState done = applyTokens(states[k], *path);
    ASSERT_TRUE(is_solved(done)) << "zbll state " << k << ": macro path must solve";
  }
}

// ---------------------------------------------------------------------------
// Admissibility (F-12).
// ---------------------------------------------------------------------------

// Goal + k random allowed moves (k = 0..6) reaches a state at true stage
// distance <= k, so the stage heuristic can never exceed k. The all-18
// stages (cross / f2l / zbll) are bounded by any walk; the EO-fix tables are
// 15-move-metric, so the EoFix heuristic is bounded by D-free walks only —
// the EoFix sub-search never uses D, so this is the right bound for it.
TEST(Zb, AdmissibilityGoalPlusK) {
  const std::vector<std::string> pool18 = allTokens();
  std::vector<std::string> pool15;
  for (const std::string& tok : pool18) {
    if (faceOf(tok) != 'D') pool15.push_back(tok);
  }
  ASSERT_EQ(pool15.size(), 15u);
  std::mt19937 rng(20270102u);
  for (int k = 0; k <= 6; ++k) {
    for (int trial = 0; trial < 40; ++trial) {
      const CubeState s18 = randomWalk(CubeState::solved(), pool18, k, rng);
      EXPECT_LE(rubik::zb::testStageHeuristic(TestStageKind::Cross, 0, s18), k)
          << "cross k=" << k;
      EXPECT_LE(rubik::zb::testStageHeuristic(TestStageKind::F2l, 0, s18), k)
          << "f2l_0 k=" << k;
      EXPECT_LE(rubik::zb::testStageHeuristic(TestStageKind::F2l, 3, s18), k)
          << "f2l_3 k=" << k;
      EXPECT_LE(rubik::zb::testStageHeuristic(TestStageKind::Zbll, 0, s18), k)
          << "zbll k=" << k;
      const CubeState s15 = randomWalk(CubeState::solved(), pool15, k, rng);
      EXPECT_LE(rubik::zb::testStageHeuristic(TestStageKind::EoFix, 0, s15), k)
          << "eofix k=" << k;
    }
  }
}

// The heuristic is exact (== 0) at every stage goal.
TEST(Zb, HeuristicZeroAtGoal) {
  const CubeState solved = CubeState::solved();
  EXPECT_EQ(rubik::zb::testStageHeuristic(TestStageKind::Cross, 0, solved), 0);
  EXPECT_EQ(rubik::zb::testStageHeuristic(TestStageKind::F2l, 0, solved), 0);
  EXPECT_EQ(rubik::zb::testStageHeuristic(TestStageKind::F2l, 3, solved), 0);
  EXPECT_EQ(rubik::zb::testStageHeuristic(TestStageKind::EoFix, 0, solved), 0);
  EXPECT_EQ(rubik::zb::testStageHeuristic(TestStageKind::Zbll, 0, solved), 0);
}
