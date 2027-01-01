//! Move-sequence pruning for the 18-move id space (`id = face*3 + amount`,
//! faces U,R,F,D,L,B = 0..6) — shared by both solver phases.
//!
//! Two rules:
//! 1. two consecutive moves on the same face merge into a single move
//!    (`U U'` is the identity, `U U2` = `U'`, ...), so a canonical
//!    solution never contains them;
//! 2. moves on opposite faces (U/D, R/L, F/B — base ids 0/3, 1/4, 2/5)
//!    commute, so `X Y X == Y X2`; the rewrite replaces a 3-move window by
//!    the 2-move form with the LOWER-id face first. A window `X Y X` where
//!    `Y` has the lower id is therefore non-canonical and pruned
//!    (`D U D` -> `U D2`); the window with the higher id first (`U D U`)
//!    is the canonical spelling and is kept.
//!
//! Completeness: both rewrites strictly shorten the sequence (a merge
//! drops one move; `X Y X` -> `Y X2` drops one move), so repeatedly
//! canonicalizing any solution terminates at a sequence no window can
//! trigger a rule on — i.e. a path the pruner never rejects — while
//! representing the SAME cube transformation. IDA* therefore loses no
//! solutions: behind every pruned branch lies an equivalent unpruned path.

/// Face base id of a move id (0..6 = U,R,F,D,L,B).
fn face(m: u8) -> u8 {
    m / 3
}

/// Base id of the opposite face (U<->D, R<->L, F<->B).
fn opposite(f: u8) -> u8 {
    (f + 3) % 6
}

/// Whether appending move `m` (a `MoveId`) to `path` (the MoveIds of the
/// current branch) would create a non-canonical window (see module docs).
///
/// Face ids come from `m / 3`, so roux's internal pseudo-ids 18..20 (M)
/// land on face 6, whose "opposite" (face 3 = D) is a REAL face the rule
/// would pair it with. M and D do not commute, so mixing them in one path
/// would make the rewrite LOSSY — no current stage mixes them, and the
/// staged solvers only ever pass face-move ids 0..17 (see
/// `staged::prunes_append_pair`). Any future stage combining M with D must
/// gate this rule, not extend it.
pub fn prunes_append(path: &[u8], m: u8) -> bool {
    let Some(&prev) = path.last() else {
        return false;
    };
    if face(m) == face(prev) {
        return true; // rule 1: mergeable same-face pair
    }
    if path.len() >= 2 {
        let prev2 = path[path.len() - 2];
        // Rule 2: window (prev2, prev, m) = (X, Y, X) on opposite faces
        // with the lower-id face second — non-canonical spelling of Y X2.
        face(m) == face(prev2) && opposite(face(m)) == face(prev) && face(prev) < face(m)
    } else {
        false
    }
}

/// Whether the whole id sequence contains a non-canonical window.
pub fn is_pruned(seq: &[u8]) -> bool {
    (1..seq.len()).any(|i| prunes_append(&seq[..i], seq[i]))
}

#[cfg(test)]
mod tests {
    use super::*;

    // MoveIds: id = face*3 + amount (0 = cw, 1 = ccw, 2 = double).
    const U: u8 = 0;
    const U2: u8 = 2;
    const R: u8 = 3;
    const R2: u8 = 5;
    const F: u8 = 6;
    const F2: u8 = 8;
    const D: u8 = 9;
    const D2: u8 = 11;
    const L: u8 = 12;
    const L2: u8 = 14;
    const B: u8 = 15;

    #[test]
    fn consecutive_same_face_is_pruned() {
        assert!(is_pruned(&[U, U]));
        assert!(is_pruned(&[U, U2]));
        assert!(is_pruned(&[R2, R]));
        assert!(is_pruned(&[L, L2, F]), "same-face pair at the front");
        assert!(!is_pruned(&[U, R]));
    }

    #[test]
    fn opposite_face_low_id_first_is_canonical() {
        // U(0) before D(3): the U-first windows are canonical and kept.
        assert!(!is_pruned(&[U, D, U]));
        assert!(!is_pruned(&[U2, D, U]));
        // D-first windows rewrite to U D2 and are pruned.
        assert!(is_pruned(&[D, U, D]));
        assert!(is_pruned(&[D2, U, D]));
        assert!(is_pruned(&[D, U2, D]));
        // R/L pair: R(1) < L(4).
        assert!(!is_pruned(&[R, L, R]));
        assert!(is_pruned(&[L, R, L]));
        // F/B pair: F(2) < B(5).
        assert!(!is_pruned(&[F, B, F]));
        assert!(is_pruned(&[B, F, B]));
    }

    #[test]
    fn non_opposite_windows_are_kept() {
        assert!(!is_pruned(&[U, R, U]));
        assert!(!is_pruned(&[R, U, R2, L2]));
        assert!(!is_pruned(&[F, R, F]));
        assert!(!is_pruned(&[F2, R2, F2]));
        assert!(!is_pruned(&[L, B, L2]));
    }

    #[test]
    fn incremental_append_agrees_with_full_scan() {
        // Rules only look at the last two moves, so a branch is pruned
        // exactly when the offending window's last move is appended.
        let seq = [R, U, R2, L2, D, U, D];
        let mut path: Vec<u8> = Vec::new();
        for (i, &m) in seq.iter().enumerate() {
            let pruned = prunes_append(&path, m);
            let mut with = path.clone();
            with.push(m);
            assert_eq!(pruned, is_pruned(&with), "step {i}");
            if pruned {
                break;
            }
            path.push(m);
        }
        assert!(is_pruned(&seq), "the D U D tail must be caught");
    }
}
