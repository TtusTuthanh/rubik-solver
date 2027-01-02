//! CLI binary — flag- and output-compatible port of the C++ oracle CLI
//! (`src/main.cpp`, the frozen contract; see docs/SPEC.md §9).
//!
//! Stdout shape (machine-parsed by `.scratch/final2/bench.py`, mirrored
//! here): `method:` / `scramble:` / `facelets:` / `solution:` +
//! `  stage: moves` / `total_moves:` / `elapsed_ms:` / `verified:`; a solve
//! error prints `error: <Name>` + `elapsed_ms:` instead of the solution
//! block. Exit codes: 0 verified solve, 1 solve error or unverified
//! solution, 2 usage/input error (message on stderr + help on stdout).
//!
//! Deliberate deltas (details in `.scratch/rust-rewrite/results/16-cli-report.md`):
//! * `--data-dir`/`--tables-dir` (plus env RUBIK_TABLES_DIR/RUBIK_DATA_DIR)
//!   select the runtime-generated tables CACHE root — the crate derives its
//!   tables at startup instead of loading a C++-era external download; a
//!   cold cache costs generation time, never an h=0 fallback.
//! * `--random-depth` walks the 18 face moves with the crate's xorshift64
//!   test RNG (seeded `seed | 1`), not std::mt19937 — C++-identical
//!   scrambles are not required; benches compare like-for-like seeds
//!   through each CLI's own generator. Seeds 0 and 1 alias.
//! * Option values are parsed strictly (std::stoi silently took numeric
//!   prefixes and aborted the process on non-numeric input).

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use rubik_solver::cube::CubeState;
use rubik_solver::error::SolveError;
use rubik_solver::moves::{self, Move, MoveId};
use rubik_solver::refsim;
use rubik_solver::tempcache;
use rubik_solver::{cfop, heise, roux, twophase, validation, zb, zz};

#[derive(Clone, Copy)]
enum Method {
    Cfop,
    Roux,
    Zz,
    Heise,
    Twophase,
    Zb,
}

fn parse_method(name: &str) -> Option<Method> {
    match name {
        "cfop" => Some(Method::Cfop),
        "roux" => Some(Method::Roux),
        "zz" => Some(Method::Zz),
        "heise" => Some(Method::Heise),
        "twophase" => Some(Method::Twophase),
        "zb" => Some(Method::Zb),
        _ => None,
    }
}

struct Args {
    method: String,
    scramble: String,
    facelets: String,
    has_random_depth: bool,
    random_depth: i64,
    seed: i64,
    data_dir: String,
    tables_dir: String,
    timeout_ms: i64,
}

impl Default for Args {
    fn default() -> Self {
        Args {
            method: String::new(),
            scramble: String::new(),
            facelets: String::new(),
            has_random_depth: false,
            random_depth: 25,
            seed: 0,
            data_dir: String::new(),
            tables_dir: String::new(),
            timeout_ms: 30000,
        }
    }
}

fn print_help() {
    println!("Usage: rubik-solver --method <cfop|roux|zz|heise|twophase|zb> [--scramble \"R U R' ...\"] [--facelets <54>] [--random-depth N] [--seed N] [--data-dir DIR] [--tables-dir DIR] [--timeout-ms N]");
    println!("Tables-dir discovery (first match wins): --tables-dir / --data-dir / env RUBIK_TABLES_DIR / RUBIK_DATA_DIR > <temp>/rubik-solver cache. Tables are generated at runtime on first use (no external download); a cold cache costs generation time, never an h=0 fallback or Timeout.");
}

fn parse_int(flag: &str, raw: &str) -> Result<i64, String> {
    raw.parse::<i64>()
        .map_err(|_| format!("invalid value for {flag}: '{raw}'"))
}

/// Parses argv. `Ok(None)` = `--help` (help already printed, exit 0);
/// `Err` = usage error (exit 2, help on stdout).
fn parse_args(argv: &[String]) -> Result<Option<Args>, String> {
    let mut args = Args::default();
    let mut err: Option<String> = None;
    let mut i = 0usize;
    while i < argv.len() {
        let flag = argv[i].as_str();
        if flag == "--help" || flag == "-h" {
            print_help();
            return Ok(None);
        }
        // Every other flag takes a value; a missing one records the error
        // and the loop moves on (C++ parse_args keeps parsing).
        let Some(value) = argv.get(i + 1).cloned() else {
            err = Some(format!("missing value for {flag}"));
            i += 1;
            continue;
        };
        i += 1;
        match flag {
            "--method" => args.method = value,
            "--scramble" => args.scramble = value,
            "--facelets" => args.facelets = value,
            "--random-depth" => match parse_int(flag, &value) {
                Ok(n) => {
                    args.random_depth = n;
                    args.has_random_depth = true;
                }
                Err(e) => err = Some(e),
            },
            "--seed" => match parse_int(flag, &value) {
                Ok(n) => args.seed = n,
                Err(e) => err = Some(e),
            },
            "--data-dir" => args.data_dir = value,
            "--tables-dir" => args.tables_dir = value,
            "--timeout-ms" => match parse_int(flag, &value) {
                Ok(n) => args.timeout_ms = n,
                Err(e) => err = Some(e),
            },
            other => return Err(format!("unknown argument: {other}")),
        }
        i += 1; // step past the consumed value
    }
    if args.method.is_empty() {
        return Err("missing --method".to_string());
    }
    if let Some(e) = err {
        return Err(e);
    }
    Ok(Some(args))
}

/// Crate-test RNG convention (twophase/roux test modules): xorshift64,
/// seeded `seed | 1` so seed 0 is valid.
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

fn apply_all(state: &mut CubeState, ms: &[Move]) {
    for m in ms {
        state
            .apply(*m)
            .expect("validated moves keep the state valid");
    }
}

/// Stage name + canonical tokens per stage, plus every solution move
/// concatenated (the verification input; `total_moves` is its length).
type Stages = (Vec<(&'static str, Vec<String>)>, Vec<String>);

fn to_tokens(mvs: &[Move]) -> Vec<String> {
    mvs.iter().map(ToString::to_string).collect()
}

fn solve(
    method: Method,
    state: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Stages, SolveError> {
    match method {
        Method::Cfop => cfop::solve_with_trace(state, deadline, stop).map(|t| {
            let stages = t
                .stages
                .iter()
                .map(|s| (s.name, to_tokens(&s.moves)))
                .collect();
            (stages, to_tokens(&t.moves))
        }),
        Method::Roux => roux::solve_with_trace(state, deadline, stop).map(|t| {
            let stages = t
                .stages
                .iter()
                .map(|s| (s.name, to_tokens(&s.moves)))
                .collect();
            (stages, to_tokens(&t.moves))
        }),
        Method::Zz => zz::solve_with_trace(state, deadline, stop).map(|t| {
            let stages = t
                .stages
                .iter()
                .map(|s| (s.name, to_tokens(&s.moves)))
                .collect();
            (stages, to_tokens(&t.moves))
        }),
        Method::Heise => heise::solve_with_trace(state, deadline, stop).map(|t| {
            let stages = t
                .stages
                .iter()
                .map(|s| (s.name, to_tokens(&s.moves)))
                .collect();
            (stages, to_tokens(&t.moves))
        }),
        // Both phase lines are always printed (the C++ twophase pushes both
        // stages unconditionally, even when empty).
        Method::Twophase => twophase::solve_with_trace(state, deadline, stop).map(|t| {
            let tok = |ids: &[MoveId]| ids.iter().map(ToString::to_string).collect();
            (
                vec![("phase1", tok(&t.phase1)), ("phase2", tok(&t.phase2))],
                tok(&t.moves),
            )
        }),
        Method::Zb => zb::solve_with_trace(state, deadline, stop).map(|t| {
            let stages = t
                .stages
                .iter()
                .map(|s| (s.name, to_tokens(&s.moves)))
                .collect();
            (stages, to_tokens(&t.moves))
        }),
    }
}

fn error_name(e: SolveError) -> &'static str {
    match e {
        SolveError::Unsolvable => "Unsolvable",
        SolveError::Timeout => "Timeout",
        SolveError::InvalidInput => "InvalidInput",
    }
}

/// Independent refsim replay (C++ main.cpp:205-216): from the raw facelets
/// input, or from solved + scramble tokens, the solution must land back on
/// the solved facelet string. Any refsim rejection means `no`.
fn verify_solution(args: &Args, scramble_tokens: &[String], solution: &[String]) -> bool {
    let mut s: [u8; 54] = refsim::SOLVED;
    if !args.facelets.is_empty() {
        if args.facelets.len() != 54 {
            return false;
        }
        s.copy_from_slice(args.facelets.as_bytes());
    } else if !scramble_tokens.is_empty() {
        let toks: Vec<&str> = scramble_tokens.iter().map(String::as_str).collect();
        match refsim::apply_sequence(s, &toks) {
            Ok(v) => s = v,
            Err(_) => return false,
        }
    }
    if !solution.is_empty() {
        let toks: Vec<&str> = solution.iter().map(String::as_str).collect();
        match refsim::apply_sequence(s, &toks) {
            Ok(v) => s = v,
            Err(_) => return false,
        }
    }
    s == refsim::SOLVED
}

fn run(args: Args) {
    let method = match parse_method(&args.method) {
        Some(m) => m,
        None => {
            eprintln!(
                "Error: unknown method '{}' (choose cfop|roux|zz|heise|twophase|zb)",
                args.method
            );
            std::process::exit(2);
        }
    };

    // --tables-dir (or legacy --data-dir) pins the tables cache root; the
    // env vars are the next discovery step; otherwise the crate default
    // (<temp>/rubik-solver) applies.
    if !args.tables_dir.is_empty() {
        tempcache::set_cache_dir(PathBuf::from(&args.tables_dir));
    } else if !args.data_dir.is_empty() {
        tempcache::set_cache_dir(PathBuf::from(&args.data_dir));
    } else if let Ok(dir) =
        std::env::var("RUBIK_TABLES_DIR").or_else(|_| std::env::var("RUBIK_DATA_DIR"))
    {
        if !dir.is_empty() {
            tempcache::set_cache_dir(PathBuf::from(dir));
        }
    }

    // Starting state: facelets > scramble > random > solved (C++ order).
    let mut scramble_tokens: Vec<String> = Vec::new();
    let mut state = CubeState::SOLVED;
    let scramble_display = if !args.facelets.is_empty() {
        match validation::parse_facelets(&args.facelets) {
            Ok(s) => state = s,
            Err(e) => {
                eprintln!("Error: invalid facelets: {e}");
                std::process::exit(2);
            }
        }
        "(facelets input)".to_string()
    } else {
        if !args.scramble.is_empty() {
            match moves::parse_moves(&args.scramble) {
                Ok(ms) => {
                    for m in &ms {
                        scramble_tokens.push(m.to_string());
                    }
                    apply_all(&mut state, &ms);
                }
                Err(e) => {
                    eprintln!("Error: invalid scramble: {e}");
                    std::process::exit(2);
                }
            }
        } else if args.has_random_depth {
            let ids = moves::all_face_moves();
            let mut rng = Xorshift::new(args.seed as u64);
            let mut ms = Vec::new();
            for _ in 0..args.random_depth.max(0) {
                ms.push(Move::from(ids[(rng.next() % 18) as usize]));
            }
            for m in &ms {
                scramble_tokens.push(m.to_string());
            }
            apply_all(&mut state, &ms);
        }
        if scramble_tokens.is_empty() {
            "(solved)".to_string()
        } else {
            scramble_tokens.join(" ")
        }
    };

    println!("method: {}", args.method);
    println!("scramble: {scramble_display}");
    println!("facelets: {}", state.to_facelets());

    let stop = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_millis(args.timeout_ms.max(0) as u64);
    let t0 = Instant::now();
    let outcome = solve(method, &state, deadline, &stop);
    let ms = t0.elapsed().as_millis();

    let (stages, all_moves) = match outcome {
        Ok(out) => out,
        Err(e) => {
            println!("error: {}", error_name(e));
            println!("elapsed_ms: {ms}");
            std::process::exit(1);
        }
    };
    println!("solution:");
    for (name, toks) in &stages {
        println!("  {name}: {}", toks.join(" "));
    }
    println!("total_moves: {}", all_moves.len());
    println!("elapsed_ms: {ms}");
    let verified = verify_solution(&args, &scramble_tokens, &all_moves);
    println!("verified: {}", if verified { "yes" } else { "no" });
    if verified {
        std::process::exit(0);
    }
    std::process::exit(1);
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&argv) {
        Ok(None) => {}
        Ok(Some(args)) => run(args),
        Err(e) => {
            eprintln!("Error: {e}");
            print_help();
            std::process::exit(2);
        }
    }
}
