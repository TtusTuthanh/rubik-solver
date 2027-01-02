//! End-to-end ZB checks: seeded depth-20 scrambles with independent
//! refsim replay, test-side re-verification of every stage predicate and
//! move-set contract, the exact three-stage name contract
//! (f2l_minus_1 → zbls → zbll), and the table cache round-trip plus
//! regeneration behaviour (same protocol as the cfop/zz/heise suite).

use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant, SystemTime};

use rubik_solver::cube::CubeState;
use rubik_solver::error::SolveError;
use rubik_solver::moves::MoveId;
use rubik_solver::{tempcache, zb};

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
fn scramble(rng: &mut Xorshift) -> (CubeState, Vec<rubik_solver::moves::Move>) {
    let mut s = CubeState::SOLVED;
    let mut moves = Vec::with_capacity(20);
    for _ in 0..20 {
        let id = MoveId::new((rng.next() % 18) as u8).expect("id");
        s.apply(id).expect("walk keeps states valid");
        moves.push(rubik_solver::moves::Move::from(id));
    }
    (s, moves)
}

fn tokens(moves: &[rubik_solver::moves::Move]) -> Vec<String> {
    moves.iter().map(ToString::to_string).collect()
}

/// Verify `scramble + solution == solved` through BOTH the core tables and
/// the independent refsim (layer 3).
fn assert_solves(
    cube: &CubeState,
    scramble_moves: &[rubik_solver::moves::Move],
    solution: &[rubik_solver::moves::Move],
) {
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

/// Build the zb table set up front so per-seed deadlines measure search
/// only.
fn warm_zb_tables() {
    let stop = AtomicBool::new(false);
    let mut rng = Xorshift::new(999);
    let (cube, _) = scramble(&mut rng);
    let deadline = Instant::now() + Duration::from_secs(600);
    zb::solve(&cube, deadline, &stop).expect("zb warmup solve");
}

/// Test-side layer 1: stage names, per-stage core replay through the
/// predicate, move-set contract on the emitted tokens, and the final
/// solved check.
fn assert_zb_stages(cube: &CubeState, trace: &zb::SolveTrace) {
    assert_eq!(
        trace.stages.iter().map(|s| s.name).collect::<Vec<_>>(),
        zb::STAGE_NAMES,
        "stage names must be exactly f2l_minus_1, zbls, zbll in order"
    );
    assert_eq!(
        zb::STAGE_NAMES,
        ["f2l_minus_1", "zbls", "zbll"],
        "the published stage-name contract"
    );
    let mut s = *cube;
    for stage in &trace.stages {
        for m in &stage.moves {
            s.apply(*m).expect("stage move");
            assert!(
                zb::stage_allows(stage.name, m),
                "zb {}: move {m} outside the stage move set",
                stage.name
            );
        }
        let ok = match stage.name {
            "f2l_minus_1" => zb::is_f2l_minus_1_solved(&s),
            "zbls" => zb::is_zbls_solved(&s),
            _ => zb::is_zbll_solved(&s),
        };
        assert!(ok, "zb stage {} predicate failed", stage.name);
    }
    assert!(s.is_solved(), "the last stage must land on the solved cube");
}

/// The zbll stage solves twisted AND permuted LL states in one contiguous
/// stage (F-05): each input is F2L solved with EO intact (the ZBLL
/// precondition), the first two stages come out empty, and the zbll stage
/// alone restores the cube — fully solved, no trailing AUF.
#[test]
fn zbll_solves_twisted_and_permuted_ll_states() {
    warm_zb_tables();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(600);
    // OLL/PLL-shaped state constructors (test inputs only, not solver
    // tables): Sune twists + permutes U corners, the T/U perms permute
    // corners and/or edges, and combinations mix both.
    let ll_algs = [
        "R U R' U R U2 R'",                                                // Sune
        "R U R' U' R' F R2 U' R' U' R U R' F'",                            // T perm
        "R U' R U R U R U' R' U' R2",                                      // Ua perm
        "R U R' U R U2 R' R U' R U R U R U' R' U' R2",                     // Sune + Ua
        "R U R' U' R' F R2 U' R' U' R U R' F' R U' R U R U R U' R' U' R2", // T perm + Ua
    ];
    for alg in ll_algs {
        // The constructor alg IS the scramble: it feeds both the core
        // state build and the independent refsim replay below.
        let alg_moves = rubik_solver::moves::parse_moves(alg).expect("LL constructor parses");
        let mut cube = CubeState::SOLVED;
        for m in &alg_moves {
            cube.apply(*m).expect("constructor move");
        }
        assert!(
            zb::is_zbls_solved(&cube),
            "{alg}: F2L solved + EO intact is the ZBLL input contract"
        );
        let trace =
            zb::solve_with_trace(&cube, deadline, &stop).unwrap_or_else(|e| panic!("{alg}: {e}"));
        assert!(
            trace.stages[0].moves.is_empty() && trace.stages[1].moves.is_empty(),
            "{alg}: F2L+EO input must leave f2l_minus_1 and zbls empty"
        );
        assert!(
            !trace.stages[2].moves.is_empty() || cube.is_solved(),
            "{alg}: the zbll stage carries the whole solve"
        );
        assert_zb_stages(&cube, &trace);
        assert_solves(&cube, &alg_moves, &trace.moves);
    }
}

/// ZBLS from an EO-broken F2L state (F-06): the EO-correction part of the
/// stage fixes the flipped U edges while keeping F2L, all inside the one
/// contiguous zbls stage.
#[test]
fn zbls_fixes_eo_broken_inputs() {
    warm_zb_tables();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(600);
    // The 6-move OLL alg from the solved cube leaves F2L solved with two U
    // edges flipped — an EO-broken ZBLL input. The alg IS the scramble for
    // the refsim replay below.
    let alg_moves = rubik_solver::moves::parse_moves("F R U R' U' F'").expect("parses");
    let mut cube = CubeState::SOLVED;
    for m in &alg_moves {
        cube.apply(*m).expect("constructor move");
    }
    assert!(zb::is_f2l_minus_1_solved(&cube), "F2L-1 trivially holds");
    assert!(!zb::is_zbls_solved(&cube), "U-edge EO must be broken here");
    let trace = zb::solve_with_trace(&cube, deadline, &stop).unwrap_or_else(|e| panic!("{e}"));
    assert!(
        trace.stages[0].moves.is_empty(),
        "F2L-1 input: f2l_minus_1 stage empty"
    );
    assert!(
        !trace.stages[1].moves.is_empty(),
        "the zbls stage carries the EO fix"
    );
    assert_zb_stages(&cube, &trace);
    assert_solves(&cube, &alg_moves, &trace.moves);
}

/// Full stage-contract verification (core replay + predicate + move set
/// per stage + refsim on the whole solution) over a few seeds with a
/// debug-friendly budget.
#[test]
fn solves_and_verifies_stage_contracts() {
    warm_zb_tables();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(600);
    for seed in [1u64, 4, 5] {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let (cube, scramble_moves) = scramble(&mut rng);
        let trace = zb::solve_with_trace(&cube, deadline, &stop)
            .unwrap_or_else(|e| panic!("zb seed {seed}: {e}"));
        assert_eq!(trace.stages.len(), 3, "zb has three stages");
        assert_eq!(
            trace.moves.len(),
            trace.stages.iter().map(|s| s.moves.len()).sum::<usize>(),
            "total_moves must equal the concatenated stage moves"
        );
        assert_solves(&cube, &scramble_moves, &trace.moves);
        assert_zb_stages(&cube, &trace);
    }
}

/// Move-set contract on the emitted tokens: face moves only in every
/// stage (no slices, no rotations), unknown stage names rejected.
#[test]
fn stage_token_contracts_hold() {
    warm_zb_tables();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(600);
    let mut rng = Xorshift::new(2 * 977 + 13);
    let (cube, _) = scramble(&mut rng);
    let trace = zb::solve_with_trace(&cube, deadline, &stop).unwrap_or_else(|e| panic!("zb: {e}"));
    for stage in &trace.stages {
        for m in &stage.moves {
            assert!(
                zb::stage_allows(stage.name, m),
                "{} token {m} outside the face-move set",
                stage.name
            );
        }
    }
    let slice = rubik_solver::moves::Move::parse_token("M").expect("M");
    for name in zb::STAGE_NAMES {
        assert!(!zb::stage_allows(name, &slice), "no slice moves in {name}");
        assert!(!zb::stage_allows("nope", &slice), "unknown stage rejected");
    }
}

#[test]
fn solved_cube_solves_to_empty_and_bad_frames_are_rejected() {
    warm_zb_tables();
    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(30);
    let sol = zb::solve(&CubeState::SOLVED, deadline, &stop).expect("solved cube is trivial");
    assert!(sol.is_empty());
    // Rotated centre frame: valid cube, unsolvable by face moves.
    let rotated = CubeState::try_new(
        [0, 1, 2, 3, 4, 5, 6, 7],
        [0; 8],
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        [0; 12],
        [1, 2, 0, 3, 4, 5],
    )
    .expect("even centre permutation is a valid state");
    assert_eq!(
        zb::solve(&rotated, deadline, &stop),
        Err(SolveError::InvalidInput)
    );
}

#[test]
fn expired_deadline_is_timeout() {
    warm_zb_tables();
    let mut rng = Xorshift::new(7);
    let (cube, _) = scramble(&mut rng);
    let stop = AtomicBool::new(false);
    let deadline = Instant::now();
    assert_eq!(zb::solve(&cube, deadline, &stop), Err(SolveError::Timeout));
}

/// The zb cache blob satisfies the load gate after a warm solve, a reload
/// must LOAD it (mtime unchanged), and a deleted blob must regenerate
/// gracefully on the next solve (never a hard error).
#[test]
fn cache_round_trip_and_regeneration() {
    warm_zb_tables();
    assert!(
        zb::tables_cached(),
        "zb cache blob must satisfy the load gate after warm"
    );
    let path = tempcache::cache_dir().join(zb::TABLES_FILE);
    let m0 = mtime(&path);
    let stop = AtomicBool::new(false);
    let mut rng = Xorshift::new(21);
    let (cube, scramble_moves) = scramble(&mut rng);
    let deadline = Instant::now() + Duration::from_secs(600);

    zb::reload_tables();
    let solution = zb::solve(&cube, deadline, &stop).expect("zb solve after reload");
    assert_solves(&cube, &scramble_moves, &solution);
    assert_eq!(mtime(&path), m0, "zb must load the cache, not regenerate");

    // Regeneration after the blob disappears.
    fs::remove_file(&path).expect("remove the zb blob");
    assert!(!zb::tables_cached(), "missing blob is a cache miss");
    zb::reload_tables();
    let solution = zb::solve(&cube, deadline, &stop).expect("zb solve regenerates");
    assert_solves(&cube, &scramble_moves, &solution);
    assert!(path.is_file(), "regeneration must rewrite the blob");
    assert!(zb::tables_cached(), "regenerated blob satisfies the gate");

    // An incomplete macro closure: a decode-VALID blob whose macro list was
    // wiped (magic, length and goal-distance structure intact, so the load
    // gate still passes) must decode as a failure — the rebuilt closure no
    // longer covers the LL group — and regenerate on the next solve instead
    // of silently installing an incomplete fallback table.
    let mut blob = fs::read(&path).expect("zb blob readable");
    for b in &mut blob[zb::MACRO_SECTION_START..] {
        *b = 0;
    }
    fs::write(&path, &blob).expect("write the wiped-macro blob");
    assert!(
        zb::tables_cached(),
        "wiped-macro blob still passes the load gate"
    );
    zb::reload_tables();
    let solution = zb::solve(&cube, deadline, &stop).expect("zb solve after incomplete closure");
    assert_solves(&cube, &scramble_moves, &solution);
    let after = fs::read(&path).expect("regenerated zb blob readable");
    assert_ne!(blob, after, "the incomplete blob must be regenerated");
    assert!(zb::tables_cached(), "regenerated blob satisfies the gate");
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .expect("cache file exists")
        .modified()
        .expect("mtime readable")
}

/// F-01/F-02 at the CLI level: `--method zb` is accepted, prints the
/// three stage lines with the canonical names, and reports a verified
/// solve.
#[test]
fn cli_accepts_zb_and_prints_stage_lines() {
    warm_zb_tables();
    let out = Command::new(env!("CARGO_BIN_EXE_rubik-solver"))
        .args(["--method", "zb", "--scramble", "R U R' U2 F2 L2 D B'"])
        .output()
        .expect("CLI runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "exit 0 on a verified solve: {stdout}");
    assert!(stdout.contains("method: zb"), "method echoed: {stdout}");
    for line in [
        "f2l_minus_1:",
        "zbls:",
        "zbll:",
        "total_moves:",
        "verified: yes",
    ] {
        assert!(
            stdout.contains(line),
            "expected {line:?} in CLI output: {stdout}"
        );
    }
}

/// S-ZB (release budget): 30 distinct depth-20 scrambles, the CLI-default
/// 30 s deadline each, every solution verified by core replay AND refsim
/// replay AND test-side stage checks. Bar: 30/30. Reports the zbll hybrid
/// path distribution (IDA* box vs generated macro-table fallback) and
/// per-stage move-count stats (avg/p50/max) — never exact zbll strings
/// (the fallback is timing-dependent).
#[test]
#[cfg_attr(debug_assertions, ignore)]
fn zb_solves_30_seeded_depth20_scrambles() {
    warm_zb_tables();
    let names = ["f2l_minus_1", "zbls", "zbll"];
    let mut solved = 0usize;
    let mut timed_out: Vec<u64> = Vec::new();
    let mut move_cols: [Vec<usize>; 3] = Default::default();
    let mut ms_cols: [Vec<u32>; 3] = Default::default();
    let mut totals: Vec<usize> = Vec::new();
    let mut ida_paths = 0usize;
    let mut macro_paths = 0usize;
    for seed in 1u64..=30 {
        let mut rng = Xorshift::new(seed * 977 + 13);
        let (cube, scramble_moves) = scramble(&mut rng);
        let stop = AtomicBool::new(false);
        match zb::solve_with_trace(&cube, Instant::now() + Duration::from_secs(30), &stop) {
            Ok(trace) => {
                assert_solves(&cube, &scramble_moves, &trace.moves);
                assert_zb_stages(&cube, &trace);
                solved += 1;
                totals.push(trace.moves.len());
                match trace.zbll_path {
                    zb::ZbllPath::Ida => ida_paths += 1,
                    zb::ZbllPath::MacroFallback => macro_paths += 1,
                    zb::ZbllPath::NotRun => {}
                }
                for ((mc, sc), stage) in move_cols
                    .iter_mut()
                    .zip(ms_cols.iter_mut())
                    .zip(trace.stages.iter())
                {
                    mc.push(stage.moves.len());
                    sc.push(stage.ms);
                }
            }
            Err(SolveError::Timeout) => timed_out.push(seed),
            Err(e) => panic!("seed {seed}: unexpected error {e}"),
        }
    }
    for ((name, moves), ms) in names.iter().zip(move_cols.iter()).zip(ms_cols.iter()) {
        let mut sorted = moves.clone();
        sorted.sort_unstable();
        let avg = moves.iter().sum::<usize>() as f64 / moves.len().max(1) as f64;
        println!(
            "{name}: avg {avg:.1} moves, p50 {} max {} moves; p50 {} ms, max {} ms",
            sorted.get(sorted.len() / 2).copied().unwrap_or(0),
            sorted.last().copied().unwrap_or(0),
            ms[ms.len() / 2],
            ms[ms.len() - 1]
        );
    }
    println!("zbll path: ida {ida_paths}, macro_fallback {macro_paths}");
    totals.sort_unstable();
    println!(
        "zb solved {solved}/30, timeouts {timed_out:?}, total_moves min {} median {} max {}",
        totals.first().copied().unwrap_or(0),
        totals.get(totals.len() / 2).copied().unwrap_or(0),
        totals.last().copied().unwrap_or(0),
    );
    assert_eq!(solved, 30, "zb must solve every seeded scramble");
}
