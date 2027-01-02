//! Cubie-level cube state: permutation/orientation arrays, validation,
//! facelet conversion, and move application via derived tables.

use crate::error::InvalidStateError;
use crate::moves::Move;
use crate::tables_gen;

/// Cubie state. `cp[i]`/`ep[i]` = cubie at position i (positions and cubie
/// ids share the Kociemba ordering, see the crate docs). `co` in 0..2,
/// `eo` in 0..1, `centers[f]` = centre cubie at face position f.
///
/// Fields are crate-internal so that construction always goes through the
/// validating [`CubeState::try_new`] (raw arrays would allow out-of-range
/// cubie/orientation values); outside callers get read-only views via the
/// accessor methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CubeState {
    pub(crate) cp: [u8; 8],
    pub(crate) co: [u8; 8],
    pub(crate) ep: [u8; 12],
    pub(crate) eo: [u8; 12],
    pub(crate) centers: [u8; 6],
}

impl CubeState {
    pub const SOLVED: CubeState = CubeState {
        cp: [0, 1, 2, 3, 4, 5, 6, 7],
        co: [0; 8],
        ep: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11],
        eo: [0; 12],
        centers: [0, 1, 2, 3, 4, 5],
    };

    /// Construct and validate (numeric invariants, see `validate`).
    pub fn try_new(
        cp: [u8; 8],
        co: [u8; 8],
        ep: [u8; 12],
        eo: [u8; 12],
        centers: [u8; 6],
    ) -> Result<CubeState, InvalidStateError> {
        let s = CubeState {
            cp,
            co,
            ep,
            eo,
            centers,
        };
        s.validate()?;
        Ok(s)
    }

    /// Numeric solvability invariants: cp/ep/centres are permutations,
    /// co in 0..2, eo in 0..1, sum(co) % 3 == 0, sum(eo) % 2 == 0 and
    /// parity(cp) xor parity(ep) xor parity(centers) == 0.
    /// (Centre-frame classification is a parse-time check, see `validation`.)
    pub fn validate(&self) -> Result<(), InvalidStateError> {
        let mut seen = [false; 8];
        for &c in &self.cp {
            if usize::from(c) >= 8 || seen[c as usize] {
                return Err(InvalidStateError::DuplicateCubie { corner: true });
            }
            seen[c as usize] = true;
        }
        let mut seen = [false; 12];
        for &e in &self.ep {
            if usize::from(e) >= 12 || seen[e as usize] {
                return Err(InvalidStateError::DuplicateCubie { corner: false });
            }
            seen[e as usize] = true;
        }
        let mut seen = [false; 6];
        for &f in &self.centers {
            if usize::from(f) >= 6 || seen[f as usize] {
                return Err(InvalidStateError::DuplicateCentre);
            }
            seen[f as usize] = true;
        }
        if self.co.iter().any(|&v| v > 2) {
            return Err(InvalidStateError::InvalidOrientation { corner: true });
        }
        if self.eo.iter().any(|&v| v > 1) {
            return Err(InvalidStateError::InvalidOrientation { corner: false });
        }
        let twist: u8 = self.co.iter().sum();
        if !twist.is_multiple_of(3) {
            return Err(InvalidStateError::CornerTwist { sum: twist });
        }
        let flip: u8 = self.eo.iter().sum();
        if !flip.is_multiple_of(2) {
            return Err(InvalidStateError::EdgeFlip { sum: flip });
        }
        if perm_parity(&self.cp) ^ perm_parity(&self.ep) ^ perm_parity(&self.centers) != 0 {
            return Err(InvalidStateError::Parity);
        }
        Ok(())
    }

    pub fn is_solved(&self) -> bool {
        *self == Self::SOLVED
    }

    /// Read-only views of the cubie arrays (only those used by callers).
    pub fn co(&self) -> &[u8; 8] {
        &self.co
    }

    pub fn ep(&self) -> &[u8; 12] {
        &self.ep
    }

    pub fn eo(&self) -> &[u8; 12] {
        &self.eo
    }

    /// 54-char facelet string (faces U,R,F,D,L,B, row-major from outside).
    pub fn to_facelets(&self) -> String {
        let a = tables_gen::anchors();
        let mut out = [b'?'; 54];
        for (f, &c) in self.centers.iter().enumerate() {
            out[f * 9 + 4] = tables_gen::FACE_LETTERS[c as usize];
        }
        // Cubie colour at home-order index k goes to the position facelet
        // index (co + k) % 3 in the position's clockwise face order.
        for (p, &cubie) in self.cp.iter().enumerate() {
            for k in 0..3 {
                let dest = (self.co[p] as usize + k) % 3;
                out[a.corner_facelets[p][dest] as usize] =
                    tables_gen::FACE_LETTERS[a.corner_colours[cubie as usize][k] as usize];
            }
        }
        for (p, &cubie) in self.ep.iter().enumerate() {
            for k in 0..2 {
                let dest = (self.eo[p] as usize + k) % 2;
                out[a.edge_facelets[p][dest] as usize] =
                    tables_gen::FACE_LETTERS[a.edge_colours[cubie as usize][k] as usize];
            }
        }
        out.iter().map(|&b| b as char).collect()
    }

    /// Apply a move in place. Accepts `MoveId` or `Move` (via `Into<Move>`).
    ///
    /// Works directly on the cubie arrays through the derived tables (no
    /// facelet round-trip). Returns Err only if the result would violate the
    /// numeric invariants — possible only for states built without
    /// validation; the original silent no-op on invalid input is structurally
    /// impossible here because a `Move`/`MoveId` cannot encode a bad token.
    pub fn apply(&mut self, m: impl Into<Move>) -> Result<(), InvalidStateError> {
        let m = m.into();
        let t = &tables_gen::tables().moves[m.face as usize][m.amount as usize];
        // self <- compose(self, t), the pinned first-then-second order.
        let cp = self.cp;
        let co = self.co;
        let ep = self.ep;
        let eo = self.eo;
        let centers = self.centers;
        self.cp = std::array::from_fn(|p| cp[t.cp[p] as usize]);
        self.co = std::array::from_fn(|p| (co[t.cp[p] as usize] + t.co[p]) % 3);
        self.ep = std::array::from_fn(|p| ep[t.ep[p] as usize]);
        self.eo = std::array::from_fn(|p| (eo[t.ep[p] as usize] + t.eo[p]) % 2);
        self.centers = std::array::from_fn(|f| centers[t.centers[f] as usize]);
        self.validate()
    }

    /// Compose two states: `second`'s sticker transformation applied AFTER
    /// `first`'s — identical to the original `compose(first, second)`, so
    /// `apply(state, m) == compose(state, move_state(m))`.
    ///
    /// This order is a maintenance contract pinned by tests:
    /// `compose(after R, after U) == state after "R U"` (NOT after "U R").
    ///
    /// Cubie formula (derived from the original facelet definition):
    /// `result.cp[p] = first.cp[second.cp[p]]`,
    /// `result.co[p] = (first.co[second.cp[p]] + second.co[p]) % 3`,
    /// edges analogous, `result.centers[f] = first.centers[second.centers[f]]`.
    pub fn compose(first: &CubeState, second: &CubeState) -> Result<CubeState, InvalidStateError> {
        let out = CubeState {
            cp: std::array::from_fn(|p| first.cp[second.cp[p] as usize]),
            co: std::array::from_fn(|p| (first.co[second.cp[p] as usize] + second.co[p]) % 3),
            ep: std::array::from_fn(|p| first.ep[second.ep[p] as usize]),
            eo: std::array::from_fn(|p| (first.eo[second.ep[p] as usize] + second.eo[p]) % 2),
            centers: std::array::from_fn(|f| first.centers[second.centers[f] as usize]),
        };
        out.validate()?;
        Ok(out)
    }

    /// State whose transformation undoes `self` (self then inverse == SOLVED).
    pub fn inverse(&self) -> CubeState {
        let mut out = CubeState {
            cp: [0; 8],
            co: [0; 8],
            ep: [0; 12],
            eo: [0; 12],
            centers: [0; 6],
        };
        for i in 0..8 {
            let dest = self.cp[i] as usize;
            out.cp[dest] = i as u8;
            out.co[dest] = (3 - self.co[i]) % 3;
        }
        for i in 0..12 {
            let dest = self.ep[i] as usize;
            out.ep[dest] = i as u8;
            out.eo[dest] = self.eo[i]; // (2 - eo) % 2 == eo
        }
        for f in 0..6 {
            out.centers[self.centers[f] as usize] = f as u8;
        }
        out
    }
}

fn perm_parity(p: &[u8]) -> u8 {
    let mut inversions = 0usize;
    for i in 0..p.len() {
        for j in (i + 1)..p.len() {
            if p[i] > p[j] {
                inversions += 1;
            }
        }
    }
    (inversions % 2) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moves::{parse_moves, Amount, Face, MoveId};

    const SOLVED_STR: &str = "UUUUUUUUURRRRRRRRRFFFFFFFFFDDDDDDDDDLLLLLLLLLBBBBBBBBB";

    fn seq(s: &str) -> CubeState {
        let mut st = CubeState::SOLVED;
        for m in parse_moves(s).unwrap() {
            st.apply(m).unwrap();
        }
        st
    }

    #[test]
    fn solved_state_is_valid_and_canonical() {
        assert!(CubeState::SOLVED.validate().is_ok());
        assert!(CubeState::SOLVED.is_solved());
        assert_eq!(CubeState::SOLVED.to_facelets(), SOLVED_STR);
    }

    #[test]
    fn facelet_roundtrip_basic() {
        for scr in ["R", "R U R' U'", "F2 D' L B2", "R U' F2 D L' B U R2"] {
            let s = seq(scr);
            let parsed = crate::validation::parse_facelets(&s.to_facelets())
                .unwrap_or_else(|e| panic!("{scr}: parse failed: {e}"));
            assert_eq!(parsed, s, "roundtrip {scr}");
        }
    }

    #[test]
    fn sexy_move_matches_refsim() {
        let s = seq("R U R' U'");
        let rf = crate::refsim::apply_sequence(crate::refsim::SOLVED, &["R", "U", "R'", "U'"])
            .expect("refsim tokens are valid");
        assert_eq!(
            s.to_facelets().as_bytes(),
            &rf[..],
            "core sexy move == refsim sexy move (also pins composition order end-to-end)"
        );
        assert_ne!(s, CubeState::SOLVED);
    }

    #[test]
    fn apply_composes_via_tables() {
        assert_eq!(seq("R R R R"), CubeState::SOLVED, "R^4 == identity");
        assert_eq!(seq("U U U U"), CubeState::SOLVED, "U^4 == identity");
        let mut s = CubeState::SOLVED;
        s.apply(MoveId::new(0).unwrap()).unwrap();
        s.apply(MoveId::new(1).unwrap()).unwrap();
        assert_eq!(s, CubeState::SOLVED, "R then R' returns to solved");
    }

    #[test]
    fn compose_order_is_first_then_second() {
        let r = seq("R");
        let u = seq("U");
        assert_eq!(
            CubeState::compose(&r, &u).unwrap(),
            seq("R U"),
            "compose(first, second) applies first's permutation, then second's"
        );
        assert_ne!(
            CubeState::compose(&r, &u).unwrap(),
            seq("U R"),
            "order is not commutative: pinning first-then-second"
        );
        assert_eq!(CubeState::compose(&CubeState::SOLVED, &r).unwrap(), r);
        assert_eq!(CubeState::compose(&r, &CubeState::SOLVED).unwrap(), r);
    }

    #[test]
    fn inverse_state_undoes_sequence() {
        let s = seq("R U F");
        assert_eq!(s.inverse(), seq("F' U' R'"));
        assert_eq!(
            CubeState::compose(&s, &s.inverse()).unwrap(),
            CubeState::SOLVED
        );
    }

    #[test]
    fn try_new_rejects_invariant_violations() {
        let cp = [0u8, 1, 2, 3, 4, 5, 6, 7];
        let ep = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        let centers = [0u8, 1, 2, 3, 4, 5];
        // duplicate corner cubie
        let mut dup_cp = cp;
        dup_cp[1] = 0;
        assert!(matches!(
            CubeState::try_new(dup_cp, [0; 8], ep, [0; 12], centers),
            Err(InvalidStateError::DuplicateCubie { corner: true })
        ));
        // duplicate edge cubie
        let mut dup_ep = ep;
        dup_ep[0] = 1;
        assert!(matches!(
            CubeState::try_new(cp, [0; 8], dup_ep, [0; 12], centers),
            Err(InvalidStateError::DuplicateCubie { corner: false })
        ));
        // duplicate centre
        let mut dup_centers = centers;
        dup_centers[1] = 0;
        assert!(matches!(
            CubeState::try_new(cp, [0; 8], ep, [0; 12], dup_centers),
            Err(InvalidStateError::DuplicateCentre)
        ));
        // orientation out of range
        let mut co3 = [0u8; 8];
        co3[0] = 3;
        assert!(matches!(
            CubeState::try_new(cp, co3, ep, [0; 12], centers),
            Err(InvalidStateError::InvalidOrientation { corner: true })
        ));
        let mut eo2 = [0u8; 12];
        eo2[0] = 2;
        assert!(matches!(
            CubeState::try_new(cp, [0; 8], ep, eo2, centers),
            Err(InvalidStateError::InvalidOrientation { corner: false })
        ));
        // corner twist sum
        let mut co1 = [0u8; 8];
        co1[0] = 1;
        assert!(matches!(
            CubeState::try_new(cp, co1, ep, [0; 12], centers),
            Err(InvalidStateError::CornerTwist { sum: 1 })
        ));
        // edge flip sum
        let mut eo1 = [0u8; 12];
        eo1[0] = 1;
        assert!(matches!(
            CubeState::try_new(cp, [0; 8], ep, eo1, centers),
            Err(InvalidStateError::EdgeFlip { sum: 1 })
        ));
        // odd parity: swap two corners
        let swap_cp = [1u8, 0, 2, 3, 4, 5, 6, 7];
        assert!(matches!(
            CubeState::try_new(swap_cp, [0; 8], ep, [0; 12], centers),
            Err(InvalidStateError::Parity)
        ));
    }

    #[test]
    fn face_enum_order_matches_move_id_faces() {
        assert_eq!(Move::from(MoveId::new(0).unwrap()).face, Face::U);
        assert_eq!(Move::from(MoveId::new(3).unwrap()).face, Face::R);
        assert_eq!(Move::from(MoveId::new(15).unwrap()).face, Face::B);
        assert_eq!(Move::from(MoveId::new(1).unwrap()).amount, Amount::Counter);
    }
}
