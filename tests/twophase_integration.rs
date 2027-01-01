//! End-to-end twophase checks: seeded scrambles, the G1 phase boundary,
//! deadline handling, and the runtime table cache (load / corrupt /
//! regenerate under the system temp directory).

use std::fs;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rubik_solver::cube::CubeState;
use rubik_solver::error::SolveError;
use rubik_solver::moves::MoveId;
use rubik_solver::twophase;

/// Cache-touching tests share one cache directory — serialize them so the
/// corruption test cannot race the solve tests.
static CACHE_LOCK: Mutex<()> = Mutex::new(());

/// Seeded xorshift64 RNG (same pattern as integration_core).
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

fn scrambled(rng: &mut Xorshift, len: usize) -> CubeState {
    let mut s = CubeState::SOLVED;
    for _ in 0..len {
        let id = MoveId::new((rng.next() % 18) as u8).expect("id");
        s.apply(id).expect("random walks keep states valid");
    }
    s
}

fn solve_ok(cube: &CubeState, secs: u64) -> Vec<MoveId> {
    let stop = AtomicBool::new(false);
    twophase::solve(cube, Instant::now() + Duration::from_secs(secs), &stop)
        .unwrap_or_else(|e| panic!("solve failed: {e}"))
}

fn assert_solves(cube: &CubeState, solution: &[MoveId]) {
    let mut s = *cube;
    for &m in solution {
        s.apply(m).expect("solution moves are valid");
    }
    assert!(s.is_solved(), "solution must restore the solved state");
}

#[test]
fn solves_20_seeded_scrambles() {
    let _guard = CACHE_LOCK.lock().expect("lock");
    let mut stats: Vec<(usize, u128)> = Vec::new();
    for seed in 1u64..=20 {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let len = 20 + (seed % 3) as usize; // 20..=22 scramble moves
        let cube = scrambled(&mut rng, len);
        let t0 = Instant::now();
        let solution = solve_ok(&cube, 120);
        let dt = t0.elapsed().as_millis();
        assert_solves(&cube, &solution);
        stats.push((solution.len(), dt));
    }
    let mut lens: Vec<usize> = stats.iter().map(|s| s.0).collect();
    lens.sort_unstable();
    let total_ms: u128 = stats.iter().map(|s| s.1).sum();
    println!(
        "twophase: 20 scrambles solved; moves min={} median={} max={}; total solve time {total_ms} ms",
        lens[0],
        lens[10],
        lens[19]
    );
    assert_eq!(lens.len(), 20);
    assert!(
        twophase::tables_cached(),
        "tables must be cached after solving"
    );
}

#[test]
fn phase_boundary_reaches_g1_and_phase2_finishes() {
    let _guard = CACHE_LOCK.lock().expect("lock");
    for seed in 1u64..=3 {
        let mut rng = Xorshift::new(seed * 31 + 7);
        let cube = scrambled(&mut rng, 22);
        let stop = AtomicBool::new(false);
        let trace =
            twophase::solve_with_trace(&cube, Instant::now() + Duration::from_secs(120), &stop)
                .unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        let mut s = cube;
        for &m in &trace.phase1 {
            s.apply(m).expect("phase-1 move");
        }
        assert!(
            s.co().iter().all(|&c| c == 0),
            "all corner orientations zero after phase 1"
        );
        assert!(
            s.eo().iter().all(|&e| e == 0),
            "all edge orientations zero after phase 1"
        );
        let mut slice_pos: Vec<usize> = s
            .ep()
            .iter()
            .enumerate()
            .filter(|(_, &e)| e >= 8)
            .map(|(p, _)| p)
            .collect();
        slice_pos.sort_unstable();
        assert_eq!(
            slice_pos,
            vec![8, 9, 10, 11],
            "slice edges in slice positions after phase 1"
        );
        for &m in &trace.phase2 {
            s.apply(m).expect("phase-2 move");
        }
        assert!(s.is_solved(), "phase 2 finishes the solve");
    }
}

#[test]
fn expired_deadline_is_timeout() {
    let _guard = CACHE_LOCK.lock().expect("lock");
    let mut rng = Xorshift::new(3);
    let cube = scrambled(&mut rng, 20);
    let stop = AtomicBool::new(false);
    // Deadline already in the past: the root poll must refuse to search.
    let result = twophase::solve(&cube, Instant::now(), &stop);
    assert_eq!(result, Err(SolveError::Timeout));
}

#[test]
fn cache_load_corrupt_regenerate_flow() {
    let _guard = CACHE_LOCK.lock().expect("lock");
    let mut rng = Xorshift::new(11);
    let cube = scrambled(&mut rng, 18);
    let path = rubik_solver::tempcache::cache_dir().join(twophase::TABLES_FILE);

    // 1. Warm the cache (load or generate in this fresh process).
    assert_solves(&cube, &solve_ok(&cube, 120));
    assert!(twophase::tables_cached(), "cache exists after first solve");

    // 2. A reload with a valid cache takes the LOAD path: the file is
    //    untouched (regeneration would rewrite it).
    let mtime0 = fs::metadata(&path)
        .expect("cache file")
        .modified()
        .expect("mtime");
    twophase::reload_tables();
    assert_solves(&cube, &solve_ok(&cube, 120));
    let mtime1 = fs::metadata(&path)
        .expect("cache file")
        .modified()
        .expect("mtime");
    assert_eq!(
        mtime0, mtime1,
        "valid cache must be loaded, not regenerated"
    );

    // 3. Corruption forces regeneration on the next call.
    fs::write(&path, b"not a table blob").expect("corrupt the cache");
    assert!(!twophase::tables_cached(), "corrupt cache must not load");
    twophase::reload_tables();
    assert_solves(&cube, &solve_ok(&cube, 120));
    assert!(
        twophase::tables_cached(),
        "regeneration re-caches the tables"
    );
}
