//! Derivation of all move tables from a 3D sticker-coordinate model.
//! No permutation table is hand-copied: facelet permutations, cubie move
//! states, colour tables and the 24 whole-cube-rotation centre arrangements
//! are all derived at first use (`OnceLock`) from the 3D model.
//!
//! Axes: x -1=L +1=R, y -1=D +1=U, z -1=B +1=F; right-handed +90 rotations:
//! rx: (y,z) -> (-z,y), ry: (x,z) -> (z,-x), rz: (x,y) -> (-y,x).
//! Quarter-turn counts per base (port of the original core module): R/U/F are
//! 3 steps of +90 (i.e. -90 = clockwise viewed from that face), L/D/B/M/E
//! are +90, S is -90, x/y/z are -90.

use std::sync::OnceLock;

use crate::cube::CubeState;
use crate::moves::{Amount, Face};

pub(crate) const FACE_LETTERS: [u8; 6] = *b"URFDLB";

const SOLVED_FACELETS: [u8; 54] = *b"UUUUUUUUURRRRRRRRRFFFFFFFFFDDDDDDDDDLLLLLLLLLBBBBBBBBB";

#[derive(Clone, Copy, PartialEq, Eq)]
struct V3 {
    x: i8,
    y: i8,
    z: i8,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Sticker {
    pos: V3,
    nrm: V3,
}

/// Facelet anchor tables + cubie home colours, derived from the 3D model.
pub(crate) struct Anchors {
    pub corner_facelets: [[u8; 3]; 8],
    pub edge_facelets: [[u8; 2]; 12],
    pub corner_colours: [[u8; 3]; 8],
    pub edge_colours: [[u8; 2]; 12],
}

/// Per-move cubie states (index [face][amount]) plus rotation frames.
pub(crate) struct Tables {
    pub anchors: Anchors,
    pub moves: [[CubeState; 3]; 12],
    /// The 24 centre arrangements reachable by whole-cube rotations
    /// (closure over the x/y/z quarter-turn centre permutations).
    pub rot_frames: Vec<[u8; 6]>,
}

/// Errors while re-deriving cubie data from a facelet array (colour
/// characters are assumed pre-validated).
pub(crate) enum DeriveError {
    DuplicateCentre,
    UnknownCubie { corner: bool, position: u8 },
    DuplicateCubie { corner: bool, id: u8 },
}

fn face_of_normal(n: V3) -> u8 {
    match (n.x, n.y, n.z) {
        (0, 1, 0) => 0,
        (1, 0, 0) => 1,
        (0, 0, 1) => 2,
        (0, -1, 0) => 3,
        (-1, 0, 0) => 4,
        (0, 0, -1) => 5,
        _ => unreachable!("axis-aligned unit normal"),
    }
}

/// Facelet index -> sticker coordinate, using the same face views as the
/// original core: each face viewed from outside, row-major.
fn sticker_table() -> [Sticker; 54] {
    let mut t = [Sticker {
        pos: V3 { x: 0, y: 0, z: 0 },
        nrm: V3 { x: 0, y: 0, z: 0 },
    }; 54];
    for r in 0..3i8 {
        for c in 0..3i8 {
            let i = (r * 3 + c) as usize;
            let mut set = |face: usize, pos: V3, nrm: V3| t[face * 9 + i] = Sticker { pos, nrm };
            set(
                0,
                V3 {
                    x: c - 1,
                    y: 1,
                    z: r - 1,
                },
                V3 { x: 0, y: 1, z: 0 },
            );
            set(
                1,
                V3 {
                    x: 1,
                    y: 1 - r,
                    z: 1 - c,
                },
                V3 { x: 1, y: 0, z: 0 },
            );
            set(
                2,
                V3 {
                    x: c - 1,
                    y: 1 - r,
                    z: 1,
                },
                V3 { x: 0, y: 0, z: 1 },
            );
            set(
                3,
                V3 {
                    x: c - 1,
                    y: -1,
                    z: 1 - r,
                },
                V3 { x: 0, y: -1, z: 0 },
            );
            set(
                4,
                V3 {
                    x: -1,
                    y: 1 - r,
                    z: c - 1,
                },
                V3 { x: -1, y: 0, z: 0 },
            );
            set(
                5,
                V3 {
                    x: 1 - c,
                    y: 1 - r,
                    z: -1,
                },
                V3 { x: 0, y: 0, z: -1 },
            );
        }
    }
    t
}

fn rot(v: V3, axis: u8, turns: u8) -> V3 {
    let mut w = v;
    for _ in 0..turns {
        w = match axis {
            0 => V3 {
                x: w.x,
                y: -w.z,
                z: w.y,
            }, // +90 about +x
            1 => V3 {
                x: w.z,
                y: w.y,
                z: -w.x,
            }, // +90 about +y
            _ => V3 {
                x: -w.y,
                y: w.x,
                z: w.z,
            }, // +90 about +z
        };
    }
    w
}

/// Facelet permutation of one base move: perm[new] = old.
fn base_permutation(base: u8) -> [u8; 54] {
    let t = sticker_table();
    let mut perm: [u8; 54] = std::array::from_fn(|i| i as u8);
    let (axis, turns, in_layer): (u8, u8, fn(V3) -> bool) = match base {
        b'R' => (0, 3, |p| p.x == 1),
        b'L' => (0, 1, |p| p.x == -1),
        b'U' => (1, 3, |p| p.y == 1),
        b'D' => (1, 1, |p| p.y == -1),
        b'F' => (2, 3, |p| p.z == 1),
        b'B' => (2, 1, |p| p.z == -1),
        b'M' => (0, 1, |p| p.x == 0),
        b'E' => (1, 1, |p| p.y == 0),
        b'S' => (2, 3, |p| p.z == 0),
        b'x' => (0, 3, |_| true),
        b'y' => (1, 3, |_| true),
        b'z' => (2, 3, |_| true),
        _ => unreachable!("invalid base move"),
    };
    for (i, s) in t.iter().enumerate() {
        if !in_layer(s.pos) {
            continue;
        }
        let np = rot(s.pos, axis, turns);
        let nn = rot(s.nrm, axis, turns);
        let j = t
            .iter()
            .position(|st| st.pos == np && st.nrm == nn)
            .unwrap_or_else(|| unreachable!("rotated sticker stays on the cube"));
        perm[j] = i as u8;
    }
    perm
}

/// Facelet permutation of a full token (base + 1/2/3 applications).
fn token_perm(token: &str) -> [u8; 54] {
    let bytes = token.as_bytes();
    let base = base_permutation(bytes[0]);
    let times = match bytes.get(1) {
        None => 1,
        Some(b'\'') => 3,
        Some(b'2') => 2,
        _ => unreachable!("validated token suffix"),
    };
    let mut result = base;
    for _ in 1..times {
        let prev = result;
        result = std::array::from_fn(|i| prev[base[i] as usize]);
    }
    result
}

fn build_anchors() -> Anchors {
    let t = sticker_table();

    // Cubie position coordinates in cp/ep order: U layer first (clockwise
    // from above starting at R), then D layer, then the middle edges
    // (clockwise starting at FR).
    let mut corner_pos = [V3 { x: 0, y: 0, z: 0 }; 8];
    let mut i = 0;
    for y in [1i8, -1] {
        for (x, z) in [(1i8, 1i8), (-1, 1), (-1, -1), (1, -1)] {
            corner_pos[i] = V3 { x, y, z };
            i += 1;
        }
    }
    let mut edge_pos = [V3 { x: 0, y: 0, z: 0 }; 12];
    let mut i = 0;
    for y in [1i8, -1] {
        for (x, z) in [(1i8, 0i8), (0, 1), (-1, 0), (0, -1)] {
            edge_pos[i] = V3 { x, y, z };
            i += 1;
        }
    }
    for (x, z) in [(1i8, 1i8), (-1, 1), (-1, -1), (1, -1)] {
        edge_pos[i] = V3 { x, y: 0, z };
        i += 1;
    }

    let mut corner_facelets = [[0u8; 3]; 8];
    let mut corner_colours = [[0u8; 3]; 8];
    for (p, pos) in corner_pos.iter().enumerate() {
        let mut stickers = [0usize; 3];
        let mut n = 0;
        for (si, s) in t.iter().enumerate() {
            if s.pos == *pos {
                stickers[n] = si;
                n += 1;
            }
        }
        debug_assert_eq!(n, 3, "every corner position has 3 stickers");
        let primary = stickers
            .iter()
            .copied()
            .find(|&si| t[si].nrm.y != 0)
            .unwrap_or_else(|| unreachable!("corner has a U/D sticker"));
        let sides: Vec<usize> = stickers
            .iter()
            .copied()
            .filter(|&si| si != primary)
            .collect();
        // Side-face clockwise cycle viewed from outside the primary face:
        // from above (U): R->F->L->B; from below (D): F->R->B->L.
        let cycle: [u8; 4] = if t[primary].nrm.y == 1 {
            [1, 2, 4, 5]
        } else {
            [2, 1, 5, 4]
        };
        let ia = cycle
            .iter()
            .position(|&f| f == face_of_normal(t[sides[0]].nrm))
            .unwrap_or_else(|| unreachable!("side face in cycle"));
        let ib = cycle
            .iter()
            .position(|&f| f == face_of_normal(t[sides[1]].nrm))
            .unwrap_or_else(|| unreachable!("side face in cycle"));
        let (first, second) = if ib == (ia + 1) % 4 {
            (sides[0], sides[1])
        } else {
            (sides[1], sides[0])
        };
        corner_facelets[p] = [primary as u8, first as u8, second as u8];
        corner_colours[p] = [
            face_of_normal(t[primary].nrm),
            face_of_normal(t[first].nrm),
            face_of_normal(t[second].nrm),
        ];
    }

    let mut edge_facelets = [[0u8; 2]; 12];
    let mut edge_colours = [[0u8; 2]; 12];
    for (p, pos) in edge_pos.iter().enumerate() {
        let mut stickers = [0usize; 2];
        let mut n = 0;
        for (si, s) in t.iter().enumerate() {
            if s.pos == *pos {
                // No `n < 2` guard: a third match is a 3D-model bug and must
                // be loud (the assert below would otherwise never fire).
                debug_assert!(n < 2, "edge position {p} has more than 2 stickers");
                stickers[n] = si;
                n += 1;
            }
        }
        debug_assert_eq!(n, 2, "every edge position has 2 stickers");
        let (a, b) = (stickers[0], stickers[1]);
        // Primary facelet: U/D beats F/B beats R/L.
        let pri = if t[a].nrm.y != 0 || t[b].nrm.y != 0 {
            if t[a].nrm.y != 0 {
                a
            } else {
                b
            }
        } else if t[a].nrm.z != 0 {
            a
        } else {
            b
        };
        let oth = if pri == a { b } else { a };
        edge_facelets[p] = [pri as u8, oth as u8];
        edge_colours[p] = [face_of_normal(t[pri].nrm), face_of_normal(t[oth].nrm)];
    }

    Anchors {
        corner_facelets,
        edge_facelets,
        corner_colours,
        edge_colours,
    }
}

/// Re-derive cubie data from a facelet array using the given anchors.
fn derive_state_with(a: &Anchors, f: &[u8; 54]) -> Result<CubeState, DeriveError> {
    let char_face = |c: u8| match c {
        b'U' => 0,
        b'R' => 1,
        b'F' => 2,
        b'D' => 3,
        b'L' => 4,
        b'B' => 5,
        _ => unreachable!("validated face letter"),
    };
    let mut st = CubeState {
        cp: [0; 8],
        co: [0; 8],
        ep: [0; 12],
        eo: [0; 12],
        centers: [0; 6],
    };

    let mut seen_centre = [false; 6];
    for fi in 0..6 {
        let c = char_face(f[fi * 9 + 4]);
        if seen_centre[c as usize] {
            return Err(DeriveError::DuplicateCentre);
        }
        seen_centre[c as usize] = true;
        st.centers[fi] = c;
    }

    let mut seen_corner = [false; 8];
    for p in 0..8 {
        let mut cols = [0u8; 3];
        for (k, slot) in a.corner_facelets[p].iter().enumerate() {
            cols[k] = char_face(f[*slot as usize]);
        }
        let mut sorted = cols;
        sorted.sort_unstable();
        let mut cubie = None;
        for (c, home) in a.corner_colours.iter().enumerate() {
            let mut hs = *home;
            hs.sort_unstable();
            if hs == sorted {
                cubie = Some(c as u8);
                break;
            }
        }
        let Some(cubie) = cubie else {
            return Err(DeriveError::UnknownCubie {
                corner: true,
                position: p as u8,
            });
        };
        if seen_corner[cubie as usize] {
            return Err(DeriveError::DuplicateCubie {
                corner: true,
                id: cubie,
            });
        }
        seen_corner[cubie as usize] = true;
        st.cp[p] = cubie;
        // co = index within the clockwise triple of the primary colour
        // (last match, exactly as the original core).
        let primary = a.corner_colours[cubie as usize][0];
        let mut co = 0u8;
        for (k, &col) in cols.iter().enumerate() {
            if col == primary {
                co = k as u8;
            }
        }
        st.co[p] = co;
    }

    let mut seen_edge = [false; 12];
    for p in 0..12 {
        let cols = [
            char_face(f[a.edge_facelets[p][0] as usize]),
            char_face(f[a.edge_facelets[p][1] as usize]),
        ];
        let mut sorted = cols;
        sorted.sort_unstable();
        let mut cubie = None;
        for (c, home) in a.edge_colours.iter().enumerate() {
            let mut hs = *home;
            hs.sort_unstable();
            if hs == sorted {
                cubie = Some(c as u8);
                break;
            }
        }
        let Some(cubie) = cubie else {
            return Err(DeriveError::UnknownCubie {
                corner: false,
                position: p as u8,
            });
        };
        if seen_edge[cubie as usize] {
            return Err(DeriveError::DuplicateCubie {
                corner: false,
                id: cubie,
            });
        }
        seen_edge[cubie as usize] = true;
        st.ep[p] = cubie;
        // eo = 0 iff the primary colour sits on the primary facelet.
        let primary = a.edge_colours[cubie as usize][0];
        st.eo[p] = if cols[0] == primary { 0 } else { 1 };
    }

    Ok(st)
}

pub(crate) fn derive_state(f: &[u8; 54]) -> Result<CubeState, DeriveError> {
    derive_state_with(&tables().anchors, f)
}

fn face_char(f: Face) -> u8 {
    match f {
        Face::U => b'U',
        Face::R => b'R',
        Face::F => b'F',
        Face::D => b'D',
        Face::L => b'L',
        Face::B => b'B',
        Face::M => b'M',
        Face::E => b'E',
        Face::S => b'S',
        Face::X => b'x',
        Face::Y => b'y',
        Face::Z => b'z',
    }
}

fn amount_suffix(a: Amount) -> &'static str {
    match a {
        Amount::Clockwise => "",
        Amount::Counter => "'",
        Amount::Double => "2",
    }
}

impl Tables {
    fn build() -> Tables {
        let anchors = build_anchors();
        let mut moves = [[CubeState::SOLVED; 3]; 12];
        for (bi, face) in [
            Face::U,
            Face::R,
            Face::F,
            Face::D,
            Face::L,
            Face::B,
            Face::M,
            Face::E,
            Face::S,
            Face::X,
            Face::Y,
            Face::Z,
        ]
        .into_iter()
        .enumerate()
        {
            for (ai, amount) in [Amount::Clockwise, Amount::Counter, Amount::Double]
                .into_iter()
                .enumerate()
            {
                let token = format!("{}{}", face_char(face) as char, amount_suffix(amount));
                let perm = token_perm(&token);
                let mut after = [0u8; 54];
                for (i, &src) in perm.iter().enumerate() {
                    after[i] = SOLVED_FACELETS[src as usize];
                }
                let st = match derive_state_with(&anchors, &after) {
                    Ok(s) => s,
                    Err(_) => {
                        unreachable!("move states derive from valid facelets by construction")
                    }
                };
                moves[bi][ai] = st;
            }
        }

        // The 24 whole-cube-rotation centre arrangements: closure over the
        // x/y/z quarter-turn centre permutations (no hand tables).
        let px = moves[Face::X as usize][0].centers;
        let py = moves[Face::Y as usize][0].centers;
        let pz = moves[Face::Z as usize][0].centers;
        let mut frames: Vec<[u8; 6]> = vec![[0, 1, 2, 3, 4, 5]];
        let mut qi = 0;
        while qi < frames.len() {
            let cur = frames[qi];
            qi += 1;
            for pm in [px, py, pz] {
                // Applying a move to an arrangement: new[f] = cur[pm[f]]
                // (compose order: arrangement first, move second).
                let next = std::array::from_fn(|f| cur[pm[f] as usize]);
                if !frames.contains(&next) {
                    frames.push(next);
                }
            }
        }

        Tables {
            anchors,
            moves,
            rot_frames: frames,
        }
    }
}

pub(crate) fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(Tables::build)
}

pub(crate) fn anchors() -> &'static Anchors {
    &tables().anchors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_closure_has_24_arrangements() {
        assert_eq!(
            tables().rot_frames.len(),
            24,
            "x/y/z quarter turns close over the 24 cube rotations"
        );
    }

    #[test]
    fn all_move_states_are_numerically_valid() {
        let t = tables();
        for face in [
            Face::U,
            Face::R,
            Face::F,
            Face::D,
            Face::L,
            Face::B,
            Face::M,
            Face::E,
            Face::S,
            Face::X,
            Face::Y,
            Face::Z,
        ] {
            for amount in [Amount::Clockwise, Amount::Counter, Amount::Double] {
                let st = t.moves[face as usize][amount as usize];
                assert!(
                    st.validate().is_ok(),
                    "{face:?}{amount:?} state must satisfy the numeric invariants"
                );
            }
        }
    }

    #[test]
    fn anchors_match_cubie_colours() {
        let a = &tables().anchors;
        // Spot-check derived anchors against the original header constants:
        assert_eq!(a.corner_facelets[0], [8, 9, 20], "URF = U9,R1,F3");
        assert_eq!(a.corner_facelets[3], [2, 45, 11], "UBR = U3,B1,R3");
        assert_eq!(a.edge_facelets[8], [23, 12], "FR = F6,R4");
        assert_eq!(a.corner_colours[0], [0, 1, 2], "URF cubie colours U,R,F");
        assert_eq!(a.edge_colours[10], [5, 4], "BL cubie colours B,L");
    }
}
