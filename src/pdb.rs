//! Generic BFS distance tables over abstract coordinate spaces, used as
//! admissible heuristics by the solver.
//!
//! A table assigns every abstract state its BFS distance (in moves) to the
//! goal state; [`UNREACHABLE`] (255) marks states the moves never reach
//! from the goal. [`lookup`] maps the sentinel to 0: an unreachable
//! projection of the real search state carries no information, and 0 is
//! always an admissible estimate.

/// Sentinel for states unreachable from the goal.
pub const UNREACHABLE: u8 = 255;

/// BFS distances from `goal` over `size` states; `moves[m][s]` is the
/// successor of state `s` under move `m`.
///
/// The distances read as "moves from the goal". They double as distances
/// TO the goal — and thus as admissible heuristics — when the move set is
/// closed under inversion (both solver phase move sets are).
pub fn bfs_distances(size: usize, moves: &[Vec<u32>], goal: usize) -> Vec<u8> {
    let mut dist = vec![UNREACHABLE; size];
    let mut queue: Vec<u32> = Vec::with_capacity(size.min(1 << 20));
    dist[goal] = 0;
    queue.push(goal as u32);
    let mut head = 0usize;
    while head < queue.len() {
        let cur = queue[head] as usize;
        head += 1;
        let d = dist[cur];
        for m in moves {
            let next = m[cur] as usize;
            if dist[next] == UNREACHABLE {
                dist[next] = d + 1;
                queue.push(next as u32);
            }
        }
    }
    dist
}

/// BFS over the product space (a, b) with `moves_a[m][a]` and
/// `moves_b[m][b]`, states indexed `a * sb + b`, distances from `goal`.
pub fn bfs_joint(
    sa: usize,
    sb: usize,
    moves_a: &[Vec<u32>],
    moves_b: &[Vec<u32>],
    goal: (usize, usize),
) -> Vec<u8> {
    debug_assert_eq!(moves_a.len(), moves_b.len(), "joint move sets must pair up");
    let size = sa * sb;
    let mut dist = vec![UNREACHABLE; size];
    let mut queue: Vec<u32> = Vec::new();
    let goal_idx = goal.0 * sb + goal.1;
    dist[goal_idx] = 0;
    queue.push(goal_idx as u32);
    let mut head = 0usize;
    while head < queue.len() {
        let cur = queue[head] as usize;
        head += 1;
        let (a, b) = (cur / sb, cur % sb);
        let d = dist[cur];
        for m in 0..moves_a.len() {
            let next = moves_a[m][a] as usize * sb + moves_b[m][b] as usize;
            if dist[next] == UNREACHABLE {
                dist[next] = d + 1;
                queue.push(next as u32);
            }
        }
    }
    dist
}

/// Heuristic read: unreachable projections count as 0 (admissible).
pub fn lookup(table: &[u8], idx: usize) -> u8 {
    let d = table[idx];
    if d == UNREACHABLE {
        0
    } else {
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Toy space of size `n` (odd, so x2 mod n is a bijection): moves
    /// +1, -1, x2 and x2^-1 — closed under inversion, so BFS-from-goal
    /// distances equal distances-to-goal and satisfy the edge property.
    fn toy_moves(n: u32) -> Vec<Vec<u32>> {
        vec![
            (0..n).map(|i| (i + 1) % n).collect(),
            (0..n).map(|i| (i + n - 1) % n).collect(),
            (0..n).map(|i| (i * 2) % n).collect(),
            (0..n).map(|i| (i * 4) % n).collect(), // 4 = 2^-1 mod 7
        ]
    }

    #[test]
    fn goal_distance_zero_and_neighbours_differ_by_at_most_one() {
        let n = 7usize;
        let mv = toy_moves(n as u32);
        let dist = bfs_distances(n, &mv, 0);
        assert_eq!(dist[0], 0, "goal distance 0");
        for s in 0..n {
            assert_ne!(dist[s], UNREACHABLE, "toy space is strongly connected");
            for m in &mv {
                let d = dist[s];
                let dn = dist[m[s] as usize];
                assert!(
                    (i16::from(d) - i16::from(dn)).abs() <= 1,
                    "edge {s}->{}: {d} vs {dn}",
                    m[s]
                );
            }
        }
        assert_eq!(dist[1], 1, "0 -+1-> 1");
        assert_eq!(dist[6], 1, "0 -(-1)-> 6");
        assert_eq!(dist[2], 2, "0 -+1-> 1 -x2-> 2");
        assert_eq!(dist[3], 2, "0 -(-1)-> 6 -x4-> 3 (6*4 = 24 = 3 mod 7)");
    }

    #[test]
    fn unreachable_states_get_sentinel_and_lookup_zero() {
        // Two components: the move swaps 0<->1 and 2<->3.
        let mv = vec![vec![1, 0, 3, 2]];
        let dist = bfs_distances(4, &mv, 0);
        assert_eq!(dist[0], 0);
        assert_eq!(dist[1], 1);
        assert_eq!(dist[2], UNREACHABLE);
        assert_eq!(dist[3], UNREACHABLE);
        assert_eq!(lookup(&dist, 2), 0, "sentinel must read as admissible 0");
        assert_eq!(lookup(&dist, 1), 1);
    }

    #[test]
    fn inverse_closed_tables_are_exact_and_admissible() {
        // With an inverse-closed move set, BFS-from-goal distance equals
        // the true remaining distance to the goal — admissible with
        // equality. (The solver weakens heuristics by projecting onto
        // fewer coordinates, never by dropping moves; the twophase tests
        // check h <= true depth on projected tables.)
        let moves = vec![
            (0..12u32).map(|i| (i + 1) % 12).collect::<Vec<_>>(),
            (0..12u32).map(|i| (i + 11) % 12).collect::<Vec<_>>(),
            (0..12u32).map(|i| (i + 5) % 12).collect::<Vec<_>>(),
            (0..12u32).map(|i| (i + 7) % 12).collect::<Vec<_>>(),
        ];
        let table = bfs_distances(12, &moves, 0);
        // Independent check: brute-force distance by exhaustive DFS.
        for s in 0..12u32 {
            let true_d = dfs_min(s, 0, &moves, 0, 12);
            assert_eq!(lookup(&table, s as usize), true_d, "state {s}");
        }
    }

    /// Exhaustive depth-limited search for the true distance (toy only).
    fn dfs_min(cur: u32, goal: u32, moves: &[Vec<u32>], depth: u8, limit: u8) -> u8 {
        if cur == goal {
            return depth;
        }
        if depth == limit {
            return 255;
        }
        let mut best = 255u8;
        for m in moves {
            let d = dfs_min(m[cur as usize], goal, moves, depth + 1, limit);
            if d < best {
                best = d;
            }
        }
        best
    }

    #[test]
    fn joint_bfs_satisfies_edge_property() {
        let mv = toy_moves(7);
        let dist = bfs_joint(7, 7, &mv, &mv, (0, 0));
        assert_eq!(dist[0], 0, "goal distance 0");
        assert_eq!(dist[7 + 1], 1, "one +1 move reaches (1,1)");
        for s in (0..49).step_by(5) {
            let (a, b) = (s / 7, s % 7);
            for m in &mv {
                let na = m[a] as usize;
                let nb = m[b] as usize;
                let d = dist[s];
                let dn = dist[na * 7 + nb];
                assert!(
                    (i16::from(d) - i16::from(dn)).abs() <= 1,
                    "edge ({a},{b})->({na},{nb}): {d} vs {dn}"
                );
            }
        }
    }
}
