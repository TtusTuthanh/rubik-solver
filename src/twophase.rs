//! Two-phase solver (Kociemba-style) with tables generated at runtime —
//! replaces the original toolchain's ~11.8 GB external table download with a
//! few megabytes of BFS tables built in seconds and cached under the
//! system temp directory.
//!
//! Phase 1 searches with all 18 face moves for a G1 state: all corner
//! orientations zero, all edge orientations zero, the four UD-slice edges
//! (FR, FL, BL, BR) in the slice positions. Heuristic: joint BFS tables
//! over (slice × twist) and (slice × flip), h = max.
//!
//! Phase 2 searches with the ten G1-preserving moves U, U', U2, D, D',
//! D2, R2, L2, F2, B2 for the solved state. Heuristic: joint BFS tables
//! over (corner permutation × slice permutation) and (U/D edge
//! permutation × slice permutation), h = max.
//!
//! Every move table is derived programmatically: for each coordinate value
//! a canonical [`CubeState`] is built, the move is applied, and the
//! coordinate is re-extracted. The walk tests below then verify on random
//! walks that the extracted coordinate progression equals the table
//! application — the anti-misindex check.
//!
//! Note on the phase-2 edge coordinates: the four U edges do NOT stay in
//! the U layer under R2/L2/F2/B2 (R2 swaps UR with DR), so a 4!
//! coordinate over the U positions alone is not a well-defined search
//! coordinate on G1 states. The phase-2 edge state is therefore the full
//! 8! arrangement of the eight U/D edges in the eight U/D positions
//! (`EPERM_UD_N`), paired with the 4! slice permutation. With the corner
//! permutation this determines the solved state exactly, so a phase-2
//! goal in coordinates IS a solved cube (the G1 entry guarantees
//! co = eo = 0, which phase-2 moves preserve).

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use crate::cube::CubeState;
use crate::error::{InvalidStateError, SolveError};
use crate::moves::MoveId;
use crate::pdb;
use crate::pruning;
use crate::search::{self, Limits, SearchProblem};
use crate::tempcache;

// --- Phase 1 coordinates -------------------------------------------------

/// Corner twist: sum of co[i] * 3^i for i in 0..7 (co[7] is dependent).
const TWIST_N: usize = 2187;
/// Edge flip: sum of eo[i] * 2^i for i in 0..11 (eo[11] is dependent).
const FLIP_N: usize = 2048;
/// UD-slice: combinatorial rank of the position set of the slice edges.
const SLICE_N: usize = 495; // C(12, 4)

// --- Phase 2 coordinates -------------------------------------------------

/// Corner permutation: Lehmer rank of cp (8!).
const CPERM_N: usize = 40320;
/// Arrangement of the eight U/D edges in the eight U/D positions (8!).
/// (Not the 4! U-layer permutation: R2/L2/F2/B2 move U edges out of the
/// U layer, see the module docs.)
const EPERM_UD_N: usize = 40320;
/// Permutation of the four slice edges among the slice positions (4!).
const EPERM_SLICE_N: usize = 24;

/// Phase-2 move set: U, U', U2, D, D', D2, R2, L2, F2, B2.
const PHASE2_MOVES: [u8; 10] = [0, 1, 2, 9, 10, 11, 5, 14, 8, 17];

/// G1 is reachable from any valid cube within 12 moves (Kociemba); one
/// spare bound for safety.
const MAX_PHASE1_DEPTH: u8 = 13;
/// G1-to-solved is reachable within 18 phase-2 moves.
const MAX_PHASE2_DEPTH: u8 = 18;

/// Cache file for the serialized tables, relative to the cache root.
pub const TABLES_FILE: &str = "twophase/tables.bin";

const IDENTITY_CP: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
const IDENTITY_EP: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const IDENTITY_CENTERS: [u8; 6] = [0, 1, 2, 3, 4, 5];
const FACTORIAL: [usize; 9] = [1, 1, 2, 6, 24, 120, 720, 5040, 40320];

// --- Small combinatorics --------------------------------------------------

fn perm_parity(p: &[u8]) -> u8 {
    let mut inversions = 0usize;
    for i in 0..p.len() {
        for later in &p[i + 1..] {
            if *later < p[i] {
                inversions += 1;
            }
        }
    }
    (inversions % 2) as u8
}

/// Lehmer rank of a permutation of 0..n (n <= 8).
fn perm_rank(perm: &[u8]) -> usize {
    let n = perm.len();
    let mut rank = 0usize;
    for (i, &pi) in perm.iter().enumerate() {
        let mut smaller = 0usize;
        for &later in &perm[i + 1..] {
            if later < pi {
                smaller += 1;
            }
        }
        rank += smaller * FACTORIAL[n - 1 - i];
    }
    rank
}

/// Inverse of [`perm_rank`].
fn perm_unrank<const N: usize>(rank: usize) -> [u8; N] {
    let mut available: Vec<u8> = (0..N as u8).collect();
    let mut out = [0u8; N];
    let mut r = rank;
    for (i, slot) in out.iter_mut().enumerate() {
        let f = FACTORIAL[N - 1 - i];
        *slot = available.remove(r / f);
        r %= f;
    }
    out
}

const fn binom_table() -> [[usize; 5]; 13] {
    let mut t = [[0usize; 5]; 13];
    let mut n = 0;
    while n < 13 {
        t[n][0] = 1;
        let mut k = 1;
        while k < 5 {
            if k <= n {
                t[n][k] = t[n - 1][k - 1] + t[n - 1][k];
            }
            k += 1;
        }
        n += 1;
    }
    t
}
const BINOM: [[usize; 5]; 13] = binom_table();

/// Colex rank of a sorted 4-subset of 0..12: sum of C(s_i, i+1).
fn subset_rank(subset: &[usize; 4]) -> u16 {
    let mut r = 0usize;
    for (i, &s) in subset.iter().enumerate() {
        r += BINOM[s][i + 1];
    }
    r as u16
}

/// Inverse of [`subset_rank`].
fn subset_unrank(rank: u16) -> [usize; 4] {
    let mut r = rank as usize;
    let mut out = [0usize; 4];
    let mut hi = 12usize;
    for k in (1..=4).rev() {
        let mut s = hi - 1;
        while BINOM[s][k] > r {
            s -= 1;
        }
        out[k - 1] = s;
        r -= BINOM[s][k];
        hi = s;
    }
    out
}

// --- Coordinate extraction -------------------------------------------------

fn twist_of(s: &CubeState) -> u16 {
    const POW3: [u16; 7] = [1, 3, 9, 27, 81, 243, 729];
    let mut v = 0u16;
    for (i, &c) in s.co[..7].iter().enumerate() {
        v += u16::from(c) * POW3[i];
    }
    v
}

fn flip_of(s: &CubeState) -> u16 {
    let mut v = 0u16;
    for (i, &e) in s.eo[..11].iter().enumerate() {
        v |= u16::from(e) << i;
    }
    v
}

/// Rank of the position SET of the slice edges (cubies 8..12).
fn slice_of(s: &CubeState) -> u16 {
    let mut pos = [0usize; 4];
    let mut i = 0usize;
    for (p, &e) in s.ep.iter().enumerate() {
        if e >= 8 {
            pos[i] = p;
            i += 1;
        }
    }
    debug_assert_eq!(i, 4, "four slice cubies exist");
    subset_rank(&pos)
}

fn cperm_of(s: &CubeState) -> u16 {
    perm_rank(&s.cp) as u16
}

/// Lehmer rank of (ep[0..8]) — the U/D edges in the U/D positions. Only
/// meaningful for G1 states, where those positions hold cubies 0..8.
fn epermud_of(s: &CubeState) -> u16 {
    perm_rank(&s.ep[..8]) as u16
}

/// Lehmer rank of (ep[8..12]) as a permutation of the slice cubies. Only
/// meaningful for G1 states.
fn eslice_of(s: &CubeState) -> u8 {
    let quad = [s.ep[8] - 8, s.ep[9] - 8, s.ep[10] - 8, s.ep[11] - 8];
    perm_rank(&quad) as u8
}

// --- Canonical states per coordinate ---------------------------------------

fn canon_twist(v: usize) -> CubeState {
    let mut co = [0u8; 8];
    let mut sum = 0u8;
    let mut x = v;
    for slot in co.iter_mut().take(7) {
        *slot = (x % 3) as u8;
        sum += *slot;
        x /= 3;
    }
    debug_assert_eq!(x, 0, "twist values fit in 7 base-3 digits");
    co[7] = (3 - sum % 3) % 3;
    CubeState::try_new(IDENTITY_CP, co, IDENTITY_EP, [0; 12], IDENTITY_CENTERS)
        .expect("canonical twist states satisfy the invariants")
}

fn canon_flip(v: usize) -> CubeState {
    let mut eo = [0u8; 12];
    let mut sum = 0u8;
    for (i, slot) in eo.iter_mut().take(11).enumerate() {
        *slot = ((v >> i) & 1) as u8;
        sum += *slot;
    }
    eo[11] = sum % 2;
    CubeState::try_new(IDENTITY_CP, [0; 8], IDENTITY_EP, eo, IDENTITY_CENTERS)
        .expect("canonical flip states satisfy the invariants")
}

fn canon_slice(rank: usize) -> CubeState {
    let subset = subset_unrank(rank as u16);
    let mut ep = [0u8; 12];
    let (mut next_slice, mut next_ud) = (8u8, 0u8);
    for (p, slot) in ep.iter_mut().enumerate() {
        if subset.contains(&p) {
            *slot = next_slice;
            next_slice += 1;
        } else {
            *slot = next_ud;
            next_ud += 1;
        }
    }
    if perm_parity(&ep) == 1 {
        // Swap two slice cubies: the slice SET (and its rank) is unchanged
        // and the state becomes parity-valid.
        ep.swap(subset[0], subset[1]);
    }
    CubeState::try_new(IDENTITY_CP, [0; 8], ep, [0; 12], IDENTITY_CENTERS)
        .expect("canonical slice states satisfy the invariants")
}

fn canon_cperm(rank: usize) -> CubeState {
    let cp = perm_unrank::<8>(rank);
    let mut ep = IDENTITY_EP;
    if perm_parity(&cp) == 1 {
        ep.swap(8, 9); // two slice cubies: fixes parity, cp rank unchanged
    }
    CubeState::try_new(cp, [0; 8], ep, [0; 12], IDENTITY_CENTERS)
        .expect("canonical cperm states satisfy the invariants")
}

fn canon_epermud(rank: usize) -> CubeState {
    let ud = perm_unrank::<8>(rank);
    let mut ep = [0u8; 12];
    ep[..8].copy_from_slice(&ud);
    ep[8..].copy_from_slice(&[8, 9, 10, 11]);
    if perm_parity(&ep) == 1 {
        ep.swap(8, 9); // two slice cubies: fixes parity
    }
    CubeState::try_new(IDENTITY_CP, [0; 8], ep, [0; 12], IDENTITY_CENTERS)
        .expect("canonical epermud states satisfy the invariants")
}

fn canon_eslice(rank: usize) -> CubeState {
    let sl = perm_unrank::<4>(rank);
    let mut ep = [0u8; 12];
    for (p, slot) in ep.iter_mut().take(8).enumerate() {
        *slot = p as u8;
    }
    for (i, &v) in sl.iter().enumerate() {
        ep[8 + i] = 8 + v;
    }
    if perm_parity(&ep) == 1 {
        ep.swap(0, 1); // two U edges: fixes parity, slice tuple unchanged
    }
    CubeState::try_new(IDENTITY_CP, [0; 8], ep, [0; 12], IDENTITY_CENTERS)
        .expect("canonical eslice states satisfy the invariants")
}

// --- Tables ----------------------------------------------------------------

fn derive_table(
    n: usize,
    moves: &[u8],
    canon: fn(usize) -> CubeState,
    extract: fn(&CubeState) -> usize,
) -> Vec<Vec<u32>> {
    moves
        .iter()
        .map(|&m| {
            (0..n)
                .map(|v| {
                    let mut s = canon(v);
                    s.apply(MoveId::new(m).expect("move lists use valid ids"))
                        .expect("canonical states are valid, so moves apply cleanly");
                    extract(&s) as u32
                })
                .collect()
        })
        .collect()
}

struct Tables {
    twist_mv: Vec<Vec<u32>>,
    flip_mv: Vec<Vec<u32>>,
    slice_mv: Vec<Vec<u32>>,
    cperm_mv: Vec<Vec<u32>>,
    epermud_mv: Vec<Vec<u32>>,
    eslice_mv: Vec<Vec<u32>>,
    /// joint (slice, twist): index slice * TWIST_N + twist
    pr_twist: Vec<u8>,
    /// joint (slice, flip): index slice * FLIP_N + flip
    pr_flip: Vec<u8>,
    /// joint (cperm, eslice): index cperm * EPERM_SLICE_N + eslice
    pr_cperm: Vec<u8>,
    /// joint (epermud, eslice): index epermud * EPERM_SLICE_N + eslice
    pr_epermud: Vec<u8>,
    slice_goal: usize,
}

const fn payload_len() -> usize {
    2 * (18 * TWIST_N
        + 18 * FLIP_N
        + 18 * SLICE_N
        + 10 * CPERM_N
        + 10 * EPERM_UD_N
        + 10 * EPERM_SLICE_N)
        + SLICE_N * TWIST_N
        + SLICE_N * FLIP_N
        + CPERM_N * EPERM_SLICE_N
        + EPERM_UD_N * EPERM_SLICE_N
}
const PAYLOAD_LEN: usize = payload_len();

impl Tables {
    fn generate() -> Tables {
        let all_moves: Vec<u8> = (0..18).collect();
        let twist_mv = derive_table(TWIST_N, &all_moves, canon_twist, |s| twist_of(s) as usize);
        let flip_mv = derive_table(FLIP_N, &all_moves, canon_flip, |s| flip_of(s) as usize);
        let slice_mv = derive_table(SLICE_N, &all_moves, canon_slice, |s| slice_of(s) as usize);
        let slice_goal = subset_rank(&[8, 9, 10, 11]) as usize;
        let pr_twist = pdb::bfs_joint(SLICE_N, TWIST_N, &slice_mv, &twist_mv, (slice_goal, 0));
        let pr_flip = pdb::bfs_joint(SLICE_N, FLIP_N, &slice_mv, &flip_mv, (slice_goal, 0));

        let cperm_mv = derive_table(CPERM_N, &PHASE2_MOVES, canon_cperm, |s| {
            cperm_of(s) as usize
        });
        let epermud_mv = derive_table(EPERM_UD_N, &PHASE2_MOVES, canon_epermud, |s| {
            epermud_of(s) as usize
        });
        let eslice_mv = derive_table(EPERM_SLICE_N, &PHASE2_MOVES, canon_eslice, |s| {
            eslice_of(s) as usize
        });

        let pr_cperm = pdb::bfs_joint(CPERM_N, EPERM_SLICE_N, &cperm_mv, &eslice_mv, (0, 0));
        let pr_epermud = pdb::bfs_joint(EPERM_UD_N, EPERM_SLICE_N, &epermud_mv, &eslice_mv, (0, 0));

        Tables {
            twist_mv,
            flip_mv,
            slice_mv,
            cperm_mv,
            epermud_mv,
            eslice_mv,
            pr_twist,
            pr_flip,
            pr_cperm,
            pr_epermud,
            slice_goal,
        }
    }

    fn push_u16_rows(out: &mut Vec<u8>, rows: &[Vec<u32>]) {
        for row in rows {
            for &v in row {
                debug_assert!(v <= u16::MAX as u32, "coordinate fits u16");
                out.extend_from_slice(&(v as u16).to_le_bytes());
            }
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PAYLOAD_LEN);
        Self::push_u16_rows(&mut out, &self.twist_mv);
        Self::push_u16_rows(&mut out, &self.flip_mv);
        Self::push_u16_rows(&mut out, &self.slice_mv);
        Self::push_u16_rows(&mut out, &self.cperm_mv);
        Self::push_u16_rows(&mut out, &self.epermud_mv);
        Self::push_u16_rows(&mut out, &self.eslice_mv);
        out.extend_from_slice(&self.pr_twist);
        out.extend_from_slice(&self.pr_flip);
        out.extend_from_slice(&self.pr_cperm);
        out.extend_from_slice(&self.pr_epermud);
        debug_assert_eq!(out.len(), PAYLOAD_LEN);
        out
    }

    fn read_u16_block(
        payload: &[u8],
        cur: &mut usize,
        rows: usize,
        row_len: usize,
    ) -> Option<Vec<Vec<u32>>> {
        let count = rows.checked_mul(row_len)?.checked_mul(2)?;
        let base = *cur;
        let end = base.checked_add(count)?;
        if end > payload.len() {
            return None;
        }
        let mut out = Vec::with_capacity(rows);
        for r in 0..rows {
            let mut row = Vec::with_capacity(row_len);
            for i in 0..row_len {
                let off = base + (r * row_len + i) * 2;
                row.push(u16::from_le_bytes([payload[off], payload[off + 1]]) as u32);
            }
            out.push(row);
        }
        *cur = end;
        Some(out)
    }

    fn read_u8_block(payload: &[u8], cur: &mut usize, len: usize) -> Option<Vec<u8>> {
        let base = *cur;
        let end = base.checked_add(len)?;
        if end > payload.len() {
            return None;
        }
        let out = payload[base..end].to_vec();
        *cur = end;
        Some(out)
    }

    fn decode(payload: &[u8]) -> Option<Tables> {
        let mut cur = 0usize;
        let twist_mv = Self::read_u16_block(payload, &mut cur, 18, TWIST_N)?;
        let flip_mv = Self::read_u16_block(payload, &mut cur, 18, FLIP_N)?;
        let slice_mv = Self::read_u16_block(payload, &mut cur, 18, SLICE_N)?;
        let cperm_mv = Self::read_u16_block(payload, &mut cur, 10, CPERM_N)?;
        let epermud_mv = Self::read_u16_block(payload, &mut cur, 10, EPERM_UD_N)?;
        let eslice_mv = Self::read_u16_block(payload, &mut cur, 10, EPERM_SLICE_N)?;
        let pr_twist = Self::read_u8_block(payload, &mut cur, SLICE_N * TWIST_N)?;
        let pr_flip = Self::read_u8_block(payload, &mut cur, SLICE_N * FLIP_N)?;
        let pr_cperm = Self::read_u8_block(payload, &mut cur, CPERM_N * EPERM_SLICE_N)?;
        let pr_epermud = Self::read_u8_block(payload, &mut cur, EPERM_UD_N * EPERM_SLICE_N)?;
        if cur != payload.len() {
            return None;
        }
        let t = Tables {
            twist_mv,
            flip_mv,
            slice_mv,
            cperm_mv,
            epermud_mv,
            eslice_mv,
            pr_twist,
            pr_flip,
            pr_cperm,
            pr_epermud,
            slice_goal: subset_rank(&[8, 9, 10, 11]) as usize,
        };
        if t.is_sane() {
            Some(t)
        } else {
            None
        }
    }

    /// Structural sanity of a decoded table: the G1 slice state (rank 494,
    /// identity slice permutation) must be preserved by the U/D moves,
    /// which permute only U/D edge positions (see the module docs).
    fn is_sane(&self) -> bool {
        let goal = subset_rank(&[8, 9, 10, 11]) as usize;
        for m in [0usize, 1, 2, 9, 10, 11] {
            if self.slice_mv[m][goal] as usize != goal {
                return false;
            }
            let Some(row2) = PHASE2_MOVES.iter().position(|&x| x == m as u8) else {
                return false;
            };
            if self.eslice_mv[row2][0] as usize != 0 {
                return false;
            }
        }
        true
    }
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
    let built = match tempcache::load(TABLES_FILE, &tempcache::MAGIC, PAYLOAD_LEN)
        .and_then(|p| Tables::decode(&p))
    {
        Some(t) => t,
        None => {
            let t = Tables::generate();
            let _ = tempcache::save(TABLES_FILE, &t.encode());
            t
        }
    };
    let arc = Arc::new(built);
    *guard = Some(Arc::clone(&arc));
    arc
}

/// True iff a structurally valid tables blob sits in the cache right now.
pub fn tables_cached() -> bool {
    tempcache::load(TABLES_FILE, &tempcache::MAGIC, PAYLOAD_LEN).is_some()
}

/// Drop the in-memory tables so the next solve reloads from the cache or
/// regenerates it — lets tests exercise both paths in one process.
pub fn reload_tables() {
    *TABLES.write().unwrap_or_else(|e| e.into_inner()) = None;
}

// --- Search problems ---------------------------------------------------------

#[derive(Clone, Copy)]
struct P1Node {
    twist: u16,
    flip: u16,
    slice: u16,
}

struct P1Problem<'a> {
    t: &'a Tables,
}

impl SearchProblem for P1Problem<'_> {
    type Node = P1Node;

    fn num_moves(&self) -> usize {
        18
    }

    fn is_goal(&self, node: &P1Node) -> bool {
        node.twist == 0 && node.flip == 0 && node.slice as usize == self.t.slice_goal
    }

    fn heuristic(&self, node: &P1Node) -> u8 {
        let with_twist = pdb::lookup(
            &self.t.pr_twist,
            node.slice as usize * TWIST_N + node.twist as usize,
        );
        let with_flip = pdb::lookup(
            &self.t.pr_flip,
            node.slice as usize * FLIP_N + node.flip as usize,
        );
        with_twist.max(with_flip)
    }

    fn step(&self, node: &P1Node, move_index: usize) -> P1Node {
        P1Node {
            twist: self.t.twist_mv[move_index][node.twist as usize] as u16,
            flip: self.t.flip_mv[move_index][node.flip as usize] as u16,
            slice: self.t.slice_mv[move_index][node.slice as usize] as u16,
        }
    }

    fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
        pruning::prunes_append(path, move_index as u8)
    }

    fn move_id(&self, move_index: usize) -> u8 {
        move_index as u8
    }
}

#[derive(Clone, Copy)]
struct P2Node {
    cperm: u16,
    epermud: u16,
    eslice: u8,
}

struct P2Problem<'a> {
    t: &'a Tables,
}

impl SearchProblem for P2Problem<'_> {
    type Node = P2Node;

    fn num_moves(&self) -> usize {
        PHASE2_MOVES.len()
    }

    fn is_goal(&self, node: &P2Node) -> bool {
        node.cperm == 0 && node.epermud == 0 && node.eslice == 0
    }

    fn heuristic(&self, node: &P2Node) -> u8 {
        let with_c = pdb::lookup(
            &self.t.pr_cperm,
            node.cperm as usize * EPERM_SLICE_N + node.eslice as usize,
        );
        let with_e = pdb::lookup(
            &self.t.pr_epermud,
            node.epermud as usize * EPERM_SLICE_N + node.eslice as usize,
        );
        with_c.max(with_e)
    }

    fn step(&self, node: &P2Node, move_index: usize) -> P2Node {
        P2Node {
            cperm: self.t.cperm_mv[move_index][node.cperm as usize] as u16,
            epermud: self.t.epermud_mv[move_index][node.epermud as usize] as u16,
            eslice: self.t.eslice_mv[move_index][node.eslice as usize] as u8,
        }
    }

    fn move_pruned(&self, path: &[u8], move_index: usize) -> bool {
        pruning::prunes_append(path, PHASE2_MOVES[move_index])
    }

    fn move_id(&self, move_index: usize) -> u8 {
        PHASE2_MOVES[move_index]
    }
}

// --- Solving ------------------------------------------------------------------

/// Successful solve broken at the phase boundary (phase 1 = search to G1
/// over all 18 moves, phase 2 = G1 to solved over the ten phase-2 moves).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolveTrace {
    pub moves: Vec<MoveId>,
    pub phase1: Vec<MoveId>,
    pub phase2: Vec<MoveId>,
}

/// Solve `cube` with the two-phase algorithm. `deadline` bounds the wall
/// time; `stop` is polled cooperatively (a set flag surfaces as
/// [`SolveError::Timeout`]). Never returns a solution that does not
/// restore `cube` to the solved state.
pub fn solve(
    cube: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<Vec<MoveId>, SolveError> {
    solve_with_trace(cube, deadline, stop).map(|t| t.moves)
}

/// Like [`solve`], but keeps the phase boundary visible.
pub fn solve_with_trace(
    cube: &CubeState,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<SolveTrace, SolveError> {
    if cube.validate().is_err() {
        return Err(SolveError::InvalidInput);
    }
    if cube.is_solved() {
        return Ok(SolveTrace {
            moves: Vec::new(),
            phase1: Vec::new(),
            phase2: Vec::new(),
        });
    }
    let t = tables();

    // Phase 1: shortest path to G1 (IDA* returns the first solution at the
    // minimal bound).
    let p1_problem = P1Problem { t: &t };
    let root1 = P1Node {
        twist: twist_of(cube),
        flip: flip_of(cube),
        slice: slice_of(cube),
    };
    let p1 = match run(&p1_problem, &root1, deadline, stop, MAX_PHASE1_DEPTH) {
        search::Outcome::Solved(path) => path,
        search::Outcome::Exhausted => return Err(SolveError::Unsolvable),
        search::Outcome::Timeout | search::Outcome::Stopped => return Err(SolveError::Timeout),
    };

    let mut state1 = *cube;
    apply_ids(&mut state1, &p1).map_err(|_| SolveError::Unsolvable)?;
    if !is_g1(&state1) {
        // Search and state disagree — refuse rather than guess. This is an
        // internal inconsistency (validated input, tables/cache mismatch),
        // not an unsolvable cube, but `SolveError` has no dedicated kind
        // for it; Unsolvable keeps the never-a-wrong-answer contract.
        return Err(SolveError::Unsolvable);
    }

    // Phase 2: shortest G1-to-solved path within the phase-2 maximum.
    // (IDA* returns the first solution at the minimal bound, so a single
    // call already yields the shortest phase-2 answer for this phase-1
    // path. No cap on the TOTAL move count is applied — long totals are
    // accepted; correctness is the contract, brevity is best-effort.)
    let p2_problem = P2Problem { t: &t };
    let root2 = P2Node {
        cperm: cperm_of(&state1),
        epermud: epermud_of(&state1),
        eslice: eslice_of(&state1),
    };
    let p2 = match run(&p2_problem, &root2, deadline, stop, MAX_PHASE2_DEPTH) {
        search::Outcome::Solved(path) => path,
        search::Outcome::Exhausted => return Err(SolveError::Unsolvable),
        search::Outcome::Timeout | search::Outcome::Stopped => return Err(SolveError::Timeout),
    };

    let mut final_state = state1;
    apply_ids(&mut final_state, &p2).map_err(|_| SolveError::Unsolvable)?;
    if !final_state.is_solved() {
        // The tables and the real cube disagree — never report a wrong
        // solution. Same as above: internal inconsistency surfaced as
        // Unsolvable (no dedicated kind; behavior stays safe).
        return Err(SolveError::Unsolvable);
    }

    let to_ids = |path: &[u8]| {
        path.iter()
            .map(|&id| MoveId::new(id).expect("table paths contain valid move ids"))
            .collect::<Vec<_>>()
    };
    let phase1 = to_ids(&p1);
    let phase2 = to_ids(&p2);
    let mut moves = phase1.clone();
    moves.extend_from_slice(&phase2);
    Ok(SolveTrace {
        moves,
        phase1,
        phase2,
    })
}

fn run<P: SearchProblem>(
    problem: &P,
    root: &P::Node,
    deadline: Instant,
    stop: &AtomicBool,
    max_depth: u8,
) -> search::Outcome {
    let limits = Limits {
        deadline,
        stop,
        max_depth,
        sort_children: true,
    };
    search::ida_star(problem, root, &limits)
}

fn apply_ids(s: &mut CubeState, ids: &[u8]) -> Result<(), InvalidStateError> {
    for &id in ids {
        s.apply(MoveId::new(id).expect("path ids are 0..18"))?;
    }
    Ok(())
}

/// G1 membership checked directly on the state (belt and braces next to
/// the coordinate goal test).
fn is_g1(s: &CubeState) -> bool {
    s.co.iter().all(|&c| c == 0) && s.eo.iter().all(|&e| e == 0) && {
        let mut slice_pos = [s.ep[8], s.ep[9], s.ep[10], s.ep[11]];
        slice_pos.sort_unstable();
        slice_pos == [8, 9, 10, 11]
    }
}

// G1 states stay G1 under the phase-2 move set: U/D permute only U/D
// edge positions; R2/L2/F2/B2 swap pairs within the U/D positions and
// within the slice positions, never across. (Seeds phase-2 walks from
// the solved cube in the tests.)

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// Seeded xorshift64 RNG (same pattern as the core integration tests).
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

    fn apply_walk(s: &mut CubeState, id: u8) {
        s.apply(MoveId::new(id).expect("id"))
            .expect("random walks keep states valid");
    }

    #[test]
    fn permutation_ranks_roundtrip() {
        for r in 0..CPERM_N {
            let p = perm_unrank::<8>(r);
            assert_eq!(perm_rank(&p), r, "cperm rank {r}");
        }
        for r in 0..EPERM_SLICE_N {
            let p = perm_unrank::<4>(r);
            assert_eq!(perm_rank(&p), r, "eslice rank {r}");
        }
    }

    #[test]
    fn subset_ranks_roundtrip() {
        for r in 0..SLICE_N {
            let s = subset_unrank(r as u16);
            assert_eq!(subset_rank(&s) as usize, r, "slice rank {r}");
            let mut sorted = s;
            sorted.sort_unstable();
            assert_eq!(sorted, s, "decode yields ascending subsets");
        }
        assert_eq!(
            subset_rank(&[8, 9, 10, 11]),
            494,
            "the G1 subset is the max rank"
        );
    }

    #[test]
    fn coordinate_extractions_roundtrip_through_canonical_states() {
        for v in (0..TWIST_N).step_by(7) {
            assert_eq!(twist_of(&canon_twist(v)) as usize, v, "twist {v}");
        }
        for v in (0..FLIP_N).step_by(9) {
            assert_eq!(flip_of(&canon_flip(v)) as usize, v, "flip {v}");
        }
        for v in (0..SLICE_N).step_by(11) {
            assert_eq!(slice_of(&canon_slice(v)) as usize, v, "slice {v}");
        }
        for v in (0..CPERM_N).step_by(211) {
            assert_eq!(cperm_of(&canon_cperm(v)) as usize, v, "cperm {v}");
        }
        for v in (0..EPERM_UD_N).step_by(211) {
            assert_eq!(epermud_of(&canon_epermud(v)) as usize, v, "epermud {v}");
        }
        for v in 0..EPERM_SLICE_N {
            assert_eq!(eslice_of(&canon_eslice(v)) as usize, v, "eslice {v}");
        }
    }

    #[test]
    fn canonical_states_are_valid() {
        for v in (0..TWIST_N).step_by(101) {
            assert!(canon_twist(v).validate().is_ok(), "twist {v}");
        }
        for v in (0..FLIP_N).step_by(103) {
            assert!(canon_flip(v).validate().is_ok(), "flip {v}");
        }
        for v in (0..SLICE_N).step_by(37) {
            assert!(canon_slice(v).validate().is_ok(), "slice {v}");
        }
        for v in (0..CPERM_N).step_by(499) {
            assert!(canon_cperm(v).validate().is_ok(), "cperm {v}");
        }
        for v in (0..EPERM_UD_N).step_by(499) {
            assert!(canon_epermud(v).validate().is_ok(), "epermud {v}");
        }
        for v in 0..EPERM_SLICE_N {
            assert!(canon_eslice(v).validate().is_ok(), "eslice {v}");
        }
    }

    #[test]
    fn move_tables_are_bijections() {
        let t = tables();
        let check = |rows: &[Vec<u32>], n: usize, name: &str| {
            for (mi, row) in rows.iter().enumerate() {
                let mut vals: Vec<u32> = row.clone();
                vals.sort_unstable();
                vals.dedup();
                assert_eq!(vals.len(), n, "{name} row {mi} covers all values");
                assert_eq!(vals[0], 0, "{name} row {mi} starts at 0");
                assert_eq!(vals[n - 1], (n - 1) as u32, "{name} row {mi} ends at max");
            }
        };
        check(&t.twist_mv, TWIST_N, "twist");
        check(&t.flip_mv, FLIP_N, "flip");
        check(&t.slice_mv, SLICE_N, "slice");
        check(&t.cperm_mv, CPERM_N, "cperm");
        check(&t.epermud_mv, EPERM_UD_N, "epermud");
        check(&t.eslice_mv, EPERM_SLICE_N, "eslice");
    }

    #[test]
    fn u_d_moves_preserve_the_g1_slice_state() {
        // From a G1 state (slice cubies in slice positions) U/D permute
        // only the U/D edge positions, so the slice position set — rank
        // 494 — and the slice permutation are preserved. (Canonical states
        // for other ranks scatter slice cubies into U/D positions, where
        // U/D moves them; the walk tests cover those.)
        let t = tables();
        let goal = subset_rank(&[8, 9, 10, 11]) as usize;
        for m in [0usize, 1, 2, 9, 10, 11] {
            assert_eq!(
                t.slice_mv[m][goal] as usize, goal,
                "G1 slice rank under move {m}"
            );
            let row = PHASE2_MOVES
                .iter()
                .position(|&x| x == m as u8)
                .expect("U/D moves are phase-2 moves");
            assert_eq!(t.eslice_mv[row][0] as usize, 0, "G1 eslice under move {m}");
        }
    }

    #[test]
    fn move_tables_compose_with_their_inverses_to_identity() {
        // Strong derived-consistency check: for every move, applying the
        // row of m then the row of m^-1 must return the original value in
        // every coordinate (they compose to the identity transformation).
        let t = tables();
        let check = |rows: &[Vec<u32>], n: usize, move_ids: &[u8], name: &str| {
            for (mi, &m) in move_ids.iter().enumerate() {
                let inv = MoveId::new(m).expect("id").inverse();
                let inv_row = move_ids
                    .iter()
                    .position(|&x| MoveId::new(x) == Some(inv))
                    .unwrap_or_else(|| panic!("{name}: inverse of move {m} must be in the set"));
                for v in 0..n {
                    let back = rows[inv_row][rows[mi][v] as usize] as usize;
                    assert_eq!(back, v, "{name} move {m} inverse roundtrip at {v}");
                }
            }
        };
        let all: Vec<u8> = (0..18).collect();
        check(&t.twist_mv, TWIST_N, &all, "twist");
        check(&t.flip_mv, FLIP_N, &all, "flip");
        check(&t.slice_mv, SLICE_N, &all, "slice");
        check(&t.cperm_mv, CPERM_N, &PHASE2_MOVES, "cperm");
        check(&t.epermud_mv, EPERM_UD_N, &PHASE2_MOVES, "epermud");
        check(&t.eslice_mv, EPERM_SLICE_N, &PHASE2_MOVES, "eslice");
    }

    /// THE anti-misindex check: on random walks over real states, the
    /// extracted coordinate progression must equal the table application.
    #[test]
    fn phase1_walks_match_move_tables() {
        let t = tables();
        let mut rng = Xorshift::new(41);
        for _ in 0..5 {
            let mut s = CubeState::SOLVED;
            for step in 0..30 {
                let m = (rng.next() % 18) as u8;
                let (tw, fl, sl) = (twist_of(&s), flip_of(&s), slice_of(&s));
                apply_walk(&mut s, m);
                let row = m as usize;
                assert_eq!(
                    twist_of(&s) as u32,
                    t.twist_mv[row][tw as usize],
                    "twist walk step {step} move {m}"
                );
                assert_eq!(
                    flip_of(&s) as u32,
                    t.flip_mv[row][fl as usize],
                    "flip walk step {step} move {m}"
                );
                assert_eq!(
                    slice_of(&s) as u32,
                    t.slice_mv[row][sl as usize],
                    "slice walk step {step} move {m}"
                );
            }
        }
    }

    #[test]
    fn phase2_walks_match_move_tables() {
        let t = tables();
        let mut rng = Xorshift::new(97);
        for _ in 0..5 {
            // Phase-2 walks from the solved cube stay in G1, so the
            // epermud/eslice extractions stay well-defined.
            let mut s = CubeState::SOLVED;
            for step in 0..25 {
                let mi = (rng.next() % PHASE2_MOVES.len() as u64) as usize;
                let (c, ud, es) = (cperm_of(&s), epermud_of(&s), eslice_of(&s));
                apply_walk(&mut s, PHASE2_MOVES[mi]);
                assert_eq!(
                    cperm_of(&s) as u32,
                    t.cperm_mv[mi][c as usize],
                    "cperm walk step {step}"
                );
                assert_eq!(
                    epermud_of(&s) as u32,
                    t.epermud_mv[mi][ud as usize],
                    "epermud walk step {step}"
                );
                assert_eq!(
                    eslice_of(&s) as u32,
                    t.eslice_mv[mi][es as usize],
                    "eslice walk step {step}"
                );
            }
        }
    }

    #[test]
    fn heuristics_stay_below_true_walk_depth() {
        // A state k moves from a goal along a real walk is solvable in k
        // moves, so its heuristic must not exceed k. This checks the
        // PROJECTED joint tables for admissibility.
        let t = tables();
        let mut rng = Xorshift::new(5);
        for k in [1usize, 3, 6] {
            let mut s = CubeState::SOLVED;
            for _ in 0..k {
                apply_walk(&mut s, (rng.next() % 18) as u8);
            }
            let n = P1Node {
                twist: twist_of(&s),
                flip: flip_of(&s),
                slice: slice_of(&s),
            };
            let h = P1Problem { t: &t }.heuristic(&n);
            assert!(h as usize <= k, "h1 {h} > true depth {k}");
        }
        for k in [1usize, 4, 8] {
            let mut s = CubeState::SOLVED;
            for _ in 0..k {
                let mi = (rng.next() % PHASE2_MOVES.len() as u64) as usize;
                apply_walk(&mut s, PHASE2_MOVES[mi]);
            }
            let n = P2Node {
                cperm: cperm_of(&s),
                epermud: epermud_of(&s),
                eslice: eslice_of(&s),
            };
            let h = P2Problem { t: &t }.heuristic(&n);
            assert!(h as usize <= k, "h2 {h} > true depth {k}");
        }
    }

    #[test]
    fn solved_cube_solves_to_empty_and_invalid_is_rejected() {
        let stop = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(30);
        let sol = solve(&CubeState::SOLVED, deadline, &stop).expect("solved cube is trivial");
        assert!(sol.is_empty());
        // Struct literal on purpose: an unvalidated, parity-violating state.
        let bad = CubeState {
            cp: [1, 0, 2, 3, 4, 5, 6, 7],
            ..CubeState::SOLVED
        };
        assert_eq!(solve(&bad, deadline, &stop), Err(SolveError::InvalidInput));
    }
}
