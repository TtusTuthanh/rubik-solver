//! ZZ solver: EOLine → ZZF2L (left then right block, R/L/U only) →
//! COLL → EPLL.
//!
//! Per-stage IDA* over the full
//! cubie state with pattern-database heuristics). Stage predicates,
//! restricted move sets, PDB constructions and the three-layer verification
//! invariant mirror the original solver.
//!
//! ## The ZZ key property
//!
//! R, L and U moves never flip an edge and never move the DF/DB edges, so
//! once EOLine is solved (all 12 edges oriented, DF/DB home) the later
//! stages preserve it — which is why the block/COLL/EPLL stages may search
//! the 9-move {R,L,U} subset only, and why their post-stage contracts
//! re-assert EOLine.
//!
//! ## Move sets
//!
//! EOLine allows all 18 face moves; ZZF2L/COLL/EPLL allow exactly the 9
//! tokens on the R, L and U faces (R/L are setup moves for cubies that
//! start on the far side, which L/U or R/U alone cannot reach).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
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
const EDGE3_BLOCKS: [u32; 6] = [110, 10, 1, 0, 0, 0];
const CORNER4_BLOCKS: [u32; 6] = [210, 30, 5, 1, 0, 0];
const EDGE4_BLOCKS: [u32; 6] = [990, 90, 9, 1, 0, 0];
const EDGE2_BLOCKS: [u32; 6] = [11, 1, 0, 0, 0, 0];

const CORNER2_RANK: u32 = 56;
const EDGE3_RANK: u32 = 1320;
const CORNER4_RANK: u32 = 1_680;
const EDGE4_RANK: u32 = 11_880;
const EDGE2_RANK: u32 = 132;

const CORNER2_ENTRIES: usize = 504; // 56 * 9
const EDGE3_ENTRIES: usize = 10_560; // 1320 * 8
const BLOCK_ENTRIES: usize = CORNER2_ENTRIES * EDGE3_ENTRIES; // 5,322,240
const COLL_ENTRIES: usize = (CORNER4_RANK * 81) as usize; // 136,080
const U_EDGE_ENTRIES: usize = (EDGE4_RANK * 16) as usize; // 190,080
const EOLINE_ENTRIES: usize = 2_048 * EDGE2_RANK as usize; // 270,336
const PERM_ENTRIES: usize = (CORNER4_RANK * EDGE4_RANK) as usize; // 19,958,400

const LEFT_CORNERS: [u8; 2] = [5, 6]; // DLF, DBL
const LEFT_EDGES: [u8; 3] = [6, 9, 10]; // DL, FL, BL
const RIGHT_CORNERS: [u8; 2] = [4, 7]; // DFR, DRB
const RIGHT_EDGES: [u8; 3] = [4, 8, 11]; // DR, FR, BR
const U_CORNERS: [u8; 4] = [0, 1, 2, 3];
const U_EDGES: [u8; 4] = [0, 1, 2, 3];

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
/// {R,L,U} in MoveId space: U, U', U2, R, R', R2, L, L', L2.
const ZZ_MOVES: [u8; 9] = [0, 1, 2, 3, 4, 5, 12, 13, 14];

/// Per-stage depth headroom — the original `SolveOptions::max_depth` default the
/// audited baseline ran with (COLL/EPLL algorithms stay well below 20
/// moves, and EOLine/block optima are <= 12).
const STAGE_MAX_DEPTH: u8 = 20;

// --- Stage predicates (public: the test-side verification contract) ---

/// All 12 edges oriented and the DF/DB edges home (the EOLine stage goal).
pub fn is_eoline_solved(s: &CubeState) -> bool {
    s.eo == [0; 12] && s.ep[5] == 5 && s.ep[7] == 7
}

/// The L 1x2x3 block: corners DLF/DBL, edges DL/FL/BL home and oriented.
pub fn is_zzf2l_left_solved(s: &CubeState) -> bool {
    s.cp[5] == 5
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

/// The R 1x2x3 block on top of a solved left block.
pub fn is_zzf2l_right_solved(s: &CubeState) -> bool {
    is_zzf2l_left_solved(s)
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

/// EOLine preserved plus both blocks (the COLL stage's input contract).
pub fn is_zzf2l_solved(s: &CubeState) -> bool {
    is_eoline_solved(s) && is_zzf2l_right_solved(s)
}

/// Both blocks home and the four U corners solved in permutation AND
/// orientation (stronger than orientation-only COLL: a solved corner set is
/// oriented, so this implies the usual COLL predicate).
pub fn is_coll_solved(s: &CubeState) -> bool {
    is_zzf2l_solved(s) && s.cp[0..4] == U_CORNERS && s.co[0..4] == [0; 4]
}

/// The EPLL stage goal: the solved cube.
pub fn is_eppl_solved(s: &CubeState) -> bool {
    s.is_solved()
}

// --- Pattern indices ---
//
// Every heuristic call builds the inverse position maps once (original
// `findCornerPos`/`findEdgePos` callers do the same in the Heise solver)
// so each tracked-cubie lookup is O(1) instead of a linear scan.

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
    orient: u32,
) -> u32 {
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    for (d, &c) in cubies.iter().enumerate().take(k) {
        let at = c_pos[c as usize] as usize;
        pos[d] = at as u8;
        ori[d] = s.co[at];
    }
    staged::rank_perm(&pos, k, blocks) * orient + staged::corner_orient_idx(&ori, k)
}

fn edge_idx_at(
    s: &CubeState,
    e_pos: &[u8; 12],
    cubies: &[u8],
    k: usize,
    blocks: &[u32; 6],
    orient: u32,
) -> u32 {
    let mut pos = [0u8; 6];
    let mut ori = [0u8; 6];
    for (d, &c) in cubies.iter().enumerate().take(k) {
        let at = e_pos[c as usize] as usize;
        pos[d] = at as u8;
        ori[d] = s.eo[at];
    }
    staged::rank_perm(&pos, k, blocks) * orient + staged::edge_orient_bits(&ori, k)
}

fn left_corner_idx_at(s: &CubeState, c_pos: &[u8; 8]) -> u32 {
    corner_idx_at(s, c_pos, &LEFT_CORNERS, 2, &CORNER2_BLOCKS, 9)
}

fn left_edge_idx_at(s: &CubeState, e_pos: &[u8; 12]) -> u32 {
    edge_idx_at(s, e_pos, &LEFT_EDGES, 3, &EDGE3_BLOCKS, 8)
}

fn right_corner_idx_at(s: &CubeState, c_pos: &[u8; 8]) -> u32 {
    corner_idx_at(s, c_pos, &RIGHT_CORNERS, 2, &CORNER2_BLOCKS, 9)
}

fn right_edge_idx_at(s: &CubeState, e_pos: &[u8; 12]) -> u32 {
    edge_idx_at(s, e_pos, &RIGHT_EDGES, 3, &EDGE3_BLOCKS, 8)
}

fn coll_idx_at(s: &CubeState, c_pos: &[u8; 8]) -> u32 {
    corner_idx_at(s, c_pos, &U_CORNERS, 4, &CORNER4_BLOCKS, 81)
}

fn u_edge_idx_at(s: &CubeState, e_pos: &[u8; 12]) -> u32 {
    edge_idx_at(s, e_pos, &U_EDGES, 4, &EDGE4_BLOCKS, 16)
}

fn perm_idx_at(c_pos: &[u8; 8], e_pos: &[u8; 12]) -> u32 {
    let mut c4 = [0u8; 6];
    let mut e4 = [0u8; 6];
    for (d, &c) in U_CORNERS.iter().enumerate() {
        c4[d] = c_pos[c as usize];
        e4[d] = e_pos[c as usize];
    }
    staged::rank_perm(&c4, 4, &CORNER4_BLOCKS) * EDGE4_RANK
        + staged::rank_perm(&e4, 4, &EDGE4_BLOCKS)
}

fn eoline_idx_at(s: &CubeState, e_pos: &[u8; 12]) -> u32 {
    let bits = staged::edge_ori_index(&s.eo);
    let pos = [e_pos[5], e_pos[7], 0, 0, 0, 0]; // DF, DB cubies
    bits * EDGE2_RANK + staged::rank_perm(&pos, 2, &EDGE2_BLOCKS)
}

// --- Tables + process-wide cache ---

struct Tables {
    md: staged::MoveData,
    eoline: Vec<u8>,
    left: Vec<u8>,
    right: Vec<u8>,
    coll: Vec<u8>,
    uedge: Vec<u8>,
    perm: Vec<u8>,
}

const TABLES_FILE: &str = "zz/tables.bin";
/// Cache payload tag (bump when the table semantics change).
const TABLES_TAG: u32 = 1;

fn eoline_goal() -> u32 {
    let pos = [5u8, 7]; // DF, DB cubies at home
    staged::rank_perm(&pos, 2, &EDGE2_BLOCKS)
}

fn block_goal(cubies: &[u8; 2], edges: &[u8; 3]) -> (usize, usize) {
    let c = (staged::rank_perm(cubies, 2, &CORNER2_BLOCKS) * 9) as usize;
    let e = (staged::rank_perm(edges, 3, &EDGE3_BLOCKS) * 8) as usize;
    (c, e)
}

/// Per-state eoline move table: states = (eo bits over positions 0..10) ×
/// (rank of the DF/DB cubie positions).
fn build_eoline_table(md: &staged::MoveData) -> Vec<Vec<u32>> {
    let mut table = Vec::with_capacity(EOLINE_ENTRIES);
    let mut eo = [0u8; 12];
    let mut pos = [0u8; 6];
    for idx in 0..EOLINE_ENTRIES as u32 {
        staged::unrank_edge_ori(idx / EDGE2_RANK, &mut eo);
        staged::unrank_perm(idx % EDGE2_RANK, 12, 2, &EDGE2_BLOCKS, &mut pos);
        let mut row = Vec::with_capacity(FACE_MOVES.len());
        for &mv in &FACE_MOVES {
            let m = mv as usize;
            let neo: [u8; 12] =
                std::array::from_fn(|p| eo[md.src_ep[m][p] as usize] ^ md.add_eo[m][p]);
            let nbits = staged::edge_ori_index(&neo);
            let n0 = md.dest_ep[m][pos[0] as usize];
            let n1 = md.dest_ep[m][pos[1] as usize];
            let npos = [n0, n1, 0, 0, 0, 0];
            row.push(nbits * EDGE2_RANK + staged::rank_perm(&npos, 2, &EDGE2_BLOCKS));
        }
        table.push(row);
    }
    table
}

fn generate_tables() -> Tables {
    let md = staged::build_move_data();
    let eoline = staged::bfs_seeded(&build_eoline_table(&md), &[eoline_goal()]);
    // Left and right block joint patterns (2 corners + 3 edges) under R/L/U.
    let c_t = staged::transpose(&staged::build_corner_move_table(
        2,
        &CORNER2_BLOCKS,
        CORNER2_RANK,
        9,
        &ZZ_MOVES,
        &md,
    ));
    let e_t = staged::transpose(&staged::build_edge_move_table(
        3,
        &EDGE3_BLOCKS,
        EDGE3_RANK,
        8,
        &ZZ_MOVES,
        &md,
    ));
    let left = pdb::bfs_joint(
        CORNER2_ENTRIES,
        EDGE3_ENTRIES,
        &c_t,
        &e_t,
        block_goal(&LEFT_CORNERS, &LEFT_EDGES),
    );
    let right = pdb::bfs_joint(
        CORNER2_ENTRIES,
        EDGE3_ENTRIES,
        &c_t,
        &e_t,
        block_goal(&RIGHT_CORNERS, &RIGHT_EDGES),
    );
    drop((c_t, e_t));
    let coll = staged::bfs_seeded(
        &staged::build_corner_move_table(4, &CORNER4_BLOCKS, CORNER4_RANK, 81, &ZZ_MOVES, &md),
        &[0],
    );
    let uedge = staged::bfs_seeded(
        &staged::build_edge_move_table(4, &EDGE4_BLOCKS, EDGE4_RANK, 16, &ZZ_MOVES, &md),
        &[0],
    );
    // Combined U-corner/U-edge permutation pattern under R/L/U (EPLL).
    let c_perm_t = staged::transpose(&staged::build_corner_perm_table(
        4,
        &CORNER4_BLOCKS,
        CORNER4_RANK,
        &ZZ_MOVES,
        &md,
    ));
    let e_perm_t = staged::transpose(&staged::build_edge_perm_table(
        4,
        &EDGE4_BLOCKS,
        EDGE4_RANK,
        &ZZ_MOVES,
        &md,
    ));
    let perm = pdb::bfs_joint(
        CORNER4_RANK as usize,
        EDGE4_RANK as usize,
        &c_perm_t,
        &e_perm_t,
        (0, 0),
    );
    Tables {
        md,
        eoline,
        left,
        right,
        coll,
        uedge,
        perm,
    }
}

fn encode_tables(t: &Tables) -> Vec<u8> {
    let mut out = Vec::with_capacity(expected_payload_len());
    out.extend_from_slice(&TABLES_TAG.to_le_bytes());
    out.extend_from_slice(&t.eoline);
    out.extend_from_slice(&t.left);
    out.extend_from_slice(&t.right);
    out.extend_from_slice(&t.coll);
    out.extend_from_slice(&t.uedge);
    out.extend_from_slice(&t.perm);
    out
}

fn expected_payload_len() -> usize {
    4 + EOLINE_ENTRIES + 2 * BLOCK_ENTRIES + COLL_ENTRIES + U_EDGE_ENTRIES + PERM_ENTRIES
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
    let eoline = next(EOLINE_ENTRIES);
    let left = next(BLOCK_ENTRIES);
    let right = next(BLOCK_ENTRIES);
    let coll = next(COLL_ENTRIES);
    let uedge = next(U_EDGE_ENTRIES);
    let perm = next(PERM_ENTRIES);
    // Structural sanity: the goal projections must carry distance 0.
    let (lc, le) = block_goal(&LEFT_CORNERS, &LEFT_EDGES);
    let (rc, re) = block_goal(&RIGHT_CORNERS, &RIGHT_EDGES);
    if eoline[eoline_goal() as usize] != 0
        || left[lc * EDGE3_ENTRIES + le] != 0
        || right[rc * EDGE3_ENTRIES + re] != 0
        || coll[0] != 0
        || uedge[0] != 0
        || perm[0] != 0
    {
        return None;
    }
    Some(Tables {
        md: staged::build_move_data(),
        eoline,
        left,
        right,
        coll,
        uedge,
        perm,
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

// --- Stages ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageKind {
    Eoline,
    Left,
    Right,
    Coll,
    Eppl,
}

impl StageKind {
    fn name(self) -> &'static str {
        match self {
            StageKind::Eoline => "eoline",
            StageKind::Left => "zzf2l_left",
            StageKind::Right => "zzf2l_right",
            StageKind::Coll => "coll",
            StageKind::Eppl => "eppl",
        }
    }

    fn moves(self) -> &'static [u8] {
        match self {
            StageKind::Eoline => &FACE_MOVES,
            _ => &ZZ_MOVES,
        }
    }

    fn goal(self, s: &CubeState) -> bool {
        match self {
            StageKind::Eoline => is_eoline_solved(s),
            StageKind::Left => is_zzf2l_left_solved(s),
            StageKind::Right => is_zzf2l_right_solved(s),
            StageKind::Coll => is_coll_solved(s),
            StageKind::Eppl => s.is_solved(),
        }
    }

    /// Post-stage assertion on the re-applied state (original `stageAssert`):
    /// the block stages must also re-assert EOLine.
    fn assert(self, s: &CubeState) -> bool {
        match self {
            StageKind::Left | StageKind::Right => self.goal(s) && is_eoline_solved(s),
            _ => self.goal(s),
        }
    }

    fn max_depth(self) -> u8 {
        STAGE_MAX_DEPTH
    }
}

/// Heuristic = max of the stage's subproblem PDBs (original `heuristicFor`).
/// The EOLine table is built over all 18 moves, so on the R/L/U-only stages
/// it reads as an all-18 distance — never larger than the restricted one
/// (admissible), matching the original wiring.
fn heuristic_for(t: &Tables, kind: StageKind, s: &CubeState) -> u8 {
    let c_pos = corner_pos_map(s);
    let e_pos = edge_pos_map(s);
    let h_eoline = pdb::lookup(&t.eoline, eoline_idx_at(s, &e_pos) as usize);
    let h_left = pdb::lookup(
        &t.left,
        (left_corner_idx_at(s, &c_pos) * EDGE3_ENTRIES as u32 + left_edge_idx_at(s, &e_pos))
            as usize,
    );
    let h_right = pdb::lookup(
        &t.right,
        (right_corner_idx_at(s, &c_pos) * EDGE3_ENTRIES as u32 + right_edge_idx_at(s, &e_pos))
            as usize,
    );
    match kind {
        StageKind::Eoline => h_eoline,
        StageKind::Left => h_eoline.max(h_left),
        StageKind::Right => h_eoline.max(h_left).max(h_right),
        StageKind::Coll => h_eoline
            .max(h_left)
            .max(h_right)
            .max(pdb::lookup(&t.coll, coll_idx_at(s, &c_pos) as usize)),
        StageKind::Eppl => h_eoline
            .max(h_left)
            .max(h_right)
            .max(pdb::lookup(&t.coll, coll_idx_at(s, &c_pos) as usize))
            .max(pdb::lookup(&t.uedge, u_edge_idx_at(s, &e_pos) as usize))
            .max(pdb::lookup(&t.perm, perm_idx_at(&c_pos, &e_pos) as usize)),
    }
}

struct StageProblem<'a> {
    t: &'a Tables,
    kind: StageKind,
    moves: &'static [u8],
}

/// Redundant-move pruning: see `staged::prunes_append_pair` (the shared
/// home of the cfop/zz/heise rule, matching the original `zzPruningTable`).
impl SearchProblem for StageProblem<'_> {
    type Node = CubeState;

    fn num_moves(&self) -> usize {
        self.moves.len()
    }

    fn is_goal(&self, node: &CubeState) -> bool {
        self.kind.goal(node)
    }

    fn heuristic(&self, node: &CubeState) -> u8 {
        heuristic_for(self.t, self.kind, node)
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
    start: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Vec<u8>, SolveError> {
    if kind.goal(start) {
        return Ok(Vec::new());
    }
    let problem = StageProblem {
        t,
        kind,
        moves: kind.moves(),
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

// --- Public API ---

/// One solved stage: name, moves, and its wall time in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageSolution {
    pub name: &'static str,
    pub moves: Vec<Move>,
    pub ms: u32,
}

/// Successful solve broken at the stage boundaries
/// (eoline, zzf2l_left, zzf2l_right, coll, eppl).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolveTrace {
    pub stages: Vec<StageSolution>,
    pub moves: Vec<Move>,
}

/// Stage names in solve order.
pub const STAGE_NAMES: [&str; 5] = ["eoline", "zzf2l_left", "zzf2l_right", "coll", "eppl"];

/// Whether `m` is inside `stage`'s allowed move set (layer-1 contract,
/// checked on the emitted tokens).
pub fn stage_allows(stage: &str, m: &Move) -> bool {
    let face_ok = matches!(
        m.face,
        Face::U | Face::R | Face::F | Face::D | Face::L | Face::B
    );
    match stage {
        "eoline" => face_ok,
        "zzf2l_left" | "zzf2l_right" | "coll" | "eppl" => {
            matches!(m.face, Face::U | Face::R | Face::L)
        }
        _ => false,
    }
}

/// Solve `cube` with ZZ. `deadline` bounds the wall time; `stop` is polled
/// cooperatively (a set flag surfaces as [`SolveError::Timeout`]). Never
/// returns a solution that does not restore `cube` to the solved state.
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
    let mut stages: Vec<StageSolution> = Vec::with_capacity(5);
    for kind in [
        StageKind::Eoline,
        StageKind::Left,
        StageKind::Right,
        StageKind::Coll,
        StageKind::Eppl,
    ] {
        let t0 = Instant::now();
        let path = run_stage(&t, kind, &cur, deadline, stop)?;
        let toks: Vec<Move> = path
            .iter()
            .map(|&id| Move::from(MoveId::new(id).expect("face id")))
            .collect();
        // Layer 1: replay through the CORE move tables (independent of the
        // solver's derived MoveData) and re-check the stage contract.
        let mut next = cur;
        for m in &toks {
            next.apply(*m).map_err(|_| SolveError::Unsolvable)?;
        }
        if !toks.iter().all(|m| stage_allows(kind.name(), m)) || !kind.assert(&next) {
            return Err(SolveError::Unsolvable);
        }
        cur = next;
        stages.push(StageSolution {
            name: kind.name(),
            moves: toks,
            ms: t0.elapsed().as_millis() as u32,
        });
    }
    // Layer 2: full-identity check including centres, plus a fresh replay
    // of the whole solution through the core tables. (The original zz checks
    // only the fast-applied final state; the fresh replay is a deliberate
    // strictness addition here, not a port of original behaviour.)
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
    use crate::moves::MoveId;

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
        assert!(is_eoline_solved(&CubeState::SOLVED));
        assert!(is_zzf2l_left_solved(&CubeState::SOLVED));
        assert!(is_zzf2l_right_solved(&CubeState::SOLVED));
        assert!(is_coll_solved(&CubeState::SOLVED));
        assert!(is_eppl_solved(&CubeState::SOLVED));
        let mut f = CubeState::SOLVED;
        f.apply(Move::parse_token("F").expect("F")).expect("apply");
        assert!(!is_eoline_solved(&f), "F flips edges");
        // R/L/U keep every edge oriented and DF/DB home.
        for tok in ["R", "R'", "R2", "L", "L'", "L2", "U", "U'", "U2"] {
            let mut s = CubeState::SOLVED;
            s.apply(Move::parse_token(tok).expect("tok"))
                .expect("apply");
            assert!(is_eoline_solved(&s), "{tok} preserves EOLine");
        }
        let mut r = CubeState::SOLVED;
        r.apply(Move::parse_token("R").expect("R")).expect("apply");
        // R touches only the R layer: the left block stays home (why R is a
        // legal setup move for the ZZF2L stages), the right block breaks.
        assert!(is_zzf2l_left_solved(&r), "R preserves the left block");
        assert!(!is_zzf2l_right_solved(&r), "R breaks the right block");
        assert!(!is_coll_solved(&r));
        assert!(!is_eppl_solved(&r));
    }

    #[test]
    fn stage_move_set_contract() {
        let r = Move::parse_token("R").expect("R");
        let f = Move::parse_token("F").expect("F");
        assert!(stage_allows("eoline", &f), "EOLine allows all face moves");
        assert!(!stage_allows("coll", &f), "COLL is R/L/U only");
        assert!(!stage_allows("zzf2l_left", &f));
        assert!(stage_allows("zzf2l_right", &r));
        let m = Move::parse_token("M").expect("M");
        assert!(!stage_allows("eoline", &m), "no slice moves");
        assert!(!stage_allows("nope", &r));
    }

    #[test]
    fn goal_projections_carry_distance_zero() {
        let t = tables();
        assert_eq!(t.eoline[eoline_goal() as usize], 0, "eoline goal");
        let (lc, le) = block_goal(&LEFT_CORNERS, &LEFT_EDGES);
        let (rc, re) = block_goal(&RIGHT_CORNERS, &RIGHT_EDGES);
        assert_eq!(t.left[lc * EDGE3_ENTRIES + le], 0, "left goal");
        assert_eq!(t.right[rc * EDGE3_ENTRIES + re], 0, "right goal");
        assert_eq!(t.coll[0], 0);
        assert_eq!(t.uedge[0], 0);
        assert_eq!(t.perm[0], 0);
    }

    #[test]
    fn heuristics_stay_below_true_walk_depth() {
        let t = tables();
        // The block/COLL/EPLL tables measure distances in the R/L/U metric,
        // so the bound is checked against R/L/U-only walks (an all-18 walk
        // can leave the {R,L,U} coset, making the restricted distance
        // larger than the walk length — not an admissibility violation for
        // the restricted searches that only use R/L/U). The EOLine table is
        // all-18, so its distance is bounded by any walk.
        let mut rng = Xorshift::new(11);
        for k in [1usize, 3, 6, 9] {
            let mut s = CubeState::SOLVED;
            for _ in 0..k {
                let id = MoveId::new(ZZ_MOVES[(rng.next() % 9) as usize]).expect("id");
                s.apply(id).expect("walk keeps states valid");
            }
            for kind in [
                StageKind::Eoline,
                StageKind::Left,
                StageKind::Right,
                StageKind::Coll,
                StageKind::Eppl,
            ] {
                let h = heuristic_for(&t, kind, &s);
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
            assert_eq!(trace.stages.len(), 5, "five stages");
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
                let kind = match stage.name {
                    "eoline" => StageKind::Eoline,
                    "zzf2l_left" => StageKind::Left,
                    "zzf2l_right" => StageKind::Right,
                    "coll" => StageKind::Coll,
                    _ => StageKind::Eppl,
                };
                assert!(kind.assert(&st), "stage {} predicate failed", stage.name);
            }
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
        println!("eoline {:?}", stats(&t.eoline));
        println!("left {:?}", stats(&t.left));
        println!("right {:?}", stats(&t.right));
        println!("coll {:?}", stats(&t.coll));
        println!("uedge {:?}", stats(&t.uedge));
        println!("perm {:?}", stats(&t.perm));
    }
}
