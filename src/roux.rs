//! Roux solver: First block → Second block → CMLL → LSE.
//!
//! Port of the audited C++ `src/solvers/roux/` (four per-stage IDA* searches
//! over the full cubie state, pattern-database heuristics, M kept native).
//! Stage predicates, move sets, table layouts and the three-layer
//! verification invariant mirror the C++ solver; see the stage predicates
//! below for the exact block definitions.
//!
//! ## CMLL deviation: {R,L,U} fast path (the tail-defect fix)
//!
//! The C++ stage searches all 18 face moves guided by `max(fb, sb, cmll)` —
//! admissible but not exact for the joint "solve the U corners while
//! restoring the right block" problem. The final IDA* iterations then
//! explode: this is the measured C++ defect (04-baseline.md, ~2% of depth-20
//! scrambles time out, e.g. seed 11; the Rust port reproduced 4/50 at the
//! CLI's 5 s budget, all inside the CMLL stage). The fix here: the stage
//! first searches the 9-move subset {R, R', R2, L, L', L2, U, U', U2},
//! guided by a PDB built over that same subset (exact for the U-corner
//! projection in the restricted metric). The subset is chosen so the
//! heuristic is never blind: R and L together reach all 8 corner slots (a
//! 2-gen {R,U} set was tried first and REJECTED — its corner-position group
//! covers only 120 of the 360 U-corner arrangements, leaving 2/3 of inputs
//! with an unreachable goal projection and a blind h=0 search), and none of
//! R/L/U flips edges, so no orientation obstruction exists for CMLL inputs.
//! The restricted search is entered only when the input projects onto a
//! visited fast-table entry (checked at the root; the pinned fast table
//! covers the whole U-corner pattern space, so L moves breaking FB mid-search
//! is immaterial — nothing relies on preserving it), and exhaustion falls
//! back to the full C++ search; the per-stage caps equal the reference's
//! `stageLimit` (default 20, `src/core/interface.hpp:12`), so search
//! completeness matches the reference solver.
//!
//! ## The LSE table covers exactly the reachable component
//!
//! The LSE distance table is BFS over the abstract space (6-edge slot
//! permutation 720 × eo 64 × centreRot 4 × cornerRot 4 = 737,280) seeded at
//! the solved abstract state. Exactly one quarter of that space is
//! reachable, and the reachable set is characterized by two invariants
//! (both preserved by M/U, both zero at the goal):
//!
//! 1. even eo parity over the 6 LSE edges — M flips exactly the four
//!    M-slice edges among them, U flips none;
//! 2. `parity(edge permutation) == (centreRot + cornerRot) % 2` — every M
//!    and every U is an odd 4-cycle of LSE edges and advances exactly one
//!    of the two rotations by one step.
//!
//! So the 184,320 visited entries are COMPLETE coverage of the reachable
//! component, not a truncated BFS. Every CMLL-solved state (the entire LSE
//! search space) satisfies both invariants and projects onto a visited
//! entry, so the LSE heuristic is exact and sentinel-free on everything the
//! LSE stage can reach — pinned by tests below.
//!
//! ## Internal move id space
//!
//! The crate's public `MoveId` space stays 0..18. Internally the LSE stage
//! uses pseudo-ids 18/19/20 for M/M'/M2 (the C++ solver's choice); they are
//! never exposed — solutions carry [`Move`] tokens (`Face::M`). The shared
//! `pruning` rules are reused unchanged: pseudo face id 6 makes the
//! same-face merge apply to M/M'/M2, and the opposite-face rewrite can
//! never fire because its partner (face 3 = D) never appears in an LSE
//! path — M and D do not commute, so they must not meet there.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Instant;

use crate::cube::CubeState;
use crate::error::SolveError;
use crate::moves::{Amount, Face, Move, MoveId};
use crate::pdb;
use crate::pruning;
use crate::search::{self, Limits, SearchProblem};
use crate::tempcache;

// --- Pattern-space constants (mirrors solver.cpp:206-218) ---

/// Rank blocks: P(n-d-1, k-d-1) per pattern depth (factorial number system).
const CORNER2_BLOCKS: [u32; 6] = [7, 1, 0, 0, 0, 0];
const EDGE3_BLOCKS: [u32; 6] = [110, 10, 1, 0, 0, 0];
const CORNER4_BLOCKS: [u32; 6] = [210, 30, 5, 1, 0, 0];
const LSE_BLOCKS: [u32; 6] = [120, 24, 6, 2, 1, 1];

const CORNER2_RANK: u32 = 56; // P(8, 2)
const EDGE3_RANK: u32 = 1320; // P(12, 3)
const CORNER4_RANK: u32 = 1680; // P(8, 4)

const CORNER2_ENTRIES: u32 = 504; // 56 * 9
const EDGE3_ENTRIES: u32 = 10560; // 1320 * 8
const BLOCK_ENTRIES: u32 = CORNER2_ENTRIES * EDGE3_ENTRIES; // 5,322,240
const CORNER4_ENTRIES: u32 = 136_080; // 1680 * 81
const LSE_EDGE_ENTRIES: u32 = 46_080; // 720 * 64
const LSE_ENTRIES: u32 = 737_280; // 46080 * 4 * 4

// Cubies per pattern (positions/cubies share the Kociemba ordering).
const FB_CORNERS: [u8; 2] = [5, 6]; // DLF, DBL
const FB_EDGES: [u8; 3] = [6, 9, 10]; // DL, FL, BL
const SB_CORNERS: [u8; 2] = [4, 7]; // DFR, DRB
const SB_EDGES: [u8; 3] = [4, 8, 11]; // DR, FR, BR
const LSE_EDGES: [u8; 6] = [0, 1, 2, 3, 5, 7]; // UR, UF, UL, UB, DF, DB
/// LSE edge slots: slot -> edge position.
const LSE_SLOT_POS: [u8; 6] = [0, 1, 2, 3, 5, 7];

/// Edge position -> LSE slot (-1 = not an LSE slot).
fn lse_pos_slot(p: usize) -> u8 {
    match p {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        5 => 4,
        7 => 5,
        _ => panic!("position {p} is not an LSE slot"),
    }
}

/// Internal move ids: 0..18 are the crate's face MoveIds, then M, M', M2.
const LSE_MOVES: [u8; 6] = [18, 19, 20, 0, 1, 2]; // M, M', M2, U, U', U2
/// CMLL fast-path subset: R, R', R2, L, L', L2, U, U', U2. R and L together
/// reach all 8 corner slots (a 2-gen {R,U} set cannot: its corner-position
/// group misses 2/3 of the U-corner arrangements), L twists corners, and
/// none of the three flips edges — no orientation obstruction for CMLL
/// inputs (the right-block edges are home with eo=0 there).
const CMLL_FAST_MOVES: [u8; 9] = [3, 4, 5, 12, 13, 14, 0, 1, 2];
const FACE_MOVE_IDS: [u8; 18] = face_move_ids();

const fn face_move_ids() -> [u8; 18] {
    let mut ids = [0u8; 18];
    let mut i = 0;
    while i < 18 {
        ids[i] = i as u8;
        i += 1;
    }
    ids
}

// --- Per-stage search depth caps ---
//
// All four caps mirror the C++ oracle exactly: `SolveOptions::max_depth{20}`
// (`src/core/interface.hpp:12`) is passed as `stageLimit` to every `runStage`
// (`src/solvers/roux/solver.cpp:902`, calls at :917/:935/:953/:970), so a
// stage with optimal depth 17..20 must be searched, not reported as Timeout.
// FB and LSE provably never reach the cap (exact pattern tables, pinned
// maxima 9 and 20); the SB/CMLL diameters are empirical only, so the cap is
// what bounds them. Exhaustion maps to Timeout, matching the C++ over-limit
// mapping (solver.cpp:844-859).
const FB_MAX_DEPTH: u8 = 20;
const SB_MAX_DEPTH: u8 = 20;
const CMLL_MAX_DEPTH: u8 = 20;
/// The fast-set CMLL diameter is well under this (pinned max distance 10 in
/// the fast PDB); the full-set fallback uses [`CMLL_MAX_DEPTH`]. Exhaustion
/// of the restricted search always falls back, so this cap never gates
/// completeness.
const CMLL_FAST_MAX_DEPTH: u8 = 16;
const LSE_MAX_DEPTH: u8 = 20;

// --- Derived rotation tables (replaces the C++ hardcoded constants) ---

/// `U_CORNER_ROT[k][p]` = cubie at U position p in U^k(solved).
fn derive_u_corner_rot() -> [[u8; 4]; 4] {
    let mut out = [[0u8; 4]; 4];
    let mut s = CubeState::SOLVED;
    for (k, row) in out.iter_mut().enumerate() {
        row.copy_from_slice(&s.cp[0..4]);
        if k < 3 {
            s.apply(Move::from(MoveId::new(0).expect("U id")))
                .expect("U keeps states valid");
        }
    }
    out
}

/// `M_CENTRE_ROT[k][f]` = centre cubie at face f in M^k(solved).
fn derive_m_centre_rot() -> [[u8; 6]; 4] {
    let mut out = [[0u8; 6]; 4];
    let mut s = CubeState::SOLVED;
    for (k, row) in out.iter_mut().enumerate() {
        row.copy_from_slice(&s.centers);
        if k < 3 {
            s.apply(Move {
                face: Face::M,
                amount: Amount::Clockwise,
            })
            .expect("M keeps states valid");
        }
    }
    out
}

fn u_rot() -> &'static [[u8; 4]; 4] {
    static T: OnceLock<[[u8; 4]; 4]> = OnceLock::new();
    T.get_or_init(derive_u_corner_rot)
}

fn m_rot() -> &'static [[u8; 6]; 4] {
    static T: OnceLock<[[u8; 6]; 4]> = OnceLock::new();
    T.get_or_init(derive_m_centre_rot)
}

fn centre_rot_of(s: &CubeState) -> Option<u8> {
    let mr = m_rot();
    (0..4).find(|&k| s.centers == mr[k]).map(|k| k as u8)
}

fn corner_rot_of(s: &CubeState) -> Option<u8> {
    if s.co[0..4].iter().any(|&c| c != 0) {
        return None;
    }
    let ur = u_rot();
    (0..4).find(|&k| s.cp[0..4] == ur[k]).map(|k| k as u8)
}

// --- Internal move machinery ---

/// The `Move` token for an internal move id (0..18 face ids, 18..21 = M/M'/M2).
fn internal_move(id: u8) -> Move {
    if let Some(mid) = MoveId::new(id) {
        Move::from(mid)
    } else {
        Move {
            face: Face::M,
            amount: match id {
                19 => Amount::Counter,
                20 => Amount::Double,
                _ => Amount::Clockwise,
            },
        }
    }
}

/// Raw per-move transformation arrays derived from the core (C++
/// `MoveData`): `src` is the position a destination reads from, `add` the
/// orientation delta it picks up — exactly `cube::apply`'s compose
/// semantics, pre-extracted so the search never re-validates states.
struct MoveData {
    src_cp: [[u8; 8]; 21],
    add_co: [[u8; 8]; 21],
    dest_cp: [[u8; 8]; 21],
    src_ep: [[u8; 12]; 21],
    add_eo: [[u8; 12]; 21],
    dest_ep: [[u8; 12]; 21],
    src_cent: [[u8; 6]; 21],
}

fn move_state(m: Move) -> CubeState {
    let mut s = CubeState::SOLVED;
    s.apply(m).expect("base move keeps the solved cube valid");
    s
}

fn build_move_data() -> MoveData {
    let mut md = MoveData {
        src_cp: std::array::from_fn(|_| [0u8; 8]),
        add_co: std::array::from_fn(|_| [0u8; 8]),
        dest_cp: std::array::from_fn(|_| [0u8; 8]),
        src_ep: std::array::from_fn(|_| [0u8; 12]),
        add_eo: std::array::from_fn(|_| [0u8; 12]),
        dest_ep: std::array::from_fn(|_| [0u8; 12]),
        src_cent: std::array::from_fn(|_| [0u8; 6]),
    };
    for mi in 0..21usize {
        let t = move_state(internal_move(mi as u8));
        for p in 0..8usize {
            md.src_cp[mi][p] = t.cp[p];
            md.add_co[mi][p] = t.co[p];
        }
        for p in 0..12usize {
            md.src_ep[mi][p] = t.ep[p];
            md.add_eo[mi][p] = t.eo[p];
        }
        for f in 0..6usize {
            md.src_cent[mi][f] = t.centers[f];
        }
    }
    for mi in 0..21usize {
        for p in 0..8usize {
            md.dest_cp[mi][md.src_cp[mi][p] as usize] = p as u8;
        }
        for p in 0..12usize {
            md.dest_ep[mi][md.src_ep[mi][p] as usize] = p as u8;
        }
    }
    md
}

/// Apply an internal move without re-validating (states stay valid
/// inductively: the input is validated and moves preserve validity).
fn fast_apply(s: &CubeState, mi: usize, md: &MoveData) -> CubeState {
    CubeState {
        cp: std::array::from_fn(|p| s.cp[md.src_cp[mi][p] as usize]),
        co: std::array::from_fn(|p| (s.co[md.src_cp[mi][p] as usize] + md.add_co[mi][p]) % 3),
        ep: std::array::from_fn(|p| s.ep[md.src_ep[mi][p] as usize]),
        eo: std::array::from_fn(|p| s.eo[md.src_ep[mi][p] as usize] ^ md.add_eo[mi][p]),
        centers: std::array::from_fn(|f| s.centers[md.src_cent[mi][f] as usize]),
    }
}

// --- Pattern indices ---

fn find_corner_pos(s: &CubeState, cubie: u8) -> usize {
    s.cp.iter()
        .position(|&c| c == cubie)
        .expect("tracked corner cubie exists in a valid state")
}

fn find_edge_pos(s: &CubeState, cubie: u8) -> usize {
    s.ep.iter()
        .position(|&e| e == cubie)
        .expect("tracked edge cubie exists in a valid state")
}

/// Lehmer rank of a k-tuple of distinct values over n (C++ `rankPerm`).
fn rank_perm(pos: &[u8], n: usize, k: usize, blocks: &[u32; 6]) -> u32 {
    let mut rank = 0u32;
    let mut used = [false; 12];
    for d in 0..k {
        let p = pos[d] as usize;
        let cnt = used[..p].iter().filter(|&&u| !u).count();
        rank += cnt as u32 * blocks[d];
        used[p] = true;
    }
    let _ = n;
    rank
}

/// Inverse of [`rank_perm`] (C++ `unrankPerm`).
fn unrank_perm(rank: u32, n: usize, k: usize, blocks: &[u32; 6], pos: &mut [u8; 6]) {
    let mut used = [false; 12];
    let mut r = rank;
    for d in 0..k {
        let block = blocks[d];
        let kk = r / block;
        r %= block;
        let mut seen = 0u32;
        let mut val = 0usize;
        for (v, &u) in used.iter().enumerate().take(n) {
            if !u {
                if seen == kk {
                    val = v;
                    break;
                }
                seen += 1;
            }
        }
        pos[d] = val as u8;
        used[val] = true;
    }
}

fn corner_orient_idx(ori: &[u8], k: usize) -> u32 {
    let mut idx = 0u32;
    let mut mult = 1u32;
    for &o in ori.iter().take(k) {
        idx += u32::from(o) * mult;
        mult *= 3;
    }
    idx
}

fn unrank_corner_orient(idx: u32, k: usize, ori: &mut [u8]) {
    let mut v = idx;
    for slot in ori.iter_mut().take(k) {
        *slot = (v % 3) as u8;
        v /= 3;
    }
}

fn edge_orient_bits(ori: &[u8], k: usize) -> u32 {
    let mut bits = 0u32;
    for (d, &o) in ori.iter().take(k).enumerate() {
        if o != 0 {
            bits |= 1 << d;
        }
    }
    bits
}

fn unrank_edge_bits(bits: u32, k: usize, ori: &mut [u8]) {
    for (d, slot) in ori.iter_mut().take(k).enumerate() {
        *slot = ((bits >> d) & 1) as u8;
    }
}

/// Combined (2-corner × 3-edge) block pattern index.
fn block_index(s: &CubeState, corners: &[u8; 2], edges: &[u8; 3]) -> usize {
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    for (d, &c) in corners.iter().enumerate() {
        let at = find_corner_pos(s, c);
        pos[d] = at as u8;
        ori[d] = s.co[at];
    }
    let c_idx = rank_perm(&pos, 8, 2, &CORNER2_BLOCKS) * 9 + corner_orient_idx(&ori, 2);
    for (d, &e) in edges.iter().enumerate() {
        let at = find_edge_pos(s, e);
        pos[d] = at as u8;
        ori[d] = s.eo[at];
    }
    let e_idx = rank_perm(&pos, 12, 3, &EDGE3_BLOCKS) * 8 + edge_orient_bits(&ori, 3);
    (c_idx * EDGE3_ENTRIES + e_idx) as usize
}

/// CMLL pattern index: positions of the 4 U corners among 8 slots × co (81).
fn cmll_idx(s: &CubeState) -> u32 {
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    for (d, &c) in [0u8, 1, 2, 3].iter().enumerate() {
        let at = find_corner_pos(s, c);
        pos[d] = at as u8;
        ori[d] = s.co[at];
    }
    rank_perm(&pos, 8, 4, &CORNER4_BLOCKS) * 81 + corner_orient_idx(&ori, 4)
}

/// LSE edge pattern index: slot permutation rank × eo bits (720 × 64).
fn lse_edge_idx(s: &CubeState) -> u32 {
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    for (d, &c) in LSE_EDGES.iter().enumerate() {
        let at = find_edge_pos(s, c);
        pos[d] = lse_pos_slot(at);
        ori[d] = s.eo[at];
    }
    rank_perm(&pos, 6, 6, &LSE_BLOCKS) * 64 + edge_orient_bits(&ori, 6)
}

// --- Stage predicates (public: the test-side verification contract) ---

/// L 1x2x3 block: L centre + corners DLF/DBL + edges DL/FL/BL all home.
pub fn is_first_block_solved(s: &CubeState) -> bool {
    s.centers[4] == 4
        && s.cp[5] == 5
        && s.co[5] == 0
        && s.cp[6] == 6
        && s.co[6] == 0
        && s.ep[6] == 6
        && s.eo[6] == 0
        && s.ep[9] == 9
        && s.eo[9] == 0
        && s.ep[10] == 10
        && s.eo[10] == 0
}

/// R 1x2x3 block on top of a solved first block.
pub fn is_second_block_solved(s: &CubeState) -> bool {
    is_first_block_solved(s)
        && s.centers[1] == 1
        && s.cp[4] == 4
        && s.co[4] == 0
        && s.cp[7] == 7
        && s.co[7] == 0
        && s.ep[4] == 4
        && s.eo[4] == 0
        && s.ep[8] == 8
        && s.eo[8] == 0
        && s.ep[11] == 11
        && s.eo[11] == 0
}

/// Blocks preserved and the 4 U corners solved up to a whole U rotation
/// (orientation must be zero: M never twists corners, so LSE cannot fix it).
pub fn is_cmll_solved(s: &CubeState) -> bool {
    if !is_second_block_solved(s) {
        return false;
    }
    if s.co[0..4].iter().any(|&c| c != 0) {
        return false;
    }
    let ur = u_rot();
    (0..4).any(|k| s.cp[0..4] == ur[k])
}

/// LSE stage goal: the solved cube (including centres).
pub fn is_lse_solved(s: &CubeState) -> bool {
    s.is_solved()
}

// --- Pattern move tables and BFS tables ---

/// Per-state rows: `table[state][move_index]` (C++ table layout).
fn build_corner_move_table(
    k: usize,
    blocks: &[u32; 6],
    rank_entries: u32,
    orient_entries: u32,
    moves: &[u8],
    md: &MoveData,
) -> Vec<Vec<u32>> {
    let entries = (rank_entries * orient_entries) as usize;
    let mut table = Vec::with_capacity(entries);
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    let mut npos = [0u8; 6];
    let mut nori = [0u8; 6];
    for idx in 0..entries as u32 {
        unrank_perm(idx / orient_entries, 8, k, blocks, &mut pos);
        unrank_corner_orient(idx % orient_entries, k, &mut ori);
        let mut row = Vec::with_capacity(moves.len());
        for &mv in moves {
            let m = mv as usize;
            for d in 0..k {
                let np = md.dest_cp[m][pos[d] as usize];
                npos[d] = np;
                nori[d] = (ori[d] + md.add_co[m][np as usize]) % 3;
            }
            row.push(rank_perm(&npos, 8, k, blocks) * orient_entries + corner_orient_idx(&nori, k));
        }
        table.push(row);
    }
    table
}

fn build_edge_move_table(
    k: usize,
    blocks: &[u32; 6],
    rank_entries: u32,
    orient_entries: u32,
    moves: &[u8],
    md: &MoveData,
) -> Vec<Vec<u32>> {
    let entries = (rank_entries * orient_entries) as usize;
    let mut table = Vec::with_capacity(entries);
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    let mut npos = [0u8; 6];
    let mut nori = [0u8; 6];
    for idx in 0..entries as u32 {
        unrank_perm(idx / orient_entries, 12, k, blocks, &mut pos);
        unrank_edge_bits(idx % orient_entries, k, &mut ori);
        let mut row = Vec::with_capacity(moves.len());
        for &mv in moves {
            let m = mv as usize;
            for d in 0..k {
                let np = md.dest_ep[m][pos[d] as usize];
                npos[d] = np;
                nori[d] = ori[d] ^ md.add_eo[m][np as usize];
            }
            row.push(rank_perm(&npos, 12, k, blocks) * orient_entries + edge_orient_bits(&nori, k));
        }
        table.push(row);
    }
    table
}

/// LSE edge move table over slot positions (n = 6) for the 6 LSE moves.
fn build_lse_edge_move_table(md: &MoveData) -> Vec<Vec<u32>> {
    let moves = &LSE_MOVES;
    let mut table = Vec::with_capacity(LSE_EDGE_ENTRIES as usize);
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    let mut npos = [0u8; 6];
    let mut nori = [0u8; 6];
    for idx in 0..LSE_EDGE_ENTRIES {
        unrank_perm(idx / 64, 6, 6, &LSE_BLOCKS, &mut pos);
        unrank_edge_bits(idx % 64, 6, &mut ori);
        let mut row = Vec::with_capacity(moves.len());
        for &mv in moves {
            let m = mv as usize;
            for d in 0..6 {
                let actual = LSE_SLOT_POS[pos[d] as usize] as usize;
                let np = md.dest_ep[m][actual];
                npos[d] = lse_pos_slot(np as usize);
                nori[d] = ori[d] ^ md.add_eo[m][np as usize];
            }
            row.push(rank_perm(&npos, 6, 6, &LSE_BLOCKS) * 64 + edge_orient_bits(&nori, 6));
        }
        table.push(row);
    }
    table
}

fn transpose(per_state: &[Vec<u32>]) -> Vec<Vec<u32>> {
    let n_moves = per_state[0].len();
    (0..n_moves)
        .map(|mi| per_state.iter().map(|row| row[mi]).collect())
        .collect()
}

/// BFS over the single 136,080-entry CMLL space, seeded with the four
/// U-rotation goal patterns (orientation 0).
fn cmll_seeds() -> [u32; 4] {
    let ur = u_rot();
    let mut seeds = [0u32; 4];
    for (k, seed) in seeds.iter_mut().enumerate() {
        let mut pos = [0u8; 6];
        // pos[c] = position of U-corner cubie c in the k-th U rotation.
        for (c, slot) in pos.iter_mut().take(4).enumerate() {
            *slot = ur[k]
                .iter()
                .position(|&cubie| cubie == c as u8)
                .expect("every U-corner cubie appears once") as u8;
        }
        *seed = rank_perm(&pos, 8, 4, &CORNER4_BLOCKS) * 81;
    }
    seeds
}

fn bfs_seeded(entries: usize, table: &[Vec<u32>], seeds: &[u32; 4]) -> Vec<u8> {
    let mut dist = vec![pdb::UNREACHABLE; entries];
    let mut queue: Vec<u32> = Vec::with_capacity(entries);
    for &s in seeds {
        if dist[s as usize] == pdb::UNREACHABLE {
            dist[s as usize] = 0;
            queue.push(s);
        }
    }
    let mut head = 0usize;
    while head < queue.len() {
        let cur = queue[head] as usize;
        head += 1;
        let d = dist[cur];
        for &next in &table[cur] {
            if dist[next as usize] == pdb::UNREACHABLE {
                dist[next as usize] = d + 1;
                queue.push(next);
            }
        }
    }
    dist
}

/// centreRot / cornerRot advance per LSE move, derived from the core
/// (replaces the C++ hardcoded `dCentre`/`dCorner`).
fn derive_lse_deltas(md: &MoveData) -> ([u8; 6], [u8; 6]) {
    // One M turn puts the centres in M-rotation 1; one U turn puts the U
    // corners in rotation 1 (orientation-free).
    let centre1 = fast_apply(&CubeState::SOLVED, 18, md);
    let corner1 = fast_apply(&CubeState::SOLVED, 0, md);
    let mut d_centre = [0u8; 6];
    let mut d_corner = [0u8; 6];
    for (i, &mv) in LSE_MOVES.iter().enumerate() {
        let after_c = fast_apply(&centre1, mv as usize, md);
        let after_k = fast_apply(&corner1, mv as usize, md);
        d_centre[i] =
            (centre_rot_of(&after_c).expect("M/U keep the centre frame in M-rotations") + 3) % 4;
        d_corner[i] =
            (corner_rot_of(&after_k).expect("M/U keep the U corners in U-rotations") + 3) % 4;
    }
    (d_centre, d_corner)
}

/// BFS over ((edge pattern × 4 + centreRot) × 4 + cornerRot) from idx 0.
/// Visits exactly the reachable component (184,320 entries — see the
/// module docs for why that is complete coverage).
fn bfs_lse(table: &[Vec<u32>], d_centre: &[u8; 6], d_corner: &[u8; 6]) -> Vec<u8> {
    let mut dist = vec![pdb::UNREACHABLE; LSE_ENTRIES as usize];
    let mut queue: Vec<u32> = Vec::with_capacity(184_320 + 16);
    dist[0] = 0;
    queue.push(0);
    let mut head = 0usize;
    while head < queue.len() {
        let cur = queue[head] as usize;
        head += 1;
        let d = dist[cur];
        let corner_rot = cur % 4;
        let centre_rot = (cur / 4) % 4;
        let e_idx = cur / 16;
        for (mi, &next_edge) in table[e_idx].iter().enumerate() {
            let nc = (centre_rot + d_centre[mi] as usize) % 4;
            let nk = (corner_rot + d_corner[mi] as usize) % 4;
            let nidx = (next_edge as usize * 4 + nc) * 4 + nk;
            if dist[nidx] == pdb::UNREACHABLE {
                dist[nidx] = d + 1;
                queue.push(nidx as u32);
            }
        }
    }
    dist
}

// --- Tables + process-wide cache ---

struct Tables {
    md: MoveData,
    fb: Vec<u8>,
    sb: Vec<u8>,
    /// CMLL distances over all 18 face moves (fallback heuristic).
    cmll: Vec<u8>,
    /// CMLL distances over the {R,L,U} fast subset (fast-path heuristic).
    cmll_fast: Vec<u8>,
    lse: Vec<u8>,
}

const TABLES_FILE: &str = "roux/tables.bin";
/// Cache payload tag (bump when the table semantics change). 3 = the CMLL
/// fast-path table uses the {R,L,U} subset (2 = a 2-gen {R,U} table, which
/// turned out to be incomplete for CMLL inputs; 1 = pre-fix all-18 only).
const TABLES_TAG: u32 = 3;

fn fb_start() -> usize {
    block_index(&CubeState::SOLVED, &FB_CORNERS, &FB_EDGES)
}

fn sb_start() -> usize {
    block_index(&CubeState::SOLVED, &SB_CORNERS, &SB_EDGES)
}

fn generate_tables() -> Tables {
    let md = build_move_data();
    let corner2 = build_corner_move_table(2, &CORNER2_BLOCKS, CORNER2_RANK, 9, &FACE_MOVE_IDS, &md);
    let edge3 = build_edge_move_table(3, &EDGE3_BLOCKS, EDGE3_RANK, 8, &FACE_MOVE_IDS, &md);
    let corner2_by_move = transpose(&corner2);
    let edge3_by_move = transpose(&edge3);
    let fb = pdb::bfs_joint(
        CORNER2_ENTRIES as usize,
        EDGE3_ENTRIES as usize,
        &corner2_by_move,
        &edge3_by_move,
        (fb_start_c(), fb_start_e()),
    );
    let sb = pdb::bfs_joint(
        CORNER2_ENTRIES as usize,
        EDGE3_ENTRIES as usize,
        &corner2_by_move,
        &edge3_by_move,
        (sb_start_c(), sb_start_e()),
    );
    drop((corner2, edge3, corner2_by_move, edge3_by_move));

    let seeds = cmll_seeds();
    let c4 = build_corner_move_table(4, &CORNER4_BLOCKS, CORNER4_RANK, 81, &FACE_MOVE_IDS, &md);
    let cmll = bfs_seeded(CORNER4_ENTRIES as usize, &c4, &seeds);
    drop(c4);
    let c4f = build_corner_move_table(4, &CORNER4_BLOCKS, CORNER4_RANK, 81, &CMLL_FAST_MOVES, &md);
    let cmll_fast = bfs_seeded(CORNER4_ENTRIES as usize, &c4f, &seeds);
    drop(c4f);

    let lse_edge = build_lse_edge_move_table(&md);
    let (d_centre, d_corner) = derive_lse_deltas(&md);
    let lse = bfs_lse(&lse_edge, &d_centre, &d_corner);

    Tables {
        md,
        fb,
        sb,
        cmll,
        cmll_fast,
        lse,
    }
}

// Corner/edge pattern components of the FB/SB goal indices.
fn fb_start_c() -> usize {
    let mut pos = [0u8; 6];
    for (d, &c) in FB_CORNERS.iter().enumerate() {
        pos[d] = c;
    }
    (rank_perm(&pos, 8, 2, &CORNER2_BLOCKS) * 9) as usize
}

fn fb_start_e() -> usize {
    let mut pos = [0u8; 6];
    for (d, &e) in FB_EDGES.iter().enumerate() {
        pos[d] = e;
    }
    (rank_perm(&pos, 12, 3, &EDGE3_BLOCKS) * 8) as usize
}

fn sb_start_c() -> usize {
    let mut pos = [0u8; 6];
    for (d, &c) in SB_CORNERS.iter().enumerate() {
        pos[d] = c;
    }
    (rank_perm(&pos, 8, 2, &CORNER2_BLOCKS) * 9) as usize
}

fn sb_start_e() -> usize {
    let mut pos = [0u8; 6];
    for (d, &e) in SB_EDGES.iter().enumerate() {
        pos[d] = e;
    }
    (rank_perm(&pos, 12, 3, &EDGE3_BLOCKS) * 8) as usize
}

fn encode_tables(t: &Tables) -> Vec<u8> {
    let mut out = Vec::with_capacity(
        4 + t.fb.len() + t.sb.len() + t.cmll.len() + t.cmll_fast.len() + t.lse.len(),
    );
    out.extend_from_slice(&TABLES_TAG.to_le_bytes());
    out.extend_from_slice(&t.fb);
    out.extend_from_slice(&t.sb);
    out.extend_from_slice(&t.cmll);
    out.extend_from_slice(&t.cmll_fast);
    out.extend_from_slice(&t.lse);
    out
}

fn decode_tables(payload: &[u8]) -> Option<Tables> {
    // Deliberately lenient: validation is tag + exact length + a few
    // goal-distance-0 spot checks, NOT a content checksum. A same-tag
    // corrupted blob therefore degrades heuristics silently — safe (the
    // layer-1 replay + stage-contract gate and the layer-2 identity check
    // make a wrong solution unreachable; degradation is only slower
    // searches) but unchecked. Any derivation change must bump the
    // tempcache FORMAT_VERSION (see the C-3 cache-keying note there).
    if payload.len() < 4 {
        return None;
    }
    let tag = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    if tag != TABLES_TAG {
        return None;
    }
    let body = &payload[4..];
    let lens = [
        BLOCK_ENTRIES as usize,
        BLOCK_ENTRIES as usize,
        CORNER4_ENTRIES as usize,
        CORNER4_ENTRIES as usize,
        LSE_ENTRIES as usize,
    ];
    if body.len() != lens.iter().sum::<usize>() {
        return None;
    }
    let mut cur = 0usize;
    let mut next = |n: usize| {
        let out = body[cur..cur + n].to_vec();
        cur += n;
        out
    };
    let fb = next(lens[0]);
    let sb = next(lens[1]);
    let cmll = next(lens[2]);
    let cmll_fast = next(lens[3]);
    let lse = next(lens[4]);
    // Structural sanity: the goal projections must carry distance 0.
    let seeds = cmll_seeds();
    if fb[fb_start()] != 0
        || sb[sb_start()] != 0
        || cmll[seeds[0] as usize] != 0
        || cmll_fast[seeds[0] as usize] != 0
        || lse[0] != 0
    {
        return None;
    }
    Some(Tables {
        md: build_move_data(),
        fb,
        sb,
        cmll,
        cmll_fast,
        lse,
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

fn expected_payload_len() -> usize {
    4 + BLOCK_ENTRIES as usize * 2 + CORNER4_ENTRIES as usize * 2 + LSE_ENTRIES as usize
}

// --- Search ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageKind {
    FirstBlock,
    SecondBlock,
    Cmll,
    Lse,
}

impl StageKind {
    fn name(self) -> &'static str {
        match self {
            StageKind::FirstBlock => "first_block",
            StageKind::SecondBlock => "second_block",
            StageKind::Cmll => "cmll",
            StageKind::Lse => "lse",
        }
    }

    fn search_moves(self) -> &'static [u8] {
        match self {
            StageKind::FirstBlock | StageKind::SecondBlock | StageKind::Cmll => &FACE_MOVE_IDS,
            StageKind::Lse => &LSE_MOVES,
        }
    }

    fn max_depth(self) -> u8 {
        match self {
            StageKind::FirstBlock => FB_MAX_DEPTH,
            StageKind::SecondBlock => SB_MAX_DEPTH,
            StageKind::Cmll => CMLL_MAX_DEPTH,
            StageKind::Lse => LSE_MAX_DEPTH,
        }
    }
}

fn stage_goal(kind: StageKind, s: &CubeState) -> bool {
    match kind {
        StageKind::FirstBlock => is_first_block_solved(s),
        StageKind::SecondBlock => is_second_block_solved(s),
        StageKind::Cmll => is_cmll_solved(s),
        StageKind::Lse => is_lse_solved(s),
    }
}

/// Heuristic = max of the stage's subproblem PDBs (C++ `heuristicFor`).
/// Unreachable projections read as 0 via [`pdb::lookup`] (admissible).
/// `fast` selects the CMLL fast-path table (distances in the restricted
/// {R,L,U} metric — admissible because the restricted search can only use
/// those moves).
fn heuristic_for(t: &Tables, kind: StageKind, fast: bool, s: &CubeState) -> u8 {
    match kind {
        StageKind::FirstBlock => pdb::lookup(&t.fb, block_index(s, &FB_CORNERS, &FB_EDGES)),
        StageKind::SecondBlock => pdb::lookup(&t.fb, block_index(s, &FB_CORNERS, &FB_EDGES))
            .max(pdb::lookup(&t.sb, block_index(s, &SB_CORNERS, &SB_EDGES))),
        StageKind::Cmll => {
            let cmll = if fast { &t.cmll_fast } else { &t.cmll };
            pdb::lookup(&t.fb, block_index(s, &FB_CORNERS, &FB_EDGES))
                .max(pdb::lookup(&t.sb, block_index(s, &SB_CORNERS, &SB_EDGES)))
                .max(pdb::lookup(cmll, cmll_idx(s) as usize))
        }
        StageKind::Lse => match (centre_rot_of(s), corner_rot_of(s)) {
            (Some(c), Some(k)) => pdb::lookup(
                &t.lse,
                (lse_edge_idx(s) as usize * 4 + c as usize) * 4 + k as usize,
            ),
            // Non-CMLL-solved projections carry no LSE information.
            _ => 0,
        },
    }
}

struct StageProblem<'a> {
    t: &'a Tables,
    kind: StageKind,
    moves: &'static [u8],
    fast: bool,
}

impl SearchProblem for StageProblem<'_> {
    type Node = CubeState;

    fn num_moves(&self) -> usize {
        self.moves.len()
    }

    fn is_goal(&self, node: &CubeState) -> bool {
        stage_goal(self.kind, node)
    }

    fn heuristic(&self, node: &CubeState) -> u8 {
        heuristic_for(self.t, self.kind, self.fast, node)
    }

    fn step(&self, node: &CubeState, move_index: usize) -> CubeState {
        fast_apply(node, self.moves[move_index] as usize, &self.t.md)
    }

    fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
        pruning::prunes_append(path, self.moves[move_index])
    }

    fn move_id(&self, move_index: usize) -> u8 {
        self.moves[move_index]
    }
}

fn run_stage(
    t: &Tables,
    kind: StageKind,
    start: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Vec<u8>, SolveError> {
    if stage_goal(kind, start) {
        return Ok(Vec::new());
    }
    // CMLL fast path: {R,L,U} first (see the module docs). Only entered
    // when the input projects onto a visited fast-table entry — otherwise
    // the restricted heuristic would be blind (h=0) and the exhaustion
    // unbounded; the full-set search below is both fallback and guard.
    // Exhaustion falls back to the full C++ move set; a hit deadline
    // aborts the stage.
    if kind == StageKind::Cmll
        && pdb::lookup(&t.cmll_fast, cmll_idx(start) as usize) != pdb::UNREACHABLE
    {
        let problem = StageProblem {
            t,
            kind,
            moves: &CMLL_FAST_MOVES,
            fast: true,
        };
        let limits = Limits {
            deadline,
            stop,
            max_depth: CMLL_FAST_MAX_DEPTH,
            sort_children: true,
        };
        match search::ida_star(&problem, start, &limits) {
            search::Outcome::Solved(path) => return Ok(path),
            search::Outcome::Exhausted => {}
            search::Outcome::Timeout | search::Outcome::Stopped => return Err(SolveError::Timeout),
        }
    }
    let problem = StageProblem {
        t,
        kind,
        moves: kind.search_moves(),
        fast: false,
    };
    let limits = Limits {
        deadline,
        stop,
        max_depth: kind.max_depth(),
        sort_children: true,
    };
    match search::ida_star(&problem, start, &limits) {
        search::Outcome::Solved(path) => Ok(path),
        search::Outcome::Timeout | search::Outcome::Stopped => Err(SolveError::Timeout),
        // Exhausted: disambiguate like the C++ capped probe
        // (solver.cpp:844-859) — reachable but over the stage bound is
        // Timeout, genuinely unreachable is Unsolvable.
        search::Outcome::Exhausted => {
            match search::probe_exhausted(&problem, start, deadline, stop) {
                search::Outcome::Exhausted => Err(SolveError::Unsolvable),
                _ => Err(SolveError::Timeout),
            }
        }
    }
}

// --- Public API ---

/// One solved stage: name, moves, and its wall time in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSolution {
    pub name: &'static str,
    pub moves: Vec<Move>,
    pub ms: u32,
}

/// Successful solve broken at the stage boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolveTrace {
    pub stages: Vec<StageSolution>,
    pub moves: Vec<Move>,
}

/// Solve `cube` with the Roux method. `deadline` bounds the wall time;
/// `stop` is polled cooperatively (a set flag surfaces as
/// [`SolveError::Timeout`]). Never returns a solution that does not
/// restore `cube` to the solved state.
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
    // Frame policy (validation::FrameKind): a non-identity centre frame is
    // rejected with the typed invalid-input kind, exactly like the cfop/
    // zz/heise solvers, instead of burning the search to a misleading
    // Timeout (the C++ validity check demanded identity centres too).
    if cube.centers != [0, 1, 2, 3, 4, 5] {
        return Err(SolveError::InvalidInput);
    }
    if cube.is_solved() {
        return Ok(SolveTrace {
            stages: Vec::new(),
            moves: Vec::new(),
        });
    }
    let t = tables();
    let mut cur = *cube;
    let mut stages: Vec<StageSolution> = Vec::with_capacity(4);
    for kind in [
        StageKind::FirstBlock,
        StageKind::SecondBlock,
        StageKind::Cmll,
        StageKind::Lse,
    ] {
        let t0 = Instant::now();
        let path = run_stage(&t, kind, &cur, deadline, stop)?;
        let toks: Vec<Move> = path.iter().map(|&id| internal_move(id)).collect();
        // Layer 1: replay through the CORE move tables (independent of the
        // solver's derived MoveData) and re-check the stage contract.
        let mut next = cur;
        for m in &toks {
            next.apply(*m).map_err(|_| SolveError::Unsolvable)?;
        }
        if !toks.iter().all(|m| stage_allows(kind, m)) || !stage_goal(kind, &next) {
            return Err(SolveError::Unsolvable);
        }
        cur = next;
        stages.push(StageSolution {
            name: kind.name(),
            moves: toks,
            ms: t0.elapsed().as_millis() as u32,
        });
    }
    // Layer 2: full-identity check including centres.
    if !cur.is_solved() {
        return Err(SolveError::Unsolvable);
    }
    let mut moves = Vec::new();
    for st in &stages {
        moves.extend_from_slice(&st.moves);
    }
    Ok(SolveTrace { stages, moves })
}

/// Stage move-set contract checked on the emitted tokens (layer 1).
fn stage_allows(kind: StageKind, m: &Move) -> bool {
    match kind {
        StageKind::FirstBlock | StageKind::SecondBlock | StageKind::Cmll => {
            matches!(
                m.face,
                Face::U | Face::R | Face::F | Face::D | Face::L | Face::B
            )
        }
        StageKind::Lse => LSE_MOVES.iter().any(|&id| internal_move(id) == *m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moves::format_moves;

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

    const CPP_U_CORNER_ROT: [[u8; 4]; 4] = [[0, 1, 2, 3], [3, 0, 1, 2], [2, 3, 0, 1], [1, 2, 3, 0]];
    const CPP_M_CENTRE_ROT: [[u8; 6]; 4] = [
        [0, 1, 2, 3, 4, 5],
        [5, 1, 0, 2, 4, 3],
        [3, 1, 5, 0, 4, 2],
        [2, 1, 3, 5, 4, 0],
    ];

    #[test]
    fn derived_rotation_tables_match_the_audited_cpp_tables() {
        assert_eq!(u_rot(), &CPP_U_CORNER_ROT, "U-corner rotations");
        assert_eq!(m_rot(), &CPP_M_CENTRE_ROT, "M-centre rotations");
    }

    /// Oracle-parity pin: `SolveOptions::max_depth{20}`
    /// (`src/core/interface.hpp:12`) flows into
    /// `stageLimit = options.max_depth` for all four stages
    /// (`src/solvers/roux/solver.cpp:902`, `runStage` calls at
    /// :917/:935/:953/:970). Stage distances 17..20 must be searched, not
    /// reported as Timeout. Only the Rust-only fast-path pre-search cap
    /// differs: its exhaustion always falls back to the full
    /// [`CMLL_MAX_DEPTH`] search, so it never gates completeness.
    #[test]
    fn stage_caps_match_the_cpp_oracle_stage_limit() {
        assert_eq!(FB_MAX_DEPTH, 20, "oracle stageLimit (interface.hpp:12)");
        assert_eq!(SB_MAX_DEPTH, 20, "oracle stageLimit (interface.hpp:12)");
        assert_eq!(CMLL_MAX_DEPTH, 20, "oracle stageLimit (interface.hpp:12)");
        assert_eq!(LSE_MAX_DEPTH, 20, "oracle stageLimit (interface.hpp:12)");
        // Constant relation pinned at compile time (clippy-preferred form).
        const { assert!(CMLL_FAST_MAX_DEPTH <= CMLL_MAX_DEPTH) }
    }

    #[test]
    fn fast_apply_matches_core_apply_for_all_internal_moves() {
        let md = build_move_data();
        let mut rng = Xorshift::new(7);
        let s = walked(&mut rng, 25);
        for mi in 0..21usize {
            let via_fast = fast_apply(&s, mi, &md);
            let mut via_core = s;
            via_core
                .apply(internal_move(mi as u8))
                .expect("internal move is a real move");
            assert_eq!(via_fast, via_core, "internal move {mi}");
        }
    }

    #[test]
    fn rank_helpers_roundtrip() {
        let mut pos = [0u8; 6];
        for r in 0..CORNER2_RANK {
            unrank_perm(r, 8, 2, &CORNER2_BLOCKS, &mut pos);
            assert_eq!(
                rank_perm(&pos, 8, 2, &CORNER2_BLOCKS),
                r,
                "corner2 rank {r}"
            );
        }
        for r in (0..EDGE3_RANK).step_by(97) {
            unrank_perm(r, 12, 3, &EDGE3_BLOCKS, &mut pos);
            assert_eq!(rank_perm(&pos, 12, 3, &EDGE3_BLOCKS), r, "edge3 rank {r}");
        }
        for r in 0..CORNER4_RANK {
            unrank_perm(r, 8, 4, &CORNER4_BLOCKS, &mut pos);
            assert_eq!(
                rank_perm(&pos, 8, 4, &CORNER4_BLOCKS),
                r,
                "corner4 rank {r}"
            );
        }
        for r in 0..720u32 {
            unrank_perm(r, 6, 6, &LSE_BLOCKS, &mut pos);
            assert_eq!(rank_perm(&pos, 6, 6, &LSE_BLOCKS), r, "lse rank {r}");
        }
    }

    #[test]
    fn pattern_move_tables_roundtrip_under_inverse() {
        let md = build_move_data();
        // Face-move ids are their own list index.
        let inv_index = |mv: u8| -> usize {
            let inv = MoveId::new(mv).expect("id").inverse();
            FACE_MOVE_IDS
                .iter()
                .position(|&x| MoveId::new(x) == Some(inv))
                .expect("inverse is a face move")
        };
        let corner2 =
            build_corner_move_table(2, &CORNER2_BLOCKS, CORNER2_RANK, 9, &FACE_MOVE_IDS, &md);
        for (mi, &mv) in FACE_MOVE_IDS.iter().enumerate() {
            let inv = inv_index(mv);
            for idx in 0..corner2.len() {
                assert_eq!(
                    corner2[corner2[idx][mi] as usize][inv], idx as u32,
                    "corner2 move {mv} inverse roundtrip at {idx}"
                );
            }
        }
        let edge3 = build_edge_move_table(3, &EDGE3_BLOCKS, EDGE3_RANK, 8, &FACE_MOVE_IDS, &md);
        for (mi, &mv) in FACE_MOVE_IDS.iter().enumerate() {
            let inv = inv_index(mv);
            for idx in (0..edge3.len()).step_by(53) {
                assert_eq!(
                    edge3[edge3[idx][mi] as usize][inv], idx as u32,
                    "edge3 move {mv} inverse roundtrip at {idx}"
                );
            }
        }
    }

    #[test]
    fn table_coverage_matches_the_reference() {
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
        // Exact coverage/diameter pins (C++ measured the same numbers).
        assert_eq!(stats(&t.fb), (BLOCK_ENTRIES as usize, 9), "fb");
        assert_eq!(stats(&t.sb), (BLOCK_ENTRIES as usize, 9), "sb");
        assert_eq!(stats(&t.cmll), (CORNER4_ENTRIES as usize, 7), "cmll");
        assert_eq!(
            stats(&t.cmll_fast),
            (CORNER4_ENTRIES as usize, 10),
            "cmll_fast"
        );
        assert_eq!(stats(&t.lse), (184_320, 20), "lse reachable component");
    }

    /// The load-bearing soundness fact for the CMLL fast path: every
    /// U-corner arrangement reachable with all 18 moves is also reachable
    /// within the {R,L,U} fast set, so the fast-path heuristic is
    /// sentinel-free over the whole pattern space.
    #[test]
    fn fast_cmll_table_is_complete() {
        let t = tables();
        let mut visited = 0usize;
        for &v in &t.cmll_fast {
            if v != pdb::UNREACHABLE {
                visited += 1;
            }
        }
        assert_eq!(visited, CORNER4_ENTRIES as usize);
    }

    /// A random SB-solved state (valid; the CMLL stage's input domain).
    fn random_sb_solved(rng: &mut Xorshift) -> CubeState {
        let mut cp = [0u8; 8];
        let mut u_corners: Vec<u8> = vec![0, 1, 2, 3];
        for i in (1..4).rev() {
            let j = (rng.next() % (i as u64 + 1)) as usize;
            u_corners.swap(i, j);
        }
        cp[0..4].copy_from_slice(&u_corners);
        cp[4..8].copy_from_slice(&[4, 5, 6, 7]);
        let mut co = [0u8; 8];
        let mut sum = 0u8;
        for slot in co.iter_mut().take(3) {
            *slot = (rng.next() % 3) as u8;
            sum += *slot;
        }
        co[3] = (3 - sum % 3) % 3;
        // Six free edges in the six LSE slots; everything else home.
        let slots = [0usize, 1, 2, 3, 5, 7];
        let mut free: Vec<u8> = LSE_EDGES.to_vec();
        for i in (1..6).rev() {
            let j = (rng.next() % (i as u64 + 1)) as usize;
            free.swap(i, j);
        }
        let mut ep = [0u8; 12];
        for (slot, &cubie) in slots.iter().zip(free.iter()) {
            ep[*slot] = cubie;
        }
        for p in [4usize, 6, 8, 9, 10, 11] {
            ep[p] = p as u8;
        }
        // Parity: corner arrangement parity must match the edge arrangement.
        let inversions = |p: &[u8]| -> usize {
            let mut inv = 0;
            for i in 0..p.len() {
                for j in i + 1..p.len() {
                    if p[i] > p[j] {
                        inv += 1;
                    }
                }
            }
            inv % 2
        };
        let mut slot_cubies = [0u8; 6];
        for (i, &slot) in slots.iter().enumerate() {
            slot_cubies[i] = ep[slot];
        }
        if inversions(&cp[0..4]) != inversions(&slot_cubies) {
            ep.swap(slots[0], slots[1]);
        }
        let mut eo = [0u8; 12];
        let mut bits = rng.next();
        let mut ones = 0u8;
        for &slot in &slots {
            eo[slot] = (bits & 1) as u8;
            ones += eo[slot];
            bits >>= 1;
        }
        if ones % 2 == 1 {
            eo[slots[0]] ^= 1;
        }
        CubeState::try_new(cp, co, ep, eo, [0u8, 1, 2, 3, 4, 5]).expect("SB-solved state is valid")
    }

    /// Diagnostic (run with --ignored --nocapture): concrete fast-set CMLL
    /// distance distribution over sampled SB-solved states.
    #[test]
    #[ignore]
    fn fast_cmll_distance_distribution() {
        let t = tables();
        let mut rng = Xorshift::new(424242);
        let mut histogram: Vec<(usize, usize)> = Vec::new(); // (length, count)
        let mut failed = 0usize;
        for i in 0..500 {
            let s = random_sb_solved(&mut rng);
            let problem = StageProblem {
                t: &t,
                kind: StageKind::Cmll,
                moves: &CMLL_FAST_MOVES,
                fast: true,
            };
            let stop = AtomicBool::new(false);
            let limits = Limits {
                deadline: Instant::now() + std::time::Duration::from_secs(10),
                stop: &stop,
                max_depth: CMLL_FAST_MAX_DEPTH,
                sort_children: true,
            };
            match search::ida_star(&problem, &s, &limits) {
                search::Outcome::Solved(path) => {
                    match histogram.iter_mut().find(|(l, _)| *l == path.len()) {
                        Some((_, c)) => *c += 1,
                        None => histogram.push((path.len(), 1)),
                    }
                }
                _ => failed += 1,
            }
            let _ = i;
        }
        histogram.sort_unstable();
        println!("fast CMLL distance histogram: {histogram:?}, failed: {failed}/500");
    }

    /// Sampled-exhaustive soundness check for the fast path: 2,000 random
    /// SB-solved states must all be solvable within the restricted move set
    /// (so the full-set fallback never has to fire in practice). A killed
    /// 20,000-sample run of this test passed ≥ 7,000 samples before its
    /// timeout with no counterexample.
    #[test]
    #[ignore]
    fn fast_cmll_solves_2000_sampled_sb_states() {
        let t = tables();
        let mut rng = Xorshift::new(20270101);
        for i in 0..2_000 {
            let s = random_sb_solved(&mut rng);
            assert!(
                is_second_block_solved(&s),
                "sample {i} must be a CMLL-stage input"
            );
            let problem = StageProblem {
                t: &t,
                kind: StageKind::Cmll,
                moves: &CMLL_FAST_MOVES,
                fast: true,
            };
            let stop = AtomicBool::new(false);
            let limits = Limits {
                deadline: Instant::now() + std::time::Duration::from_secs(60),
                stop: &stop,
                max_depth: CMLL_FAST_MAX_DEPTH,
                sort_children: true,
            };
            match search::ida_star(&problem, &s, &limits) {
                search::Outcome::Solved(path) => {
                    let mut cur = s;
                    for &id in &path {
                        cur = fast_apply(&cur, id as usize, &t.md);
                    }
                    assert!(
                        is_cmll_solved(&cur),
                        "sample {i}: fast path must reach the CMLL goal"
                    );
                }
                other => panic!("sample {i}: fast-path CMLL must be solvable, got {other:?}"),
            }
        }
    }

    #[test]
    fn lse_projections_of_all_cmll_solved_states_are_sentinel_free() {
        // Every CMLL-solved state (the LSE stage's entire input domain):
        // 4 U-rotations × 6-edge permutations with matching parity ×
        // even-sum eo patterns, centreRot = 0 (face moves keep centres).
        let t = tables();
        let mut count = 0usize;
        for k in 0..4u8 {
            for rank in 0..720u32 {
                let mut pos = [0u8; 6];
                unrank_perm(rank, 6, 6, &LSE_BLOCKS, &mut pos);
                // parity of the edge permutation must equal k % 2.
                let mut inv = 0usize;
                for i in 0..6 {
                    for j in i + 1..6 {
                        if pos[i] > pos[j] {
                            inv += 1;
                        }
                    }
                }
                if inv % 2 != k as usize % 2 {
                    continue;
                }
                for bits in 0..64u32 {
                    if bits.count_ones() % 2 != 0 {
                        continue;
                    }
                    let idx = (rank_perm(&pos, 6, 6, &LSE_BLOCKS) * 64 + bits) as usize;
                    let combined = (idx * 4) * 4 + k as usize;
                    assert_ne!(
                        t.lse[combined],
                        pdb::UNREACHABLE,
                        "sentinel at LSE-start projection k={k} rank={rank} bits={bits}"
                    );
                    count += 1;
                }
            }
        }
        assert_eq!(count, 46_080, "LSE-start state count");
    }

    #[test]
    fn lse_heuristic_is_exact_on_sampled_lse_states() {
        let t = tables();
        let mut rng = Xorshift::new(2027);
        for _ in 0..100 {
            let s = random_lse_start(&mut rng);
            let c = centre_rot_of(&s).expect("LSE start has M-frame centres") as usize;
            let k = corner_rot_of(&s).expect("LSE start has rotation U corners") as usize;
            let expected = t.lse[(lse_edge_idx(&s) as usize * 4 + c) * 4 + k] as usize;
            let stop = AtomicBool::new(false);
            let path = run_stage(
                &t,
                StageKind::Lse,
                &s,
                Instant::now() + std::time::Duration::from_secs(30),
                &stop,
            )
            .expect("LSE stage must solve");
            assert_eq!(path.len(), expected, "LSE heuristic must be exact");
        }
    }

    /// A random CMLL-solved state (valid, blocks home, U corners a rotation).
    fn random_lse_start(rng: &mut Xorshift) -> CubeState {
        let ur = u_rot();
        let k = (rng.next() % 4) as usize;
        let mut cp = [0u8; 8];
        cp[0..4].copy_from_slice(&ur[k]);
        cp[4..8].copy_from_slice(&[4, 5, 6, 7]);
        // 6 LSE cubies in the 6 LSE slots, parity matched to k % 2.
        let cubies = LSE_EDGES;
        let mut perm: Vec<u8> = cubies.to_vec();
        for i in (1..6).rev() {
            let j = (rng.next() % (i as u64 + 1)) as usize;
            perm.swap(i, j);
        }
        let mut ep = [0u8; 12];
        let slots = [0usize, 1, 2, 3, 5, 7];
        for (slot, &cubie) in slots.iter().zip(perm.iter()) {
            ep[*slot] = cubie;
        }
        for (p, slot) in ep.iter_mut().enumerate() {
            if !slots.contains(&p) {
                *slot = p as u8; // the block edges stay home
            }
        }
        let mut inv = 0usize;
        for i in 0..6 {
            for j in i + 1..6 {
                if ep[slots[i]] > ep[slots[j]] {
                    inv += 1;
                }
            }
        }
        if inv % 2 != k % 2 {
            ep.swap(slots[0], slots[1]);
        }
        let mut eo = [0u8; 12];
        let mut bits = rng.next();
        let mut ones = 0u8;
        for &slot in &slots {
            eo[slot] = (bits & 1) as u8;
            ones += eo[slot];
            bits >>= 1;
        }
        if ones % 2 == 1 {
            eo[slots[0]] ^= 1;
        }
        CubeState::try_new(cp, [0u8; 8], ep, eo, [0u8, 1, 2, 3, 4, 5])
            .expect("constructed LSE start is valid")
    }

    #[test]
    fn heuristics_stay_below_true_walk_depth() {
        let t = tables();
        let mut rng = Xorshift::new(11);
        for k in [1usize, 3, 6, 9] {
            let s = walked(&mut rng, k);
            for kind in [
                StageKind::FirstBlock,
                StageKind::SecondBlock,
                StageKind::Cmll,
                StageKind::Lse,
            ] {
                let h = heuristic_for(&t, kind, false, &s);
                assert!(h as usize <= k, "{kind:?} h {h} > walk depth {k}");
            }
        }
    }

    #[test]
    fn stage_predicates_on_solved_and_broken_states() {
        assert!(is_first_block_solved(&CubeState::SOLVED));
        assert!(is_second_block_solved(&CubeState::SOLVED));
        assert!(is_cmll_solved(&CubeState::SOLVED));
        assert!(is_lse_solved(&CubeState::SOLVED));
        let mut l = CubeState::SOLVED;
        l.apply(Move::parse_token("L").expect("L")).expect("apply");
        assert!(!is_first_block_solved(&l));
        let mut m = CubeState::SOLVED;
        m.apply(Move::parse_token("M").expect("M")).expect("apply");
        // M turns the middle slice: L/R centres and all block cubies stay
        // home, but the U/F/D/B centres rotate — so blocks stay solved
        // while the cube is not solved.
        assert!(is_first_block_solved(&m));
        assert!(is_cmll_solved(&m));
        assert!(!is_lse_solved(&m), "M rotates centres");
    }

    #[test]
    fn solved_cube_solves_to_empty_and_invalid_is_rejected() {
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let sol = solve(&CubeState::SOLVED, deadline, &stop).expect("solved cube is trivial");
        assert!(sol.is_empty());
        let bad = CubeState {
            cp: [1, 0, 2, 3, 4, 5, 6, 7],
            ..CubeState::SOLVED
        };
        assert_eq!(solve(&bad, deadline, &stop), Err(SolveError::InvalidInput));
    }

    #[test]
    fn rotated_frame_is_rejected_as_invalid_input() {
        // An x-rotated cube (whole-cube rotation, numerically valid) must
        // hit the typed frame rejection, not burn the search to Timeout.
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(30);
        let rotated = x_rotated();
        assert!(rotated.validate().is_ok(), "rotation keeps the state valid");
        assert_eq!(
            solve(&rotated, deadline, &stop),
            Err(SolveError::InvalidInput)
        );
    }

    /// The whole-cube x rotation as a state (R M' L' in roux moves).
    fn x_rotated() -> CubeState {
        let mut s = CubeState::SOLVED;
        for tok in ["R", "M'", "L'"] {
            s.apply(crate::moves::parse_moves(tok).expect("valid notation")[0])
                .expect("rotation keeps the state valid");
        }
        s
    }

    #[test]
    fn solves_and_verifies_small_scrambles() {
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(120);
        for seed in 1u64..=3 {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let cube = walked(&mut rng, 20);
            let trace = solve_with_trace(&cube, deadline, &stop).unwrap_or_else(|e| panic!("{e}"));
            let mut s = cube;
            for m in &trace.moves {
                s.apply(*m).expect("solution move");
            }
            assert!(s.is_solved(), "seed {seed} solution restores the cube");
            assert_eq!(trace.stages.len(), 4, "four stages");
        }
    }

    #[test]
    fn cmll_solutions_use_only_the_fast_moves() {
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(120);
        let fast = ["R", "R'", "R2", "L", "L'", "L2", "U", "U'", "U2"];
        for seed in 4u64..=12 {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let cube = walked(&mut rng, 20);
            let trace = solve_with_trace(&cube, deadline, &stop).unwrap_or_else(|e| panic!("{e}"));
            let cmll = trace
                .stages
                .iter()
                .find(|s| s.name == "cmll")
                .expect("cmll stage present");
            for m in &cmll.moves {
                assert!(
                    fast.contains(&&*m.to_string()),
                    "cmll move {m} outside the fast set (fallback fired)"
                );
            }
        }
    }

    #[test]
    fn lse_solutions_use_only_m_and_u() {
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + std::time::Duration::from_secs(120);
        let allowed = ["M", "M'", "M2", "U", "U'", "U2"];
        for seed in 13u64..=18 {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let cube = walked(&mut rng, 20);
            let trace = solve_with_trace(&cube, deadline, &stop).unwrap_or_else(|e| panic!("{e}"));
            let lse = trace
                .stages
                .iter()
                .find(|s| s.name == "lse")
                .expect("lse stage present");
            for m in &lse.moves {
                assert!(
                    allowed.contains(&&*m.to_string()),
                    "lse move {m} outside the M/U set"
                );
            }
            assert!(
                format_moves(&lse.moves).contains('M') || lse.moves.is_empty(),
                "solution should exercise native M moves"
            );
        }
    }

    /// Diagnostic (run with --ignored --nocapture): per-stage wall time over
    /// depth-20 scrambles, to locate the timeout tail.
    #[test]
    #[ignore]
    fn scan_stage_timings_over_seeds() {
        let stop = AtomicBool::new(false);
        println!("seed | total_ms | fb_ms | sb_ms | cmll_ms | lse_ms | moves");
        for seed in 1u64..=60 {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let cube = walked(&mut rng, 20);
            let t0 = Instant::now();
            let trace = match solve_with_trace(
                &cube,
                Instant::now() + std::time::Duration::from_secs(10),
                &stop,
            ) {
                Ok(t) => t,
                Err(e) => {
                    println!("{seed} | ERROR {e} after {} ms", t0.elapsed().as_millis());
                    continue;
                }
            };
            let ms = |name: &str| {
                trace
                    .stages
                    .iter()
                    .find(|s| s.name == name)
                    .map(|s| s.ms)
                    .unwrap_or(0)
            };
            println!(
                "{seed} | {} | {} | {} | {} | {} | {}",
                t0.elapsed().as_millis(),
                ms("first_block"),
                ms("second_block"),
                ms("cmll"),
                ms("lse"),
                trace.moves.len()
            );
        }
    }
}
