//! End-to-end CFOP / ZZ / Heise checks: seeded depth-20 scrambles with
//! independent refsim replay, test-side re-verification of every stage
//! predicate and move-set contract, and the per-stage timing distributions
//! for the release-budget suites (same protocol as the roux suite).

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime};

use rubik_solver::cube::CubeState;
use rubik_solver::error::SolveError;
use rubik_solver::moves::{format_moves, Move, MoveId};
use rubik_solver::{cfop, heise, zz};

/// Seeded xorshift64 RNG (same pattern as the other integration tests).
struct Xorshift(u64);

impl Xorshift {
    fn new(seed: u64) -> Self {
        Xorshift(seed | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Depth-20 random-walk scramble (the crate's established scramble shape).
fn scramble(rng: &mut Xorshift) -> (CubeState, Vec<Move>) {
    let mut s = CubeState::SOLVED;
    let mut moves = Vec::with_capacity(20);
    for _ in 0..20 {
        let id = MoveId::new((rng.next() % 18) as u8).expect("id");
        s.apply(id).expect("walk keeps states valid");
        moves.push(Move::from(id));
    }
    (s, moves)
}

fn tokens(moves: &[Move]) -> Vec<String> {
    moves.iter().map(ToString::to_string).collect()
}

/// Verify `scramble + solution == solved` through BOTH the core tables and
/// the independent refsim (layer 3).
fn assert_solves(cube: &CubeState, scramble_moves: &[Move], solution: &[Move]) {
    let mut s = *cube;
    for m in solution {
        s.apply(*m).expect("solution move is a real move");
    }
    assert!(s.is_solved(), "core replay must reach the solved state");
    let scr = tokens(scramble_moves);
    let sol = tokens(solution);
    let mut seq: Vec<&str> = scr.iter().map(String::as_str).collect();
    seq.extend(sol.iter().map(String::as_str));
    let replayed = rubik_solver::refsim::apply_sequence(rubik_solver::refsim::SOLVED, &seq)
        .expect("refsim tokens are valid");
    assert_eq!(
        replayed,
        rubik_solver::refsim::SOLVED,
        "refsim replay must reach the solved state"
    );
}

/// Build all three table sets up front so per-seed deadlines measure
/// search only.
fn warm_tables() {
    let stop = AtomicBool::new(false);
    let mut rng = Xorshift::new(999);
    let (cube, _) = scramble(&mut rng);
    let deadline = Instant::now() + Duration::from_secs(600);
    cfop::solve(&cube, deadline, &stop).expect("cfop warmup solve");
    zz::solve(&cube, deadline, &stop).expect("zz warmup solve");
    heise::solve(&cube, deadline, &stop).expect("heise warmup solve");
}

// --- Test-side layer 1: stage predicates + move-set contracts ---

fn assert_cfop_stages(cube: &CubeState, trace: &cfop::SolveTrace) {
    let mut s = *cube;
    for stage in &trace.stages {
        for m in &stage.moves {
            s.apply(*m).expect("stage move");
            assert!(
                cfop::stage_allows(stage.name, m),
                "cfop {}: move {m} outside the stage move set",
                stage.name
            );
        }
        let ok = match stage.name {
            "cross" => cfop::is_cross_solved(&s),
            "f2l_1" => cfop::is_cross_solved(&s) && cfop::is_f2l_pair_solved(&s, 0),
            "f2l_2" => cfop::is_cross_solved(&s) && (0..2).all(|j| cfop::is_f2l_pair_solved(&s, j)),
            "f2l_3" => cfop::is_cross_solved(&s) && (0..3).all(|j| cfop::is_f2l_pair_solved(&s, j)),
            "f2l_4" => cfop::is_f2l_solved(&s),
            "oll" => cfop::is_oll_solved(&s),
            _ => cfop::is_pll_solved(&s),
        };
        assert!(ok, "cfop stage {} predicate failed", stage.name);
    }
}

fn assert_zz_stages(cube: &CubeState, trace: &zz::SolveTrace) {
    let mut s = *cube;
    for stage in &trace.stages {
        for m in &stage.moves {
            s.apply(*m).expect("stage move");
            assert!(
                zz::stage_allows(stage.name, m),
                "zz {}: move {m} outside the stage move set",
                stage.name
            );
        }
        let ok = match stage.name {
            "eoline" => zz::is_eoline_solved(&s),
            "zzf2l_left" => zz::is_zzf2l_left_solved(&s) && zz::is_eoline_solved(&s),
            "zzf2l_right" => zz::is_zzf2l_right_solved(&s) && zz::is_eoline_solved(&s),
            "coll" => zz::is_coll_solved(&s),
            _ => zz::is_eppl_solved(&s),
        };
        assert!(ok, "zz stage {} predicate failed", stage.name);
    }
}

fn assert_heise_stages(cube: &CubeState, trace: &heise::SolveTrace) {
    let mut s = *cube;
    for stage in &trace.stages {
        for m in &stage.moves {
            s.apply(*m).expect("stage move");
            assert!(
                heise::stage_allows(stage.name, m),
                "heise {}: move {m} outside the stage move set",
                stage.name
            );
        }
        let ok = match stage.name {
            "squares" => heise::is_squares_solved(&s),
            "f2l_minus_1" => heise::is_f2l_minus_1_solved(&s),
            "corner_edge_pairs" => heise::is_corner_edge_pairs_solved(&s),
            _ => heise::is_final_corners_solved(&s),
        };
        assert!(ok, "heise stage {} predicate failed", stage.name);
    }
}

fn stage_ms<T: StageTimes>(trace: &T, name: &str) -> u32 {
    trace.stage_ms(name)
}

trait StageTimes {
    fn stage_ms(&self, name: &str) -> u32;
}

impl StageTimes for cfop::SolveTrace {
    fn stage_ms(&self, name: &str) -> u32 {
        self.stages
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.ms)
            .unwrap_or(0)
    }
}

impl StageTimes for zz::SolveTrace {
    fn stage_ms(&self, name: &str) -> u32 {
        self.stages
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.ms)
            .unwrap_or(0)
    }
}

impl StageTimes for heise::SolveTrace {
    fn stage_ms(&self, name: &str) -> u32 {
        self.stages
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.ms)
            .unwrap_or(0)
    }
}

fn print_distribution(name: &str, mut v: Vec<u32>) {
    v.sort_unstable();
    let (p50, p95, max) = (v[v.len() / 2], v[(v.len() * 95) / 100], v[v.len() - 1]);
    println!("{name}: p50 {p50} ms, p95 {p95} ms, max {max} ms");
}

// --- Release-budget suites (the original CLI's 5 s contract) ---
//
// The 5 s budget is a release-profile contract (the original baseline was
// measured the same way; debug builds are ~20x slower, which is why this
// crate's other integration tests use 120 s budgets).

/// S-1 (cfop): 50 distinct depth-20 scrambles, 5 s each, every solution
/// verified by core replay AND refsim replay AND test-side stage checks.
/// Bar: 50/50 (the original baseline was 10/10 at this budget).
#[test]
#[cfg_attr(debug_assertions, ignore)]
fn cfop_solves_50_seeded_depth20_scrambles() {
    warm_tables();
    let names = ["cross", "f2l_1", "f2l_2", "f2l_3", "f2l_4", "oll", "pll"];
    let mut solved = 0usize;
    let mut timed_out: Vec<u64> = Vec::new();
    let mut cols: [Vec<u32>; 7] = Default::default();
    for seed in 1u64..=50 {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let (cube, scramble_moves) = scramble(&mut rng);
        let stop = AtomicBool::new(false);
        match cfop::solve_with_trace(&cube, Instant::now() + Duration::from_secs(5), &stop) {
            Ok(trace) => {
                assert_solves(&cube, &scramble_moves, &trace.moves);
                assert_cfop_stages(&cube, &trace);
                solved += 1;
                for (c, name) in cols.iter_mut().zip(names) {
                    c.push(stage_ms(&trace, name));
                }
            }
            Err(SolveError::Timeout) => timed_out.push(seed),
            Err(e) => panic!("seed {seed}: unexpected error {e}"),
        }
    }
    for (name, col) in names.iter().zip(cols.iter()) {
        print_distribution(name, col.clone());
    }
    println!("cfop solved {solved}/50, timeouts {timed_out:?}");
    assert_eq!(solved, 50, "cfop must match the baseline rate");
}

/// S-1 (zz): same protocol; bar 50/50 (original baseline 10/10).
#[test]
#[cfg_attr(debug_assertions, ignore)]
fn zz_solves_50_seeded_depth20_scrambles() {
    warm_tables();
    let names = ["eoline", "zzf2l_left", "zzf2l_right", "coll", "eppl"];
    let mut solved = 0usize;
    let mut timed_out: Vec<u64> = Vec::new();
    let mut cols: [Vec<u32>; 5] = Default::default();
    for seed in 1u64..=50 {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let (cube, scramble_moves) = scramble(&mut rng);
        let stop = AtomicBool::new(false);
        match zz::solve_with_trace(&cube, Instant::now() + Duration::from_secs(5), &stop) {
            Ok(trace) => {
                assert_solves(&cube, &scramble_moves, &trace.moves);
                assert_zz_stages(&cube, &trace);
                solved += 1;
                for (c, name) in cols.iter_mut().zip(names) {
                    c.push(stage_ms(&trace, name));
                }
            }
            Err(SolveError::Timeout) => timed_out.push(seed),
            Err(e) => panic!("seed {seed}: unexpected error {e}"),
        }
    }
    for (name, col) in names.iter().zip(cols.iter()) {
        print_distribution(name, col.clone());
    }
    println!("zz solved {solved}/50, timeouts {timed_out:?}");
    assert_eq!(solved, 50, "zz must match the baseline rate");
}

/// S-1 (heise): same protocol; bar >= 49/50 (the original baseline was 9/10 —
/// its one timeout was seed 8 at this budget).
#[test]
#[cfg_attr(debug_assertions, ignore)]
fn heise_solves_50_seeded_depth20_scrambles() {
    warm_tables();
    let names = [
        "squares",
        "f2l_minus_1",
        "corner_edge_pairs",
        "final_corners",
    ];
    let mut solved = 0usize;
    let mut timed_out: Vec<u64> = Vec::new();
    let mut cols: [Vec<u32>; 4] = Default::default();
    for seed in 1u64..=50 {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let (cube, scramble_moves) = scramble(&mut rng);
        let stop = AtomicBool::new(false);
        match heise::solve_with_trace(&cube, Instant::now() + Duration::from_secs(5), &stop) {
            Ok(trace) => {
                assert_solves(&cube, &scramble_moves, &trace.moves);
                assert_heise_stages(&cube, &trace);
                solved += 1;
                for (c, name) in cols.iter_mut().zip(names) {
                    c.push(stage_ms(&trace, name));
                }
            }
            Err(SolveError::Timeout) => timed_out.push(seed),
            Err(e) => panic!("seed {seed}: unexpected error {e}"),
        }
    }
    for (name, col) in names.iter().zip(cols.iter()) {
        print_distribution(name, col.clone());
    }
    println!("heise solved {solved}/50, timeouts {timed_out:?}");
    assert!(solved >= 49, "expected >= 49/50 solved, got {solved}");
}

// --- Debug-safe contract tests ---

#[test]
fn solved_cube_solves_to_empty_for_all_methods() {
    warm_tables();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);
    assert!(cfop::solve(&CubeState::SOLVED, deadline, &stop)
        .expect("solved cube is trivial")
        .is_empty());
    assert!(zz::solve(&CubeState::SOLVED, deadline, &stop)
        .expect("solved cube is trivial")
        .is_empty());
    assert!(heise::solve(&CubeState::SOLVED, deadline, &stop)
        .expect("solved cube is trivial")
        .is_empty());
}

/// Face-move methods need the identity centre frame: a rotated (but valid)
/// centre arrangement is rejected as InvalidInput, not searched.
#[test]
fn rotated_centre_frames_are_rejected_for_all_methods() {
    warm_tables();
    let rotated = CubeState::try_new(
        [0, 1, 2, 3, 4, 5, 6, 7],
        [0; 8],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        [0; 12],
        [1, 2, 0, 3, 4, 5],
    )
    .expect("even centre permutation is a valid state");
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);
    assert_eq!(
        cfop::solve(&rotated, deadline, &stop),
        Err(SolveError::InvalidInput)
    );
    assert_eq!(
        zz::solve(&rotated, deadline, &stop),
        Err(SolveError::InvalidInput)
    );
    assert_eq!(
        heise::solve(&rotated, deadline, &stop),
        Err(SolveError::InvalidInput)
    );
}

#[test]
fn expired_deadline_is_timeout_for_all_methods() {
    warm_tables();
    let mut rng = Xorshift::new(7);
    let (cube, _) = scramble(&mut rng);
    let stop = AtomicBool::new(false);
    let deadline = Instant::now();
    assert_eq!(
        cfop::solve(&cube, deadline, &stop),
        Err(SolveError::Timeout)
    );
    assert_eq!(zz::solve(&cube, deadline, &stop), Err(SolveError::Timeout));
    assert_eq!(
        heise::solve(&cube, deadline, &stop),
        Err(SolveError::Timeout)
    );
}

/// Documented move-set contracts, exercised on solved solutions: OLL
/// tokens never move D, the ZZ post-EOLine stages are R/L/U only, and
/// Heise stages use face moves only (no slices/rotations).
#[test]
fn stage_token_contracts_hold() {
    warm_tables();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(120);
    for seed in [2u64, 3] {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let (cube, _) = scramble(&mut rng);

        let cfop_trace = cfop::solve_with_trace(&cube, deadline, &stop)
            .unwrap_or_else(|e| panic!("cfop seed {seed}: {e}"));
        let oll = cfop_trace
            .stages
            .iter()
            .find(|s| s.name == "oll")
            .expect("oll stage present");
        assert!(
            oll.moves
                .iter()
                .all(|m| m.face != rubik_solver::moves::Face::D),
            "OLL tokens must not move D"
        );
        assert!(oll.moves.iter().all(|m| cfop::stage_allows("oll", m)));

        let zz_trace = zz::solve_with_trace(&cube, deadline, &stop)
            .unwrap_or_else(|e| panic!("zz seed {seed}: {e}"));
        for stage in &zz_trace.stages {
            if stage.name != "eoline" {
                assert!(
                    stage.moves.iter().all(|m| zz::stage_allows(stage.name, m)),
                    "zz {} tokens outside the R/L/U set: {}",
                    stage.name,
                    format_moves(&stage.moves)
                );
            }
        }

        let heise_trace = heise::solve_with_trace(&cube, deadline, &stop)
            .unwrap_or_else(|e| panic!("heise seed {seed}: {e}"));
        for stage in &heise_trace.stages {
            assert!(
                stage
                    .moves
                    .iter()
                    .all(|m| heise::stage_allows(stage.name, m)),
                "heise {} tokens outside the face-move set",
                stage.name
            );
        }
    }
}

/// Full stage-contract verification (core replay + predicate + move set
/// per stage + refsim on the whole solution) over a few seeds with a
/// debug-friendly budget.
#[test]
fn solves_and_verifies_stage_contracts() {
    warm_tables();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(120);
    for seed in [1u64, 4, 5] {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let (cube, scramble_moves) = scramble(&mut rng);

        let trace = cfop::solve_with_trace(&cube, deadline, &stop)
            .unwrap_or_else(|e| panic!("cfop seed {seed}: {e}"));
        assert_eq!(trace.stages.len(), 7, "cfop has seven stages");
        assert_solves(&cube, &scramble_moves, &trace.moves);
        assert_cfop_stages(&cube, &trace);

        let trace = zz::solve_with_trace(&cube, deadline, &stop)
            .unwrap_or_else(|e| panic!("zz seed {seed}: {e}"));
        assert_eq!(trace.stages.len(), 5, "zz has five stages");
        assert_solves(&cube, &scramble_moves, &trace.moves);
        assert_zz_stages(&cube, &trace);

        let trace = heise::solve_with_trace(&cube, deadline, &stop)
            .unwrap_or_else(|e| panic!("heise seed {seed}: {e}"));
        assert_eq!(trace.stages.len(), 4, "heise has four stages");
        assert_solves(&cube, &scramble_moves, &trace.moves);
        assert_heise_stages(&cube, &trace);
    }
}

// --- Table cache round-trip (the MAJOR-1 regression guard) ---
//
// Before the fix the cached-length gate omitted the 15-move tables, so
// cfop/heise regenerated (and re-saved an unusable blob) in every process.
// Per module: warm once, then prove the second build takes the LOAD path —
// the cache file must not be rewritten (regeneration would rewrite it).

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .expect("cache file exists")
        .modified()
        .expect("mtime readable")
}

/// cfop + heise expose the twophase-style cache hooks, so the load path is
/// proven in-process: the blob gate must accept the saved file, and a
/// reload must not regenerate it.
#[test]
fn cache_round_trip_loads_cfop_and_heise_tables() {
    warm_tables();
    let stop = AtomicBool::new(false);
    let mut rng = Xorshift::new(21);
    let (cube, scramble_moves) = scramble(&mut rng);
    let deadline = Instant::now() + Duration::from_secs(600);

    assert!(
        cfop::tables_cached(),
        "cfop cache blob must satisfy the load gate after warm"
    );
    let path = rubik_solver::tempcache::cache_dir().join(cfop::TABLES_FILE);
    let m0 = mtime(&path);
    cfop::reload_tables();
    let solution = cfop::solve(&cube, deadline, &stop).expect("cfop solve after reload");
    assert_solves(&cube, &scramble_moves, &solution);
    assert_eq!(mtime(&path), m0, "cfop must load the cache, not regenerate");

    assert!(
        heise::tables_cached(),
        "heise cache blob must satisfy the load gate after warm"
    );
    let path = rubik_solver::tempcache::cache_dir().join(heise::TABLES_FILE);
    let m0 = mtime(&path);
    heise::reload_tables();
    let solution = heise::solve(&cube, deadline, &stop).expect("heise solve after reload");
    assert_solves(&cube, &scramble_moves, &solution);
    assert_eq!(
        mtime(&path),
        m0,
        "heise must load the cache, not regenerate"
    );
}

/// zz has no in-process reload hook (its module is outside this wave's
/// write set), so the load path is proven across a fresh process: this test
/// re-runs itself as a child whose statics are cold — a valid cache must be
/// loaded there without regenerating (rewriting) the blob.
#[test]
fn zz_cache_loads_in_a_fresh_process() {
    // "zz/tables.bin" mirrors the private src/zz.rs TABLES_FILE.
    let path = rubik_solver::tempcache::cache_dir().join("zz/tables.bin");
    if std::env::var_os("ZZ_CACHE_PROBE_CHILD").is_some() {
        let m0 = mtime(&path);
        let stop = AtomicBool::new(false);
        let mut rng = Xorshift::new(21);
        let (cube, scramble_moves) = scramble(&mut rng);
        let deadline = Instant::now() + Duration::from_secs(600);
        let solution = zz::solve(&cube, deadline, &stop).expect("zz solve in the child");
        assert_solves(&cube, &scramble_moves, &solution);
        assert_eq!(
            mtime(&path),
            m0,
            "a fresh process must load zz tables from cache, not regenerate"
        );
        return;
    }
    warm_tables();
    assert!(path.is_file(), "zz cache file must exist after warm");
    let exe = std::env::current_exe().expect("test binary path");
    let out = Command::new(exe)
        .args([
            "--exact",
            "zz_cache_loads_in_a_fresh_process",
            "--nocapture",
        ])
        .env("ZZ_CACHE_PROBE_CHILD", "1")
        .output()
        .expect("spawn child test process");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "child zz cache-load probe must run and pass: {stdout}"
    );
}
