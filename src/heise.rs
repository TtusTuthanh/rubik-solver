//! Heise solver: squares → F2L-1 → corner-edge pairs → final corners.
//!
//! Per-stage IDA* over the
//! full cubie state with pattern-database heuristics; all 18 face moves are
//! allowed at every step, so centres stay identity throughout). The
//! canonical four reported stages decompose into the original substeps:
//!
//! * `squares` — one search.
//! * `f2l_minus_1` — four substeps (Mid1..Mid3 pair three F2L pairs,
//!   Orient finishes the stage goal), concatenated.
//! * `corner_edge_pairs` — two substeps (BrPair completes F2L, Oll orients
//!   the last layer), then a BFS over the F2L-preserving U-permutation
//!   commutator group (U rotations + an edge 3-cycle + a corner 3-cycle)
//!   that solves the last five edges and two corners while deliberately
//!   leaving three corners; a full IDA* on the stage predicate is the
//!   fallback.
//! * `final_corners` — the same BFS restricted to the corner commutator
//!   (U rotations + corner 3-cycle), IDA* fallback.
//!
//! Every stage and substep path is re-verified through the core before it
//! is committed (layer 1), the final state must be the solved cube
//! including centres (layer 2), and the integration tests replay every
//! solution through the independent facelet simulator (layer 3).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Instant;

use crate::cube::CubeState;
use crate::error::SolveError;
use crate::moves::{Face, Move, MoveId};
use crate::pdb;
use crate::search::{self, Limits, SearchProblem};
use crate::staged;
use crate::tempcache;

// --- Pattern-space constants (mirrors the original solver) ---

const CORNER2_BLOCKS: [u32; 6] = [7, 1, 0, 0, 0, 0];
const CORNER3_BLOCKS: [u32; 6] = [42, 6, 1, 0, 0, 0];
const EDGE3_BLOCKS: [u32; 6] = [110, 10, 1, 0, 0, 0];
const EDGE4_BLOCKS: [u32; 6] = [990, 90, 9, 1, 0, 0];
/// Permutation-only blocks for the combined stage 3/4 PDBs.
const EDGE5_PERM_BLOCKS: [u32; 6] = [7920, 720, 72, 8, 1, 0];

const CORNER2_RANK: u32 = 56;
const CORNER3_RANK: u32 = 336;
const EDGE3_RANK: u32 = 1320;
const EDGE4_RANK: u32 = 11_880;
const EDGE5_PERM_RANK: u32 = 95_040;

const CORNER2_ENTRIES: usize = 504; // 56 * 9
const CORNER3_ENTRIES: usize = 9_072; // 336 * 27
const EDGE3_ENTRIES: usize = 10_560; // 1320 * 8
const EDGE4_ENTRIES: usize = (EDGE4_RANK * 16) as usize; // 190,080
const EDGE_ORI_ENTRIES: usize = 2_048; // 2^11
const CORNER_ORI_ENTRIES: usize = 2_187; // 3^7
const BR_ENTRIES: usize = 24; // 12 positions x 2 orientations
const URF_ENTRIES: usize = 24; // 8 positions x 3 orientations
const PAIR_ENTRIES: usize = 576; // 24 x 24
const U_EDGE_CORNER_ENTRIES: usize = EDGE4_ENTRIES * CORNER2_RANK as usize; // 10,644,480
const PAIR_PERM_ENTRIES: usize = (EDGE5_PERM_RANK * CORNER2_RANK) as usize; // 5,322,240
const FINAL_PERM_ENTRIES: usize = (EDGE4_RANK * CORNER3_RANK) as usize; // 3,991,680

const D_EDGES: [u8; 4] = [4, 5, 6, 7];
const D_CORNERS3: [u8; 3] = [4, 5, 6];
const MID_EDGES: [u8; 3] = [8, 9, 10];
const U_EDGES: [u8; 4] = [0, 1, 2, 3];
/// DRB + URF: the two corners the pairs stage solves.
const CORNER_PAIR: [u8; 2] = [7, 0];
/// UFL, ULB, UBR: the three corners left for the final stage.
const FINAL_CORNERS: [u8; 3] = [1, 2, 3];
const F2L_PAIRS: [(u8, u8); 4] = [(4, 8), (5, 9), (6, 10), (7, 11)];

const CORNER4_BLOCKS: [u32; 6] = [210, 30, 5, 1, 0, 0];

/// OLL fast-path move set: the 15 non-D face moves (ids 9..11 = D, D', D2).
/// Any OLL algorithm needs no D move, and D turns never change any
/// orientation — the same restriction the original CFOP solver puts on its OLL
/// stage. The Oll substep tries this set first and falls back to all 18
/// moves on exhaustion, so completeness is never worse than the original.
const NO_D_MOVES: [u8; 15] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 13, 14, 15, 16, 17];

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

/// Per-stage depth headroom — the original `SolveOptions::max_depth` default the
/// audited baseline ran with (each substep optimum stays far below 20).
const STAGE_MAX_DEPTH: u8 = 20;

// --- Stage predicates (public: the test-side verification contract) ---

/// The four D edges (DR, DF, DL, DB) home and oriented, and all four D
/// corner positions oriented (D-corner permutation still free).
pub fn is_squares_solved(s: &CubeState) -> bool {
    is_cross(s) && s.co[4..8] == [0; 4]
}

/// Squares + the middle edges FR/FL/BL solved + the four U edges oriented.
/// The one remaining F2L pair is DRB+BR.
pub fn is_f2l_minus_1_solved(s: &CubeState) -> bool {
    is_squares_solved(s)
        && s.ep[8..11] == MID_EDGES
        && s.eo[8..11] == [0; 3]
        && s.eo[0..4] == [0; 4]
}

/// F2L-1 + BR and the four U edges solved + DRB and URF solved. Only the
/// three corners UFL/ULB/UBR remain unsolved.
pub fn is_corner_edge_pairs_solved(s: &CubeState) -> bool {
    is_f2l_minus_1_solved(s)
        && s.ep[11] == 11
        && s.eo[11] == 0
        && s.ep[0..4] == U_EDGES
        && s.eo[0..4] == [0; 4]
        && s.cp[7] == 7
        && s.co[7] == 0
        && s.cp[0] == 0
        && s.co[0] == 0
}

/// The final-corners stage goal: the solved cube.
pub fn is_final_corners_solved(s: &CubeState) -> bool {
    s.is_solved()
}

// --- Internal sub-goal helpers ---

fn is_cross(s: &CubeState) -> bool {
    s.ep[4..8] == D_EDGES && s.eo[4..8] == [0; 4]
}

fn is_pair_solved(s: &CubeState, corner: u8, edge: u8) -> bool {
    let (c, e) = (corner as usize, edge as usize);
    s.cp[c] == corner && s.co[c] == 0 && s.ep[e] == edge && s.eo[e] == 0
}

fn is_all_pairs_solved(s: &CubeState) -> bool {
    F2L_PAIRS.iter().all(|&(c, e)| is_pair_solved(s, c, e))
}

// --- Pattern indices ---

/// Inverse position maps (original caches these once per heuristic call).
fn corner_pos_map(s: &CubeState) -> [u8; 8] {
    let mut c_pos = [0u8; 8];
    for (p, &c) in s.cp.iter().enumerate() {
        c_pos[c as usize] = p as u8;
    }
    c_pos
}

fn edge_pos_map(s: &CubeState) -> [u8; 12] {
    let mut e_pos = [0u8; 12];
    for (p, &e) in s.ep.iter().enumerate() {
        e_pos[e as usize] = p as u8;
    }
    e_pos
}

fn corner_idx_at(
    s: &CubeState,
    c_pos: &[u8; 8],
    cubies: &[u8],
    k: usize,
    blocks: &[u32; 6],
    oe: u32,
) -> u32 {
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    for (d, &c) in cubies.iter().enumerate().take(k) {
        let at = c_pos[c as usize] as usize;
        pos[d] = at as u8;
        ori[d] = s.co[at];
    }
    staged::rank_perm(&pos, k, blocks) * oe + staged::corner_orient_idx(&ori, k)
}

fn edge_idx_at(
    s: &CubeState,
    e_pos: &[u8; 12],
    cubies: &[u8],
    k: usize,
    blocks: &[u32; 6],
    oe: u32,
) -> u32 {
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    for (d, &c) in cubies.iter().enumerate().take(k) {
        let at = e_pos[c as usize] as usize;
        pos[d] = at as u8;
        ori[d] = s.eo[at];
    }
    staged::rank_perm(&pos, k, blocks) * oe + staged::edge_orient_bits(&ori, k)
}

fn pair_id_at(s: &CubeState, c_pos: &[u8; 8], e_pos: &[u8; 12], corner: u8, edge: u8) -> u32 {
    let atc = c_pos[corner as usize] as usize;
    let ate = e_pos[edge as usize] as usize;
    ((atc as u32 * 3 + u32::from(s.co[atc])) * 24) + ate as u32 * 2 + u32::from(s.eo[ate])
}

fn corner_perm_rank(c_pos: &[u8; 8], cubies: &[u8], k: usize, blocks: &[u32; 6]) -> u32 {
    let mut pos = [0u8; 6];
    for (d, &c) in cubies.iter().enumerate().take(k) {
        pos[d] = c_pos[c as usize];
    }
    staged::rank_perm(&pos, k, blocks)
}

fn edge_perm_rank(e_pos: &[u8; 12], cubies: &[u8], k: usize, blocks: &[u32; 6]) -> u32 {
    let mut pos = [0u8; 6];
    for (d, &c) in cubies.iter().enumerate().take(k) {
        pos[d] = e_pos[c as usize];
    }
    staged::rank_perm(&pos, k, blocks)
}

// --- Tables + process-wide cache ---

struct Tables {
    md: staged::MoveData,
    d_edge: Vec<u8>,
    d_corner3: Vec<u8>,
    mid_edge: Vec<u8>,
    u_edge: Vec<u8>,
    corner_pair: Vec<u8>,
    final_corner3: Vec<u8>,
    br: Vec<u8>,
    eo: Vec<u8>,
    f2l_pair: [Vec<u8>; 4],
    urf: Vec<u8>,
    d_orient: Vec<u8>,
    u_edge_corner: Vec<u8>,
    ori_full: Vec<u8>,
    ori5: Vec<u8>,
    ori_both: Vec<u8>,
    pair_perm: Vec<u8>,
    final_perm: Vec<u8>,
    /// Oll fast-path tables: the same patterns with distances measured in
    /// the restricted 15-move (non-D) metric — exact for the 15-move Oll
    /// search, inadmissible for the all-18 fallback (flag-gated, like the
    /// roux CMLL fast table).
    d_edge15: Vec<u8>,
    mid_edge15: Vec<u8>,
    d_corner15: Vec<u8>,
    d_orient15: Vec<u8>,
    pair15: [Vec<u8>; 4],
    ori_both15: Vec<u8>,
}

const ORI_BOTH_ENTRIES: usize = CORNER_ORI_ENTRIES * EDGE_ORI_ENTRIES; // 4,478,976

pub const TABLES_FILE: &str = "heise/tables.bin";
/// Cache payload tag (bump when the table semantics change). 4 = the Oll
/// 15-move fast-path tables (see `NO_D_MOVES`); 3 = the Oll heuristic
/// gained the joint corner+edge orientation PDB (see `heuristic_for`);
/// 2 = the joint permutation PDB goals are the computed solved ranks (the
/// first draft seeded two of them at the literal index 7, which is a
/// different corner arrangement).
const TABLES_TAG: u32 = 4;

fn d_edge_seed() -> usize {
    (staged::rank_perm(&D_EDGES, 4, &EDGE4_BLOCKS) * 16) as usize
}

fn corner3_seed(cubies: &[u8; 3]) -> usize {
    (staged::rank_perm(cubies, 3, &CORNER3_BLOCKS) * 27) as usize
}

fn mid_edge_seed() -> usize {
    (staged::rank_perm(&MID_EDGES, 3, &EDGE3_BLOCKS) * 8) as usize
}

fn corner_pair_seed() -> usize {
    (staged::rank_perm(&CORNER_PAIR, 2, &CORNER2_BLOCKS) * 9) as usize
}

/// Goal projection of the pairs-stage combined permutation PDB:
/// (BR, UR, UF, UL, UB) edges x (DRB, URF) corners, both solved.
fn pair_perm_goal() -> (usize, usize) {
    let e_pos = [11u8, 0, 1, 2, 3, 0];
    let c_pos = [7u8, 0, 0, 0, 0, 0];
    (
        staged::rank_perm(&e_pos, 5, &EDGE5_PERM_BLOCKS) as usize,
        staged::rank_perm(&c_pos, 2, &CORNER2_BLOCKS) as usize,
    )
}

/// Corner component of the uEdgeCorner goal: the solved (DRB, URF)
/// permutation rank (49, not the position pair [7, 0]).
fn corner_pair_goal_rank() -> usize {
    staged::rank_perm(&[7u8, 0, 0, 0, 0, 0], 2, &CORNER2_BLOCKS) as usize
}

/// Goal projection of the final-stage combined permutation PDB:
/// (UR, UF, UL, UB) edges x (UFL, ULB, UBR) corners, all solved.
fn final_perm_goal() -> (usize, usize) {
    let e_pos = [0u8, 1, 2, 3, 0, 0];
    let c_pos = [1u8, 2, 3, 0, 0, 0];
    (
        staged::rank_perm(&e_pos, 4, &EDGE4_BLOCKS) as usize,
        staged::rank_perm(&c_pos, 3, &CORNER3_BLOCKS) as usize,
    )
}

/// Orientation-space BFS seeds: every orientation vector whose selected
/// positions are zero (original multi-source goal sets).
fn ori_seeds(pred: impl Fn(&[u8; 8]) -> bool) -> Vec<u32> {
    let mut seeds = Vec::new();
    for r in 0..CORNER_ORI_ENTRIES as u32 {
        let mut co = [0u8; 8];
        staged::unrank_corner_ori(r, &mut co);
        if pred(&co) {
            seeds.push(r);
        }
    }
    seeds
}

fn corner_ori_transitions(moves: &[u8], md: &staged::MoveData) -> Vec<Vec<u32>> {
    moves
        .iter()
        .map(|&mv| {
            let m = mv as usize;
            (0..CORNER_ORI_ENTRIES as u32)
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

fn edge_ori_transitions(moves: &[u8], md: &staged::MoveData) -> Vec<Vec<u32>> {
    moves
        .iter()
        .map(|&mv| {
            let m = mv as usize;
            (0..EDGE_ORI_ENTRIES as u32)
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

/// Single-cubie PDB over (position, orientation) for one corner or edge.
fn build_cubie_db(is_corner: bool, seed: u32, md: &staged::MoveData) -> Vec<u8> {
    let entries = if is_corner { URF_ENTRIES } else { BR_ENTRIES };
    let mut dist = vec![pdb::UNREACHABLE; entries];
    dist[seed as usize] = 0;
    let mut queue = vec![seed];
    let mut head = 0usize;
    while head < queue.len() {
        let idx = queue[head];
        head += 1;
        let d = dist[idx as usize];
        let (pos, ori) = if is_corner {
            ((idx / 3) as usize, (idx % 3) as u8)
        } else {
            ((idx / 2) as usize, (idx % 2) as u8)
        };
        for m in 0..18usize {
            let (npos, nori) = if is_corner {
                let np = md.dest_cp[m][pos] as usize;
                (np, (ori + md.add_co[m][np]) % 3)
            } else {
                let np = md.dest_ep[m][pos] as usize;
                (np, ori ^ md.add_eo[m][np])
            };
            let nidx = if is_corner {
                npos * 3 + nori as usize
            } else {
                npos * 2 + nori as usize
            };
            if dist[nidx] == pdb::UNREACHABLE {
                dist[nidx] = d + 1;
                queue.push(nidx as u32);
            }
        }
    }
    dist
}

fn generate_tables() -> Tables {
    let md = staged::build_move_data();
    // One edge-4 (perm+ori) move table feeds dEdge, uEdge and the edge
    // component of the uEdgeCorner joint PDB (original rebuilds it three times).
    let edge4 = staged::build_edge_move_table(4, &EDGE4_BLOCKS, EDGE4_RANK, 16, &FACE_MOVES, &md);
    let d_edge = staged::bfs_seeded(&edge4, &[d_edge_seed() as u32]);
    let u_edge = staged::bfs_seeded(&edge4, &[0]);
    let corner3 =
        staged::build_corner_move_table(3, &CORNER3_BLOCKS, CORNER3_RANK, 27, &FACE_MOVES, &md);
    let d_corner3 = staged::bfs_seeded(&corner3, &[corner3_seed(&D_CORNERS3) as u32]);
    let final_corner3 = staged::bfs_seeded(&corner3, &[corner3_seed(&FINAL_CORNERS) as u32]);
    drop(corner3);
    let mid_edge = staged::bfs_seeded(
        &staged::build_edge_move_table(3, &EDGE3_BLOCKS, EDGE3_RANK, 8, &FACE_MOVES, &md),
        &[mid_edge_seed() as u32],
    );
    let corner_pair = staged::bfs_seeded(
        &staged::build_corner_move_table(2, &CORNER2_BLOCKS, CORNER2_RANK, 9, &FACE_MOVES, &md),
        &[corner_pair_seed() as u32],
    );
    let br = build_cubie_db(false, 11 * 2, &md); // BR edge home at pos 11
    let urf = build_cubie_db(true, 0, &md); // URF corner home at pos 0
    let t_c = corner_ori_transitions(&FACE_MOVES, &md);
    let t_e = edge_ori_transitions(&FACE_MOVES, &md);
    // The orientation PDBs share one transition table; dOrient/ori5 are
    // multi-source (all D-corners-oriented / D+URF-oriented states are
    // goals), so they BFS over the per-state layout.
    let t_c_state = staged::transpose(&t_c);
    let d_orient = staged::bfs_seeded(
        &t_c_state,
        &ori_seeds(|co| co[4] == 0 && co[5] == 0 && co[6] == 0 && co[7] == 0),
    );
    let ori_full = staged::bfs_seeded(&t_c_state, &[0]);
    let ori5 = staged::bfs_seeded(
        &t_c_state,
        &ori_seeds(|co| co[0] == 0 && co[4] == 0 && co[5] == 0 && co[6] == 0 && co[7] == 0),
    );
    let eo = pdb::bfs_distances(EDGE_ORI_ENTRIES, &t_e, 0);
    // Joint corner+edge orientation distance over all 18 moves — the same
    // strengthening the original CFOP solver applies to its OLL stage (the original
    // heise solver only maxes the separate eo/oriFull tables, which
    // measurably explodes the Oll substep; see the report). Exact for the
    // orientation-only subproblem, hence admissible for Oll.
    let ori_both = pdb::bfs_joint(CORNER_ORI_ENTRIES, EDGE_ORI_ENTRIES, &t_c, &t_e, (0, 0));
    drop(t_e);
    drop(t_c);
    // Oll fast-path tables: exact distances in the 15-move (non-D) metric.
    let edge15 = staged::build_edge_move_table(4, &EDGE4_BLOCKS, EDGE4_RANK, 16, &NO_D_MOVES, &md);
    let d_edge15 = staged::bfs_seeded(&edge15, &[d_edge_seed() as u32]);
    let mid_edge15 = staged::bfs_seeded(
        &staged::build_edge_move_table(3, &EDGE3_BLOCKS, EDGE3_RANK, 8, &NO_D_MOVES, &md),
        &[mid_edge_seed() as u32],
    );
    let d_corner15 = staged::bfs_seeded(
        &staged::build_corner_move_table(3, &CORNER3_BLOCKS, CORNER3_RANK, 27, &NO_D_MOVES, &md),
        &[corner3_seed(&D_CORNERS3) as u32],
    );
    let pair15 = std::array::from_fn(|k| {
        staged::build_pair_db(F2L_PAIRS[k].0, F2L_PAIRS[k].1, &NO_D_MOVES, &md)
    });
    let t_c15 = corner_ori_transitions(&NO_D_MOVES, &md);
    let t_e15 = edge_ori_transitions(&NO_D_MOVES, &md);
    let ori_both15 = pdb::bfs_joint(CORNER_ORI_ENTRIES, EDGE_ORI_ENTRIES, &t_c15, &t_e15, (0, 0));
    let t_c_state15 = staged::transpose(&t_c15);
    let d_orient15 = staged::bfs_seeded(
        &t_c_state15,
        &ori_seeds(|co| co[4] == 0 && co[5] == 0 && co[6] == 0 && co[7] == 0),
    );
    drop(edge15);
    let f2l_pair = std::array::from_fn(|k| {
        staged::build_pair_db(F2L_PAIRS[k].0, F2L_PAIRS[k].1, &FACE_MOVES, &md)
    });
    // Combined permutation PDBs for stage 3 (BR+U edges x DRB+URF) and
    // stage 4 (U edges x last 3 corners); uEdgeCorner joins the U-edge
    // perm+ori pattern with the DRB+URF corner permutation.
    let c2_perm_t = staged::transpose(&staged::build_corner_perm_table(
        2,
        &CORNER2_BLOCKS,
        CORNER2_RANK,
        &FACE_MOVES,
        &md,
    ));
    let c3_perm_t = staged::transpose(&staged::build_corner_perm_table(
        3,
        &CORNER3_BLOCKS,
        CORNER3_RANK,
        &FACE_MOVES,
        &md,
    ));
    let e5_perm_t = staged::transpose(&staged::build_edge_perm_table(
        5,
        &EDGE5_PERM_BLOCKS,
        EDGE5_PERM_RANK,
        &FACE_MOVES,
        &md,
    ));
    let e4_perm_t = staged::transpose(&staged::build_edge_perm_table(
        4,
        &EDGE4_BLOCKS,
        EDGE4_RANK,
        &FACE_MOVES,
        &md,
    ));
    let edge4_t = staged::transpose(&edge4);
    drop(edge4);
    let pair_perm = pdb::bfs_joint(
        EDGE5_PERM_RANK as usize,
        CORNER2_RANK as usize,
        &e5_perm_t,
        &c2_perm_t,
        pair_perm_goal(),
    );
    let final_perm = pdb::bfs_joint(
        EDGE4_RANK as usize,
        CORNER3_RANK as usize,
        &e4_perm_t,
        &c3_perm_t,
        final_perm_goal(),
    );
    // uEdgeCorner: edge pattern index 0 = U edges solved (perm+ori); the
    // corner component is the solved (DRB, URF) permutation rank (the original
    // buildPdbs seeds the joint BFS at exactly this combined index).
    let u_edge_corner = pdb::bfs_joint(
        EDGE4_ENTRIES,
        CORNER2_RANK as usize,
        &edge4_t,
        &c2_perm_t,
        (0, corner_pair_goal_rank()),
    );
    Tables {
        md,
        d_edge,
        d_corner3,
        mid_edge,
        u_edge,
        corner_pair,
        final_corner3,
        br,
        eo,
        f2l_pair,
        urf,
        d_orient,
        u_edge_corner,
        ori_full,
        ori5,
        ori_both,
        pair_perm,
        final_perm,
        d_edge15,
        mid_edge15,
        d_corner15,
        d_orient15,
        pair15,
        ori_both15,
    }
}

fn encode_tables(t: &Tables) -> Vec<u8> {
    let mut out = Vec::with_capacity(expected_payload_len());
    out.extend_from_slice(&TABLES_TAG.to_le_bytes());
    out.extend_from_slice(&t.d_edge);
    out.extend_from_slice(&t.d_corner3);
    out.extend_from_slice(&t.mid_edge);
    out.extend_from_slice(&t.u_edge);
    out.extend_from_slice(&t.corner_pair);
    out.extend_from_slice(&t.final_corner3);
    out.extend_from_slice(&t.br);
    out.extend_from_slice(&t.eo);
    for db in &t.f2l_pair {
        out.extend_from_slice(db);
    }
    out.extend_from_slice(&t.urf);
    out.extend_from_slice(&t.d_orient);
    out.extend_from_slice(&t.u_edge_corner);
    out.extend_from_slice(&t.ori_full);
    out.extend_from_slice(&t.ori5);
    out.extend_from_slice(&t.ori_both);
    out.extend_from_slice(&t.pair_perm);
    out.extend_from_slice(&t.final_perm);
    out.extend_from_slice(&t.d_edge15);
    out.extend_from_slice(&t.mid_edge15);
    out.extend_from_slice(&t.d_corner15);
    out.extend_from_slice(&t.d_orient15);
    for db in &t.pair15 {
        out.extend_from_slice(db);
    }
    out.extend_from_slice(&t.ori_both15);
    out
}

fn expected_payload_len() -> usize {
    // Lockstep with encode_tables: tag + d_edge + d_corner3 + mid_edge +
    // u_edge + corner_pair + final_corner3 + br + eo + f2l_pair x4 + urf +
    // d_orient + u_edge_corner + ori_full + ori5 + ori_both + pair_perm +
    // final_perm + d_edge15 + mid_edge15 + d_corner15 + d_orient15 +
    // pair15 x4 + ori_both15. The Oll fast-path tables d_edge15/d_corner15
    // were once missing here, which made tempcache::load reject every blob
    // (permanent cache miss). Table sizes are the reference oracle's
    // (the same 190,080 / 9,072 / 10,560 / 504 /
    // 24 / 576 / 10,644,480 / 5,322,240 / 3,991,680 / 4,478,976-entry
    // tables).
    4 + 3 * EDGE4_ENTRIES
        + 3 * CORNER3_ENTRIES
        + 2 * EDGE3_ENTRIES
        + CORNER2_ENTRIES
        + BR_ENTRIES
        + EDGE_ORI_ENTRIES
        + 8 * PAIR_ENTRIES
        + URF_ENTRIES
        + 4 * CORNER_ORI_ENTRIES
        + 2 * ORI_BOTH_ENTRIES
        + U_EDGE_CORNER_ENTRIES
        + PAIR_PERM_ENTRIES
        + FINAL_PERM_ENTRIES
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
    let d_edge = next(EDGE4_ENTRIES);
    let d_corner3 = next(CORNER3_ENTRIES);
    let mid_edge = next(EDGE3_ENTRIES);
    let u_edge = next(EDGE4_ENTRIES);
    let corner_pair = next(CORNER2_ENTRIES);
    let final_corner3 = next(CORNER3_ENTRIES);
    let br = next(BR_ENTRIES);
    let eo = next(EDGE_ORI_ENTRIES);
    let f2l_pair = std::array::from_fn(|_| next(PAIR_ENTRIES));
    let urf = next(URF_ENTRIES);
    let d_orient = next(CORNER_ORI_ENTRIES);
    let u_edge_corner = next(U_EDGE_CORNER_ENTRIES);
    let ori_full = next(CORNER_ORI_ENTRIES);
    let ori5 = next(CORNER_ORI_ENTRIES);
    let ori_both = next(ORI_BOTH_ENTRIES);
    let pair_perm = next(PAIR_PERM_ENTRIES);
    let final_perm = next(FINAL_PERM_ENTRIES);
    let d_edge15 = next(EDGE4_ENTRIES);
    let mid_edge15 = next(EDGE3_ENTRIES);
    let d_corner15 = next(CORNER3_ENTRIES);
    let d_orient15 = next(CORNER_ORI_ENTRIES);
    let pair15 = std::array::from_fn(|_| next(PAIR_ENTRIES));
    let ori_both15 = next(ORI_BOTH_ENTRIES);
    // Structural sanity: the goal projections must carry distance 0.
    if d_edge[d_edge_seed()] != 0
        || d_corner3[corner3_seed(&D_CORNERS3)] != 0
        || mid_edge[mid_edge_seed()] != 0
        || u_edge[0] != 0
        || corner_pair[corner_pair_seed()] != 0
        || final_corner3[corner3_seed(&FINAL_CORNERS)] != 0
        || br[22] != 0
        || eo[0] != 0
        || f2l_pair[0][((4 * 3) * 24 + 8 * 2) as usize] != 0
        || urf[0] != 0
        || d_orient[0] != 0
        || u_edge_corner[corner_pair_goal_rank()] != 0
        || ori_full[0] != 0
        || ori5[0] != 0
        || ori_both[0] != 0
        || pair_perm[pair_perm_goal().0 * CORNER2_RANK as usize + pair_perm_goal().1] != 0
        || final_perm[final_perm_goal().0 * CORNER3_RANK as usize + final_perm_goal().1] != 0
        || d_edge15[d_edge_seed()] != 0
        || mid_edge15[mid_edge_seed()] != 0
        || d_corner15[corner3_seed(&D_CORNERS3)] != 0
        || d_orient15[0] != 0
        || pair15[0][((4 * 3) * 24 + 8 * 2) as usize] != 0
        || ori_both15[0] != 0
    {
        return None;
    }
    Some(Tables {
        md: staged::build_move_data(),
        d_edge,
        d_corner3,
        mid_edge,
        u_edge,
        corner_pair,
        final_corner3,
        br,
        eo,
        f2l_pair,
        urf,
        d_orient,
        u_edge_corner,
        ori_full,
        ori5,
        ori_both,
        pair_perm,
        final_perm,
        d_edge15,
        mid_edge15,
        d_corner15,
        d_orient15,
        pair15,
        ori_both15,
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

/// Stage and substep kinds (original `StageKind`; the test-only Urf/UEdges
/// variants are unreachable from solve() and are not ported — the Pairs
/// heuristic is identical to the UEdges one in the original chain).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageKind {
    Squares,
    Mid1,
    Mid2,
    Mid3,
    Orient,
    BrPair,
    Oll,
    Pairs,
    Final,
}

/// Per-stage/substep goal (original `stageGoal`).
fn stage_goal(kind: StageKind, s: &CubeState) -> bool {
    match kind {
        StageKind::Squares => is_squares_solved(s),
        StageKind::Mid1 => is_cross(s) && is_pair_solved(s, 4, 8),
        StageKind::Mid2 => is_cross(s) && is_pair_solved(s, 4, 8) && is_pair_solved(s, 5, 9),
        StageKind::Mid3 => {
            is_cross(s)
                && is_pair_solved(s, 4, 8)
                && is_pair_solved(s, 5, 9)
                && is_pair_solved(s, 6, 10)
        }
        StageKind::Orient => is_f2l_minus_1_solved(s),
        StageKind::Oll => {
            is_cross(s) && is_all_pairs_solved(s) && s.co == [0; 8] && s.eo == [0; 12]
        }
        StageKind::BrPair => is_cross(s) && is_all_pairs_solved(s),
        StageKind::Pairs => is_corner_edge_pairs_solved(s),
        StageKind::Final => s.is_solved(),
    }
}

/// Heuristic = max of the stage's subproblem PDBs (original `stageHeuristic`).
/// Unreachable projections read as 0 via [`pdb::lookup`] (admissible).
/// Hand-rolled multi-source PDB indices stay here (see `generate_tables`).
/// `fast` selects the Oll 15-move-metric tables (exact for the restricted
/// Oll search); the all-18 tables stay admissible for every other search.
fn heuristic_for(t: &Tables, kind: StageKind, s: &CubeState, fast: bool) -> u8 {
    let c_pos = corner_pos_map(s);
    let e_pos = edge_pos_map(s);
    let c_idx = |cubies: &[u8], k: usize, blocks: &[u32; 6], oe: u32| {
        corner_idx_at(s, &c_pos, cubies, k, blocks, oe) as usize
    };
    let e_idx = |cubies: &[u8], k: usize, blocks: &[u32; 6], oe: u32| {
        edge_idx_at(s, &e_pos, cubies, k, blocks, oe) as usize
    };
    let pair_id = |corner: u8, edge: u8| pair_id_at(s, &c_pos, &e_pos, corner, edge) as usize;
    let ori_idx = staged::corner_ori_index(&s.co) as usize;
    let eo_idx = staged::edge_ori_index(&s.eo) as usize;
    let pair_perm_idx = || {
        (edge_perm_rank(&e_pos, &[11, 0, 1, 2, 3], 5, &EDGE5_PERM_BLOCKS) * CORNER2_RANK
            + corner_perm_rank(&c_pos, &CORNER_PAIR, 2, &CORNER2_BLOCKS)) as usize
    };
    let u_edge_corner_idx = || {
        (edge_idx_at(s, &e_pos, &U_EDGES, 4, &EDGE4_BLOCKS, 16) * CORNER2_RANK
            + corner_perm_rank(&c_pos, &CORNER_PAIR, 2, &CORNER2_BLOCKS)) as usize
    };
    let final_perm_idx = || {
        (edge_perm_rank(&e_pos, &U_EDGES, 4, &EDGE4_BLOCKS) * CORNER3_RANK
            + corner_perm_rank(&c_pos, &FINAL_CORNERS, 3, &CORNER3_BLOCKS)) as usize
    };
    let at0 = c_pos[0] as usize;
    let urf_idx = at0 * 3 + s.co[at0] as usize;
    let at11 = e_pos[11] as usize;
    let br_idx = at11 * 2 + s.eo[at11] as usize;

    // Every kind's chain starts with the D-edge distance (original flow).
    let h = pdb::lookup(&t.d_edge, e_idx(&D_EDGES, 4, &EDGE4_BLOCKS, 16));
    match kind {
        StageKind::Squares => h.max(pdb::lookup(&t.d_orient, ori_idx)),
        StageKind::Mid1 => h.max(pdb::lookup(&t.f2l_pair[0], pair_id(4, 8))),
        StageKind::Mid2 => h
            .max(pdb::lookup(&t.f2l_pair[0], pair_id(4, 8)))
            .max(pdb::lookup(&t.f2l_pair[1], pair_id(5, 9))),
        StageKind::Mid3 => h
            .max(pdb::lookup(&t.f2l_pair[0], pair_id(4, 8)))
            .max(pdb::lookup(&t.f2l_pair[1], pair_id(5, 9)))
            .max(pdb::lookup(&t.f2l_pair[2], pair_id(6, 10))),
        StageKind::Orient => h
            .max(pdb::lookup(&t.d_orient, ori_idx))
            .max(pdb::lookup(
                &t.d_corner3,
                c_idx(&D_CORNERS3, 3, &CORNER3_BLOCKS, 27),
            ))
            .max(pdb::lookup(
                &t.mid_edge,
                e_idx(&MID_EDGES, 3, &EDGE3_BLOCKS, 8),
            ))
            .max(pdb::lookup(&t.eo, eo_idx))
            .max(pdb::lookup(&t.f2l_pair[0], pair_id(4, 8)))
            .max(pdb::lookup(&t.f2l_pair[1], pair_id(5, 9)))
            .max(pdb::lookup(&t.f2l_pair[2], pair_id(6, 10))),
        StageKind::BrPair => h
            .max(pdb::lookup(&t.d_orient, ori_idx))
            .max(pdb::lookup(
                &t.d_corner3,
                c_idx(&D_CORNERS3, 3, &CORNER3_BLOCKS, 27),
            ))
            .max(pdb::lookup(&t.f2l_pair[0], pair_id(4, 8)))
            .max(pdb::lookup(&t.f2l_pair[1], pair_id(5, 9)))
            .max(pdb::lookup(&t.f2l_pair[2], pair_id(6, 10)))
            .max(pdb::lookup(&t.f2l_pair[3], pair_id(7, 11))),
        StageKind::Oll if fast => {
            // 15-move fast path: every term is exact in the restricted
            // metric (see `NO_D_MOVES`).
            h.max(pdb::lookup(
                &t.d_edge15,
                e_idx(&D_EDGES, 4, &EDGE4_BLOCKS, 16),
            ))
            .max(pdb::lookup(&t.d_orient15, ori_idx))
            .max(pdb::lookup(
                &t.d_corner15,
                c_idx(&D_CORNERS3, 3, &CORNER3_BLOCKS, 27),
            ))
            .max(pdb::lookup(
                &t.mid_edge15,
                e_idx(&MID_EDGES, 3, &EDGE3_BLOCKS, 8),
            ))
            .max(pdb::lookup(&t.pair15[0], pair_id(4, 8)))
            .max(pdb::lookup(&t.pair15[1], pair_id(5, 9)))
            .max(pdb::lookup(&t.pair15[2], pair_id(6, 10)))
            .max(pdb::lookup(&t.pair15[3], pair_id(7, 11)))
            .max(pdb::lookup(
                &t.ori_both15,
                ori_idx * EDGE_ORI_ENTRIES + eo_idx,
            ))
        }
        StageKind::Oll => h
            .max(pdb::lookup(&t.d_orient, ori_idx))
            .max(pdb::lookup(
                &t.d_corner3,
                c_idx(&D_CORNERS3, 3, &CORNER3_BLOCKS, 27),
            ))
            .max(pdb::lookup(
                &t.mid_edge,
                e_idx(&MID_EDGES, 3, &EDGE3_BLOCKS, 8),
            ))
            .max(pdb::lookup(&t.eo, eo_idx))
            .max(pdb::lookup(&t.f2l_pair[0], pair_id(4, 8)))
            .max(pdb::lookup(&t.f2l_pair[1], pair_id(5, 9)))
            .max(pdb::lookup(&t.f2l_pair[2], pair_id(6, 10)))
            .max(pdb::lookup(&t.f2l_pair[3], pair_id(7, 11)))
            .max(pdb::lookup(&t.ori_full, ori_idx))
            // Deviation from the original heise heuristic (the roux-report tail
            // fix, ported on evidence): the original maxes only the SEPARATE
            // eo/oriFull orientation tables, and the Oll substep explodes
            // (measured 2.3-10.4 s per solve, seeds 12/14 hard-timeout at
            // 30 s). oriBoth is the exact joint corner+edge orientation
            // distance in the all-18 metric — admissible for Oll, whose
            // goal requires zero orientation among other things, and the
            // same strengthening the original CFOP OLL ships. The table is
            // indexed by the JOINT orientation (corner * 2048 + edge).
            .max(pdb::lookup(
                &t.ori_both,
                ori_idx * EDGE_ORI_ENTRIES + eo_idx,
            )),
        StageKind::Pairs => h
            .max(pdb::lookup(&t.d_orient, ori_idx))
            .max(pdb::lookup(
                &t.d_corner3,
                c_idx(&D_CORNERS3, 3, &CORNER3_BLOCKS, 27),
            ))
            .max(pdb::lookup(&t.f2l_pair[0], pair_id(4, 8)))
            .max(pdb::lookup(&t.f2l_pair[1], pair_id(5, 9)))
            .max(pdb::lookup(&t.f2l_pair[2], pair_id(6, 10)))
            .max(pdb::lookup(&t.f2l_pair[3], pair_id(7, 11)))
            .max(pdb::lookup(&t.urf, urf_idx))
            .max(pdb::lookup(
                &t.mid_edge,
                e_idx(&MID_EDGES, 3, &EDGE3_BLOCKS, 8),
            ))
            .max(pdb::lookup(&t.eo, eo_idx))
            .max(pdb::lookup(
                &t.u_edge,
                e_idx(&U_EDGES, 4, &EDGE4_BLOCKS, 16),
            ))
            .max(pdb::lookup(
                &t.corner_pair,
                c_idx(&CORNER_PAIR, 2, &CORNER2_BLOCKS, 9),
            ))
            .max(pdb::lookup(&t.br, br_idx))
            .max(pdb::lookup(&t.pair_perm, pair_perm_idx()))
            .max(pdb::lookup(&t.u_edge_corner, u_edge_corner_idx()))
            .max(pdb::lookup(&t.ori5, ori_idx)),
        StageKind::Final => h
            .max(pdb::lookup(&t.d_orient, ori_idx))
            .max(pdb::lookup(
                &t.d_corner3,
                c_idx(&D_CORNERS3, 3, &CORNER3_BLOCKS, 27),
            ))
            .max(pdb::lookup(&t.f2l_pair[0], pair_id(4, 8)))
            .max(pdb::lookup(&t.f2l_pair[1], pair_id(5, 9)))
            .max(pdb::lookup(&t.f2l_pair[2], pair_id(6, 10)))
            .max(pdb::lookup(&t.f2l_pair[3], pair_id(7, 11)))
            .max(pdb::lookup(&t.urf, urf_idx))
            .max(pdb::lookup(
                &t.mid_edge,
                e_idx(&MID_EDGES, 3, &EDGE3_BLOCKS, 8),
            ))
            .max(pdb::lookup(&t.eo, eo_idx))
            .max(pdb::lookup(
                &t.u_edge,
                e_idx(&U_EDGES, 4, &EDGE4_BLOCKS, 16),
            ))
            .max(pdb::lookup(
                &t.corner_pair,
                c_idx(&CORNER_PAIR, 2, &CORNER2_BLOCKS, 9),
            ))
            .max(pdb::lookup(&t.br, br_idx))
            .max(pdb::lookup(&t.pair_perm, pair_perm_idx()))
            .max(pdb::lookup(&t.u_edge_corner, u_edge_corner_idx()))
            .max(pdb::lookup(&t.ori5, ori_idx))
            .max(pdb::lookup(
                &t.final_corner3,
                c_idx(&FINAL_CORNERS, 3, &CORNER3_BLOCKS, 27),
            ))
            .max(pdb::lookup(&t.ori_full, ori_idx))
            .max(pdb::lookup(&t.final_perm, final_perm_idx())),
    }
}

struct StageProblem<'a> {
    t: &'a Tables,
    kind: StageKind,
    moves: &'a [u8],
    fast: bool,
}

/// Redundant-move pruning: see `staged::prunes_append_pair` (the shared
/// home of the cfop/zz/heise rule).
///
/// Deliberate divergence: this keeps the LOWER opposite-face id first
/// (matching the cfop/zz wiring), while the original heise implementation
/// keeps the HIGHER id first (its documented outlier). Both directions are
/// lossless and preserve optimal per-stage lengths — solutions differ only
/// within their equal-length canonical class, never in validity.
impl SearchProblem for StageProblem<'_> {
    type Node = CubeState;

    fn num_moves(&self) -> usize {
        self.moves.len()
    }

    fn is_goal(&self, node: &CubeState) -> bool {
        stage_goal(self.kind, node)
    }

    fn heuristic(&self, node: &CubeState) -> u8 {
        heuristic_for(self.t, self.kind, node, self.fast)
    }

    fn step(&self, node: &CubeState, move_index: usize) -> CubeState {
        staged::fast_apply(node, self.moves[move_index] as usize, &self.t.md)
    }

    fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
        staged::prunes_append_pair(path, self.moves[move_index])
    }

    fn move_id(&self, move_index: usize) -> u8 {
        self.moves[move_index]
    }
}

fn run_stage(
    t: &Tables,
    kind: StageKind,
    moves: &[u8],
    fast: bool,
    start: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Vec<u8>, SolveError> {
    if stage_goal(kind, start) {
        return Ok(Vec::new());
    }
    let problem = StageProblem {
        t,
        kind,
        moves,
        fast,
    };
    let limits = Limits {
        deadline,
        stop,
        max_depth: STAGE_MAX_DEPTH,
        sort_children: true,
    };
    match search::ida_star(&problem, start, &limits) {
        search::Outcome::Solved(path) => Ok(path),
        search::Outcome::Timeout | search::Outcome::Stopped => Err(SolveError::Timeout),
        // Exhausted on the real (all-18) move set: disambiguate like the
        // original capped probe — reachable but over the stage bound is Timeout,
        // genuinely unreachable is Unsolvable. The restricted fast path
        // skips the probe: its exhaustion falls back to the full search
        // (run_oll_stage), which is itself the disambiguator.
        search::Outcome::Exhausted if !fast => {
            match search::probe_exhausted(&problem, start, deadline, stop) {
                search::Outcome::Exhausted => Err(SolveError::Unsolvable),
                _ => Err(SolveError::Timeout),
            }
        }
        search::Outcome::Exhausted => Err(SolveError::Timeout),
    }
}

/// The Oll substep: 15-move fast path first (see `NO_D_MOVES`), full
/// all-18 search as the completeness fallback.
fn run_oll_stage(
    t: &Tables,
    start: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Vec<u8>, SolveError> {
    if stage_goal(StageKind::Oll, start) {
        return Ok(Vec::new());
    }
    match run_stage(t, StageKind::Oll, &NO_D_MOVES, true, start, deadline, stop) {
        Ok(path) => Ok(path),
        Err(SolveError::Timeout) if stop.load(Ordering::Relaxed) => Err(SolveError::Timeout),
        // Exhausted (or deadline) on the restricted set: retry the full
        // move set — the shared deadline keeps the retry bounded.
        Err(_) => run_stage(t, StageKind::Oll, &FACE_MOVES, false, start, deadline, stop),
    }
}

// --- Commutator-group BFS (the pairs / final-corners steps) ---

/// F2L-preserving U-permutation generators: U rotations plus the edge
/// 3-cycle (`edgeAlg`, preserves corners) and the corner 3-cycle
/// (`cornerAlg`, preserves edges), each with its inverse.
fn pll_generators(include_edge_alg: bool) -> &'static Vec<Vec<u8>> {
    fn parse(text: &str) -> Vec<u8> {
        crate::moves::parse_moves(text)
            .expect("the commutator generators are valid notation")
            .iter()
            .map(|&m| staged::move_idx(m).expect("generator moves are face moves"))
            .collect()
    }
    fn inverse(seq: &[u8]) -> Vec<u8> {
        seq.iter().rev().map(|&id| staged::inverse_id(id)).collect()
    }
    static WITH: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    static WITHOUT: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    let build = |with_edge: bool| -> Vec<Vec<u8>> {
        let edge_alg = parse("R' U R' U' R' U' R' U R U R2");
        let corner_alg = parse("R2 F2 R' B' R F2 R' B R'");
        let mut gens = vec![parse("U"), parse("U2"), parse("U'")];
        if with_edge {
            let inv = inverse(&edge_alg);
            gens.push(edge_alg);
            gens.push(inv);
        }
        let inv = inverse(&corner_alg);
        gens.push(corner_alg);
        gens.push(inv);
        gens
    };
    if include_edge_alg {
        WITH.get_or_init(|| build(true))
    } else {
        WITHOUT.get_or_init(|| build(false))
    }
}

/// BFS key: joint (U-edge positions, U-corner positions) permutation rank.
/// The generators preserve every non-U cubie and all orientations, so this
/// key is injective on the states the BFS reaches.
fn u_perm_key(s: &CubeState) -> u32 {
    let mut e_pos = [0u8; 6];
    let mut c_pos = [0u8; 6];
    for (d, &c) in U_EDGES.iter().enumerate() {
        e_pos[d] = staged::find_edge_pos(s, c) as u8;
        c_pos[d] = staged::find_corner_pos(s, c) as u8;
    }
    staged::rank_perm(&e_pos, 4, &EDGE4_BLOCKS) * 1_680
        + staged::rank_perm(&c_pos, 4, &CORNER4_BLOCKS)
}

/// BFS over the F2L-preserving U-permutation group. `goal_pairs` selects
/// the pairs-stage goal (P3 state that is NOT yet solved — the method's
/// shape keeps three corners for the final stage); otherwise the goal is
/// the solved cube. Returns move ids, or `None` when unreachable (the
/// caller falls back to IDA*).
fn pll_bfs(
    start: &CubeState,
    md: &staged::MoveData,
    include_edge_alg: bool,
    goal_pairs: bool,
) -> Option<Vec<u8>> {
    let goal = |s: &CubeState| {
        if goal_pairs {
            is_corner_edge_pairs_solved(s) && !s.is_solved()
        } else {
            s.is_solved()
        }
    };
    if goal(start) {
        return Some(Vec::new());
    }
    let gens = pll_generators(include_edge_alg);
    let start_key = u_perm_key(start);
    let mut states: HashMap<u32, CubeState> = HashMap::with_capacity(600);
    let mut parent: HashMap<u32, (u32, u8)> = HashMap::with_capacity(600);
    let mut queue: Vec<u32> = Vec::with_capacity(600);
    states.insert(start_key, *start);
    queue.push(start_key);
    let mut found = None;
    let mut head = 0usize;
    while head < queue.len() && found.is_none() {
        let key = queue[head];
        head += 1;
        let cur = states[&key];
        for (gi, gen) in gens.iter().enumerate() {
            let mut next = cur;
            for &mv in gen {
                next = staged::fast_apply(&next, mv as usize, md);
            }
            let nkey = u_perm_key(&next);
            if states.contains_key(&nkey) {
                continue;
            }
            states.insert(nkey, next);
            parent.insert(nkey, (key, gi as u8));
            if goal(&next) {
                found = Some(nkey);
                break;
            }
            queue.push(nkey);
        }
    }
    let found = found?;
    let mut gen_path = Vec::new();
    let mut k = found;
    while k != start_key {
        let (pk, gi) = parent[&k];
        gen_path.push(gi);
        k = pk;
    }
    gen_path.reverse();
    let mut out = Vec::new();
    for &gi in &gen_path {
        out.extend_from_slice(&gens[gi as usize]);
    }
    Some(out)
}

// --- Public API ---

/// One solved stage: name, moves, and its wall time in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSolution {
    pub name: &'static str,
    pub moves: Vec<Move>,
    pub ms: u32,
}

/// Successful solve broken at the stage boundaries
/// (squares, f2l_minus_1, corner_edge_pairs, final_corners).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolveTrace {
    pub stages: Vec<StageSolution>,
    pub moves: Vec<Move>,
}

/// Stage names in solve order.
pub const STAGE_NAMES: [&str; 4] = [
    "squares",
    "f2l_minus_1",
    "corner_edge_pairs",
    "final_corners",
];

/// Whether `m` is inside `stage`'s allowed move set (layer-1 contract,
/// checked on the emitted tokens). Every Heise stage allows all 18 face
/// moves.
pub fn stage_allows(stage: &str, m: &Move) -> bool {
    let face_ok = matches!(
        m.face,
        Face::U | Face::R | Face::F | Face::D | Face::L | Face::B
    );
    matches!(
        stage,
        "squares" | "f2l_minus_1" | "corner_edge_pairs" | "final_corners"
    ) && face_ok
}

fn stage_predicate(name: &str, s: &CubeState) -> bool {
    match name {
        "squares" => is_squares_solved(s),
        "f2l_minus_1" => is_f2l_minus_1_solved(s),
        "corner_edge_pairs" => is_corner_edge_pairs_solved(s),
        "final_corners" => s.is_solved(),
        _ => false,
    }
}

/// Apply a stage/substep path through the CORE move tables and re-check
/// its goal (layer 1). Returns the emitted tokens.
fn commit_path(
    kind: StageKind,
    path: &[u8],
    cur: &mut CubeState,
    out: &mut Vec<Move>,
) -> Result<(), SolveError> {
    for &id in path {
        let m = Move::from(MoveId::new(id).expect("face id"));
        cur.apply(m).map_err(|_| SolveError::Unsolvable)?;
        out.push(m);
    }
    if !stage_goal(kind, cur) {
        return Err(SolveError::Unsolvable);
    }
    Ok(())
}

/// Solve `cube` with Heise. `deadline` bounds the wall time; `stop` is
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
        });
    }
    let t = tables();
    let mut cur = *cube;
    let mut stages: Vec<StageSolution> = Vec::with_capacity(4);

    // Stage 1: squares.
    let t0 = Instant::now();
    let path = run_stage(
        &t,
        StageKind::Squares,
        &FACE_MOVES,
        false,
        &cur,
        deadline,
        stop,
    )?;
    let mut toks = Vec::new();
    commit_path(StageKind::Squares, &path, &mut cur, &mut toks)?;
    stages.push(StageSolution {
        name: "squares",
        moves: toks,
        ms: t0.elapsed().as_millis() as u32,
    });

    // Stage 2: F2L-1 — three F2L sub-pairs plus orientation, so each IDA*
    // stays deep only within one pair; the concatenated moves form the
    // reported stage.
    let t0 = Instant::now();
    let mut toks = Vec::new();
    for kind in [
        StageKind::Mid1,
        StageKind::Mid2,
        StageKind::Mid3,
        StageKind::Orient,
    ] {
        let path = run_stage(&t, kind, &FACE_MOVES, false, &cur, deadline, stop)?;
        commit_path(kind, &path, &mut cur, &mut toks)?;
    }
    if !toks.iter().all(|m| stage_allows("f2l_minus_1", m)) || !stage_predicate("f2l_minus_1", &cur)
    {
        return Err(SolveError::Unsolvable);
    }
    stages.push(StageSolution {
        name: "f2l_minus_1",
        moves: toks,
        ms: t0.elapsed().as_millis() as u32,
    });

    // Stage 3: corner-edge pairs — complete F2L, orient the last layer,
    // then the commutator-group BFS for the last five edges + two corners
    // (leaving three corners); full IDA* on the stage predicate as
    // fallback.
    let t0 = Instant::now();
    let mut toks = Vec::new();
    for kind in [StageKind::BrPair, StageKind::Oll] {
        let path = if kind == StageKind::Oll {
            run_oll_stage(&t, &cur, deadline, stop)?
        } else {
            run_stage(&t, kind, &FACE_MOVES, false, &cur, deadline, stop)?
        };
        commit_path(kind, &path, &mut cur, &mut toks)?;
    }
    if !is_corner_edge_pairs_solved(&cur) {
        match pll_bfs(&cur, &t.md, true, true) {
            Some(path) => {
                let mut path_toks = Vec::new();
                commit_path(StageKind::Pairs, &path, &mut cur, &mut path_toks)?;
                toks.extend(path_toks);
            }
            None => {
                let path = run_stage(
                    &t,
                    StageKind::Pairs,
                    &FACE_MOVES,
                    false,
                    &cur,
                    deadline,
                    stop,
                )?;
                commit_path(StageKind::Pairs, &path, &mut cur, &mut toks)?;
            }
        }
    }
    if !toks.iter().all(|m| stage_allows("corner_edge_pairs", m))
        || !stage_predicate("corner_edge_pairs", &cur)
    {
        return Err(SolveError::Unsolvable);
    }
    stages.push(StageSolution {
        name: "corner_edge_pairs",
        moves: toks,
        ms: t0.elapsed().as_millis() as u32,
    });

    // Stage 4: final corners — BFS over the corner 3-cycle commutator
    // group; IDA* fallback.
    let t0 = Instant::now();
    let mut toks = Vec::new();
    match pll_bfs(&cur, &t.md, false, false) {
        Some(path) => commit_path(StageKind::Final, &path, &mut cur, &mut toks)?,
        None => {
            let path = run_stage(
                &t,
                StageKind::Final,
                &FACE_MOVES,
                false,
                &cur,
                deadline,
                stop,
            )?;
            commit_path(StageKind::Final, &path, &mut cur, &mut toks)?;
        }
    }
    if !toks.iter().all(|m| stage_allows("final_corners", m))
        || !stage_predicate("final_corners", &cur)
    {
        return Err(SolveError::Unsolvable);
    }
    stages.push(StageSolution {
        name: "final_corners",
        moves: toks,
        ms: t0.elapsed().as_millis() as u32,
    });

    // Layer 2: full-identity check including centres, plus a fresh replay
    // of the whole solution through the core tables. (The original heise checks
    // only the fast-applied final state; the fresh replay is a deliberate
    // strictness addition here, not a port of the original behaviour.)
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
    Ok(SolveTrace { stages, moves })
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(is_squares_solved(&CubeState::SOLVED));
        assert!(is_f2l_minus_1_solved(&CubeState::SOLVED));
        assert!(is_corner_edge_pairs_solved(&CubeState::SOLVED));
        assert!(is_final_corners_solved(&CubeState::SOLVED));
        // R keeps the D edges home but twists DFR/DRB orientations.
        let mut r = CubeState::SOLVED;
        r.apply(Move::parse_token("R").expect("R")).expect("apply");
        assert!(!is_squares_solved(&r), "R moves D corner orientations");
        // D keeps D-corner orientations but breaks the D-edge positions.
        let mut d = CubeState::SOLVED;
        d.apply(Move::parse_token("D").expect("D")).expect("apply");
        assert!(!is_squares_solved(&d));
        // The commutator generators really are PLLs: each preserves the
        // other piece set's positions and all orientations.
        let mut e = CubeState::SOLVED;
        for m in crate::moves::parse_moves("R' U R' U' R' U' R' U R U R2").expect("edge alg") {
            e.apply(m).expect("apply");
        }
        assert!(
            e.cp == CubeState::SOLVED.cp && e.co == CubeState::SOLVED.co,
            "edge alg preserves corners"
        );
        assert_ne!(e, CubeState::SOLVED, "edge alg cycles U edges");
        let mut c = CubeState::SOLVED;
        for m in crate::moves::parse_moves("R2 F2 R' B' R F2 R' B R'").expect("corner alg") {
            c.apply(m).expect("apply");
        }
        assert!(
            c.ep == CubeState::SOLVED.ep && c.eo == CubeState::SOLVED.eo,
            "corner alg preserves edges"
        );
        assert_ne!(c, CubeState::SOLVED, "corner alg cycles U corners");
    }

    #[test]
    fn stage_move_set_contract() {
        for name in STAGE_NAMES {
            for tok in ["U", "R'", "F2", "D", "L2", "B"] {
                let m = Move::parse_token(tok).expect("tok");
                assert!(stage_allows(name, &m), "{name} allows {tok}");
            }
            let m = Move::parse_token("M").expect("M");
            assert!(!stage_allows(name, &m), "{name} forbids slice moves");
        }
        assert!(!stage_allows("nope", &Move::parse_token("U").expect("U")));
    }

    #[test]
    fn goal_projections_carry_distance_zero() {
        let t = tables();
        assert_eq!(t.d_edge[d_edge_seed()], 0, "dEdge goal");
        assert_eq!(t.d_corner3[corner3_seed(&D_CORNERS3)], 0, "dCorner3 goal");
        assert_eq!(t.mid_edge[mid_edge_seed()], 0, "midEdge goal");
        assert_eq!(t.u_edge[0], 0, "uEdge goal");
        assert_eq!(t.corner_pair[corner_pair_seed()], 0, "cornerPair goal");
        assert_eq!(
            t.final_corner3[corner3_seed(&FINAL_CORNERS)],
            0,
            "finalCorner3 goal"
        );
        assert_eq!(t.br[22], 0, "br goal");
        assert_eq!(t.eo[0], 0, "eo goal");
        for k in 0..4usize {
            let (c, e) = F2L_PAIRS[k];
            let start = ((c as u32 * 3) * 24 + e as u32 * 2) as usize;
            assert_eq!(t.f2l_pair[k][start], 0, "f2lPair[{k}] goal");
        }
        assert_eq!(t.urf[0], 0, "urf goal");
        assert_eq!(t.d_orient[0], 0, "dOrient goal (all-zero orientation)");
        assert_eq!(
            t.u_edge_corner[corner_pair_goal_rank()],
            0,
            "uEdgeCorner goal"
        );
        assert_eq!(t.ori_full[0], 0, "oriFull goal");
        assert_eq!(t.ori5[0], 0, "ori5 goal");
        assert_eq!(t.ori_both[0], 0, "oriBoth goal");
        assert_eq!(
            t.pair_perm[pair_perm_goal().0 * CORNER2_RANK as usize + pair_perm_goal().1],
            0,
            "pairPerm goal"
        );
        assert_eq!(
            t.final_perm[final_perm_goal().0 * CORNER3_RANK as usize + final_perm_goal().1],
            0,
            "finalPerm goal"
        );
    }

    #[test]
    fn heuristics_stay_below_true_walk_depth() {
        let t = tables();
        let mut rng = Xorshift::new(11);
        for k in [1usize, 3, 6, 9] {
            let s = walked(&mut rng, k);
            for kind in [
                StageKind::Squares,
                StageKind::Mid1,
                StageKind::Mid2,
                StageKind::Mid3,
                StageKind::Orient,
                StageKind::BrPair,
                StageKind::Oll,
                StageKind::Pairs,
                StageKind::Final,
            ] {
                let h = heuristic_for(&t, kind, &s, false);
                assert!(h as usize <= k, "{kind:?} h {h} > walk depth {k}");
            }
        }
        // The fast tables measure distances in the 15-move (non-D) metric,
        // so they are only bounded by walks that never use D (a D-move walk
        // can leave the no-D coset, making the restricted distance larger
        // than the walk length — not an admissibility violation for the
        // restricted search that never uses D).
        let mut rng = Xorshift::new(12);
        for k in [1usize, 3, 6, 9] {
            let mut s = CubeState::SOLVED;
            for _ in 0..k {
                let id = MoveId::new(NO_D_MOVES[(rng.next() % 15) as usize]).expect("id");
                s.apply(id).expect("walk keeps states valid");
            }
            for kind in [StageKind::Oll, StageKind::Pairs] {
                let hf = heuristic_for(&t, kind, &s, true);
                assert!(hf as usize <= k, "{kind:?} fast h {hf} > walk depth {k}");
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
        let deadline = Instant::now() + std::time::Duration::from_secs(300);
        for seed in 1u64..=2 {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let cube = walked(&mut rng, 20);
            let trace = solve_with_trace(&cube, deadline, &stop).unwrap_or_else(|e| panic!("{e}"));
            let mut s = cube;
            for m in &trace.moves {
                s.apply(*m).expect("solution move");
            }
            assert!(s.is_solved(), "seed {seed} solution restores the cube");
            assert_eq!(trace.stages.len(), 4, "four stages");
            assert_eq!(
                trace.stages.iter().map(|st| st.name).collect::<Vec<_>>(),
                STAGE_NAMES
            );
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
                assert!(
                    stage_predicate(stage.name, &st),
                    "stage {} predicate failed",
                    stage.name
                );
            }
        }
    }

    /// Diagnostic (run with --ignored --nocapture): per-substep wall time
    /// over depth-20 scrambles, to locate the timeout tail.
    #[test]
    #[ignore]
    fn scan_substep_timings_over_seeds() {
        let stop = AtomicBool::new(false);
        println!("seed | squares | mid1 | mid2 | mid3 | orient | brpair | oll | total_ms");
        for seed in 1u64..=50 {
            let mut rng = Xorshift::new(seed * 977 + 13);
            let cube = walked(&mut rng, 20);
            let t = tables();
            let deadline = Instant::now() + std::time::Duration::from_secs(30);
            let mut cur = cube;
            let mut cells: Vec<String> = Vec::new();
            let mut total = 0u128;
            let mut failed = false;
            for kind in [
                StageKind::Squares,
                StageKind::Mid1,
                StageKind::Mid2,
                StageKind::Mid3,
                StageKind::Orient,
                StageKind::BrPair,
                StageKind::Oll,
            ] {
                let t0 = Instant::now();
                let result = if kind == StageKind::Oll {
                    run_oll_stage(&t, &cur, deadline, &stop)
                } else {
                    run_stage(&t, kind, &FACE_MOVES, false, &cur, deadline, &stop)
                };
                match result {
                    Ok(path) => {
                        for &id in &path {
                            cur = staged::fast_apply(&cur, id as usize, &t.md);
                        }
                        let ms = t0.elapsed().as_millis();
                        total += ms;
                        cells.push(format!("{ms}"));
                    }
                    Err(e) => {
                        cells.push(format!("ERR({e})"));
                        total += t0.elapsed().as_millis();
                        failed = true;
                        break;
                    }
                }
            }
            println!(
                "{seed} | {} | total {}{}",
                cells.join(" | "),
                total,
                if failed { " (failed)" } else { "" }
            );
        }
    }

    /// Diagnostic (run with --ignored --nocapture): table coverage stats,
    /// for comparison against the original build log.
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
        println!("dEdge {:?}", stats(&t.d_edge));
        println!("dCorner3 {:?}", stats(&t.d_corner3));
        println!("midEdge {:?}", stats(&t.mid_edge));
        println!("uEdge {:?}", stats(&t.u_edge));
        println!("cornerPair {:?}", stats(&t.corner_pair));
        println!("finalCorner3 {:?}", stats(&t.final_corner3));
        println!("br {:?}", stats(&t.br));
        println!("eo {:?}", stats(&t.eo));
        println!("f2lPair0 {:?}", stats(&t.f2l_pair[0]));
        println!("urf {:?}", stats(&t.urf));
        println!("dOrient {:?}", stats(&t.d_orient));
        println!("uEdgeCorner {:?}", stats(&t.u_edge_corner));
        println!("oriFull {:?}", stats(&t.ori_full));
        println!("ori5 {:?}", stats(&t.ori5));
        println!("oriBoth {:?}", stats(&t.ori_both));
        println!("pairPerm {:?}", stats(&t.pair_perm));
        println!("finalPerm {:?}", stats(&t.final_perm));
    }
}
