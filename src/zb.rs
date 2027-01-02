//! ZB solver: F2L-1 → ZBLS → ZBLL.
//!
//! Independent per-stage IDA* implementation of the Zborowski–Bruchem
//! method over the same frozen core as the other face-move solvers
//! (`crate::cfop` is the structural template; the module shares only the
//! private `staged`/`pdb`/`search` machinery, never another solver's
//! internals). No algorithm case databases and no imported or invented
//! algorithm lists: every stage is a plain search with admissible
//! pattern-database heuristics built over its own move set.
//!
//! ## Stage contracts
//!
//! * `f2l_minus_1` — cross (DR/DF/DL/DB) plus F2L pairs 0..2 (FR, FL, BL)
//!   solved; the canonical last pair (pair 3 = DRB + BR) and the whole U
//!   layer stay free. Internally the CFOP-style cumulative sub-searches
//!   (cross, then pairs 0, 1, 2) are concatenated into the one reported
//!   stage.
//! * `zbls` — from the F2L-1 state to F2L solved AND all four U edges
//!   oriented (the ZBLL precondition). Internally two sub-searches: the
//!   last-pair insertion (CFOP f2l_4 shape, all 18 moves) then the EO
//!   correction (the 15 non-D moves, like OLL). The concatenated moves
//!   form the one reported stage.
//! * `zbll` — HYBRID (user gate decision): a time-boxed one-phase IDA*
//!   search from the F2L+EO state to the solved cube (full identity, no
//!   trailing AUF) over all 18 moves — heuristic = MAX of three
//!   18-move-metric PDBs: U-corner position+orientation, U-edge
//!   permutation, and the edge-orientation projection — falling back to
//!   the generated macro table when the box expires (see the hybrid
//!   section below).
//!
//! ## Verification
//!
//! Same three-layer invariant as cfop/zz: every stage (and sub-search)
//! is re-applied through the core move tables and checked against its
//! goal, the emitted tokens are checked against the stage move set, the
//! final state must be the solved cube including centres, and the whole
//! solution is replayed once more from the original state.
//!
//! ## The zbll hybrid: generated macro table
//!
//! The one-phase IDA* gets a short wall-time box ([`ZBLL_IDA_BOX_MS`],
//! clamped to the remaining solve deadline — a spent total deadline is
//! `Timeout` per the staged conventions). When the box does not cut the
//! search off, the emitted path is stage-optimal (admissible heuristic,
//! iterative deepening). On box expiry the stage finishes over the
//! GENERATED MACRO TABLE:
//!
//! * A fixed candidate pool of known-shape face-move sequences is written
//!   out in this file (AUF turns, edge-flip OLLs, OCLL shapes, PLL
//!   shapes). Nothing is imported and nothing is trusted: a candidate is
//!   a macro iff applying it to the SOLVED cube through the frozen core
//!   leaves all eight lower cubies (cross + F2L pairs) home and oriented.
//!   U-edge flips are allowed — that is what widens the space from the
//!   7,776 ZBLL states to the full 62,208-state LL group. The composed
//!   U-layer effect is checked against the simulation for every macro.
//! * Kept macros are selected greedily: a candidate stays only if it
//!   grows the BFS frontier. The final table is a clean breadth-first
//!   closure over the kept macros from the solved LL state.
//! * Completeness proof: the closure reaches exactly 62,208 states — the
//!   full LL group with F2L fixed and U-edge flips free, |L| =
//!   (4!·4!/2)·3³·2³ (zb-research §4) — and its EO-zero subset is exactly
//!   the 7,776 ZBLL states. The coverage test asserts both numbers and
//!   solves + core-replays every one of the 7,776 states.
//!
//! The macro path is reconstructed by walking the BFS tree from the
//! current state to the root and concatenating each tree edge's inverse
//! (a macro or its inverse); its length is optimal in MACRO count, not in
//! move count. No optimality is claimed for the stage as a whole: the
//! IDA* path is stage-optimal only when the box did not cut it off, and
//! the macro path is optimal only within the macro decomposition.
//! Expected solution lengths: the IDA* path stays ≤ 20 HTM; the macro
//! path is typically a handful of macros (order 20–100 moves).
//!
//! The fallback is timing-dependent: identical inputs may produce
//! different (both verified) zbll solutions on different machines or
//! under load. Tests therefore assert solve + replay + stage contracts
//! and the [`ZbllPath`] distribution, never exact zbll move strings.
//! The macro list is cache-warmable (`TABLES_TAG` bump) and is
//! re-verified by simulation on every cache load; the BFS table itself
//! rebuilds in memory at tables-init, never inside a solve deadline.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use crate::cube::CubeState;
use crate::error::SolveError;
use crate::moves::{Face, Move, MoveId};
use crate::pdb;
use crate::search::{self, Limits, SearchProblem};
use crate::staged;
use crate::tempcache;

// --- Pattern-space constants (cfop.rs is the template) ---

const CROSS_IDS: [u8; 4] = [4, 5, 6, 7]; // DR, DF, DL, DB
const U_IDS: [u8; 4] = [0, 1, 2, 3];

const EDGE4_BLOCKS: [u32; 6] = [990, 90, 9, 1, 0, 0]; // P(12-d-1, 4-d-1)
const CORNER4_BLOCKS: [u32; 6] = [210, 30, 5, 1, 0, 0]; // P(8-d-1, 4-d-1)
const EDGE4_RANK: u32 = 11_880; // P(12, 4)
const CORNER4_RANK: u32 = 1_680; // P(8, 4)
const EDGE4_ENTRIES: usize = (EDGE4_RANK * 16) as usize; // 190,080
const CORNER4_ENTRIES: usize = (CORNER4_RANK * 81) as usize; // 136,080
const PAIR_ENTRIES: usize = 576; // 24 * 24
const ORI_E_ENTRIES: usize = 2_048; // 2^11
const UEDGE_PERM_ENTRIES: usize = EDGE4_RANK as usize; // 11,880

const fn face_move_ids() -> [u8; 18] {
    let mut ids = [0u8; 18];
    let mut i = 0;
    while i < 18 {
        ids[i] = i as u8;
        i += 1;
    }
    ids
}

const FACE_MOVES: [u8; 18] = face_move_ids();
/// EO-correction move set: the 15 non-D face moves (ids 9..11 = D, D', D2),
/// exactly CFOP's OLL set — the EO fix never needs a D move, and excluding
/// D keeps the F2L-breaking search space smaller.
const NO_D_MOVES: [u8; 15] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 13, 14, 15, 16, 17];

/// ZBLL hybrid: the one-phase IDA* gets this wall-time box, clamped to the
/// remaining solve deadline. 200 ms keeps the common case (shallow LL
/// states) on the stage-optimal search while bounding the worst case; the
/// macro-table walk it falls back to takes microseconds and is NOT boxed.
const ZBLL_IDA_BOX_MS: u64 = 200;

/// LL group order with the eight lower cubies fixed — cross + F2L pairs
/// home and oriented, the U layer free with edge flips allowed:
/// (4!·4!/2)·3³·2³ (zb-research §4, verified). The macro table's
/// completeness proof is |BFS| == this number.
const LL_GROUP_SIZE: usize = 62_208;

/// Fixed-size cache section for the macro list: [`MACRO_SLOTS`] entries
/// of a length byte plus [`MACRO_MAX_LEN`] move ids (zero-padded), so the
/// payload length stays a compile-time constant (the cache load gate is
/// length-exact).
const MACRO_SLOTS: usize = 32;
const MACRO_MAX_LEN: usize = 28;

/// Per-stage depth headroom — the same bound every other face-move stage
/// runs with (the longest ZBLL optima stay below it; exhaustion maps to
/// Timeout via the capped probe).
const STAGE_MAX_DEPTH: u8 = 20;

// --- Stage predicates (public: the test-side verification contract) ---

/// Cross: the four D edges (DR, DF, DL, DB) home and oriented.
pub fn is_cross_solved(s: &CubeState) -> bool {
    s.ep[4..8] == CROSS_IDS && s.eo[4..8] == [0; 4]
}

/// F2L pair `pair` (0..4 = FR, FL, BL, BR): corner 4+pair and edge 8+pair
/// home and oriented.
pub fn is_f2l_pair_solved(s: &CubeState, pair: usize) -> bool {
    let c = 4 + pair;
    let e = 8 + pair;
    s.cp[c] == c as u8 && s.co[c] == 0 && s.ep[e] == e as u8 && s.eo[e] == 0
}

/// Cross plus all four F2L pairs.
pub fn is_f2l_solved(s: &CubeState) -> bool {
    is_cross_solved(s) && (0..4).all(|i| is_f2l_pair_solved(s, i))
}

/// The f2l_minus_1 stage goal: cross plus F2L pairs 0..2 solved; the
/// canonical last pair (DRB + BR) and the U layer stay free.
pub fn is_f2l_minus_1_solved(s: &CubeState) -> bool {
    is_cross_solved(s) && (0..3).all(|j| is_f2l_pair_solved(s, j))
}

/// The zbls stage goal: F2L solved AND every U edge oriented. With the
/// eight lower cubies home and oriented this is the ZBLL precondition
/// (edge orientation zero everywhere).
pub fn is_zbls_solved(s: &CubeState) -> bool {
    is_f2l_solved(s) && s.eo[0..4] == [0; 4]
}

/// The zbll stage goal: the solved cube (full identity, no trailing AUF).
pub fn is_zbll_solved(s: &CubeState) -> bool {
    s.is_solved()
}

// --- Pattern indices ---
//
// Every heuristic call builds the inverse position maps once (the same
// O(1) lookup shape cfop/zz/heise use) so each tracked-cubie lookup is
// O(1) instead of a linear scan.

fn edge_pos_map(s: &CubeState) -> [u8; 12] {
    let mut e_pos = [0u8; 12];
    for (p, &e) in s.ep.iter().enumerate() {
        e_pos[e as usize] = p as u8;
    }
    e_pos
}

fn corner_pos_map(s: &CubeState) -> [u8; 8] {
    let mut c_pos = [0u8; 8];
    for (p, &c) in s.cp.iter().enumerate() {
        c_pos[c as usize] = p as u8;
    }
    c_pos
}

fn edge4_idx_at(s: &CubeState, e_pos: &[u8; 12], ids: &[u8; 4]) -> u32 {
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    for (d, &c) in ids.iter().enumerate() {
        let at = e_pos[c as usize] as usize;
        pos[d] = at as u8;
        ori[d] = s.eo[at];
    }
    staged::rank_perm(&pos, 4, &EDGE4_BLOCKS) * 16 + staged::edge_orient_bits(&ori, 4)
}

fn corner4_idx_at(s: &CubeState, c_pos: &[u8; 8], ids: &[u8; 4]) -> u32 {
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    for (d, &c) in ids.iter().enumerate() {
        let at = c_pos[c as usize] as usize;
        pos[d] = at as u8;
        ori[d] = s.co[at];
    }
    staged::rank_perm(&pos, 4, &CORNER4_BLOCKS) * 81 + staged::corner_orient_idx(&ori, 4)
}

fn pair_idx_at(s: &CubeState, c_pos: &[u8; 8], e_pos: &[u8; 12], corner: u8, edge: u8) -> u32 {
    let c_at = c_pos[corner as usize] as usize;
    let e_at = e_pos[edge as usize] as usize;
    (c_at as u32 * 3 + u32::from(s.co[c_at])) * 24 + e_at as u32 * 2 + u32::from(s.eo[e_at])
}

/// U-edge permutation-only index (the zbll edge-perm PDB ignores
/// orientation because EO is part of the stage contract; the table still
/// guides branches that flip edges on the way).
fn uedge_perm_idx(e_pos: &[u8; 12]) -> u32 {
    let mut pos = [0u8; 6];
    for (d, &c) in U_IDS.iter().enumerate() {
        pos[d] = e_pos[c as usize];
    }
    staged::rank_perm(&pos, 4, &EDGE4_BLOCKS)
}

// --- LL macro table (the zbll hybrid fallback) ---

/// Last-layer state over the LL group: the four U corners (permutation +
/// twist) and four U edges (permutation + flip), all eight lower cubies
/// fixed. `co[3]`/`eo[3]` are the parity-derived entries (twist sum ≡ 0
/// mod 3, flip sum even) and match the validated core arrays exactly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LlState {
    cp: [u8; 4],
    co: [u8; 4],
    ep: [u8; 4],
    eo: [u8; 4],
}

impl LlState {
    const SOLVED: LlState = LlState {
        cp: [0, 1, 2, 3],
        co: [0; 4],
        ep: [0, 1, 2, 3],
        eo: [0; 4],
    };

    fn from_cube(s: &CubeState) -> LlState {
        let mut st = LlState {
            cp: [0; 4],
            co: [0; 4],
            ep: [0; 4],
            eo: [0; 4],
        };
        st.cp.copy_from_slice(&s.cp[0..4]);
        st.co.copy_from_slice(&s.co[0..4]);
        st.ep.copy_from_slice(&s.ep[0..4]);
        st.eo.copy_from_slice(&s.eo[0..4]);
        st
    }
}

/// A macro's effect on the LL coordinates, in the core move convention:
/// `new[p] = old[src[p]]` with an orientation delta added at `p` (mod 3
/// corners, XOR mod 2 edges). Computed once per macro from the shared
/// move tables, so BFS edges are array permutations instead of move
/// replays.
#[derive(Clone, Copy)]
struct LlEffect {
    sc: [u8; 4],
    ac: [u8; 4],
    se: [u8; 4],
    ae: [u8; 4],
}

impl LlEffect {
    fn apply(&self, s: LlState) -> LlState {
        let mut n = LlState {
            cp: [0; 4],
            co: [0; 4],
            ep: [0; 4],
            eo: [0; 4],
        };
        for p in 0..4 {
            n.cp[p] = s.cp[self.sc[p] as usize];
            n.co[p] = (s.co[self.sc[p] as usize] + self.ac[p]) % 3;
            n.ep[p] = s.ep[self.se[p] as usize];
            n.eo[p] = s.eo[self.se[p] as usize] ^ self.ae[p];
        }
        // Parity-derived fourth entries keep every stored state canonical.
        n.co[3] = (3 - (n.co[0] + n.co[1] + n.co[2]) % 3) % 3;
        n.eo[3] = n.eo[0] ^ n.eo[1] ^ n.eo[2];
        n
    }

    /// The inverse effect: `new[q] = old[src^-1[q]]` with the negated
    /// delta (edges XOR their delta away, so the edge delta is unchanged).
    fn inverse(&self) -> LlEffect {
        let mut inv = LlEffect {
            sc: [0; 4],
            ac: [0; 4],
            se: [0; 4],
            ae: [0; 4],
        };
        for p in 0..4 {
            let c = self.sc[p] as usize;
            inv.sc[c] = p as u8;
            inv.ac[c] = (3 - self.ac[p]) % 3;
            let e = self.se[p] as usize;
            inv.se[e] = p as u8;
            inv.ae[e] = self.ae[p];
        }
        inv
    }
}

/// One verified macro: a face-move sequence that preserves F2L (applied
/// to the solved cube, all eight lower cubies stay home and oriented;
/// U-edge flips are allowed — that is what widens the space to the full
/// 62,208-state LL group), plus its composed LL effect.
#[derive(Clone)]
struct MacroDef {
    moves: Vec<u8>,
    fwd: LlEffect,
    inv: LlEffect,
}

/// The fixed candidate pool: known-shape face-move algorithms written out
/// here (AUF turns, edge-flip OLLs, OCLL shapes, PLL shapes). Nothing is
/// imported and nothing is trusted: every candidate must pass
/// [`verify_macro`] before it can become a macro, and a wrong-from-memory
/// sequence simply fails verification and is dropped.
const MACRO_CANDIDATES: &[&str] = &[
    // AUF turns (F2L-trivially preserved; they give the macro graph its
    // U-conjugacy reach).
    "U",
    "U2",
    "U'",
    // Edge-orientation flips (two U edges each, F2L preserved).
    "F R U R' U' F'",
    "F U R U' R' F'",
    "F' L' U' L U F",
    // Corner orientation (OCLL shapes).
    "R U R' U R U2 R'",           // Sune
    "R U2 R' U' R U' R'",         // Antisune (the Sune inverse)
    "R U R' U R U' R' U R U2 R'", // H (double Sune)
    "R U2 R2 U' R2 U' R2 U2 R",   // Pi
    "R U R' U' R' F R F'",        // T
    "R2 D R' U2 R D' R' U2 R'",   // U (headlights)
    "L' U' L U' L U2 L'",         // lefty Sune (mirror)
    // Permutations (PLL shapes).
    "R U R' U' R' F R2 U' R' U' R U R' F'",       // T-perm
    "R' F R' B2 R F' R' B2 R2",                   // Aa-perm
    "R2 B2 R F R' B2 R F' R",                     // Ab-perm
    "R U' R U R U R U' R' U' R2",                 // Ua-perm
    "R2 U R U R' U' R' U' R' U R'",               // Ub-perm
    "R U R' F' R U R' U' R' F R2 U' R'",          // Jb-perm
    "F R U' R' U' R U R' F' R U R' U' R' F R F'", // Y-perm
    "R U' R' D R U R' D' R U R' D R U' R' D'",    // E-perm
    "R' U' R U' R U R U' R' U R U R2 U' R'",      // 2-gen Z-perm shape
];

/// Parse a macro token list into the 18 face-move ids (U..B faces ×
/// cw/ccw/180). Returns None for anything outside the face-move space —
/// macros are face-move sequences by the stage token contract.
fn macro_move_ids(tokens: &str) -> Option<Vec<u8>> {
    let mut ids = Vec::new();
    for tok in tokens.split_whitespace() {
        let b = tok.as_bytes();
        let face = match b.first()? {
            b'U' => 0u8,
            b'R' => 1,
            b'F' => 2,
            b'D' => 3,
            b'L' => 4,
            b'B' => 5,
            _ => return None,
        };
        let amount = match b.len() {
            1 => 0u8,
            2 => match b[1] {
                b'\'' => 1,
                b'2' => 2,
                _ => return None,
            },
            _ => return None,
        };
        ids.push(face * 3 + amount);
    }
    Some(ids)
}

/// Compose `ids` into full src/delta maps over all positions (the core
/// convention `new[p] = old[src[p]] (+delta)`), the building block for
/// both the F2L-preservation check and the U-layer effect.
fn compose_effect(ids: &[u8], md: &staged::MoveData) -> ([u8; 8], [u8; 8], [u8; 12], [u8; 12]) {
    let mut sc: [u8; 8] = std::array::from_fn(|p| p as u8);
    let mut ac = [0u8; 8];
    let mut se: [u8; 12] = std::array::from_fn(|p| p as u8);
    let mut ae = [0u8; 12];
    for &id in ids {
        let m = id as usize;
        let nsc: [u8; 8] = std::array::from_fn(|p| sc[md.src_cp[m][p] as usize]);
        let nac: [u8; 8] =
            std::array::from_fn(|p| (ac[md.src_cp[m][p] as usize] + md.add_co[m][p]) % 3);
        let nse: [u8; 12] = std::array::from_fn(|p| se[md.src_ep[m][p] as usize]);
        let nae: [u8; 12] = std::array::from_fn(|p| ae[md.src_ep[m][p] as usize] ^ md.add_eo[m][p]);
        sc = nsc;
        ac = nac;
        se = nse;
        ae = nae;
    }
    (sc, ac, se, ae)
}

/// Verify one candidate and derive its LL effect. A candidate is a macro
/// iff (a) its composed effect fixes every lower position with zero delta,
/// (b) replaying it on the SOLVED cube through the frozen core leaves F2L
/// solved — the simulation is the ground truth — and (c) the derived
/// U-layer effect reproduces the simulated result exactly. Never includes
/// an unverified macro.
fn verify_macro(ids: &[u8], md: &staged::MoveData) -> Option<MacroDef> {
    if ids.is_empty() || ids.len() > MACRO_MAX_LEN {
        return None;
    }
    let (sc, ac, se, ae) = compose_effect(ids, md);
    if (4..8).any(|p| sc[p] != p as u8 || ac[p] != 0) {
        return None;
    }
    if (4..12).any(|p| se[p] != p as u8 || ae[p] != 0) {
        return None;
    }
    let mut sim = CubeState::SOLVED;
    for &id in ids {
        sim.apply(MoveId::new(id)?).ok()?;
    }
    if !is_f2l_solved(&sim) {
        return None;
    }
    let fwd = LlEffect {
        sc: [sc[0], sc[1], sc[2], sc[3]],
        ac: [ac[0], ac[1], ac[2], ac[3]],
        se: [se[0], se[1], se[2], se[3]],
        ae: [ae[0], ae[1], ae[2], ae[3]],
    };
    if fwd.apply(LlState::SOLVED) != LlState::from_cube(&sim) {
        return None;
    }
    Some(MacroDef {
        moves: ids.to_vec(),
        fwd,
        inv: fwd.inverse(),
    })
}

/// BFS table over the LL group from the solved LL state; edges are the
/// kept macros in both directions. Built once at tables-init (never
/// inside a solve deadline); the macro list is cache-warmable and is
/// re-verified by simulation on every cache load.
struct MacroTable {
    macros: Vec<MacroDef>,
    /// BFS arena; `states[0]` is the solved LL state.
    states: Vec<LlState>,
    /// BFS-tree parent index per state (0 for the root).
    parent: Vec<u32>,
    /// Tree edge per state: `(macro_index << 1) | inverted`.
    edge: Vec<u16>,
    index: HashMap<LlState, u32>,
}

fn fresh_macro_table() -> MacroTable {
    let mut index = HashMap::with_capacity(LL_GROUP_SIZE);
    index.insert(LlState::SOLVED, 0);
    MacroTable {
        macros: Vec::new(),
        states: vec![LlState::SOLVED],
        parent: vec![0],
        edge: vec![u16::MAX],
        index,
    }
}

/// Incremental BFS closure: expand every state from `from` on with every
/// macro in `macros` (both directions) until no new state appears.
fn close_macro_bfs(macros: &[MacroDef], mt: &mut MacroTable, from: usize) {
    let mut i = from;
    while i < mt.states.len() {
        let s = mt.states[i];
        for (mi, m) in macros.iter().enumerate() {
            for (dir, eff) in [(0u16, &m.fwd), (1u16, &m.inv)] {
                let t = eff.apply(s);
                if mt.index.contains_key(&t) {
                    continue;
                }
                let idx = mt.states.len() as u32;
                mt.index.insert(t, idx);
                mt.states.push(t);
                mt.parent.push(i as u32);
                mt.edge.push((mi as u16) << 1 | dir);
            }
        }
        i += 1;
    }
}

/// Clean BFS closure over `kept` — the authoritative table shape, also
/// used to rebuild from the cache, so warm and cold tables are identical.
fn bfs_macro_table(kept: &[MacroDef]) -> MacroTable {
    let mut mt = fresh_macro_table();
    close_macro_bfs(kept, &mut mt, 0);
    mt.macros = kept.to_vec();
    mt
}

/// Greedy cover over the verified candidate pool, then one clean BFS over
/// the kept set: a candidate stays only if it grows the BFS frontier (the
/// tentative pass explores the candidate's own edges from every state so
/// far; one that adds nothing is dropped with nothing to roll back). If
/// the greedy set stalls below the LL group order, every verified
/// candidate is kept instead — the coverage test asserts the final
/// closure either way.
fn build_macro_table(md: &staged::MoveData) -> MacroTable {
    let candidates: Vec<MacroDef> = MACRO_CANDIDATES
        .iter()
        .filter_map(|t| macro_move_ids(t))
        .filter_map(|ids| verify_macro(&ids, md))
        .collect();
    let mut kept: Vec<MacroDef> = Vec::new();
    let mut probe = fresh_macro_table();
    for cand in &candidates {
        if kept.len() == MACRO_SLOTS {
            break; // cache section full; the coverage test polices the pool
        }
        let save = probe.states.len();
        close_macro_bfs(std::slice::from_ref(cand), &mut probe, 0);
        if probe.states.len() == save {
            continue;
        }
        kept.push(cand.clone());
        close_macro_bfs(&kept, &mut probe, save);
    }
    if probe.states.len() < LL_GROUP_SIZE && kept.len() < candidates.len() {
        kept = candidates;
    }
    bfs_macro_table(&kept)
}

impl MacroTable {
    /// Macro-path from `start` back to the solved LL state: walk the BFS
    /// tree to the root, emitting the inverse of each tree edge (the edge
    /// macro's inverse, or the macro itself when the edge stored the
    /// inverse). The emitted sequence applies start → solved in order.
    fn solve_sequence(&self, start: LlState) -> Option<Vec<u8>> {
        let mut idx = *self.index.get(&start)?;
        let mut seq = Vec::new();
        while idx != 0 {
            let p = self.parent[idx as usize];
            let e = self.edge[idx as usize];
            let mv = &self.macros[(e >> 1) as usize].moves;
            if e & 1 == 1 {
                // Tree edge = inverse(macro); its inverse is the macro.
                seq.extend_from_slice(mv);
            } else {
                seq.extend(mv.iter().rev().map(|&id| invert_move_id(id)));
            }
            idx = p;
        }
        Some(seq)
    }
}

/// Inverse of one of the 18 face-move ids (cw ↔ ccw, 180 fixed).
fn invert_move_id(id: u8) -> u8 {
    (id / 3) * 3
        + match id % 3 {
            0 => 1,
            1 => 0,
            _ => 2,
        }
}

// --- Tables + process-wide cache ---

struct Tables {
    md: staged::MoveData,
    cross18: Vec<u8>,
    cross15: Vec<u8>,
    pair18: [Vec<u8>; 4],
    pair15_3: Vec<u8>,
    eori15: Vec<u8>,
    eori18: Vec<u8>,
    ucorner18: Vec<u8>,
    uedgeperm18: Vec<u8>,
    macros: MacroTable,
}

pub const TABLES_FILE: &str = "zb/tables.bin";
/// Start of the macro section inside the tables blob (the macro list is
/// the blob tail; tests zero from here to forge a decode-valid blob with
/// an incomplete closure).
pub const MACRO_SECTION_START: usize = FIXED_PAYLOAD_LEN;
/// Cache payload tag (bump when the table semantics change). Bumped to 2:
/// the payload gained the fixed-size zbll macro section.
const TABLES_TAG: u32 = 2;

fn cross_seed() -> u32 {
    staged::rank_perm(&CROSS_IDS, 4, &EDGE4_BLOCKS) * 16
}

fn pair_goal_e(pair: usize) -> usize {
    (4 + pair) * 3 * 24 + (8 + pair) * 2
}

/// Edge-orientation-space move transitions (`moves[m][state]`), the layout
/// `pdb::bfs_distances` expects.
fn edge_ori_transitions(moves: &[u8], md: &staged::MoveData) -> Vec<Vec<u32>> {
    moves
        .iter()
        .map(|&mv| {
            let m = mv as usize;
            (0..ORI_E_ENTRIES as u32)
                .map(|r| {
                    let mut eo = [0u8; 12];
                    staged::unrank_edge_ori(r, &mut eo);
                    let out: [u8; 12] =
                        std::array::from_fn(|p| eo[md.src_ep[m][p] as usize] ^ md.add_eo[m][p]);
                    staged::edge_ori_index(&out)
                })
                .collect()
        })
        .collect()
}

fn generate_tables() -> Tables {
    let md = staged::build_move_data();
    // F2L-1 stage (all 18 moves): cross and the four pair PDBs.
    let e18 = staged::build_edge_move_table(4, &EDGE4_BLOCKS, EDGE4_RANK, 16, &FACE_MOVES, &md);
    let cross18 = staged::bfs_seeded(&e18, &[cross_seed()]);
    drop(e18);
    let pair18 =
        std::array::from_fn(|k| staged::build_pair_db(4 + k as u8, 8 + k as u8, &FACE_MOVES, &md));
    // EO correction (15 non-D moves): cross + last-pair projections prune
    // F2L-disturbing branches; the pure-EO table drives the fix itself.
    let e15 = staged::build_edge_move_table(4, &EDGE4_BLOCKS, EDGE4_RANK, 16, &NO_D_MOVES, &md);
    let cross15 = staged::bfs_seeded(&e15, &[cross_seed()]);
    drop(e15);
    let pair15_3 = staged::build_pair_db(7, 11, &NO_D_MOVES, &md);
    let eori15 = pdb::bfs_distances(ORI_E_ENTRIES, &edge_ori_transitions(&NO_D_MOVES, &md), 0);
    // ZBLL (all 18 moves): U-corner position+orientation, U-edge
    // permutation, and the tiny edge-orientation projection.
    let c18 =
        staged::build_corner_move_table(4, &CORNER4_BLOCKS, CORNER4_RANK, 81, &FACE_MOVES, &md);
    let ucorner18 = staged::bfs_seeded(&c18, &[0]);
    drop(c18);
    let ep18 = staged::build_edge_perm_table(4, &EDGE4_BLOCKS, EDGE4_RANK, &FACE_MOVES, &md);
    let uedgeperm18 = staged::bfs_seeded(&ep18, &[0]);
    drop(ep18);
    let eori18 = pdb::bfs_distances(ORI_E_ENTRIES, &edge_ori_transitions(&FACE_MOVES, &md), 0);
    // zbll hybrid fallback: the verified macro table over the LL group.
    let macros = build_macro_table(&md);
    Tables {
        md,
        cross18,
        cross15,
        pair18,
        pair15_3,
        eori15,
        eori18,
        ucorner18,
        uedgeperm18,
        macros,
    }
}

fn encode_tables(t: &Tables) -> Vec<u8> {
    let mut out = Vec::with_capacity(expected_payload_len());
    out.extend_from_slice(&TABLES_TAG.to_le_bytes());
    out.extend_from_slice(&t.cross18);
    out.extend_from_slice(&t.cross15);
    for db in &t.pair18 {
        out.extend_from_slice(db);
    }
    out.extend_from_slice(&t.pair15_3);
    out.extend_from_slice(&t.eori15);
    out.extend_from_slice(&t.eori18);
    out.extend_from_slice(&t.ucorner18);
    out.extend_from_slice(&t.uedgeperm18);
    // Macro section: fixed-size, length-prefixed move-id lists (zero
    // padding keeps the payload length a compile-time constant).
    debug_assert!(t.macros.macros.len() <= MACRO_SLOTS);
    let mut section = vec![0u8; MACRO_SLOTS * (1 + MACRO_MAX_LEN)];
    for (i, m) in t.macros.macros.iter().enumerate() {
        let off = i * (1 + MACRO_MAX_LEN);
        section[off] = m.moves.len() as u8;
        section[off + 1..off + 1 + m.moves.len()].copy_from_slice(&m.moves);
    }
    out.extend_from_slice(&section);
    out
}

const FIXED_PAYLOAD_LEN: usize = 4
    + 2 * EDGE4_ENTRIES
    + 5 * PAIR_ENTRIES
    + 2 * ORI_E_ENTRIES
    + CORNER4_ENTRIES
    + UEDGE_PERM_ENTRIES;

fn expected_payload_len() -> usize {
    // Lockstep with encode_tables: tag + cross18 + cross15 + pair18 x4 +
    // pair15_3 + eori15 + eori18 + ucorner18 + uedgeperm18 + macros.
    FIXED_PAYLOAD_LEN + MACRO_SLOTS * (1 + MACRO_MAX_LEN)
}

fn decode_tables(payload: &[u8]) -> Option<Tables> {
    if payload.len() != expected_payload_len() {
        return None;
    }
    if u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) != TABLES_TAG {
        return None;
    }
    let mut cur = 4usize;
    let mut next = |n: usize| {
        let out = payload[cur..cur + n].to_vec();
        cur += n;
        out
    };
    let cross18 = next(EDGE4_ENTRIES);
    let cross15 = next(EDGE4_ENTRIES);
    let pair18 = std::array::from_fn(|_| next(PAIR_ENTRIES));
    let pair15_3 = next(PAIR_ENTRIES);
    let eori15 = next(ORI_E_ENTRIES);
    let eori18 = next(ORI_E_ENTRIES);
    let ucorner18 = next(CORNER4_ENTRIES);
    let uedgeperm18 = next(UEDGE_PERM_ENTRIES);
    // Structural sanity: the goal projections must carry distance 0.
    let pair18_goals_ok = (0..4).all(|k| pair18[k][pair_goal_e(k)] == 0);
    if cross18[cross_seed() as usize] != 0
        || cross15[cross_seed() as usize] != 0
        || !pair18_goals_ok
        || pair15_3[pair_goal_e(3)] != 0
        || eori15[0] != 0
        || eori18[0] != 0
        || ucorner18[0] != 0
        || uedgeperm18[0] != 0
    {
        return None;
    }
    // Macro section: re-verify every cached macro through the core (a
    // cached macro is never trusted — the simulation IS the membership
    // test) and rebuild the BFS from the verified list. Any decode or
    // verification failure regenerates the whole blob gracefully.
    let md = staged::build_move_data();
    let section = &payload[FIXED_PAYLOAD_LEN..];
    let mut macros = Vec::new();
    for i in 0..MACRO_SLOTS {
        let off = i * (1 + MACRO_MAX_LEN);
        let len = section[off] as usize;
        if len == 0 {
            break;
        }
        if len > MACRO_MAX_LEN {
            return None;
        }
        macros.push(verify_macro(&section[off + 1..off + 1 + len], &md)?);
    }
    // Decode-path completeness gate: the rebuilt macro closure must cover
    // the LL group exactly (the invariant the coverage test polices on the
    // fresh-build path). A structurally valid blob with a partial macro
    // list (e.g. a truncated section, every kept macro still individually
    // valid) is a decode failure -> regenerate, never a silently
    // incomplete fallback table that would surface later as Unsolvable.
    let macros = bfs_macro_table(&macros);
    if macros.states.len() != LL_GROUP_SIZE {
        return None;
    }
    Some(Tables {
        md,
        cross18,
        cross15,
        pair18,
        pair15_3,
        eori15,
        eori18,
        ucorner18,
        uedgeperm18,
        macros,
    })
}

static TABLES: RwLock<Option<Arc<Tables>>> = RwLock::new(None);

fn tables() -> Arc<Tables> {
    if let Some(t) = TABLES.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return t;
    }
    let mut guard = TABLES.write().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = guard.clone() {
        return t;
    }
    let built = match tempcache::load(TABLES_FILE, &tempcache::MAGIC, expected_payload_len())
        .and_then(|p| decode_tables(&p))
    {
        Some(t) => t,
        None => {
            let t = generate_tables();
            let _ = tempcache::save(TABLES_FILE, &encode_tables(&t));
            t
        }
    };
    let arc = Arc::new(built);
    *guard = Some(Arc::clone(&arc));
    arc
}

/// True iff a structurally valid tables blob sits in the cache right now.
pub fn tables_cached() -> bool {
    tempcache::load(TABLES_FILE, &tempcache::MAGIC, expected_payload_len()).is_some()
}

/// Drop the in-memory tables so the next solve reloads from the cache or
/// regenerates it — lets tests exercise both paths in one process.
pub fn reload_tables() {
    *TABLES.write().unwrap_or_else(|e| e.into_inner()) = None;
}

// --- Stages ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageKind {
    /// Cross sub-search of the f2l_minus_1 stage.
    Cross,
    /// Cumulative F2L sub-searches: pairs 0..2 inside f2l_minus_1, pair 3
    /// as the zbls last-pair insertion (the CFOP f2l_4 shape).
    F2l,
    /// EO correction inside zbls (15 non-D moves).
    EoFix,
    /// The zbll stage: F2L+EO state to the solved cube, one search.
    Zbll,
}

/// Per-stage/sub-search goal. `pair` is the last F2L pair the F2l goal
/// must have solved (0..3); ignored by the other kinds.
fn stage_goal(kind: StageKind, pair: usize, s: &CubeState) -> bool {
    match kind {
        StageKind::Cross => is_cross_solved(s),
        StageKind::F2l => is_cross_solved(s) && (0..=pair).all(|j| is_f2l_pair_solved(s, j)),
        StageKind::EoFix => is_zbls_solved(s),
        StageKind::Zbll => s.is_solved(),
    }
}

/// Heuristic = max of the sub-search's PDBs over its own move set.
/// Unreachable projections read as 0 via [`pdb::lookup`] (admissible).
fn heuristic_for(t: &Tables, kind: StageKind, pair: usize, s: &CubeState) -> u8 {
    let e_pos = edge_pos_map(s);
    let c_pos = corner_pos_map(s);
    let cross_idx = edge4_idx_at(s, &e_pos, &CROSS_IDS) as usize;
    match kind {
        StageKind::Cross => pdb::lookup(&t.cross18, cross_idx),
        StageKind::F2l => {
            let mut h = pdb::lookup(&t.cross18, cross_idx);
            for (j, db) in t.pair18.iter().enumerate().take(pair + 1) {
                h = h.max(pdb::lookup(
                    db,
                    pair_idx_at(s, &c_pos, &e_pos, 4 + j as u8, 8 + j as u8) as usize,
                ));
            }
            h
        }
        StageKind::EoFix => {
            // The 15-move tables are exact lower bounds for this restricted
            // search; cross15/pair15_3 rise as soon as a branch disturbs F2L
            // (the cfop OLL pattern).
            pdb::lookup(&t.eori15, staged::edge_ori_index(&s.eo) as usize)
                .max(pdb::lookup(&t.cross15, cross_idx))
                .max(pdb::lookup(
                    &t.pair15_3,
                    pair_idx_at(s, &c_pos, &e_pos, 7, 11) as usize,
                ))
        }
        StageKind::Zbll => pdb::lookup(&t.ucorner18, corner4_idx_at(s, &c_pos, &U_IDS) as usize)
            .max(pdb::lookup(&t.uedgeperm18, uedge_perm_idx(&e_pos) as usize))
            .max(pdb::lookup(
                &t.eori18,
                staged::edge_ori_index(&s.eo) as usize,
            )),
    }
}

struct StageSpec {
    kind: StageKind,
    pair: usize,
    moves: &'static [u8],
    max_depth: u8,
}

struct StageProblem<'a> {
    t: &'a Tables,
    spec: &'a StageSpec,
}

impl SearchProblem for StageProblem<'_> {
    type Node = CubeState;

    fn num_moves(&self) -> usize {
        self.spec.moves.len()
    }

    fn is_goal(&self, node: &CubeState) -> bool {
        stage_goal(self.spec.kind, self.spec.pair, node)
    }

    fn heuristic(&self, node: &CubeState) -> u8 {
        heuristic_for(self.t, self.spec.kind, self.spec.pair, node)
    }

    fn step(&self, node: &CubeState, move_index: usize) -> CubeState {
        staged::fast_apply(node, self.spec.moves[move_index] as usize, &self.t.md)
    }

    fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
        staged::prunes_append_pair(path, self.spec.moves[move_index])
    }

    fn move_id(&self, move_index: usize) -> u8 {
        self.spec.moves[move_index]
    }
}

fn run_stage(
    t: &Tables,
    spec: &StageSpec,
    start: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Vec<u8>, SolveError> {
    if stage_goal(spec.kind, spec.pair, start) {
        return Ok(Vec::new());
    }
    let problem = StageProblem { t, spec };
    let limits = Limits {
        deadline,
        stop,
        max_depth: spec.max_depth,
        sort_children: true,
    };
    match search::ida_star(&problem, start, &limits) {
        search::Outcome::Solved(path) => Ok(path),
        search::Outcome::Timeout | search::Outcome::Stopped => Err(SolveError::Timeout),
        // Exhausted: disambiguate like the original capped probe — reachable but
        // over the stage bound is Timeout, genuinely unreachable is
        // Unsolvable.
        search::Outcome::Exhausted => {
            match search::probe_exhausted(&problem, start, deadline, stop) {
                search::Outcome::Exhausted => Err(SolveError::Unsolvable),
                _ => Err(SolveError::Timeout),
            }
        }
    }
}

/// Apply a sub-search path through the CORE move tables and re-check its
/// goal (layer 1). Returns the emitted tokens.
fn commit_path(
    spec: &StageSpec,
    path: &[u8],
    cur: &mut CubeState,
    out: &mut Vec<Move>,
) -> Result<(), SolveError> {
    for &id in path {
        let m = Move::from(MoveId::new(id).expect("face id"));
        cur.apply(m).map_err(|_| SolveError::Unsolvable)?;
        out.push(m);
    }
    if !stage_goal(spec.kind, spec.pair, cur) {
        return Err(SolveError::Unsolvable);
    }
    Ok(())
}

// --- Public API ---

/// One solved stage: name, moves, and its wall time in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSolution {
    pub name: &'static str,
    pub moves: Vec<Move>,
    pub ms: u32,
}

/// Which path the zbll stage took (hybrid observability — the fallback
/// is timing-dependent, so this is diagnostic, never a solution contract).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZbllPath {
    /// The time-boxed one-phase IDA* found the stage solution.
    Ida,
    /// The IDA* box expired; the generated macro table finished the stage.
    MacroFallback,
    /// No zbll stage ran (already-solved input).
    NotRun,
}

/// Successful solve broken at the stage boundaries
/// (f2l_minus_1, zbls, zbll).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolveTrace {
    pub stages: Vec<StageSolution>,
    pub moves: Vec<Move>,
    /// Which path the zbll stage took ([`ZbllPath::NotRun`] when the
    /// input was already solved and no stage ran at all).
    pub zbll_path: ZbllPath,
}

/// Stage names in solve order.
pub const STAGE_NAMES: [&str; 3] = ["f2l_minus_1", "zbls", "zbll"];

/// Whether `m` is inside `stage`'s allowed move set (layer-1 contract,
/// checked on the emitted tokens). Every ZB stage allows all 18 face
/// moves (the zbls stage concatenates an all-18 insertion with a
/// non-D EO fix, so its token set is the face-move set).
pub fn stage_allows(stage: &str, m: &Move) -> bool {
    let face_ok = matches!(
        m.face,
        Face::U | Face::R | Face::F | Face::D | Face::L | Face::B
    );
    matches!(stage, "f2l_minus_1" | "zbls" | "zbll") && face_ok
}

/// Solve `cube` with ZB. `deadline` bounds the wall time; `stop` is
/// polled cooperatively (a set flag surfaces as [`SolveError::Timeout`]).
/// Never returns a solution that does not restore `cube` to the solved
/// state.
pub fn solve(
    cube: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Vec<Move>, SolveError> {
    solve_with_trace(cube, deadline, stop).map(|t| t.moves)
}

/// Like [`solve`], but keeps the stage boundary visible.
pub fn solve_with_trace(
    cube: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<SolveTrace, SolveError> {
    if stop.load(Ordering::Relaxed) {
        return Err(SolveError::Timeout);
    }
    if cube.validate().is_err() {
        return Err(SolveError::InvalidInput);
    }
    // Face moves never move centres: a non-identity centre frame cannot be
    // solved by this method (the original validity check demanded the same).
    if cube.centers != [0, 1, 2, 3, 4, 5] {
        return Err(SolveError::InvalidInput);
    }
    if cube.is_solved() {
        return Ok(SolveTrace {
            stages: Vec::new(),
            moves: Vec::new(),
            zbll_path: ZbllPath::NotRun,
        });
    }
    let t = tables();
    let mut cur = *cube;
    let mut stages: Vec<StageSolution> = Vec::with_capacity(3);

    // Stage 1: f2l_minus_1 — cross + pairs 0..2, the CFOP-style cumulative
    // sub-searches concatenated into the one reported stage.
    let t0 = Instant::now();
    let mut toks = Vec::new();
    for (kind, pair) in [
        (StageKind::Cross, 0usize),
        (StageKind::F2l, 0),
        (StageKind::F2l, 1),
        (StageKind::F2l, 2),
    ] {
        let spec = StageSpec {
            kind,
            pair,
            moves: &FACE_MOVES,
            max_depth: STAGE_MAX_DEPTH,
        };
        let path = run_stage(&t, &spec, &cur, deadline, stop)?;
        commit_path(&spec, &path, &mut cur, &mut toks)?;
    }
    if !toks.iter().all(|m| stage_allows("f2l_minus_1", m)) || !is_f2l_minus_1_solved(&cur) {
        return Err(SolveError::Unsolvable);
    }
    stages.push(StageSolution {
        name: "f2l_minus_1",
        moves: toks,
        ms: t0.elapsed().as_millis() as u32,
    });

    // Stage 2: zbls — last-pair insertion (CFOP f2l_4 shape) + EO
    // correction (15 non-D moves), concatenated into the one reported
    // stage.
    let t0 = Instant::now();
    let mut toks = Vec::new();
    let insert = StageSpec {
        kind: StageKind::F2l,
        pair: 3,
        moves: &FACE_MOVES,
        max_depth: STAGE_MAX_DEPTH,
    };
    let path = run_stage(&t, &insert, &cur, deadline, stop)?;
    commit_path(&insert, &path, &mut cur, &mut toks)?;
    let eofix = StageSpec {
        kind: StageKind::EoFix,
        pair: 0,
        moves: &NO_D_MOVES,
        max_depth: STAGE_MAX_DEPTH,
    };
    let path = run_stage(&t, &eofix, &cur, deadline, stop)?;
    commit_path(&eofix, &path, &mut cur, &mut toks)?;
    if !toks.iter().all(|m| stage_allows("zbls", m)) || !is_zbls_solved(&cur) {
        return Err(SolveError::Unsolvable);
    }
    stages.push(StageSolution {
        name: "zbls",
        moves: toks,
        ms: t0.elapsed().as_millis() as u32,
    });

    // Stage 3: zbll — hybrid. A short time-boxed one-phase IDA* (the box
    // is clamped to the remaining solve deadline) keeps the stage-optimal
    // path for states it solves in time; when the box expires, the
    // generated macro table finishes the stage (see the module docs).
    let t0 = Instant::now();
    let mut toks = Vec::new();
    let mut zbll_path = ZbllPath::Ida;
    let zbll = StageSpec {
        kind: StageKind::Zbll,
        pair: 0,
        moves: &FACE_MOVES,
        max_depth: STAGE_MAX_DEPTH,
    };
    let path: Vec<u8> = if is_zbll_solved(&cur) {
        Vec::new()
    } else {
        let now = Instant::now();
        let remaining = deadline.checked_duration_since(now).unwrap_or_default();
        let box_deadline = now + remaining.min(Duration::from_millis(ZBLL_IDA_BOX_MS));
        let problem = StageProblem { t: &t, spec: &zbll };
        let limits = Limits {
            deadline: box_deadline,
            stop,
            max_depth: STAGE_MAX_DEPTH,
            sort_children: true,
        };
        match search::ida_star(&problem, &cur, &limits) {
            search::Outcome::Solved(path) => path,
            search::Outcome::Stopped => return Err(SolveError::Timeout),
            // Box spent without a solution (or the search exhausted its
            // depth bound on a degenerate input): the macro path finishes
            // the stage while the total budget still has time — the walk
            // is a parent-chain traversal, microseconds. A spent total
            // deadline is Timeout per the staged conventions.
            _ => {
                if Instant::now() >= deadline {
                    return Err(SolveError::Timeout);
                }
                zbll_path = ZbllPath::MacroFallback;
                if !is_f2l_solved(&cur) {
                    return Err(SolveError::Unsolvable);
                }
                t.macros
                    .solve_sequence(LlState::from_cube(&cur))
                    .ok_or(SolveError::Unsolvable)?
            }
        }
    };
    commit_path(&zbll, &path, &mut cur, &mut toks)?;
    if !toks.iter().all(|m| stage_allows("zbll", m)) || !is_zbll_solved(&cur) {
        return Err(SolveError::Unsolvable);
    }
    stages.push(StageSolution {
        name: "zbll",
        moves: toks,
        ms: t0.elapsed().as_millis() as u32,
    });

    // Layer 2: full-identity check including centres, plus a fresh replay
    // of the whole solution through the core tables.
    if !cur.is_solved() {
        return Err(SolveError::Unsolvable);
    }
    let mut replay = *cube;
    for st in &stages {
        for m in &st.moves {
            replay.apply(*m).map_err(|_| SolveError::Unsolvable)?;
        }
    }
    if !replay.is_solved() {
        return Err(SolveError::Unsolvable);
    }
    let mut moves = Vec::new();
    for st in &stages {
        moves.extend_from_slice(&st.moves);
    }
    Ok(SolveTrace {
        stages,
        moves,
        zbll_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moves::format_moves;

    /// The ZBLL subset: the LL group with U-edge orientation additionally
    /// fixed — 62,208 / 2³ states, exhaustively solved and replayed by the
    /// coverage test below.
    const ZBLL_STATE_COUNT: usize = 7_776;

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

    fn walked(rng: &mut Xorshift, len: usize) -> CubeState {
        let mut s = CubeState::SOLVED;
        for _ in 0..len {
            let id = MoveId::new((rng.next() % 18) as u8).expect("id");
            s.apply(id).expect("walk keeps states valid");
        }
        s
    }

    #[test]
    fn stage_predicates_on_solved_and_broken_states() {
        assert!(is_cross_solved(&CubeState::SOLVED));
        assert!(is_f2l_minus_1_solved(&CubeState::SOLVED));
        assert!(is_zbls_solved(&CubeState::SOLVED));
        assert!(is_zbll_solved(&CubeState::SOLVED));
        let mut l = CubeState::SOLVED;
        l.apply(Move::parse_token("L").expect("L")).expect("apply");
        assert!(!is_cross_solved(&l), "L moves the DL edge");
        assert!(!is_f2l_pair_solved(&l, 1), "pair FL holds the DL edge");
        assert!(!is_f2l_minus_1_solved(&l));
        // R breaks the FR pair (inside f2l_minus_1's solved set) but keeps
        // the canonical last pair free-set semantics intact.
        let mut r = CubeState::SOLVED;
        r.apply(Move::parse_token("R").expect("R")).expect("apply");
        assert!(!is_f2l_minus_1_solved(&r), "R breaks the FR pair");
        // F2 twists the FR edge: cross broken, orientation gone.
        let mut f = CubeState::SOLVED;
        f.apply(Move::parse_token("F").expect("F")).expect("apply");
        assert!(!is_cross_solved(&f));
        assert!(!is_zbls_solved(&f), "F2 flips edges");
        // F (R U R' U') F' from solved: F2L restored, two U edges flipped.
        let mut eo_broken = CubeState::SOLVED;
        for m in crate::moves::parse_moves("F R U R' U' F'").expect("alg") {
            eo_broken.apply(m).expect("apply");
        }
        assert!(is_f2l_solved(&eo_broken), "the OLL alg restores F2L");
        assert!(!is_zbls_solved(&eo_broken), "but U-edge EO is broken");
    }

    #[test]
    fn stage_move_set_contract() {
        let d = Move::parse_token("D").expect("D");
        for name in STAGE_NAMES {
            assert!(stage_allows(name, &d), "{name} allows all face moves");
            assert!(
                stage_allows(name, &Move::parse_token("U2").expect("U2")),
                "{name} allows U2"
            );
        }
        let m = Move::parse_token("M").expect("M");
        assert!(!stage_allows("zbls", &m), "no slice moves in any stage");
        assert!(!stage_allows("nope", &d), "unknown stage rejected");
    }

    #[test]
    fn goal_projections_carry_distance_zero() {
        let t = tables();
        assert_eq!(t.cross18[cross_seed() as usize], 0, "cross18 goal");
        assert_eq!(t.cross15[cross_seed() as usize], 0, "cross15 goal");
        for k in 0..4usize {
            assert_eq!(t.pair18[k][pair_goal_e(k)], 0, "pair18[{k}] goal");
        }
        assert_eq!(t.pair15_3[pair_goal_e(3)], 0, "pair15_3 goal");
        assert_eq!(t.eori15[0], 0, "eori15 goal");
        assert_eq!(t.eori18[0], 0, "eori18 goal");
        assert_eq!(t.ucorner18[0], 0, "ucorner18 goal");
        assert_eq!(t.uedgeperm18[0], 0, "uedgeperm18 goal");
    }

    #[test]
    fn heuristics_stay_below_true_walk_depth() {
        let t = tables();
        // The EO-correction tables measure distances in the 15-move
        // (non-D) metric, so the bound is checked against D-free walks (an
        // all-18 walk can leave the no-D coset, making the restricted
        // distance larger than the walk length — not an admissibility
        // violation for the restricted search that never uses D). The
        // all-18 tables (cross, F2L, zbll) are bounded by any walk.
        let mut rng = Xorshift::new(11);
        for k in [1usize, 3, 6, 9] {
            let mut s = CubeState::SOLVED;
            for _ in 0..k {
                let id = MoveId::new(NO_D_MOVES[(rng.next() % 15) as usize]).expect("id");
                s.apply(id).expect("walk keeps states valid");
            }
            for (kind, pair) in [
                (StageKind::Cross, 0),
                (StageKind::F2l, 0),
                (StageKind::F2l, 2),
                (StageKind::F2l, 3),
                (StageKind::EoFix, 0),
                (StageKind::Zbll, 0),
            ] {
                let h = heuristic_for(&t, kind, pair, &s);
                assert!(h as usize <= k, "{kind:?} h {h} > walk depth {k}");
            }
        }
    }

    #[test]
    fn solved_cube_solves_to_empty_and_bad_frames_are_rejected() {
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let sol = solve(&CubeState::SOLVED, deadline, &stop).expect("solved cube is trivial");
        assert!(sol.is_empty());
        let rotated = CubeState::try_new(
            [0, 1, 2, 3, 4, 5, 6, 7],
            [0; 8],
            [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
            [0; 12],
            [1, 2, 0, 3, 4, 5],
        )
        .expect("even centre permutation is a valid state");
        assert_eq!(
            solve(&rotated, deadline, &stop),
            Err(SolveError::InvalidInput)
        );
    }

    #[test]
    fn solves_and_verifies_small_scrambles() {
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(600);
        for seed in 1u64..=2 {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let cube = walked(&mut rng, 20);
            let trace = solve_with_trace(&cube, deadline, &stop).unwrap_or_else(|e| panic!("{e}"));
            let mut s = cube;
            for m in &trace.moves {
                s.apply(*m).expect("solution move");
            }
            assert!(s.is_solved(), "seed {seed} solution restores the cube");
            assert_eq!(trace.stages.len(), 3, "three stages");
            assert_eq!(
                trace.stages.iter().map(|s| s.name).collect::<Vec<_>>(),
                STAGE_NAMES
            );
            // Layer 1 re-check, test-side: every stage lands on its
            // predicate with in-set moves.
            let mut st = cube;
            for stage in &trace.stages {
                for m in &stage.moves {
                    st.apply(*m).expect("stage move");
                    assert!(
                        stage_allows(stage.name, m),
                        "{} move {m} outside the stage move set",
                        stage.name
                    );
                }
                let ok = match stage.name {
                    "f2l_minus_1" => is_f2l_minus_1_solved(&st),
                    "zbls" => is_zbls_solved(&st),
                    _ => is_zbll_solved(&st),
                };
                assert!(ok, "stage {} predicate failed", stage.name);
            }
            let _ = format_moves(&trace.moves);
        }
    }

    /// Rebuild a full CubeState from an LL-group state (solved lower
    /// cubies + the state's U layer). Fails only for a malformed LlState,
    /// which the BFS table never produces.
    fn cube_from_ll(st: LlState) -> Option<CubeState> {
        let mut cp = [0u8; 8];
        cp[0..4].copy_from_slice(&st.cp);
        cp[4..8].copy_from_slice(&[4, 5, 6, 7]);
        let mut co = [0u8; 8];
        co[0..4].copy_from_slice(&st.co);
        co[4..8].copy_from_slice(&[0; 4]);
        let mut ep = [0u8; 12];
        ep[0..4].copy_from_slice(&st.ep);
        ep[4..12].copy_from_slice(&[4, 5, 6, 7, 8, 9, 10, 11]);
        let mut eo = [0u8; 12];
        eo[0..4].copy_from_slice(&st.eo);
        eo[4..12].copy_from_slice(&[0; 8]);
        CubeState::try_new(cp, co, ep, eo, [0, 1, 2, 3, 4, 5]).ok()
    }

    /// Every kept macro is a non-empty face-move sequence inside the zbll
    /// stage token contract that preserves F2L under core replay from the
    /// solved cube (the simulation is re-checked here, independent of the
    /// build), and the composed U-effect agrees with the simulation.
    #[test]
    fn macros_are_simulation_verified_face_move_sequences() {
        let t = tables();
        assert!(!t.macros.macros.is_empty(), "at least one macro kept");
        for m in &t.macros.macros {
            assert!(!m.moves.is_empty());
            let mut s = CubeState::SOLVED;
            for &id in &m.moves {
                let mid = MoveId::new(id).expect("macro ids are face ids");
                assert!(stage_allows("zbll", &Move::from(mid)), "macro move {mid}");
                s.apply(mid).expect("macro replay");
            }
            assert!(is_f2l_solved(&s), "macro must preserve F2L from solved");
            assert_eq!(
                m.fwd.apply(LlState::SOLVED),
                LlState::from_cube(&s),
                "effect/simulation agreement"
            );
        }
    }

    /// The decisive coverage test: the BFS closure IS the enumeration of
    /// the LL group — |BFS| must be exactly 62,208 (the group order with
    /// F2L fixed and U-edge flips free, zb-research §4; the completeness
    /// proof), and its EO-zero subset must be exactly the 7,776 ZBLL
    /// states. Every one of those states is solved through the macro path
    /// (forced, to exercise the hybrid fallback deterministically) and
    /// replayed through the frozen core back to the solved cube.
    #[test]
    fn zbll_macro_table_covers_ll_group_and_solves_every_zbll_state() {
        let t = tables();
        assert_eq!(
            t.macros.states.len(),
            LL_GROUP_SIZE,
            "|BFS| must equal the LL group order (completeness proof)"
        );
        let zbll_states: Vec<LlState> = t
            .macros
            .states
            .iter()
            .copied()
            .filter(|s| s.eo == [0; 4])
            .collect();
        assert_eq!(
            zbll_states.len(),
            ZBLL_STATE_COUNT,
            "the EO-zero subset must be exactly the ZBLL state space"
        );
        for (k, st) in zbll_states.iter().enumerate() {
            let cube = cube_from_ll(*st).unwrap_or_else(|| panic!("zbll state {k}: invalid"));
            assert_eq!(LlState::from_cube(&cube), *st, "zbll state {k}: roundtrip");
            let seq = t
                .macros
                .solve_sequence(*st)
                .unwrap_or_else(|| panic!("zbll state {k}: not covered"));
            let mut replay = cube;
            for &id in &seq {
                replay
                    .apply(MoveId::new(id).expect("face id"))
                    .expect("macro path move");
            }
            assert!(replay.is_solved(), "zbll state {k}: macro path must solve");
        }
    }

    /// Diagnostic (run with --ignored --nocapture): macro-table build
    /// stats for the hybrid zbll fallback — kept candidate tokens, BFS
    /// coverage vs the LL group order, build time, and the cache payload
    /// size (the macro section is the tail of the zb tables blob).
    #[test]
    #[ignore]
    fn macro_table_stats() {
        let md = staged::build_move_data();
        let t0 = Instant::now();
        let mt = build_macro_table(&md);
        println!(
            "macro table: {} states (|LL group| = {LL_GROUP_SIZE}, complete: {}), {} macros, build {} ms",
            mt.states.len(),
            mt.states.len() == LL_GROUP_SIZE,
            mt.macros.len(),
            t0.elapsed().as_millis()
        );
        for m in &mt.macros {
            let toks: Vec<String> = m
                .moves
                .iter()
                .map(|&id| Move::from(MoveId::new(id).expect("id")).to_string())
                .collect();
            println!("  macro: {}", toks.join(" "));
        }
        println!("payload bytes: {}", expected_payload_len());
    }

    /// Joint permutation index for the gate diagnostic below (the cfop
    /// `pll_perm_idx_at` shape, duplicated here because zb must not import
    /// another solver's internals).
    fn joint_perm_idx(s: &CubeState) -> usize {
        let c_pos = corner_pos_map(s);
        let e_pos = edge_pos_map(s);
        let mut c4 = [0u8; 6];
        let mut e4 = [0u8; 6];
        for (d, &c) in U_IDS.iter().enumerate() {
            c4[d] = c_pos[c as usize];
            e4[d] = e_pos[c as usize];
        }
        (staged::rank_perm(&c4, 4, &CORNER4_BLOCKS) * EDGE4_RANK
            + staged::rank_perm(&e4, 4, &EDGE4_BLOCKS)) as usize
    }

    /// The gate candidate's zbll problem: the approved heuristic MAX plus
    /// the joint permutation PDB. Diagnostic-only; never used by solve().
    struct GateProblem<'a> {
        t: &'a Tables,
        joint: &'a [u8],
    }

    impl SearchProblem for GateProblem<'_> {
        type Node = CubeState;

        fn num_moves(&self) -> usize {
            FACE_MOVES.len()
        }

        fn is_goal(&self, node: &CubeState) -> bool {
            node.is_solved()
        }

        fn heuristic(&self, node: &CubeState) -> u8 {
            heuristic_for(self.t, StageKind::Zbll, 0, node)
                .max(pdb::lookup(self.joint, joint_perm_idx(node)))
        }

        fn step(&self, node: &CubeState, move_index: usize) -> CubeState {
            staged::fast_apply(node, FACE_MOVES[move_index] as usize, &self.t.md)
        }

        fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
            staged::prunes_append_pair(path, FACE_MOVES[move_index])
        }

        fn move_id(&self, move_index: usize) -> u8 {
            FACE_MOVES[move_index]
        }
    }

    /// Decision-gate diagnostic (run with --ignored --nocapture; NOT wired
    /// into solve() or the tables cache). The approved 2-small-PDB zbll
    /// heuristic measured 27/30 thirty-second timeouts on the seeded
    /// release suite, which fires the plan's decision gate; this test
    /// produces the cost/success numbers the gate decision needs: build
    /// time and memory of the joint U-corner x U-edge permutation PDB (the
    /// cfop pllPerm pattern, 19,958,400 entries over the 18-move set) and
    /// zbll solve times for the suite's timed-out seeds with it added to
    /// the heuristic MAX.
    #[test]
    #[ignore]
    fn gate_diagnostic_joint_perm_pdb() {
        let t = tables();
        let t0 = Instant::now();
        let c_perm_t = staged::transpose(&staged::build_corner_perm_table(
            4,
            &CORNER4_BLOCKS,
            CORNER4_RANK,
            &FACE_MOVES,
            &t.md,
        ));
        let e_perm_t = staged::transpose(&staged::build_edge_perm_table(
            4,
            &EDGE4_BLOCKS,
            EDGE4_RANK,
            &FACE_MOVES,
            &t.md,
        ));
        let joint = pdb::bfs_joint(
            CORNER4_RANK as usize,
            EDGE4_RANK as usize,
            &c_perm_t,
            &e_perm_t,
            (0, 0),
        );
        println!(
            "joint perm PDB: {} entries, build {} ms, payload {} MiB",
            joint.len(),
            t0.elapsed().as_millis(),
            joint.len() / (1024 * 1024)
        );

        let stop = AtomicBool::new(false);
        let far = Instant::now() + std::time::Duration::from_secs(600);
        for seed in [2u64, 4, 5, 6, 8] {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let mut cur = walked(&mut rng, 20);
            // Stages 1-2 with the production sub-searches (fast), leaving
            // cur at the exact zbll input.
            for (kind, pair) in [
                (StageKind::Cross, 0usize),
                (StageKind::F2l, 0),
                (StageKind::F2l, 1),
                (StageKind::F2l, 2),
                (StageKind::F2l, 3),
                (StageKind::EoFix, 0),
            ] {
                let spec = StageSpec {
                    kind,
                    pair,
                    moves: if kind == StageKind::EoFix {
                        &NO_D_MOVES
                    } else {
                        &FACE_MOVES
                    },
                    max_depth: STAGE_MAX_DEPTH,
                };
                let path = run_stage(&t, &spec, &cur, far, &stop)
                    .unwrap_or_else(|e| panic!("seed {seed} substep: {e}"));
                commit_path(&spec, &path, &mut cur, &mut Vec::new())
                    .unwrap_or_else(|e| panic!("seed {seed} commit: {e}"));
            }
            let h_old = heuristic_for(&t, StageKind::Zbll, 0, &cur);
            let h_new = h_old.max(pdb::lookup(&joint, joint_perm_idx(&cur)));
            let problem = GateProblem {
                t: &t,
                joint: &joint,
            };
            let limits = Limits {
                deadline: Instant::now() + std::time::Duration::from_secs(60),
                stop: &stop,
                max_depth: STAGE_MAX_DEPTH,
                sort_children: true,
            };
            let t1 = Instant::now();
            match search::ida_star(&problem, &cur, &limits) {
                search::Outcome::Solved(path) => println!(
                    "seed {seed}: zbll {} moves in {} ms (root h {h_old} -> {h_new} with joint)",
                    path.len(),
                    t1.elapsed().as_millis()
                ),
                other => println!(
                    "seed {seed}: {other:?} after {} ms (root h {h_old} -> {h_new})",
                    t1.elapsed().as_millis()
                ),
            }
        }
    }

    /// Scenario B of the gate diagnostic (run with --ignored --nocapture;
    /// NOT wired into solve() or the tables cache): an internally split
    /// zbll stage in the cfop-PLL-split shape — sub-search A solves the U
    /// corners (permutation + orientation) over the 15 non-D moves with
    /// the EXACT corner-projection PDB plus F2L/EO prunes; sub-search B
    /// finishes the U-edge permutation over all 18 moves with its exact
    /// projection PDB. Both sub-solutions would concatenate into the one
    /// reported zbll stage. Measures whether this shape is fast enough to
    /// be the gate decision's recommendation (it gives up zbll stage
    /// optimality, which the one-phase design claimed).
    #[test]
    #[ignore]
    fn gate_diagnostic_split_zbll() {
        let t = tables();
        // Exact U-corner (pos+ori) projection over the 15-move metric, plus
        // the four pair prunes in that metric.
        let c15 = staged::bfs_seeded(
            &staged::build_corner_move_table(
                4,
                &CORNER4_BLOCKS,
                CORNER4_RANK,
                81,
                &NO_D_MOVES,
                &t.md,
            ),
            &[0],
        );
        let pair15 = std::array::from_fn(|k| {
            staged::build_pair_db(4 + k as u8, 8 + k as u8, &NO_D_MOVES, &t.md)
        });

        struct CornerProblem<'a> {
            t: &'a Tables,
            c15: &'a [u8],
            pair15: &'a [Vec<u8>; 4],
        }

        impl SearchProblem for CornerProblem<'_> {
            type Node = CubeState;

            fn num_moves(&self) -> usize {
                NO_D_MOVES.len()
            }

            fn is_goal(&self, node: &CubeState) -> bool {
                is_f2l_solved(node)
                    && node.eo[0..4] == [0; 4]
                    && node.cp[0..4] == U_IDS
                    && node.co[0..4] == [0; 4]
            }

            fn heuristic(&self, node: &CubeState) -> u8 {
                let e_pos = edge_pos_map(node);
                let c_pos = corner_pos_map(node);
                let mut h = pdb::lookup(self.c15, corner4_idx_at(node, &c_pos, &U_IDS) as usize);
                h = h.max(pdb::lookup(
                    &self.t.cross15,
                    edge4_idx_at(node, &e_pos, &CROSS_IDS) as usize,
                ));
                for (k, db) in self.pair15.iter().enumerate() {
                    h = h.max(pdb::lookup(
                        db,
                        pair_idx_at(node, &c_pos, &e_pos, 4 + k as u8, 8 + k as u8) as usize,
                    ));
                }
                h.max(pdb::lookup(
                    &self.t.eori15,
                    staged::edge_ori_index(&node.eo) as usize,
                ))
            }

            fn step(&self, node: &CubeState, move_index: usize) -> CubeState {
                staged::fast_apply(node, NO_D_MOVES[move_index] as usize, &self.t.md)
            }

            fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
                staged::prunes_append_pair(path, NO_D_MOVES[move_index])
            }

            fn move_id(&self, move_index: usize) -> u8 {
                NO_D_MOVES[move_index]
            }
        }

        /// Corner sub-search variant over ALL 18 moves, heuristics from the
        /// production 18-move-metric tables.
        struct Corner18Problem<'a> {
            t: &'a Tables,
        }

        impl SearchProblem for Corner18Problem<'_> {
            type Node = CubeState;

            fn num_moves(&self) -> usize {
                FACE_MOVES.len()
            }

            fn is_goal(&self, node: &CubeState) -> bool {
                is_f2l_solved(node)
                    && node.eo[0..4] == [0; 4]
                    && node.cp[0..4] == U_IDS
                    && node.co[0..4] == [0; 4]
            }

            fn heuristic(&self, node: &CubeState) -> u8 {
                let e_pos = edge_pos_map(node);
                let c_pos = corner_pos_map(node);
                let mut h = pdb::lookup(
                    &self.t.ucorner18,
                    corner4_idx_at(node, &c_pos, &U_IDS) as usize,
                );
                h = h.max(pdb::lookup(
                    &self.t.cross18,
                    edge4_idx_at(node, &e_pos, &CROSS_IDS) as usize,
                ));
                for (k, db) in self.t.pair18.iter().enumerate() {
                    h = h.max(pdb::lookup(
                        db,
                        pair_idx_at(node, &c_pos, &e_pos, 4 + k as u8, 8 + k as u8) as usize,
                    ));
                }
                h.max(pdb::lookup(
                    &self.t.eori18,
                    staged::edge_ori_index(&node.eo) as usize,
                ))
            }

            fn step(&self, node: &CubeState, move_index: usize) -> CubeState {
                staged::fast_apply(node, FACE_MOVES[move_index] as usize, &self.t.md)
            }

            fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
                staged::prunes_append_pair(path, FACE_MOVES[move_index])
            }

            fn move_id(&self, move_index: usize) -> u8 {
                FACE_MOVES[move_index]
            }
        }

        struct EdgeProblem<'a> {
            t: &'a Tables,
        }

        impl SearchProblem for EdgeProblem<'_> {
            type Node = CubeState;

            fn num_moves(&self) -> usize {
                FACE_MOVES.len()
            }

            fn is_goal(&self, node: &CubeState) -> bool {
                node.is_solved()
            }

            fn heuristic(&self, node: &CubeState) -> u8 {
                let e_pos = edge_pos_map(node);
                let c_pos = corner_pos_map(node);
                pdb::lookup(&self.t.uedgeperm18, uedge_perm_idx(&e_pos) as usize)
                    .max(pdb::lookup(
                        &self.t.ucorner18,
                        corner4_idx_at(node, &c_pos, &U_IDS) as usize,
                    ))
                    .max(pdb::lookup(
                        &self.t.eori18,
                        staged::edge_ori_index(&node.eo) as usize,
                    ))
            }

            fn step(&self, node: &CubeState, move_index: usize) -> CubeState {
                staged::fast_apply(node, FACE_MOVES[move_index] as usize, &self.t.md)
            }

            fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
                staged::prunes_append_pair(path, FACE_MOVES[move_index])
            }

            fn move_id(&self, move_index: usize) -> u8 {
                FACE_MOVES[move_index]
            }
        }

        let stop = AtomicBool::new(false);
        let far = Instant::now() + std::time::Duration::from_secs(600);
        for seed in [2u64, 4, 5, 6, 8] {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let mut cur = walked(&mut rng, 20);
            // Stages 1-2 with the production sub-searches (fast), leaving
            // cur at the exact zbll input.
            for (kind, pair) in [
                (StageKind::Cross, 0usize),
                (StageKind::F2l, 0),
                (StageKind::F2l, 1),
                (StageKind::F2l, 2),
                (StageKind::F2l, 3),
                (StageKind::EoFix, 0),
            ] {
                let spec = StageSpec {
                    kind,
                    pair,
                    moves: if kind == StageKind::EoFix {
                        &NO_D_MOVES
                    } else {
                        &FACE_MOVES
                    },
                    max_depth: STAGE_MAX_DEPTH,
                };
                let path = run_stage(&t, &spec, &cur, far, &stop)
                    .unwrap_or_else(|e| panic!("seed {seed} substep: {e}"));
                commit_path(&spec, &path, &mut cur, &mut Vec::new())
                    .unwrap_or_else(|e| panic!("seed {seed} commit: {e}"));
            }
            // Sub-search A: corners (perm+ori) over the 15 non-D moves.
            let corner_problem = CornerProblem {
                t: &t,
                c15: &c15,
                pair15: &pair15,
            };
            let limits = Limits {
                deadline: Instant::now() + std::time::Duration::from_secs(120),
                stop: &stop,
                max_depth: STAGE_MAX_DEPTH,
                sort_children: true,
            };
            let t0 = Instant::now();
            let a = match search::ida_star(&corner_problem, &cur, &limits) {
                search::Outcome::Solved(path) => path,
                other => {
                    println!(
                        "seed {seed}: corner subsearch {other:?} after {} ms",
                        t0.elapsed().as_millis()
                    );
                    continue;
                }
            };
            let a_ms = t0.elapsed().as_millis();
            // Variant: the same corner subsearch over ALL 18 moves with the
            // production 18-move-metric tables (ucorner18/cross18/pair18/
            // eori18) — does D-move freedom close the preservation gap?
            let corner18_problem = Corner18Problem { t: &t };
            let limits18 = Limits {
                deadline: Instant::now() + std::time::Duration::from_secs(120),
                stop: &stop,
                max_depth: STAGE_MAX_DEPTH,
                sort_children: true,
            };
            let t2 = Instant::now();
            match search::ida_star(&corner18_problem, &cur, &limits18) {
                search::Outcome::Solved(path) => println!(
                    "seed {seed}: corner subsearch ALL-18 variant: {} moves in {} ms",
                    path.len(),
                    t2.elapsed().as_millis()
                ),
                other => println!(
                    "seed {seed}: corner ALL-18 variant {other:?} after {} ms",
                    t2.elapsed().as_millis()
                ),
            }
            let mut mid = cur;
            for &id in &a {
                mid = staged::fast_apply(&mid, id as usize, &t.md);
            }
            // Sub-search B: U-edge permutation over all 18 moves.
            let edge_problem = EdgeProblem { t: &t };
            let limits = Limits {
                deadline: Instant::now() + std::time::Duration::from_secs(120),
                stop: &stop,
                max_depth: STAGE_MAX_DEPTH,
                sort_children: true,
            };
            let t1 = Instant::now();
            let b = match search::ida_star(&edge_problem, &mid, &limits) {
                search::Outcome::Solved(path) => path,
                other => {
                    println!(
                        "seed {seed}: edge subsearch {other:?} after {} ms",
                        t1.elapsed().as_millis()
                    );
                    continue;
                }
            };
            let b_ms = t1.elapsed().as_millis();
            let mut done = mid;
            for &id in &b {
                done = staged::fast_apply(&done, id as usize, &t.md);
            }
            assert!(done.is_solved(), "seed {seed}: split must reach solved");
            println!(
                "seed {seed}: split zbll {} + {} = {} moves in {a_ms} + {b_ms} ms",
                a.len(),
                b.len(),
                a.len() + b.len()
            );
        }
    }

    /// Scenario C of the gate diagnostic (run with --ignored --nocapture;
    /// NOT wired into solve() or the tables cache): an internally split
    /// zbll stage in the cfop OLL+PLL shape, algorithm-table-free —
    /// sub-search A orients the last layer (co + eo; the eo part is
    /// already zero at the zbll input) over the 15 non-D moves with the
    /// full cfop OLL heuristic (orientation PDBs incl. the joint
    /// corner x edge orientation table); sub-search B solves the remaining
    /// pure permutation over all 18 moves where the joint corner x edge
    /// permutation PDB is EXACT (an orientation-solved state is fully
    /// described by that projection). Measures the fully proven-machinery
    /// option for the gate decision.
    #[test]
    #[ignore]
    fn gate_diagnostic_oll_pll_split() {
        let t = tables();
        let md = &t.md;
        // cfop's OLL heuristic set, all over the 15 non-D moves.
        let c15 =
            staged::build_corner_move_table(4, &CORNER4_BLOCKS, CORNER4_RANK, 81, &NO_D_MOVES, md);
        let e15 = staged::build_edge_move_table(4, &EDGE4_BLOCKS, EDGE4_RANK, 16, &NO_D_MOVES, md);
        let oll_c =
            staged::bfs_seeded(&c15, &(0..CORNER4_RANK).map(|r| r * 81).collect::<Vec<_>>());
        let oll_e = staged::bfs_seeded(&e15, &(0..EDGE4_RANK).map(|r| r * 16).collect::<Vec<_>>());
        let t_c = cfop_style_ori_transitions_corner(&NO_D_MOVES, md);
        let t_e = edge_ori_transitions(&NO_D_MOVES, md);
        let ori_c = pdb::bfs_distances(2_187, &t_c, 0);
        let ori_e = pdb::bfs_distances(ORI_E_ENTRIES, &t_e, 0);
        let ori_both = pdb::bfs_joint(2_187, ORI_E_ENTRIES, &t_c, &t_e, (0, 0));
        let pair15 = std::array::from_fn(|k| {
            staged::build_pair_db(4 + k as u8, 8 + k as u8, &NO_D_MOVES, md)
        });
        // Joint permutation PDB over all 18 moves (exact on
        // orientation-solved states).
        let joint = pdb::bfs_joint(
            CORNER4_RANK as usize,
            EDGE4_RANK as usize,
            &staged::transpose(&staged::build_corner_perm_table(
                4,
                &CORNER4_BLOCKS,
                CORNER4_RANK,
                &FACE_MOVES,
                md,
            )),
            &staged::transpose(&staged::build_edge_perm_table(
                4,
                &EDGE4_BLOCKS,
                EDGE4_RANK,
                &FACE_MOVES,
                md,
            )),
            (0, 0),
        );

        struct OrientProblem<'a> {
            t: &'a Tables,
            oll_c: &'a [u8],
            oll_e: &'a [u8],
            ori_c: &'a [u8],
            ori_e: &'a [u8],
            ori_both: &'a [u8],
            pair15: &'a [Vec<u8>; 4],
        }

        impl SearchProblem for OrientProblem<'_> {
            type Node = CubeState;

            fn num_moves(&self) -> usize {
                NO_D_MOVES.len()
            }

            fn is_goal(&self, node: &CubeState) -> bool {
                is_f2l_solved(node) && node.co == [0; 8] && node.eo == [0; 12]
            }

            fn heuristic(&self, node: &CubeState) -> u8 {
                let e_pos = edge_pos_map(node);
                let c_pos = corner_pos_map(node);
                let mut h = pdb::lookup(self.oll_c, corner4_idx_at(node, &c_pos, &U_IDS) as usize);
                h = h.max(pdb::lookup(
                    self.oll_e,
                    edge4_idx_at(node, &e_pos, &U_IDS) as usize,
                ));
                h = h.max(pdb::lookup(
                    self.ori_c,
                    staged::corner_ori_index(&node.co) as usize,
                ));
                h = h.max(pdb::lookup(
                    self.ori_e,
                    staged::edge_ori_index(&node.eo) as usize,
                ));
                h = h.max(pdb::lookup(
                    self.ori_both,
                    (staged::corner_ori_index(&node.co) * ORI_E_ENTRIES as u32
                        + staged::edge_ori_index(&node.eo)) as usize,
                ));
                h = h.max(pdb::lookup(
                    &self.t.cross15,
                    edge4_idx_at(node, &e_pos, &CROSS_IDS) as usize,
                ));
                for (k, db) in self.pair15.iter().enumerate() {
                    h = h.max(pdb::lookup(
                        db,
                        pair_idx_at(node, &c_pos, &e_pos, 4 + k as u8, 8 + k as u8) as usize,
                    ));
                }
                h
            }

            fn step(&self, node: &CubeState, move_index: usize) -> CubeState {
                staged::fast_apply(node, NO_D_MOVES[move_index] as usize, &self.t.md)
            }

            fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
                staged::prunes_append_pair(path, NO_D_MOVES[move_index])
            }

            fn move_id(&self, move_index: usize) -> u8 {
                NO_D_MOVES[move_index]
            }
        }

        struct PermProblem<'a> {
            t: &'a Tables,
            joint: &'a [u8],
        }

        impl SearchProblem for PermProblem<'_> {
            type Node = CubeState;

            fn num_moves(&self) -> usize {
                FACE_MOVES.len()
            }

            fn is_goal(&self, node: &CubeState) -> bool {
                node.is_solved()
            }

            fn heuristic(&self, node: &CubeState) -> u8 {
                let c_pos = corner_pos_map(node);
                let e_pos = edge_pos_map(node);
                let mut c4 = [0u8; 6];
                let mut e4 = [0u8; 6];
                for (d, &c) in U_IDS.iter().enumerate() {
                    c4[d] = c_pos[c as usize];
                    e4[d] = e_pos[c as usize];
                }
                pdb::lookup(
                    self.joint,
                    (staged::rank_perm(&c4, 4, &CORNER4_BLOCKS) * EDGE4_RANK
                        + staged::rank_perm(&e4, 4, &EDGE4_BLOCKS)) as usize,
                )
            }

            fn step(&self, node: &CubeState, move_index: usize) -> CubeState {
                staged::fast_apply(node, FACE_MOVES[move_index] as usize, &self.t.md)
            }

            fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
                staged::prunes_append_pair(path, FACE_MOVES[move_index])
            }

            fn move_id(&self, move_index: usize) -> u8 {
                FACE_MOVES[move_index]
            }
        }

        let stop = AtomicBool::new(false);
        let far = Instant::now() + std::time::Duration::from_secs(600);
        for seed in [2u64, 4, 5, 6, 8] {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let mut cur = walked(&mut rng, 20);
            for (kind, pair) in [
                (StageKind::Cross, 0usize),
                (StageKind::F2l, 0),
                (StageKind::F2l, 1),
                (StageKind::F2l, 2),
                (StageKind::F2l, 3),
                (StageKind::EoFix, 0),
            ] {
                let spec = StageSpec {
                    kind,
                    pair,
                    moves: if kind == StageKind::EoFix {
                        &NO_D_MOVES
                    } else {
                        &FACE_MOVES
                    },
                    max_depth: STAGE_MAX_DEPTH,
                };
                let path = run_stage(&t, &spec, &cur, far, &stop)
                    .unwrap_or_else(|e| panic!("seed {seed} substep: {e}"));
                commit_path(&spec, &path, &mut cur, &mut Vec::new())
                    .unwrap_or_else(|e| panic!("seed {seed} commit: {e}"));
            }
            let orient_problem = OrientProblem {
                t: &t,
                oll_c: &oll_c,
                oll_e: &oll_e,
                ori_c: &ori_c,
                ori_e: &ori_e,
                ori_both: &ori_both,
                pair15: &pair15,
            };
            let limits = Limits {
                deadline: Instant::now() + std::time::Duration::from_secs(120),
                stop: &stop,
                max_depth: STAGE_MAX_DEPTH,
                sort_children: true,
            };
            let t0 = Instant::now();
            let a = match search::ida_star(&orient_problem, &cur, &limits) {
                search::Outcome::Solved(path) => path,
                other => {
                    println!(
                        "seed {seed}: orient subsearch {other:?} after {} ms",
                        t0.elapsed().as_millis()
                    );
                    continue;
                }
            };
            let a_ms = t0.elapsed().as_millis();
            let mut mid = cur;
            for &id in &a {
                mid = staged::fast_apply(&mid, id as usize, md);
            }
            let perm_problem = PermProblem {
                t: &t,
                joint: &joint,
            };
            let limits = Limits {
                deadline: Instant::now() + std::time::Duration::from_secs(120),
                stop: &stop,
                max_depth: STAGE_MAX_DEPTH,
                sort_children: true,
            };
            let t1 = Instant::now();
            let b = match search::ida_star(&perm_problem, &mid, &limits) {
                search::Outcome::Solved(path) => path,
                other => {
                    println!(
                        "seed {seed}: perm subsearch {other:?} after {} ms",
                        t1.elapsed().as_millis()
                    );
                    continue;
                }
            };
            let b_ms = t1.elapsed().as_millis();
            let mut done = mid;
            for &id in &b {
                done = staged::fast_apply(&done, id as usize, md);
            }
            assert!(done.is_solved(), "seed {seed}: split must reach solved");
            println!(
                "seed {seed}: oll+pll split zbll {} + {} = {} moves in {a_ms} + {b_ms} ms",
                a.len(),
                b.len(),
                a.len() + b.len()
            );
        }
    }

    /// Corner-orientation-space move transitions (the cfop
    /// `ori_corner_transitions` shape, duplicated because zb must not
    /// import another solver's internals).
    fn cfop_style_ori_transitions_corner(moves: &[u8], md: &staged::MoveData) -> Vec<Vec<u32>> {
        moves
            .iter()
            .map(|&mv| {
                let m = mv as usize;
                (0..2_187u32)
                    .map(|r| {
                        let mut co = [0u8; 8];
                        staged::unrank_corner_ori(r, &mut co);
                        let out: [u8; 8] = std::array::from_fn(|p| {
                            (co[md.src_cp[m][p] as usize] + md.add_co[m][p]) % 3
                        });
                        staged::corner_ori_index(&out)
                    })
                    .collect()
            })
            .collect()
    }

    /// Diagnostic (run with --ignored --nocapture): table coverage stats.
    #[test]
    #[ignore]
    fn table_coverage_stats() {
        let t = tables();
        let stats = |db: &[u8]| -> (usize, u8) {
            let mut visited = 0usize;
            let mut max = 0u8;
            for &v in db {
                if v != pdb::UNREACHABLE {
                    visited += 1;
                    max = max.max(v);
                }
            }
            (visited, max)
        };
        println!("cross18 {:?}", stats(&t.cross18));
        println!("cross15 {:?}", stats(&t.cross15));
        println!("pair18_0 {:?}", stats(&t.pair18[0]));
        println!("pair15_3 {:?}", stats(&t.pair15_3));
        println!("eori15 {:?}", stats(&t.eori15));
        println!("eori18 {:?}", stats(&t.eori18));
        println!("ucorner18 {:?}", stats(&t.ucorner18));
        println!("uedgeperm18 {:?}", stats(&t.uedgeperm18));
    }
}
