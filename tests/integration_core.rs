//! Cross-checks of the derived core against the independent `refsim`
//! oracle, random-walk property tests (seeded xorshift RNG) and the
//! acceptance checks for the core engine.

use rubik_solver::cube::CubeState;
use rubik_solver::error::{FaceletError, InvalidStateError, ParseMoveError};
use rubik_solver::moves::{all_face_moves, format_moves, parse_moves, Move, MoveId};
use rubik_solver::refsim;
use rubik_solver::validation::parse_facelets;

/// Seeded xorshift64 RNG (deterministic; nonzero state guaranteed).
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

fn apply_ids(start: CubeState, ids: &[MoveId]) -> CubeState {
    let mut s = start;
    for &id in ids {
        s.apply(id).unwrap();
    }
    s
}

fn apply_tokens(start: CubeState, tokens: &[&str]) -> CubeState {
    let mut s = start;
    for t in tokens {
        s.apply(Move::parse_token(t).unwrap()).unwrap();
    }
    s
}

fn core_facelets(tokens: &[&str]) -> String {
    apply_tokens(CubeState::SOLVED, tokens).to_facelets()
}

fn ref_facelets(tokens: &[&str]) -> Vec<u8> {
    refsim::apply_sequence(refsim::SOLVED, tokens)
        .expect("refsim tokens are valid")
        .to_vec()
}

const ALL_TOKENS: [&str; 36] = [
    "U", "U'", "U2", "R", "R'", "R2", "F", "F'", "F2", "D", "D'", "D2", "L", "L'", "L2", "B", "B'",
    "B2", "M", "M'", "M2", "E", "E'", "E2", "S", "S'", "S2", "x", "x'", "x2", "y", "y'", "y2", "z",
    "z'", "z2",
];

#[test]
fn core_agrees_with_refsim_on_every_single_token() {
    for t in ALL_TOKENS {
        let core = core_facelets(&[t]);
        let rf = ref_facelets(&[t]);
        assert_eq!(core.as_bytes(), &rf[..], "token {t}");
    }
}

#[test]
fn core_agrees_with_refsim_on_scrambles() {
    let scrambles = [
        "R U R' U'",
        "F2 D' L B2 U R",
        "M E S x y z",
        "R2 U2 F2 D2 L2 B2",
        "U R' F' D2 L B U2 R",
        "R U R' F2 D L' B2",
    ];
    for scr in scrambles {
        let tokens: Vec<&str> = scr.split_whitespace().collect();
        let core = core_facelets(&tokens);
        let rf = ref_facelets(&tokens);
        assert_eq!(core.as_bytes(), &rf[..], "scramble {scr}");
    }
}

#[test]
fn random_walks_match_refsim() {
    for seed in 1u64..=5 {
        let mut rng = Xorshift::new(seed * 31 + 5);
        let tokens: Vec<String> = (0..20)
            .map(|_| ALL_TOKENS[(rng.next() % 36) as usize].to_string())
            .collect();
        let refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
        let core = core_facelets(&refs);
        let rf = ref_facelets(&refs);
        assert_eq!(core.as_bytes(), &rf[..], "random walk seed {seed}");
    }
}

#[test]
fn sexy_move_matches_refsim_and_undoes() {
    let tokens = ["R", "U", "R'", "U'"];
    let s = apply_tokens(CubeState::SOLVED, &tokens);
    assert_ne!(s, CubeState::SOLVED);
    assert_eq!(
        s.to_facelets().as_bytes(),
        &ref_facelets(&tokens)[..],
        "sexy move equivalence vs refsim"
    );
    let inv = refsim::inverse_sequence(&tokens);
    let inv: Vec<&str> = inv.iter().map(String::as_str).collect();
    assert_eq!(
        apply_tokens(s, &inv),
        CubeState::SOLVED,
        "sexy move then inverse restores solved"
    );
}

#[test]
fn every_token_is_period_four() {
    for t in ALL_TOKENS {
        let m = Move::parse_token(t).unwrap();
        let mut s = CubeState::SOLVED;
        for _ in 0..4 {
            s.apply(m).unwrap();
        }
        assert_eq!(s, CubeState::SOLVED, "{t}^4 != identity");
    }
}

#[test]
fn move_ids_are_period_four_and_inverse_roundtrips() {
    for id in all_face_moves() {
        let mut s = CubeState::SOLVED;
        for _ in 0..4 {
            s.apply(id).unwrap();
        }
        assert_eq!(s, CubeState::SOLVED, "MoveId {} ^4", id);
        let mut t = CubeState::SOLVED;
        t.apply(id).unwrap();
        t.apply(id.inverse()).unwrap();
        assert_eq!(t, CubeState::SOLVED, "MoveId {} then inverse", id);
    }
}

#[test]
fn parser_accepts_canonical_tokens() {
    let parsed = parse_moves("R U R' U2 M E S x y z").unwrap();
    assert_eq!(parsed.len(), 10);
    assert_eq!(format_moves(&parsed), "R U R' U2 M E S x y z");
    assert!(
        parse_moves("").unwrap().is_empty(),
        "empty input parses to zero moves"
    );
}

#[test]
fn parser_rejects_bad_tokens() {
    for bad in ["R3", "u", "Uw", "U-1", "RR", "Q", "2U"] {
        assert!(
            matches!(parse_moves(bad), Err(ParseMoveError { .. })),
            "token {bad}"
        );
    }
    // An empty token cannot arise from whitespace splitting; the single
    // token parser still rejects it.
    assert!(Move::parse_token("").is_err());
}

#[test]
fn move_id_random_walks_hold_invariants_and_roundtrip() {
    for seed in 1u64..=10 {
        let mut rng = Xorshift::new(seed);
        let mut s = CubeState::SOLVED;
        for step in 0..200 {
            let prev = s;
            let id = MoveId::new((rng.next() % 18) as u8).unwrap();
            s.apply(id).unwrap(); // apply itself validates
            s.validate().unwrap();
            // Face moves keep the identity frame, so the facelet string
            // must parse back to exactly this state.
            let f = s.to_facelets();
            let parsed = parse_facelets(&f)
                .unwrap_or_else(|e| panic!("seed {seed} step {step}: parse failed: {e}"));
            assert_eq!(parsed, s, "facelet roundtrip seed {seed} step {step}");
            let mut back = s;
            back.apply(id.inverse()).unwrap();
            assert_eq!(
                back, prev,
                "inverse of step {step} (seed {seed}) restores previous state"
            );
        }
    }
}

#[test]
fn compose_order_matches_sequence_application() {
    // Pinned composition order: compose(first, second) applies first, THEN
    // second — verified against sequence application for random splits.
    for seed in 1u64..=10 {
        let mut rng = Xorshift::new(seed * 7 + 1);
        let seq: Vec<MoveId> = (0..12)
            .map(|_| MoveId::new((rng.next() % 18) as u8).unwrap())
            .collect();
        let full = apply_ids(CubeState::SOLVED, &seq);
        for split in 1..12 {
            let a = apply_ids(CubeState::SOLVED, &seq[..split]);
            let b = apply_ids(CubeState::SOLVED, &seq[split..]);
            assert_eq!(
                CubeState::compose(&a, &b).unwrap(),
                full,
                "compose(prefix, suffix) must equal prefix-then-suffix (seed {seed}, split {split})"
            );
        }
    }
    // Explicit pin from the original suite.
    let r = apply_tokens(CubeState::SOLVED, &["R"]);
    let u = apply_tokens(CubeState::SOLVED, &["U"]);
    assert_eq!(
        CubeState::compose(&r, &u).unwrap(),
        apply_tokens(CubeState::SOLVED, &["R", "U"]),
        "compose(r, u) == state after R U"
    );
    assert_ne!(
        CubeState::compose(&r, &u).unwrap(),
        apply_tokens(CubeState::SOLVED, &["U", "R"]),
        "compose order is first-then-second, not second-then-first"
    );
}

#[test]
fn slice_and_rotation_flip_behaviour() {
    let mut s = CubeState::SOLVED;
    s.apply(Move::parse_token("M").unwrap()).unwrap();
    assert_eq!(
        s.eo(),
        &[0, 1, 0, 1, 0, 1, 0, 1, 0, 0, 0, 0],
        "M flips exactly UF,UB,DF,DB"
    );
    assert_eq!(
        s.ep(),
        &[0, 3, 2, 7, 4, 1, 6, 5, 8, 9, 10, 11],
        "M edge cycle UF<-UB, UB<-DB, DB<-DF, DF<-UF"
    );

    let mut s = CubeState::SOLVED;
    s.apply(Move::parse_token("E").unwrap()).unwrap();
    assert_eq!(
        s.eo(),
        &[0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1],
        "E flips exactly FR,FL,BL,BR"
    );

    let mut s = CubeState::SOLVED;
    s.apply(Move::parse_token("S").unwrap()).unwrap();
    assert_eq!(
        s.eo(),
        &[1, 0, 1, 0, 1, 0, 1, 0, 0, 0, 0, 0],
        "S flips exactly UR,UL,DR,DL"
    );
}

#[test]
fn rotated_frames_rejected_by_parse() {
    for t in ["M", "x", "y", "z", "M E S"] {
        let tokens: Vec<&str> = t.split_whitespace().collect();
        let f = core_facelets(&tokens);
        assert!(
            matches!(
                parse_facelets(&f),
                Err(FaceletError::State(InvalidStateError::Frame(_)))
            ),
            "{t} produces a non-identity frame and must be rejected"
        );
    }
}
