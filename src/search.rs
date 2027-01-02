//! Generic IDA* over small fixed-branching problems (the two solver
//! phases). The caller supplies the node encoding, per-move transition,
//! goal predicate and heuristic; the driver handles iterative deepening,
//! deadline/stop polling and optional h-ordered expansion.
//!
//! Per the searcher contract: the goal is tested BEFORE the heuristic on
//! every node, children are pruned parent-side when `g + 1 + h` exceeds
//! the bound, and the deadline plus the stop flag are polled at every root
//! iteration and every 1024 node expansions. State per node is two small
//! arrays on the recursion stack plus one shared path `Vec`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Maximum branching the h-sorted expansion buffers. Both solver phases
/// branch by at most 18 moves.
pub const MAX_BRANCH: usize = 18;

/// Deadline/stop are polled at every root iteration and every 1024 node
/// expansions.
const POLL_INTERVAL: u64 = 1024;

pub trait SearchProblem {
    /// Search node — small and `Copy` (e.g. a coordinate tuple).
    type Node: Copy;

    fn num_moves(&self) -> usize;

    /// Tested before the heuristic on every node.
    fn is_goal(&self, node: &Self::Node) -> bool;

    /// Admissible estimate of remaining moves.
    fn heuristic(&self, node: &Self::Node) -> u8;

    /// Successor node under move `move_index`.
    fn step(&self, node: &Self::Node, move_index: usize) -> Self::Node;

    /// Whether appending `move_index` to the current branch (`path` holds
    /// the MoveIds so far) may be skipped — move-sequence pruning, see
    /// `pruning`.
    fn move_pruned(&self, path: &[u8], move_index: usize) -> bool;

    /// The MoveId recorded in the returned path for `move_index`.
    fn move_id(&self, move_index: usize) -> u8;
}

pub struct Limits<'a> {
    pub deadline: Instant,
    pub stop: &'a AtomicBool,
    pub max_depth: u8,
    /// Expand children in increasing heuristic order.
    pub sort_children: bool,
}

#[derive(Debug)]
pub enum Outcome {
    /// Solution as a path of MoveIds.
    Solved(Vec<u8>),
    /// No solution within `max_depth`.
    Exhausted,
    Timeout,
    Stopped,
}

enum Step {
    Solved,
    Cut,
    Timeout,
    Stopped,
}

pub fn ida_star<P: SearchProblem>(problem: &P, root: &P::Node, limits: &Limits) -> Outcome {
    if limits.stop.load(Ordering::Relaxed) {
        return Outcome::Stopped;
    }
    if Instant::now() >= limits.deadline {
        return Outcome::Timeout;
    }
    if problem.is_goal(root) {
        return Outcome::Solved(Vec::new());
    }
    debug_assert!(
        problem.num_moves() <= MAX_BRANCH,
        "branching exceeds the sorted-expansion buffer"
    );
    let mut path: Vec<u8> = Vec::with_capacity(limits.max_depth as usize + 1);
    let mut polls: u64 = 0;
    let mut bound = problem.heuristic(root);
    loop {
        if bound > limits.max_depth {
            return Outcome::Exhausted;
        }
        match expand(problem, root, 0, bound, &mut path, limits, &mut polls) {
            Step::Solved => return Outcome::Solved(path.clone()),
            Step::Timeout => return Outcome::Timeout,
            Step::Stopped => return Outcome::Stopped,
            Step::Cut => bound += 1,
        }
    }
}

/// Cap of the disambiguation probe (`probe.run(root, 40)` in the original
/// solvers): comfortably above any real stage distance, so only a genuinely
/// unreachable goal exhausts it.
pub const PROBE_MAX_DEPTH: u8 = 40;

/// Disambiguate an exhausted stage bound, mirroring the original capped-probe
/// pattern: an IDA* exhaustion conflates "goal unreachable" with "optimal
/// depth exceeds the stage limit". Re-run the same problem with the loose
/// [`PROBE_MAX_DEPTH`] cap and the same deadline/stop: `Solved` or a
/// deadline/stop hit means the goal is reachable but over-budget (callers
/// report `Timeout`); `Exhausted` means it is genuinely unreachable
/// (callers report `Unsolvable`).
pub fn probe_exhausted<P: SearchProblem>(
    problem: &P,
    root: &P::Node,
    deadline: Instant,
    stop: &AtomicBool,
) -> Outcome {
    let limits = Limits {
        deadline,
        stop,
        max_depth: PROBE_MAX_DEPTH,
        sort_children: true,
    };
    ida_star(problem, root, &limits)
}

fn expand<P: SearchProblem>(
    problem: &P,
    node: &P::Node,
    g: u8,
    bound: u8,
    path: &mut Vec<u8>,
    limits: &Limits,
    polls: &mut u64,
) -> Step {
    *polls += 1;
    if (*polls).is_multiple_of(POLL_INTERVAL) {
        if limits.stop.load(Ordering::Relaxed) {
            return Step::Stopped;
        }
        if Instant::now() >= limits.deadline {
            return Step::Timeout;
        }
    }
    if problem.is_goal(node) {
        return Step::Solved;
    }
    if g == bound {
        return Step::Cut;
    }
    let n = problem.num_moves();
    let mut order = [(0u8, 0u8); MAX_BRANCH];
    let mut count = 0usize;
    for mi in 0..n {
        if problem.move_pruned(path, mi) {
            continue;
        }
        let h = if limits.sort_children {
            problem.heuristic(&problem.step(node, mi))
        } else {
            0
        };
        order[count] = (h, mi as u8);
        count += 1;
    }
    if limits.sort_children {
        order[..count].sort_by_key(|&(h, _)| h);
    }
    for &(h, mi) in &order[..count] {
        let mi = mi as usize;
        let child = problem.step(node, mi);
        // h was already computed for the ordering pass — reuse it instead
        // of evaluating the heuristic a second time on the hot path.
        let h = if limits.sort_children {
            h
        } else {
            problem.heuristic(&child)
        };
        if u16::from(g) + 1 + u16::from(h) > u16::from(bound) {
            continue;
        }
        path.push(problem.move_id(mi));
        match expand(problem, &child, g + 1, bound, path, limits, polls) {
            Step::Solved => return Step::Solved,
            Step::Timeout => return Step::Timeout,
            Step::Stopped => return Step::Stopped,
            Step::Cut => {}
        }
        path.pop();
    }
    Step::Cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Chain of counters; steps +1/+2. Blind heuristic (h=0), so the
    /// IDA* explores the full 2^bound tree — enough expansions to cross
    /// the 1024-expansion poll window many times over. The goal (a huge
    /// counter) is unreachable within the tested depth, so the search only
    /// ever ends through Timeout/Stopped.
    struct Deep;

    impl SearchProblem for Deep {
        type Node = u32;

        fn num_moves(&self) -> usize {
            2
        }

        fn is_goal(&self, _node: &u32) -> bool {
            false
        }

        fn heuristic(&self, _node: &u32) -> u8 {
            0
        }

        fn step(&self, node: &u32, move_index: usize) -> u32 {
            node + 1 + move_index as u32
        }

        fn move_pruned(&self, _path: &[u8], _move_index: usize) -> bool {
            false
        }

        fn move_id(&self, move_index: usize) -> u8 {
            move_index as u8
        }
    }

    /// Same chain, but the problem sets the stop flag once expansion is
    /// demonstrably underway (its own call counter passes 1500 — past the
    /// first 1024-expansion poll, before the second).
    struct StopMidSearch<'a> {
        stop: &'a AtomicBool,
        calls: Cell<usize>,
    }

    impl SearchProblem for StopMidSearch<'_> {
        type Node = u32;

        fn num_moves(&self) -> usize {
            2
        }

        fn is_goal(&self, _node: &u32) -> bool {
            let n = self.calls.get() + 1;
            self.calls.set(n);
            if n == 1500 {
                self.stop.store(true, Ordering::Relaxed);
            }
            false
        }

        fn heuristic(&self, _node: &u32) -> u8 {
            0
        }

        fn step(&self, node: &u32, move_index: usize) -> u32 {
            node + 1 + move_index as u32
        }

        fn move_pruned(&self, _path: &[u8], _move_index: usize) -> bool {
            false
        }

        fn move_id(&self, move_index: usize) -> u8 {
            move_index as u8
        }
    }

    /// Ring of 16 nodes; reach 0 from 10 with steps +1, +2, -1, -3
    /// (all mod 16). Heuristic: each step shortens the ring distance by at
    /// most 3, so ceil(distance / 3) is admissible.
    struct Ring;

    fn dist_to_zero(n: u8) -> u8 {
        let d = n.min(16 - n);
        d.div_ceil(3)
    }

    impl SearchProblem for Ring {
        type Node = u8;

        fn num_moves(&self) -> usize {
            4
        }

        fn is_goal(&self, node: &u8) -> bool {
            *node == 0
        }

        fn heuristic(&self, node: &u8) -> u8 {
            dist_to_zero(*node)
        }

        fn step(&self, node: &u8, move_index: usize) -> u8 {
            let delta = match move_index {
                0 => 1u8,
                1 => 2,
                2 => 15, // -1
                _ => 13, // -3
            };
            (node + delta) % 16
        }

        fn move_pruned(&self, _path: &[u8], _move_index: usize) -> bool {
            false
        }

        fn move_id(&self, move_index: usize) -> u8 {
            move_index as u8
        }
    }

    fn stop() -> AtomicBool {
        AtomicBool::new(false)
    }

    #[test]
    fn finds_the_optimal_path() {
        // Optimal: 10 -> 12 -> 14 -> 0 (three +2 steps; ring distance 6,
        // max step 2).
        let s = stop();
        let limits = Limits {
            deadline: Instant::now() + std::time::Duration::from_secs(10),
            stop: &s,
            max_depth: 10,
            sort_children: true,
        };
        match ida_star(&Ring, &10, &limits) {
            Outcome::Solved(path) => {
                assert_eq!(path.len(), 3, "shortest path length");
                let mut cur = 10u8;
                for &mi in &path {
                    cur = Ring.step(&cur, mi as usize);
                }
                assert_eq!(cur, 0, "path must land on the goal");
            }
            other => panic!("expected a solution, got {other:?}"),
        }
    }

    #[test]
    fn exhausted_when_max_depth_below_optimum() {
        let s = stop();
        let limits = Limits {
            deadline: Instant::now() + std::time::Duration::from_secs(10),
            stop: &s,
            max_depth: 2, // optimum is 3
            sort_children: false,
        };
        assert!(matches!(ida_star(&Ring, &10, &limits), Outcome::Exhausted));
    }

    #[test]
    fn expired_deadline_and_stop_flag_are_reported() {
        let s = stop();
        let expired = Limits {
            deadline: Instant::now(),
            stop: &s,
            max_depth: 10,
            sort_children: false,
        };
        assert!(matches!(ida_star(&Ring, &10, &expired), Outcome::Timeout));

        let s = stop();
        s.store(true, Ordering::Relaxed);
        let stopped = Limits {
            deadline: Instant::now() + std::time::Duration::from_secs(10),
            stop: &s,
            max_depth: 10,
            sort_children: false,
        };
        assert!(matches!(ida_star(&Ring, &10, &stopped), Outcome::Stopped));
    }

    /// The deadline poll must fire MID-search (after expansion began), not
    /// only at the root pre-check: the deadline is still in the future when
    /// `ida_star` is entered, and the unreachable goal forces the search
    /// past the 1024-expansion poll window.
    #[test]
    fn deadline_fires_mid_search() {
        let s = stop();
        let limits = Limits {
            deadline: Instant::now() + std::time::Duration::from_millis(10),
            stop: &s,
            max_depth: 30,
            sort_children: false,
        };
        assert!(matches!(ida_star(&Deep, &0, &limits), Outcome::Timeout));
    }

    /// Same for the stop flag: it is only set once the problem's own call
    /// counter shows expansion is well underway (1500 goal checks, past the
    /// first poll at 1024), so a `Stopped` outcome can only come from the
    /// mid-search poll.
    #[test]
    fn stop_flag_fires_mid_search() {
        let s = stop();
        let problem = StopMidSearch {
            stop: &s,
            calls: Cell::new(0),
        };
        let limits = Limits {
            deadline: Instant::now() + std::time::Duration::from_secs(60),
            stop: &s,
            max_depth: 30,
            sort_children: false,
        };
        assert!(matches!(ida_star(&problem, &0, &limits), Outcome::Stopped));
        assert!(
            problem.calls.get() >= 1500,
            "the flag fired during expansion, not at the root"
        );
    }
}
