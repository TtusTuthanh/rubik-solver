//! Shared machinery for the face-move stage solvers ([`crate::cfop`],
//! [`crate::zz`], [`crate::heise`]): per-move transformation arrays derived
//! from the core, factorial-number-system ranking helpers, and pattern move
//! tables for the PDB BFS sweeps.
//!
//! ([`crate::roux`] predates this module and keeps its own 21-move copy that
//! also covers M/M'/M2; its cache payload tag is bound to that copy, so the
//! two are deliberately not merged.)

use crate::cube::CubeState;
use crate::moves::{Move, MoveId};
use crate::pdb;
use crate::pruning;

/// Raw per-move transformation arrays: `src` is the position a destination
/// reads from, `add` the orientation delta it picks up — exactly
/// `cube::apply`'s compose semantics, pre-extracted so the search never
/// re-validates states. Index 0..18 = the crate's face `MoveId`s.
pub(crate) struct MoveData {
    pub src_cp: [[u8; 8]; 18],
    pub add_co: [[u8; 8]; 18],
    pub dest_cp: [[u8; 8]; 18],
    pub src_ep: [[u8; 12]; 18],
    pub add_eo: [[u8; 12]; 18],
    pub dest_ep: [[u8; 12]; 18],
}

fn move_state(m: Move) -> CubeState {
    let mut s = CubeState::SOLVED;
    s.apply(m).expect("base move keeps the solved cube valid");
    s
}

pub(crate) fn build_move_data() -> MoveData {
    let mut md = MoveData {
        src_cp: std::array::from_fn(|_| [0u8; 8]),
        add_co: std::array::from_fn(|_| [0u8; 8]),
        dest_cp: std::array::from_fn(|_| [0u8; 8]),
        src_ep: std::array::from_fn(|_| [0u8; 12]),
        add_eo: std::array::from_fn(|_| [0u8; 12]),
        dest_ep: std::array::from_fn(|_| [0u8; 12]),
    };
    for mi in 0..18usize {
        let t = move_state(Move::from(MoveId::new(mi as u8).expect("face id")));
        for p in 0..8usize {
            md.src_cp[mi][p] = t.cp[p];
            md.add_co[mi][p] = t.co[p];
        }
        for p in 0..12usize {
            md.src_ep[mi][p] = t.ep[p];
            md.add_eo[mi][p] = t.eo[p];
        }
        for p in 0..8usize {
            md.dest_cp[mi][md.src_cp[mi][p] as usize] = p as u8;
        }
        for p in 0..12usize {
            md.dest_ep[mi][md.src_ep[mi][p] as usize] = p as u8;
        }
    }
    md
}

/// Apply an internal face move without re-validating (states stay valid
/// inductively: the input is validated and moves preserve validity).
/// Face moves never touch centres, so they are copied unchanged.
pub(crate) fn fast_apply(s: &CubeState, mi: usize, md: &MoveData) -> CubeState {
    CubeState {
        cp: std::array::from_fn(|p| s.cp[md.src_cp[mi][p] as usize]),
        co: std::array::from_fn(|p| (s.co[md.src_cp[mi][p] as usize] + md.add_co[mi][p]) % 3),
        ep: std::array::from_fn(|p| s.ep[md.src_ep[mi][p] as usize]),
        eo: std::array::from_fn(|p| s.eo[md.src_ep[mi][p] as usize] ^ md.add_eo[mi][p]),
        centers: s.centers,
    }
}

/// Redundant-move pruning shared by the cfop/zz/heise staged solvers,
/// matching the original `MovePruningTable` exactly: the shared same-face/window
/// rules plus the consecutive opposite-face rule — opposite faces commute
/// (disjoint cubie sets), so only the lower-face-id order is kept; an
/// adjacent high→low pair is rewritten by swapping the two moves, which
/// preserves the transformation, so the rule is lossless. Only face-move
/// ids (0..17) reach this pruner, so the shared pruner's pseudo-face-6 (M)
/// caveat never applies here (roux keeps its own bare `prunes_append`).
pub(crate) fn prunes_append_pair(path: &[u8], m: u8) -> bool {
    if pruning::prunes_append(path, m) {
        return true;
    }
    if let Some(&prev) = path.last() {
        let (pf, cf) = (prev / 3, m / 3);
        if pf != cf && (pf + 3) % 6 == cf && pf > cf {
            return true;
        }
    }
    false
}

pub(crate) fn find_corner_pos(s: &CubeState, cubie: u8) -> usize {
    s.cp.iter()
        .position(|&c| c == cubie)
        .expect("tracked corner cubie exists in a valid state")
}

pub(crate) fn find_edge_pos(s: &CubeState, cubie: u8) -> usize {
    s.ep.iter()
        .position(|&e| e == cubie)
        .expect("tracked edge cubie exists in a valid state")
}

/// Lehmer rank of a k-tuple of distinct values (`blocks[d]` =
/// P(n-d-1, k-d-1), factorial number system).
pub(crate) fn rank_perm(pos: &[u8], k: usize, blocks: &[u32; 6]) -> u32 {
    let mut rank = 0u32;
    let mut used = [false; 12];
    for d in 0..k {
        let p = pos[d] as usize;
        let cnt = used[..p].iter().filter(|&&u| !u).count();
        rank += cnt as u32 * blocks[d];
        used[p] = true;
    }
    rank
}

/// Inverse of [`rank_perm`] (`n` bounds the value domain).
pub(crate) fn unrank_perm(rank: u32, n: usize, k: usize, blocks: &[u32; 6], pos: &mut [u8; 6]) {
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

pub(crate) fn corner_orient_idx(ori: &[u8], k: usize) -> u32 {
    let mut idx = 0u32;
    let mut mult = 1u32;
    for &o in ori.iter().take(k) {
        idx += u32::from(o) * mult;
        mult *= 3;
    }
    idx
}

pub(crate) fn unrank_corner_orient(idx: u32, k: usize, ori: &mut [u8]) {
    let mut v = idx;
    for slot in ori.iter_mut().take(k) {
        *slot = (v % 3) as u8;
        v /= 3;
    }
}

pub(crate) fn edge_orient_bits(ori: &[u8], k: usize) -> u32 {
    let mut bits = 0u32;
    for (d, &o) in ori.iter().take(k).enumerate() {
        if o != 0 {
            bits |= 1 << d;
        }
    }
    bits
}

pub(crate) fn unrank_edge_bits(bits: u32, k: usize, ori: &mut [u8]) {
    for (d, slot) in ori.iter_mut().take(k).enumerate() {
        *slot = ((bits >> d) & 1) as u8;
    }
}

/// Full corner-orientation index over the first 7 positions (co[7] is the
/// dependent digit).
pub(crate) fn corner_ori_index(co: &[u8; 8]) -> u32 {
    let mut idx = 0u32;
    let mut mult = 1u32;
    for &c in co.iter().take(7) {
        idx += u32::from(c) * mult;
        mult *= 3;
    }
    idx
}

/// Inverse of [`corner_ori_index`]: rebuilds the full co vector with the
/// dependent twist in co[7].
pub(crate) fn unrank_corner_ori(idx: u32, co: &mut [u8; 8]) {
    let mut v = idx;
    let mut sum = 0u8;
    for slot in co.iter_mut().take(7) {
        *slot = (v % 3) as u8;
        v /= 3;
        sum += *slot;
    }
    co[7] = (3 - sum % 3) % 3;
}

/// Full edge-orientation index over the first 11 positions (eo[11] is the
/// dependent bit).
pub(crate) fn edge_ori_index(eo: &[u8; 12]) -> u32 {
    let mut bits = 0u32;
    for (i, &e) in eo.iter().take(11).enumerate() {
        if e != 0 {
            bits |= 1 << i;
        }
    }
    bits
}

/// Inverse of [`edge_ori_index`]: rebuilds the full eo vector with the
/// dependent flip in eo[11].
pub(crate) fn unrank_edge_ori(bits: u32, eo: &mut [u8; 12]) {
    let mut sum = 0u8;
    for (i, slot) in eo.iter_mut().take(11).enumerate() {
        *slot = ((bits >> i) & 1) as u8;
        sum += *slot;
    }
    eo[11] = sum % 2;
}

/// Per-state corner pattern move table: `table[state][move_index]`, states
/// indexed `rank * orient_entries + corner_orient_idx`.
pub(crate) fn build_corner_move_table(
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
            row.push(rank_perm(&npos, k, blocks) * orient_entries + corner_orient_idx(&nori, k));
        }
        table.push(row);
    }
    table
}

/// Per-state edge pattern move table, states indexed
/// `rank * orient_entries + edge_orient_bits`.
pub(crate) fn build_edge_move_table(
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
            row.push(rank_perm(&npos, k, blocks) * orient_entries + edge_orient_bits(&nori, k));
        }
        table.push(row);
    }
    table
}

/// Per-state permutation-only corner move table (orientation-free; used for
/// the combined permutation PDBs where orientation is not tracked).
pub(crate) fn build_corner_perm_table(
    k: usize,
    blocks: &[u32; 6],
    rank_entries: u32,
    moves: &[u8],
    md: &MoveData,
) -> Vec<Vec<u32>> {
    let entries = rank_entries as usize;
    let mut table = Vec::with_capacity(entries);
    let mut pos = [0u8; 6];
    let mut npos = [0u8; 6];
    for idx in 0..entries as u32 {
        unrank_perm(idx, 8, k, blocks, &mut pos);
        let mut row = Vec::with_capacity(moves.len());
        for &mv in moves {
            let m = mv as usize;
            for d in 0..k {
                npos[d] = md.dest_cp[m][pos[d] as usize];
            }
            row.push(rank_perm(&npos, k, blocks));
        }
        table.push(row);
    }
    table
}

/// Per-state permutation-only edge move table (see
/// [`build_corner_perm_table`]).
pub(crate) fn build_edge_perm_table(
    k: usize,
    blocks: &[u32; 6],
    rank_entries: u32,
    moves: &[u8],
    md: &MoveData,
) -> Vec<Vec<u32>> {
    let entries = rank_entries as usize;
    let mut table = Vec::with_capacity(entries);
    let mut pos = [0u8; 6];
    let mut npos = [0u8; 6];
    for idx in 0..entries as u32 {
        unrank_perm(idx, 12, k, blocks, &mut pos);
        let mut row = Vec::with_capacity(moves.len());
        for &mv in moves {
            let m = mv as usize;
            for d in 0..k {
                npos[d] = md.dest_ep[m][pos[d] as usize];
            }
            row.push(rank_perm(&npos, k, blocks));
        }
        table.push(row);
    }
    table
}

/// `Move` -> face-move id (U/R/F/D/L/B x cw/ccw/double), `None` for slice
/// moves and whole-cube rotations.
pub(crate) fn move_idx(m: Move) -> Option<u8> {
    let face = match m.face {
        crate::moves::Face::U => 0,
        crate::moves::Face::R => 1,
        crate::moves::Face::F => 2,
        crate::moves::Face::D => 3,
        crate::moves::Face::L => 4,
        crate::moves::Face::B => 5,
        _ => return None,
    };
    let amount = match m.amount {
        crate::moves::Amount::Clockwise => 0,
        crate::moves::Amount::Counter => 1,
        crate::moves::Amount::Double => 2,
    };
    Some(face * 3 + amount)
}

/// Inverse of a face-move id (R -> R', R2 -> R2).
pub(crate) fn inverse_id(id: u8) -> u8 {
    match id % 3 {
        0 => id + 1,
        1 => id - 1,
        _ => id,
    }
}

/// Corner+edge pair PDB over (corner position+ori, edge position+ori),
/// 24 x 24 = 576 states, seeded at the solved pair.
pub(crate) fn build_pair_db(corner: u8, edge: u8, moves: &[u8], md: &MoveData) -> Vec<u8> {
    let mut dist = vec![pdb::UNREACHABLE; 576];
    let start = (u32::from(corner) * 3) * 24 + u32::from(edge) * 2;
    dist[start as usize] = 0;
    let mut queue = vec![start];
    let mut head = 0usize;
    while head < queue.len() {
        let idx = queue[head];
        head += 1;
        let d = dist[idx as usize];
        let e_part = idx % 24;
        let c_part = idx / 24;
        let c_pos = (c_part / 3) as usize;
        let c_ori = (c_part % 3) as u8;
        let e_pos = (e_part / 2) as usize;
        let e_ori = (e_part % 2) as u8;
        for &mv in moves {
            let m = mv as usize;
            let nc_pos = md.dest_cp[m][c_pos] as usize;
            let nc_ori = (c_ori + md.add_co[m][nc_pos]) % 3;
            let ne_pos = md.dest_ep[m][e_pos] as usize;
            let ne_ori = e_ori ^ md.add_eo[m][ne_pos];
            let nidx = ((nc_pos as u32 * 3 + u32::from(nc_ori)) * 24
                + ne_pos as u32 * 2
                + u32::from(ne_ori)) as usize;
            if dist[nidx] == pdb::UNREACHABLE {
                dist[nidx] = d + 1;
                queue.push(nidx as u32);
            }
        }
    }
    dist
}

/// Transpose per-state rows into per-move rows (`moves[m][s]`), the layout
/// `pdb::bfs_distances` / `pdb::bfs_joint` expect.
pub(crate) fn transpose(per_state: &[Vec<u32>]) -> Vec<Vec<u32>> {
    let n_moves = per_state[0].len();
    (0..n_moves)
        .map(|mi| per_state.iter().map(|row| row[mi]).collect())
        .collect()
}

/// BFS distances over `per_state.len()` states seeded at every `seeds`
/// entry (single- or multi-source goals).
pub(crate) fn bfs_seeded(per_state: &[Vec<u32>], seeds: &[u32]) -> Vec<u8> {
    let mut dist = vec![pdb::UNREACHABLE; per_state.len()];
    let mut queue: Vec<u32> = Vec::with_capacity(per_state.len());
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
        for &next in &per_state[cur] {
            if dist[next as usize] == pdb::UNREACHABLE {
                dist[next as usize] = d + 1;
                queue.push(next);
            }
        }
    }
    dist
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

    const CORNER2_BLOCKS: [u32; 6] = [7, 1, 0, 0, 0, 0];
    const EDGE3_BLOCKS: [u32; 6] = [110, 10, 1, 0, 0, 0];
    const CORNER3_BLOCKS: [u32; 6] = [42, 6, 1, 0, 0, 0];
    const EDGE5_BLOCKS: [u32; 6] = [7920, 720, 72, 8, 1, 0];

    #[test]
    fn rank_helpers_roundtrip() {
        let mut pos = [0u8; 6];
        for r in 0..56u32 {
            unrank_perm(r, 8, 2, &CORNER2_BLOCKS, &mut pos);
            assert_eq!(rank_perm(&pos, 2, &CORNER2_BLOCKS), r, "corner2 rank {r}");
        }
        for r in (0..1320u32).step_by(97) {
            unrank_perm(r, 12, 3, &EDGE3_BLOCKS, &mut pos);
            assert_eq!(rank_perm(&pos, 3, &EDGE3_BLOCKS), r, "edge3 rank {r}");
        }
        for r in (0..336u32).step_by(13) {
            unrank_perm(r, 8, 3, &CORNER3_BLOCKS, &mut pos);
            assert_eq!(rank_perm(&pos, 3, &CORNER3_BLOCKS), r, "corner3 rank {r}");
        }
        for r in (0..95040u32).step_by(997) {
            unrank_perm(r, 12, 5, &EDGE5_BLOCKS, &mut pos);
            assert_eq!(rank_perm(&pos, 5, &EDGE5_BLOCKS), r, "edge5 rank {r}");
        }
        for r in 0..2187u32 {
            let mut co = [0u8; 8];
            unrank_corner_ori(r, &mut co);
            assert_eq!(corner_ori_index(&co), r, "corner ori rank {r}");
        }
        for r in 0..2048u32 {
            let mut eo = [0u8; 12];
            unrank_edge_ori(r, &mut eo);
            assert_eq!(edge_ori_index(&eo), r, "edge ori rank {r}");
        }
    }

    #[test]
    fn fast_apply_matches_core_apply_for_all_face_moves() {
        let md = build_move_data();
        let mut rng = Xorshift::new(7);
        let s = walked(&mut rng, 25);
        for mi in 0..18usize {
            let via_fast = fast_apply(&s, mi, &md);
            let mut via_core = s;
            via_core
                .apply(Move::from(MoveId::new(mi as u8).expect("id")))
                .expect("internal move is a real move");
            assert_eq!(via_fast, via_core, "internal move {mi}");
        }
    }

    #[test]
    fn pattern_move_tables_roundtrip_under_inverse() {
        let md = build_move_data();
        let face_ids: [u8; 18] = std::array::from_fn(|i| i as u8);
        let inv_index = |mv: u8| -> usize {
            let inv = MoveId::new(mv).expect("id").inverse();
            face_ids
                .iter()
                .position(|&x| MoveId::new(x) == Some(inv))
                .expect("inverse is a face move")
        };
        let corner2 = build_corner_move_table(2, &CORNER2_BLOCKS, 56, 9, &face_ids, &md);
        for (mi, &mv) in face_ids.iter().enumerate() {
            let inv = inv_index(mv);
            for idx in 0..corner2.len() {
                assert_eq!(
                    corner2[corner2[idx][mi] as usize][inv], idx as u32,
                    "corner2 move {mv} inverse roundtrip at {idx}"
                );
            }
        }
        let edge3 = build_edge_move_table(3, &EDGE3_BLOCKS, 1320, 8, &face_ids, &md);
        for (mi, &mv) in face_ids.iter().enumerate() {
            let inv = inv_index(mv);
            for idx in (0..edge3.len()).step_by(53) {
                assert_eq!(
                    edge3[edge3[idx][mi] as usize][inv], idx as u32,
                    "edge3 move {mv} inverse roundtrip at {idx}"
                );
            }
        }
        let edge5p = build_edge_perm_table(5, &EDGE5_BLOCKS, 95040, &face_ids, &md);
        for (mi, &mv) in face_ids.iter().enumerate() {
            let inv = inv_index(mv);
            for idx in (0..edge5p.len()).step_by(401) {
                assert_eq!(
                    edge5p[edge5p[idx][mi] as usize][inv], idx as u32,
                    "edge5 perm move {mv} inverse roundtrip at {idx}"
                );
            }
        }
    }
}
