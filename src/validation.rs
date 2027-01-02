//! Facelet-string parsing with full validation, including centre-frame
//! classification (identity frame required; whole-cube rotations and
//! unreachable centre arrangements are rejected with a typed error —
//! the original core silently accepted them).

use crate::cube::CubeState;
use crate::error::{FaceletError, FrameKind, InvalidStateError, ParseFaceletsError};
use crate::tables_gen;

/// Parse a 54-character facelet string (faces U,R,F,D,L,B, 9 each,
/// row-major viewed from outside each face) into a validated cubie state.
///
/// Checks, in order: length, character set, 9-per-colour, centre uniqueness,
/// cubie identification (unknown/duplicate), numeric invariants
/// (twist/flip/parity) and finally the centre frame: only the identity
/// frame is accepted; one of the 24 whole-cube-rotation centre arrangements
/// yields [`InvalidStateError::Frame`]`(`[`FrameKind::Rotated`]`)`, any
/// other numerically valid arrangement yields [`FrameKind::Unreachable`].
pub fn parse_facelets(facelets: &str) -> Result<CubeState, FaceletError> {
    let b = facelets.as_bytes();
    if b.len() != 54 {
        return Err(FaceletError::Parse(ParseFaceletsError::WrongLength {
            got: b.len(),
        }));
    }
    let mut counts = [0usize; 6];
    for &c in b {
        let Some(f) = char_face(c) else {
            return Err(FaceletError::Parse(ParseFaceletsError::BadChar {
                c: c as char,
            }));
        };
        counts[f as usize] += 1;
    }
    for (f, &n) in counts.iter().enumerate() {
        if n != 9 {
            return Err(FaceletError::Parse(ParseFaceletsError::ColourCount {
                c: tables_gen::FACE_LETTERS[f] as char,
                got: n,
            }));
        }
    }
    let mut arr = [0u8; 54];
    arr.copy_from_slice(b);
    let state = tables_gen::derive_state(&arr).map_err(|e| {
        FaceletError::Parse(match e {
            tables_gen::DeriveError::DuplicateCentre => ParseFaceletsError::BadCentres,
            tables_gen::DeriveError::UnknownCubie { corner, position } => {
                ParseFaceletsError::UnknownCubie { corner, position }
            }
            tables_gen::DeriveError::DuplicateCubie { corner, id } => {
                ParseFaceletsError::DuplicateCubie { corner, id }
            }
        })
    })?;
    state.validate().map_err(FaceletError::State)?;
    match frame_kind(&state.centers) {
        None => Ok(state),
        Some(kind) => Err(FaceletError::State(InvalidStateError::Frame(kind))),
    }
}

/// None for the identity frame; Some(kind) for rejected frames.
fn frame_kind(centers: &[u8; 6]) -> Option<FrameKind> {
    if *centers == CubeState::SOLVED.centers {
        return None;
    }
    if tables_gen::tables().rot_frames.contains(centers) {
        Some(FrameKind::Rotated)
    } else {
        Some(FrameKind::Unreachable)
    }
}

fn char_face(c: u8) -> Option<u8> {
    match c {
        b'U' => Some(0),
        b'R' => Some(1),
        b'F' => Some(2),
        b'D' => Some(3),
        b'L' => Some(4),
        b'B' => Some(5),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::moves::parse_moves;

    const SOLVED_STR: &str = "UUUUUUUUURRRRRRRRRFFFFFFFFFDDDDDDDDDLLLLLLLLLBBBBBBBBB";

    fn seq(s: &str) -> CubeState {
        let mut st = CubeState::SOLVED;
        for m in parse_moves(s).unwrap() {
            st.apply(m).unwrap();
        }
        st
    }

    #[test]
    fn parses_solved() {
        assert_eq!(parse_facelets(SOLVED_STR).unwrap(), CubeState::SOLVED);
    }

    #[test]
    fn rejects_wrong_length() {
        assert!(matches!(
            parse_facelets(""),
            Err(FaceletError::Parse(ParseFaceletsError::WrongLength {
                got: 0
            }))
        ));
        assert!(matches!(
            parse_facelets("UUU"),
            Err(FaceletError::Parse(ParseFaceletsError::WrongLength {
                got: 3
            }))
        ));
    }

    #[test]
    fn rejects_unknown_char() {
        let mut s = SOLVED_STR.as_bytes().to_vec();
        s[0] = b'X';
        let s = String::from_utf8(s).unwrap();
        assert!(matches!(
            parse_facelets(&s),
            Err(FaceletError::Parse(ParseFaceletsError::BadChar { c: 'X' }))
        ));
    }

    #[test]
    fn rejects_bad_colour_count() {
        let mut s = SOLVED_STR.as_bytes().to_vec();
        s[9] = b'U'; // one R becomes U: U=10, R=8
        let s = String::from_utf8(s).unwrap();
        assert!(matches!(
            parse_facelets(&s),
            Err(FaceletError::Parse(ParseFaceletsError::ColourCount {
                c: 'U',
                got: 10
            }))
        ));
    }

    #[test]
    fn rejects_duplicate_centres() {
        let mut s = SOLVED_STR.as_bytes().to_vec();
        s[4] = b'R'; // U centre shows R
        s[13] = b'R'; // R centre shows R too -> duplicate centre colour
        s[9] = b'U'; // rebalance: colour counts stay 9 each
        let s = String::from_utf8(s).unwrap();
        assert!(matches!(
            parse_facelets(&s),
            Err(FaceletError::Parse(ParseFaceletsError::BadCentres))
        ));
    }

    #[test]
    fn rejects_rotated_frame() {
        for scr in ["x", "M E S", "y2 z"] {
            let f = seq(scr).to_facelets();
            assert!(
                matches!(
                    parse_facelets(&f),
                    Err(FaceletError::State(InvalidStateError::Frame(
                        FrameKind::Rotated
                    )))
                ),
                "scramble {scr} must be rejected as a rotated frame"
            );
        }
    }

    #[test]
    fn rejects_unreachable_frame() {
        let mut s = SOLVED_STR.as_bytes().to_vec();
        // centres 3-cycle U<-R<-F<-U: even permutation, non-rotation
        // arrangement, passes all numeric checks.
        s[4] = b'R';
        s[13] = b'F';
        s[22] = b'U';
        let s = String::from_utf8(s).unwrap();
        assert!(matches!(
            parse_facelets(&s),
            Err(FaceletError::State(InvalidStateError::Frame(
                FrameKind::Unreachable
            )))
        ));
    }

    #[test]
    fn accepts_identity_frame_scrambles() {
        for scr in [
            "R",
            "R U R' U'",
            "F2 D' L B2",
            "R U' F2 D L' B U R2",
            "R2 U2 F2 D2 L2 B2",
        ] {
            let s = seq(scr);
            let f = s.to_facelets();
            assert_eq!(parse_facelets(&f).unwrap(), s, "scramble {scr}");
        }
    }
}
