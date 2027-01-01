//! CFOP solver: Cross → F2L (4 pairs) → OLL → PLL.
//!
//! Port of the audited C++ `src/solvers/cfop/` (per-stage IDA* over the
//! full cubie state with pattern-database heuristics; centres stay identity
//! throughout because only the 18 face moves are ever searched or emitted).
//! Stage predicates, restricted move sets, PDB constructions and the
//! three-layer verification invariant mirror the C++ solver.
//!
//! ## Stage move sets
//!
//! Cross/F2L/PLL allow all 18 face moves; OLL forbids D moves (15 tokens)
//! so the first two layers stay intact in the ordinary CFOP sense (any OLL
//! algorithm needs no D move); PLL allows D because several standard PLL
//! algorithms use D moves.
//!
//! ## PLL ordering
//!
//! The 21 standard face-only PLL algorithms are tried first with U pre/post
//! rotations (simulation-verified before emission); per-stage IDA* remains
//! as fallback — first the two-phase split (solve the U corners, then the U
//! edges, both over the 15 non-D moves with the split's remaining depth as
//! the second bound), then the single-phase search. Every candidate path is
//! re-verified through the core before it is reported.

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

// --- Pattern-space constants (mirrors solver.cpp:31-42) ---

const CROSS_IDS: [u8; 4] = [4, 5, 6, 7]; // DR, DF, DL, DB
const U_IDS: [u8; 4] = [0, 1, 2, 3];

const EDGE4_BLOCKS: [u32; 6] = [990, 90, 9, 1, 0, 0]; // P(12-d-1, 4-d-1)
const CORNER4_BLOCKS: [u32; 6] = [210, 30, 5, 1, 0, 0]; // P(8-d-1, 4-d-1)
const EDGE4_RANK: u32 = 11_880; // P(12, 4)
const CORNER4_RANK: u32 = 1_680; // P(8, 4)
const EDGE4_ENTRIES: usize = (EDGE4_RANK * 16) as usize; // 190,080
const CORNER4_ENTRIES: usize = (CORNER4_RANK * 81) as usize; // 136,080
const PAIR_ENTRIES: usize = 576; // 24 * 24
const ORI_C_ENTRIES: usize = 2_187; // 3^7
const ORI_E_ENTRIES: usize = 2_048; // 2^11
const ORI_BOTH_ENTRIES: usize = ORI_C_ENTRIES * ORI_E_ENTRIES; // 4,478,976
const PLL_PERM_ENTRIES: usize = (CORNER4_RANK * EDGE4_RANK) as usize; // 19,958,400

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
/// OLL/search move set: the 15 non-D face moves (ids 9..11 = D, D', D2).
const NO_D_MOVES: [u8; 15] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 12, 13, 14, 15, 16, 17];

/// Per-stage depth headroom — the C++ `SolveOptions::max_depth` default the
/// audited baseline ran with; every stage's optimum is well below it (the
/// longest standard OLL/PLL algorithms are 14/15 moves plus U pre/post
/// rotations). Exhaustion maps to Timeout, as in the C++ probe run.
const STAGE_MAX_DEPTH: u8 = 20;

// --- PDB builders ---

fn cross_seed() -> u32 {
    let pos = CROSS_IDS;
    staged::rank_perm(&pos, 4, &EDGE4_BLOCKS) * 16
}

fn multi_edge_seeds(rank_entries: u32) -> Vec<u32> {
    // Goal set "any permutation, orientation 0" (C++ multiSourceOriented).
    (0..rank_entries).map(|r| r * 16).collect()
}

fn multi_corner_seeds(rank_entries: u32) -> Vec<u32> {
    (0..rank_entries).map(|r| r * 81).collect()
}

fn ori_corner_transitions(moves: &[u8], md: &staged::MoveData) -> Vec<Vec<u32>> {
    moves
        .iter()
        .map(|&mv| {
            let m = mv as usize;
            (0..ORI_C_ENTRIES as u32)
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

fn ori_edge_transitions(moves: &[u8], md: &staged::MoveData) -> Vec<Vec<u32>> {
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

struct Tables {
    md: staged::MoveData,
    cross18: Vec<u8>,
    cross15: Vec<u8>,
    pair18: [Vec<u8>; 4],
    pair15: [Vec<u8>; 4],
    oll_c: Vec<u8>,
    oll_e: Vec<u8>,
    pll_c: Vec<u8>,
    pll_e: Vec<u8>,
    ori_c: Vec<u8>,
    ori_e: Vec<u8>,
    ori_both: Vec<u8>,
    pll_perm: Vec<u8>,
}

pub const TABLES_FILE: &str = "cfop/tables.bin";
/// Cache payload tag (bump when the table semantics change).
const TABLES_TAG: u32 = 1;

fn cross_goal_e() -> usize {
    (staged::rank_perm(&CROSS_IDS, 4, &EDGE4_BLOCKS) * 16) as usize
}

fn generate_tables() -> Tables {
    let md = staged::build_move_data();
    let e18 = staged::build_edge_move_table(4, &EDGE4_BLOCKS, EDGE4_RANK, 16, &FACE_MOVES, &md);
    let cross18 = staged::bfs_seeded(&e18, &[cross_seed()]);
    drop(e18);
    // One 15-move edge table feeds cross15, oll_e and pll_e (C++ rebuilds
    // the identical table three times).
    let e15 = staged::build_edge_move_table(4, &EDGE4_BLOCKS, EDGE4_RANK, 16, &NO_D_MOVES, &md);
    let cross15 = staged::bfs_seeded(&e15, &[cross_seed()]);
    let oll_e = staged::bfs_seeded(&e15, &multi_edge_seeds(EDGE4_RANK));
    let pll_e = staged::bfs_seeded(&e15, &[0]);
    drop(e15);
    let c15 =
        staged::build_corner_move_table(4, &CORNER4_BLOCKS, CORNER4_RANK, 81, &NO_D_MOVES, &md);
    let oll_c = staged::bfs_seeded(&c15, &multi_corner_seeds(CORNER4_RANK));
    let pll_c = staged::bfs_seeded(&c15, &[0]);
    drop(c15);
    let pair18 =
        std::array::from_fn(|k| staged::build_pair_db(4 + k as u8, 8 + k as u8, &FACE_MOVES, &md));
    let pair15 =
        std::array::from_fn(|k| staged::build_pair_db(4 + k as u8, 8 + k as u8, &NO_D_MOVES, &md));
    let t_c = ori_corner_transitions(&NO_D_MOVES, &md);
    let t_e = ori_edge_transitions(&NO_D_MOVES, &md);
    let ori_c = pdb::bfs_distances(ORI_C_ENTRIES, &t_c, 0);
    let ori_e = pdb::bfs_distances(ORI_E_ENTRIES, &t_e, 0);
    let ori_both = pdb::bfs_joint(ORI_C_ENTRIES, ORI_E_ENTRIES, &t_c, &t_e, (0, 0));
    // PLL permutation PDB over ALL 18 moves (see heuristic_for: the 15-move
    // tables can overestimate the all-18 PLL distance; the permutation
    // relaxation is rebuilt with the full move set instead).
    let c_perm_t = staged::transpose(&staged::build_corner_perm_table(
        4,
        &CORNER4_BLOCKS,
        CORNER4_RANK,
        &FACE_MOVES,
        &md,
    ));
    let e_perm_t = staged::transpose(&staged::build_edge_perm_table(
        4,
        &EDGE4_BLOCKS,
        EDGE4_RANK,
        &FACE_MOVES,
        &md,
    ));
    let pll_perm = pdb::bfs_joint(
        CORNER4_RANK as usize,
        EDGE4_RANK as usize,
        &c_perm_t,
        &e_perm_t,
        (0, 0),
    );
    Tables {
        md,
        cross18,
        cross15,
        pair18,
        pair15,
        oll_c,
        oll_e,
        pll_c,
        pll_e,
        ori_c,
        ori_e,
        ori_both,
        pll_perm,
    }
}

fn encode_tables(t: &Tables) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + expected_payload_len() - 4);
    out.extend_from_slice(&TABLES_TAG.to_le_bytes());
    out.extend_from_slice(&t.cross18);
    out.extend_from_slice(&t.cross15);
    for db in &t.pair18 {
        out.extend_from_slice(db);
    }
    for db in &t.pair15 {
        out.extend_from_slice(db);
    }
    out.extend_from_slice(&t.oll_c);
    out.extend_from_slice(&t.oll_e);
    out.extend_from_slice(&t.pll_c);
    out.extend_from_slice(&t.pll_e);
    out.extend_from_slice(&t.ori_c);
    out.extend_from_slice(&t.ori_e);
    out.extend_from_slice(&t.ori_both);
    out.extend_from_slice(&t.pll_perm);
    out
}

fn expected_payload_len() -> usize {
    // Lockstep with encode_tables: tag + cross18 + cross15 + pair18 x4 +
    // pair15 x4 + oll_c + oll_e + pll_c + pll_e + ori_c + ori_e + ori_both +
    // pll_perm. The 15-move edge tables oll_e/pll_e were once missing here,
    // which made tempcache::load reject every blob (permanent cache miss).
    // Table sizes are the C++ oracle's (cfop/solver.cpp builds the same
    // 190,080 / 136,080 / 576 / 2,187 / 2,048 / 4,478,976 / 19,958,400-
    // entry tables).
    4 + 4 * EDGE4_ENTRIES
        + 2 * CORNER4_ENTRIES
        + 8 * PAIR_ENTRIES
        + ORI_C_ENTRIES
        + ORI_E_ENTRIES
        + ORI_BOTH_ENTRIES
        + PLL_PERM_ENTRIES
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
    let pair15 = std::array::from_fn(|_| next(PAIR_ENTRIES));
    let oll_c = next(CORNER4_ENTRIES);
    let oll_e = next(EDGE4_ENTRIES);
    let pll_c = next(CORNER4_ENTRIES);
    let pll_e = next(EDGE4_ENTRIES);
    let ori_c = next(ORI_C_ENTRIES);
    let ori_e = next(ORI_E_ENTRIES);
    let ori_both = next(ORI_BOTH_ENTRIES);
    let pll_perm = next(PLL_PERM_ENTRIES);
    // Structural sanity: the goal projections must carry distance 0.
    if cross18[cross_goal_e()] != 0
        || cross15[cross_goal_e()] != 0
        || pair18[0][((4 * 3) * 24 + 8 * 2) as usize] != 0
        || oll_c[0] != 0
        || oll_e[0] != 0
        || pll_c[0] != 0
        || pll_e[0] != 0
        || ori_c[0] != 0
        || ori_e[0] != 0
        || ori_both[0] != 0
        || pll_perm[0] != 0
    {
        return None;
    }
    Some(Tables {
        md: staged::build_move_data(),
        cross18,
        cross15,
        pair18,
        pair15,
        oll_c,
        oll_e,
        pll_c,
        pll_e,
        ori_c,
        ori_e,
        ori_both,
        pll_perm,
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

/// F2L solved and every corner/edge oriented (the OLL stage goal).
pub fn is_oll_solved(s: &CubeState) -> bool {
    is_f2l_solved(s) && s.co == [0; 8] && s.eo == [0; 12]
}

/// The PLL stage goal: the solved cube.
pub fn is_pll_solved(s: &CubeState) -> bool {
    s.is_solved()
}

// --- Pattern indices ---
//
// Every heuristic call builds the inverse position maps once (C++
// `edgePatternIdx`/`cornerPatternIdx` do the same: solver.cpp:725-764) so
// each tracked-cubie lookup is O(1) instead of a linear scan.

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

fn pll_perm_idx_at(c_pos: &[u8; 8], e_pos: &[u8; 12]) -> u32 {
    let mut c4 = [0u8; 6];
    let mut e4 = [0u8; 6];
    for (d, &c) in U_IDS.iter().enumerate() {
        c4[d] = c_pos[c as usize];
        e4[d] = e_pos[c as usize];
    }
    staged::rank_perm(&c4, 4, &CORNER4_BLOCKS) * EDGE4_RANK
        + staged::rank_perm(&e4, 4, &EDGE4_BLOCKS)
}

// --- Stages ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageKind {
    Cross,
    F2l,
    Oll,
    PllCorners,
    Pll,
}

/// Per-stage goal (C++ `stageGoal`). `pair` is the last F2L pair the stage
/// must have solved (0..3 for f2l_1..f2l_4).
fn stage_goal(kind: StageKind, pair: usize, s: &CubeState) -> bool {
    match kind {
        StageKind::Cross => is_cross_solved(s),
        StageKind::F2l => is_cross_solved(s) && (0..=pair).all(|j| is_f2l_pair_solved(s, j)),
        StageKind::Oll => is_oll_solved(s),
        // Corners done + all orientations zero: the split's intermediate
        // goal before the edge-only PLL search.
        StageKind::PllCorners => {
            is_f2l_solved(s) && s.cp[0..4] == U_IDS && s.co[0..4] == [0; 4] && s.eo == [0; 12]
        }
        StageKind::Pll => s.is_solved(),
    }
}

/// Heuristic = max of the stage's subproblem PDBs (C++ `stageHeuristic`).
/// Unreachable projections read as 0 via [`pdb::lookup`] (admissible).
fn heuristic_for(t: &Tables, kind: StageKind, pair: usize, s: &CubeState) -> u8 {
    let e_pos = edge_pos_map(s);
    let c_pos = corner_pos_map(s);
    let cross_idx = edge4_idx_at(s, &e_pos, &CROSS_IDS) as usize;
    let u_edge_idx = edge4_idx_at(s, &e_pos, &U_IDS) as usize;
    let u_corner_idx = corner4_idx_at(s, &c_pos, &U_IDS) as usize;
    let ori_idx = (staged::corner_ori_index(&s.co) * ORI_E_ENTRIES as u32
        + staged::edge_ori_index(&s.eo)) as usize;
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
        StageKind::Oll => {
            // OLL must orient the last layer AND keep F2L intact. The non-D
            // moves can disturb the D-layer cross and the four F2L pairs, so
            // cross15/pair15 are real admissible lower bounds that rise as
            // soon as a branch disturbs F2L (C++ solver.cpp:912-936).
            let mut h = pdb::lookup(&t.cross15, cross_idx);
            for (j, db) in t.pair15.iter().enumerate() {
                h = h.max(pdb::lookup(
                    db,
                    pair_idx_at(s, &c_pos, &e_pos, 4 + j as u8, 8 + j as u8) as usize,
                ));
            }
            h = h.max(pdb::lookup(&t.oll_c, u_corner_idx));
            h = h.max(pdb::lookup(&t.oll_e, u_edge_idx));
            h = h.max(pdb::lookup(
                &t.ori_c,
                staged::corner_ori_index(&s.co) as usize,
            ));
            h = h.max(pdb::lookup(
                &t.ori_e,
                staged::edge_ori_index(&s.eo) as usize,
            ));
            h = h.max(pdb::lookup(&t.ori_both, ori_idx));
            h
        }
        StageKind::PllCorners => {
            // Same shape as Oll with the corner-permutation term instead of
            // the corner-orientation one (C++ solver.cpp:937-951).
            let mut h = pdb::lookup(&t.cross15, cross_idx);
            for (j, db) in t.pair15.iter().enumerate() {
                h = h.max(pdb::lookup(
                    db,
                    pair_idx_at(s, &c_pos, &e_pos, 4 + j as u8, 8 + j as u8) as usize,
                ));
            }
            h = h.max(pdb::lookup(&t.oll_e, u_edge_idx));
            h = h.max(pdb::lookup(&t.pll_c, u_corner_idx));
            h = h.max(pdb::lookup(
                &t.ori_c,
                staged::corner_ori_index(&s.co) as usize,
            ));
            h = h.max(pdb::lookup(
                &t.ori_e,
                staged::edge_ori_index(&s.eo) as usize,
            ));
            h = h.max(pdb::lookup(&t.ori_both, ori_idx));
            h
        }
        StageKind::Pll => {
            // Only the all-18 permutation relaxation: the 15-move tables can
            // overestimate the all-18 PLL distance (D moves can shuttle
            // U-layer cubies through the D layer), so the C++ drops every
            // 15-move term here (solver.cpp:952-966).
            pdb::lookup(&t.pll_perm, pll_perm_idx_at(&c_pos, &e_pos) as usize)
        }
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
        // Exhausted: disambiguate like the C++ capped probe — reachable but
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

// --- Public API ---

/// One solved stage: name, moves, and its wall time in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSolution {
    pub name: &'static str,
    pub moves: Vec<Move>,
    pub ms: u32,
}

/// Successful solve broken at the stage boundaries
/// (cross, f2l_1..f2l_4, oll, pll).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolveTrace {
    pub stages: Vec<StageSolution>,
    pub moves: Vec<Move>,
}

/// Stage names in solve order.
pub const STAGE_NAMES: [&str; 7] = ["cross", "f2l_1", "f2l_2", "f2l_3", "f2l_4", "oll", "pll"];

/// Whether `m` is inside `stage`'s allowed move set (layer-1 contract,
/// checked on the emitted tokens).
pub fn stage_allows(stage: &str, m: &Move) -> bool {
    let face_ok = matches!(
        m.face,
        Face::U | Face::R | Face::F | Face::D | Face::L | Face::B
    );
    match stage {
        "oll" => face_ok && m.face != Face::D,
        "cross" | "f2l_1" | "f2l_2" | "f2l_3" | "f2l_4" | "pll" => face_ok,
        _ => false,
    }
}

fn stage_predicate(name: &str, s: &CubeState) -> bool {
    match name {
        "cross" => is_cross_solved(s),
        "f2l_1" => is_cross_solved(s) && is_f2l_pair_solved(s, 0),
        "f2l_2" => is_cross_solved(s) && (0..2).all(|j| is_f2l_pair_solved(s, j)),
        "f2l_3" => is_cross_solved(s) && (0..3).all(|j| is_f2l_pair_solved(s, j)),
        "f2l_4" => is_f2l_solved(s),
        "oll" => is_oll_solved(s),
        "pll" => s.is_solved(),
        _ => false,
    }
}

/// Standard PLL algorithms (21, Speedsolving Wiki face-only versions, each
/// token valid in the PLL move set). solve() tries these with U pre/post
/// rotations first; per-stage IDA* remains as fallback.
const PLL_ALGORITHMS: [&str; 21] = [
    "R2 F2 B2 L2 D' R2 F2 B2 L2",
    "R U R' U R' U' R2 U' R' U R' U R",
    "R' U R' U' R' U' R' U R U R2",
    "R' U' R U' R U R U' R' U R U R2 U' R'",
    "R2 F2 R' B' R F2 R' B R'",
    "R' D R U2 R' D' R U R' D R U R' D' R",
    "F R B R' F' R L F L' B' L F' R' L'",
    "R' U R U' R2 F' U' F U R F R' F' R2 U'",
    "R U R' U' R' U F R U R U' R' F' U R' U2 R",
    "R' U' R U D' R2 U R' U R U' R U' R2 D",
    "L' U' L U L U' F' L' U' L' U L F U' L U2 L'",
    "L U L' B2 D' R U' R' U R' D B2",
    "L2 D L D' L B2 R' U R B2",
    "R2 D' R' D R' B2 L U' L' B2",
    "R' U R2 B2 U R' B2 R U' B2 R2 U' R",
    "L U' L2 B2 U' L B2 L' U B2 L2 U L'",
    "R U2 R' U2 R B' R' U' R U R B R2 U",
    "R' U2 R U2 R' F R U R' U' R' F' R2",
    "R U R' U' R' F R2 U' R' U' R U R' F'",
    "R' U R' U' B' D B' D' B2 R' B' R B R",
    "R2 U' R2 U' R2 U F U F' R2 F U' F'",
];

fn pll_alg_table() -> &'static Vec<Vec<u8>> {
    static TABLE: OnceLock<Vec<Vec<u8>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        PLL_ALGORITHMS
            .iter()
            .filter_map(|alg| {
                crate::moves::parse_moves(alg)
                    .ok()?
                    .iter()
                    .map(|&m| staged::move_idx(m))
                    .collect::<Option<Vec<u8>>>()
            })
            .collect()
    })
}

/// Try the algorithm table with U pre/post rotations first (O(1)).
/// Simulation-verified before returning (C++ `tryPllTable`).
fn try_pll_table(start: &CubeState, md: &staged::MoveData, stage_limit: u8) -> Option<Vec<u8>> {
    if start.is_solved() {
        return Some(Vec::new());
    }
    let prepost: [Vec<u8>; 4] = [Vec::new(), vec![0], vec![1], vec![2]]; // none, U, U', U2
    let attempt = |seq: &[u8]| -> bool {
        let mut cur = *start;
        for &id in seq {
            cur = staged::fast_apply(&cur, id as usize, md);
        }
        cur.is_solved()
    };
    for only in &prepost {
        if only.len() as u8 > stage_limit {
            continue;
        }
        if attempt(only) {
            return Some(only.clone());
        }
    }
    let table = pll_alg_table();
    for alg in table {
        for pre in &prepost {
            for post in &prepost {
                let len = pre.len() + alg.len() + post.len();
                if len as u8 > stage_limit {
                    continue;
                }
                let mut seq = Vec::with_capacity(len);
                seq.extend_from_slice(pre);
                seq.extend_from_slice(alg);
                seq.extend_from_slice(post);
                if attempt(&seq) {
                    return Some(seq);
                }
            }
        }
    }
    None
}

/// Solve `cube` with CFOP. `deadline` bounds the wall time; `stop` is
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
    // solved by this method (the C++ validity check demanded the same).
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
    let mut stages: Vec<StageSolution> = Vec::with_capacity(7);

    let push_stage =
        |name: &'static str, toks: Vec<Move>, ms: u32, stages: &mut Vec<StageSolution>| {
            stages.push(StageSolution {
                name,
                moves: toks,
                ms,
            });
        };

    // Cross + F2L + OLL: one IDA* each, re-verified through the core before
    // commit (layer 1).
    let early: [(&str, StageSpec); 6] = [
        (
            "cross",
            StageSpec {
                kind: StageKind::Cross,
                pair: 0,
                moves: &FACE_MOVES,
                max_depth: STAGE_MAX_DEPTH,
            },
        ),
        (
            "f2l_1",
            StageSpec {
                kind: StageKind::F2l,
                pair: 0,
                moves: &FACE_MOVES,
                max_depth: STAGE_MAX_DEPTH,
            },
        ),
        (
            "f2l_2",
            StageSpec {
                kind: StageKind::F2l,
                pair: 1,
                moves: &FACE_MOVES,
                max_depth: STAGE_MAX_DEPTH,
            },
        ),
        (
            "f2l_3",
            StageSpec {
                kind: StageKind::F2l,
                pair: 2,
                moves: &FACE_MOVES,
                max_depth: STAGE_MAX_DEPTH,
            },
        ),
        (
            "f2l_4",
            StageSpec {
                kind: StageKind::F2l,
                pair: 3,
                moves: &FACE_MOVES,
                max_depth: STAGE_MAX_DEPTH,
            },
        ),
        (
            "oll",
            StageSpec {
                kind: StageKind::Oll,
                pair: 0,
                moves: &NO_D_MOVES,
                max_depth: STAGE_MAX_DEPTH,
            },
        ),
    ];
    for (name, spec) in &early {
        let t0 = Instant::now();
        let path = run_stage(&t, spec, &cur, deadline, stop)?;
        let toks: Vec<Move> = path
            .iter()
            .map(|&id| Move::from(MoveId::new(id).expect("face id")))
            .collect();
        let mut next = cur;
        for m in &toks {
            next.apply(*m).map_err(|_| SolveError::Unsolvable)?;
        }
        if !toks.iter().all(|m| stage_allows(name, m)) || !stage_predicate(name, &next) {
            return Err(SolveError::Unsolvable);
        }
        cur = next;
        push_stage(name, toks, t0.elapsed().as_millis() as u32, &mut stages);
    }

    // PLL: algorithm table with U pre/post rotations first (simulation
    // verified), then the two-phase split, then the single-phase search.
    let pll_spec = StageSpec {
        kind: StageKind::Pll,
        pair: 0,
        moves: &NO_D_MOVES,
        max_depth: STAGE_MAX_DEPTH,
    };
    let mut ids: Option<Vec<u8>> = try_pll_table(&cur, &t.md, STAGE_MAX_DEPTH);
    if ids.is_none() {
        let corners_spec = StageSpec {
            kind: StageKind::PllCorners,
            pair: 0,
            moves: &NO_D_MOVES,
            max_depth: STAGE_MAX_DEPTH,
        };
        if let Ok(r1) = run_stage(&t, &corners_spec, &cur, deadline, stop) {
            let mut mid = cur;
            for &id in &r1 {
                mid = staged::fast_apply(&mid, id as usize, &t.md);
            }
            let remaining = STAGE_MAX_DEPTH.saturating_sub(r1.len() as u8);
            let edge_spec = StageSpec {
                kind: StageKind::Pll,
                pair: 0,
                moves: &NO_D_MOVES,
                max_depth: remaining,
            };
            if let Ok(r2) = run_stage(&t, &edge_spec, &mid, deadline, stop) {
                let mut seq = Vec::with_capacity(r1.len() + r2.len());
                seq.extend_from_slice(&r1);
                seq.extend_from_slice(&r2);
                ids = Some(seq);
            }
        }
    }
    let ids = match ids {
        Some(ids) => ids,
        None => run_stage(&t, &pll_spec, &cur, deadline, stop)?,
    };
    let t0 = Instant::now();
    let toks: Vec<Move> = ids
        .iter()
        .map(|&id| Move::from(MoveId::new(id).expect("face id")))
        .collect();
    let mut next = cur;
    for m in &toks {
        next.apply(*m).map_err(|_| SolveError::Unsolvable)?;
    }
    if !toks.iter().all(|m| stage_allows("pll", m)) || !stage_predicate("pll", &next) {
        return Err(SolveError::Unsolvable);
    }
    cur = next;
    push_stage("pll", toks, t0.elapsed().as_millis() as u32, &mut stages);

    // Layer 2: full-identity check including centres, plus a fresh replay
    // of the whole solution through the core tables (C++ solve() re-applies
    // the flattened solution from the original state).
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

    #[test]
    fn stage_predicates_on_solved_and_broken_states() {
        assert!(is_cross_solved(&CubeState::SOLVED));
        assert!(is_f2l_solved(&CubeState::SOLVED));
        assert!(is_oll_solved(&CubeState::SOLVED));
        assert!(is_pll_solved(&CubeState::SOLVED));
        let mut l = CubeState::SOLVED;
        l.apply(Move::parse_token("L").expect("L")).expect("apply");
        assert!(!is_cross_solved(&l), "L moves the DL edge");
        assert!(!is_f2l_pair_solved(&l, 1), "pair FL holds the DL edge");
        // R moves the DR edge (cross broken) and the FR pair; the FL pair
        // stays home.
        let mut r = CubeState::SOLVED;
        r.apply(Move::parse_token("R").expect("R")).expect("apply");
        assert!(!is_cross_solved(&r), "R moves the DR edge");
        assert!(!is_f2l_pair_solved(&r, 0), "R breaks the FR pair");
        assert!(is_f2l_pair_solved(&r, 1), "R preserves the FL pair");
        // F2 twists the FR edge: cross broken, orientation gone.
        let mut f = CubeState::SOLVED;
        f.apply(Move::parse_token("F").expect("F")).expect("apply");
        assert!(!is_cross_solved(&f));
    }

    #[test]
    fn stage_move_set_contract() {
        let d = Move::parse_token("D").expect("D");
        assert!(!stage_allows("oll", &d), "OLL forbids D");
        assert!(stage_allows("pll", &d), "PLL allows D");
        assert!(stage_allows("cross", &d));
        let m = Move::parse_token("M").expect("M");
        assert!(!stage_allows("cross", &m), "no slice moves in any stage");
        for name in STAGE_NAMES {
            assert!(stage_allows(name, &Move::parse_token("U2").expect("U2")));
        }
        assert!(!stage_allows("nope", &d));
    }

    #[test]
    fn pll_algorithm_table_is_complete_and_parses() {
        let table = pll_alg_table();
        assert_eq!(table.len(), PLL_ALGORITHMS.len(), "every alg must parse");
        for alg in table {
            for &id in alg {
                assert!(id < 18, "alg moves must be face moves");
            }
        }
    }

    #[test]
    fn goal_projections_carry_distance_zero() {
        let t = tables();
        assert_eq!(t.cross18[cross_goal_e()], 0, "cross18 goal");
        assert_eq!(t.cross15[cross_goal_e()], 0, "cross15 goal");
        for k in 0..4usize {
            let start = ((4 + k) * 3) * 24 + (8 + k) * 2;
            assert_eq!(t.pair18[k][start], 0, "pair18[{k}] goal");
            assert_eq!(t.pair15[k][start], 0, "pair15[{k}] goal");
        }
        assert_eq!(t.oll_c[0], 0);
        assert_eq!(t.oll_e[0], 0);
        assert_eq!(t.pll_c[0], 0);
        assert_eq!(t.pll_e[0], 0);
        assert_eq!(t.ori_c[0], 0);
        assert_eq!(t.ori_e[0], 0);
        assert_eq!(t.ori_both[0], 0);
        assert_eq!(t.pll_perm[0], 0);
    }

    #[test]
    fn heuristics_stay_below_true_walk_depth() {
        let t = tables();
        // The OLL/PLL-corner tables measure distances in the 15-move
        // (non-D) metric, so the bound is checked against D-free walks (a
        // D-move walk can leave the no-D coset, making the restricted
        // distance larger than the walk length — not an admissibility
        // violation for the restricted searches that never use D). The
        // all-18 tables (cross, F2L, PLL) are bounded by any walk.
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
                (StageKind::F2l, 3),
                (StageKind::Oll, 0),
                (StageKind::PllCorners, 0),
                (StageKind::Pll, 0),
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
            assert_eq!(trace.stages.len(), 7, "seven stages");
            assert_eq!(
                trace.stages.iter().map(|s| s.name).collect::<Vec<_>>(),
                STAGE_NAMES
            );
            // Layer 1 re-check, test-side: every stage lands on its predicate
            // with in-set moves.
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
            let _ = format_moves(&trace.moves);
        }
    }

    /// Diagnostic (run with --ignored --nocapture): table coverage stats,
    /// for comparison against the C++ build log.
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
        println!("pair15_0 {:?}", stats(&t.pair15[0]));
        println!("ollC {:?}", stats(&t.oll_c));
        println!("ollE {:?}", stats(&t.oll_e));
        println!("pllC {:?}", stats(&t.pll_c));
        println!("pllE {:?}", stats(&t.pll_e));
        println!("oriC {:?}", stats(&t.ori_c));
        println!("oriE {:?}", stats(&t.ori_e));
        println!("oriBoth {:?}", stats(&t.ori_both));
        println!("pllPerm {:?}", stats(&t.pll_perm));
    }
}
