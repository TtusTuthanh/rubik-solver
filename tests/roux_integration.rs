//! End-to-end Roux checks: seeded depth-20 scrambles with independent
//! refsim replay, the stage-contract re-verification, the original seed-11
//! facelets repro, and the CMLL-tail regression.

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use rubik_solver::cube::CubeState;
use rubik_solver::error::SolveError;
use rubik_solver::moves::{format_moves, Move, MoveId};
use rubik_solver::roux;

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

fn stage_ms(trace: &roux::SolveTrace, name: &str) -> u32 {
    trace
        .stages
        .iter()
        .find(|s| s.name == name)
        .map(|s| s.ms)
        .unwrap_or(0)
}

/// Build the tables up front so per-seed deadlines measure search only.
fn warm_tables() {
    let stop = AtomicBool::new(false);
    let mut rng = Xorshift::new(999);
    let (cube, _) = scramble(&mut rng);
    roux::solve(&cube, Instant::now() + Duration::from_secs(600), &stop).expect("warmup solve");
}

/// The R-3 contract: 50 distinct depth-20 scrambles, the original CLI's 5 s
/// budget each, every solution verified by core replay AND independent
/// refsim replay, plus test-side re-verification of every stage predicate.
/// Release-gated: the 5 s budget is a release-profile contract (the original
/// baseline was measured the same way; debug builds are ~20x slower, which
/// is why this crate's other integration tests use 120 s budgets).
#[test]
#[cfg_attr(debug_assertions, ignore)]
fn solves_50_seeded_depth20_scrambles() {
    warm_tables();
    let mut solved = 0usize;
    let mut timed_out: Vec<u64> = Vec::new();
    let mut per_stage: Vec<[u32; 4]> = Vec::new();
    for seed in 1u64..=50 {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let (cube, scramble_moves) = scramble(&mut rng);
        let stop = AtomicBool::new(false);
        let t0 = Instant::now();
        let result = roux::solve_with_trace(&cube, Instant::now() + Duration::from_secs(5), &stop);
        match result {
            Ok(trace) => {
                assert_solves(&cube, &scramble_moves, &trace.moves);
                // Test-side layer 1: each stage's moves land on its predicate.
                let mut s = cube;
                for stage in &trace.stages {
                    for m in &stage.moves {
                        s.apply(*m).expect("stage move");
                    }
                    let ok = match stage.name {
                        "first_block" => roux::is_first_block_solved(&s),
                        "second_block" => roux::is_second_block_solved(&s),
                        "cmll" => roux::is_cmll_solved(&s),
                        _ => roux::is_lse_solved(&s),
                    };
                    assert!(ok, "seed {seed}: stage {} predicate failed", stage.name);
                }
                solved += 1;
                per_stage.push([
                    stage_ms(&trace, "first_block"),
                    stage_ms(&trace, "second_block"),
                    stage_ms(&trace, "cmll"),
                    stage_ms(&trace, "lse"),
                ]);
            }
            Err(SolveError::Timeout) => timed_out.push(seed),
            Err(e) => panic!("seed {seed}: unexpected error {e}"),
        }
        let _ = t0;
    }
    // Distribution summary (p50/p95/max per stage).
    let mut cols: [Vec<u32>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for row in &per_stage {
        for (c, &v) in row.iter().enumerate() {
            cols[c].push(v);
        }
    }
    let names = ["first_block", "second_block", "cmll", "lse"];
    for (name, col) in names.iter().zip(cols.iter()) {
        let mut v = col.clone();
        v.sort_unstable();
        let (p50, p95, max) = (v[v.len() / 2], v[(v.len() * 95) / 100], v[v.len() - 1]);
        println!("{name}: p50 {p50} ms, p95 {p95} ms, max {max} ms");
    }
    println!("solved {solved}/50, timeouts {timed_out:?}");
    assert!(solved >= 49, "expected >= 49/50 solved, got {solved}");
}

/// R-2 regression: seed 4 timed out at this budget on the pre-fix original
/// solver and on the pre-fix port (all inside the CMLL stage). Release-only
/// for the same reason as the 50-seed suite.
#[test]
#[cfg_attr(debug_assertions, ignore)]
fn cmll_tail_regression_seed4_solves_quickly() {
    warm_tables();
    let mut rng = Xorshift::new(4 * 977 + 13);
    let (cube, scramble_moves) = scramble(&mut rng);
    let stop = AtomicBool::new(false);
    let t0 = Instant::now();
    let trace = roux::solve_with_trace(&cube, Instant::now() + Duration::from_secs(5), &stop)
        .unwrap_or_else(|e| panic!("seed 4 must solve within the CLI budget: {e}"));
    let total = t0.elapsed().as_millis() as u32;
    assert_solves(&cube, &scramble_moves, &trace.moves);
    assert!(
        stage_ms(&trace, "cmll") < 1500,
        "CMLL stage took {} ms (tail defect)",
        stage_ms(&trace, "cmll")
    );
    assert!(total < 3000, "total solve took {total} ms");
}

/// R-2 regression for the second pre-fix timeout seed.
#[test]
#[cfg_attr(debug_assertions, ignore)]
fn cmll_tail_regression_seed33_solves_quickly() {
    warm_tables();
    let mut rng = Xorshift::new(33 * 977 + 13);
    let (cube, _) = scramble(&mut rng);
    let stop = AtomicBool::new(false);
    let trace = roux::solve_with_trace(&cube, Instant::now() + Duration::from_secs(5), &stop)
        .unwrap_or_else(|e| panic!("seed 33 must solve within the CLI budget: {e}"));
    assert!(
        stage_ms(&trace, "cmll") < 1500,
        "CMLL stage took {} ms (tail defect)",
        stage_ms(&trace, "cmll")
    );
}

/// The original CLI's documented failing case (04-baseline.md: roux seed 11,
/// depth 20) supplied through the facelets path — deterministic repro of
/// the original 5 s timeout, which must now solve. Release-only (5 s budget).
#[test]
#[cfg_attr(debug_assertions, ignore)]
fn baseline_seed11_facelets_repro_solves() {
    warm_tables();
    let facelets = "RFLDUDDBULRFURDLDBFLBFFFFUDUBFRDBLLRULRRLRBBRULBFBUDUD";
    let cube = rubik_solver::validation::parse_facelets(facelets)
        .expect("the documented repro facelets must parse");
    let stop = AtomicBool::new(false);
    let trace = roux::solve_with_trace(&cube, Instant::now() + Duration::from_secs(5), &stop)
        .unwrap_or_else(|e| panic!("baseline seed-11 repro must solve: {e}"));
    let mut s = cube;
    for m in &trace.moves {
        s.apply(*m).expect("solution move");
    }
    assert!(s.is_solved());
    assert!(
        stage_ms(&trace, "cmll") < 1500,
        "CMLL stage took {} ms",
        stage_ms(&trace, "cmll")
    );
}

#[test]
fn expired_deadline_is_timeout() {
    warm_tables();
    let mut rng = Xorshift::new(7);
    let (cube, _) = scramble(&mut rng);
    let stop = AtomicBool::new(false);
    assert_eq!(
        roux::solve(&cube, Instant::now(), &stop),
        Err(SolveError::Timeout)
    );
    // Invalid states are unconstructable through the public API (fields are
    // crate-internal and every constructor validates); the InvalidInput
    // path is covered by the in-crate unit tests.
    assert!(roux::solve(&CubeState::SOLVED, Instant::now(), &stop)
        .expect("solved cube is trivial")
        .is_empty());
}

/// LSE solutions may only contain M/M'/M2/U/U'/U2 (documented move-set
/// contract; also proves solutions carry native M tokens).
#[test]
fn lse_stage_tokens_stay_within_the_m_u_set() {
    warm_tables();
    let allowed = ["M", "M'", "M2", "U", "U'", "U2"];
    for seed in [21u64, 22, 23] {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let (cube, _) = scramble(&mut rng);
        let stop = AtomicBool::new(false);
        let trace = roux::solve_with_trace(&cube, Instant::now() + Duration::from_secs(120), &stop)
            .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let lse = trace
            .stages
            .iter()
            .find(|s| s.name == "lse")
            .expect("lse stage present");
        for m in &lse.moves {
            assert!(
                allowed.contains(&&*m.to_string()),
                "lse token {} outside the M/U set",
                format_moves(std::slice::from_ref(m))
            );
        }
    }
}
