//! Move notation: `Move` (face + amount, all 36 accepted tokens), the
//! `MoveId` newtype for the 18 face moves, parsing and canonical formatting.

use std::fmt;

use crate::error::ParseMoveError;

/// Move face (or slice / whole-cube rotation base).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Face {
    U,
    R,
    F,
    D,
    L,
    B,
    M,
    E,
    S,
    X,
    Y,
    Z,
}

impl Face {
    pub fn from_char(c: u8) -> Option<Face> {
        Some(match c {
            b'U' => Face::U,
            b'R' => Face::R,
            b'F' => Face::F,
            b'D' => Face::D,
            b'L' => Face::L,
            b'B' => Face::B,
            b'M' => Face::M,
            b'E' => Face::E,
            b'S' => Face::S,
            b'x' => Face::X,
            b'y' => Face::Y,
            b'z' => Face::Z,
            _ => return None,
        })
    }

    pub fn to_char(self) -> char {
        match self {
            Face::U => 'U',
            Face::R => 'R',
            Face::F => 'F',
            Face::D => 'D',
            Face::L => 'L',
            Face::B => 'B',
            Face::M => 'M',
            Face::E => 'E',
            Face::S => 'S',
            Face::X => 'x',
            Face::Y => 'y',
            Face::Z => 'z',
        }
    }
}

/// Turn amount: no suffix (clockwise), `'` (counter-clockwise) or `2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Amount {
    Clockwise,
    Counter,
    Double,
}

impl Amount {
    fn from_suffix(b: u8) -> Option<Amount> {
        Some(match b {
            b'\'' => Amount::Counter,
            b'2' => Amount::Double,
            _ => return None,
        })
    }

    fn suffix(self) -> &'static str {
        match self {
            Amount::Clockwise => "",
            Amount::Counter => "'",
            Amount::Double => "2",
        }
    }
}

/// One move token: base + amount. Face moves (U/R/F/D/L/B) map to a
/// `MoveId`; M/E/S/x/y/z live outside that id space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Move {
    pub face: Face,
    pub amount: Amount,
}

impl Move {
    /// Parse a single token ("R", "U'", "M2", "x'", ...). Whitespace is not
    /// accepted here; use `parse_moves` for sequences.
    pub fn parse_token(token: &str) -> Result<Move, ParseMoveError> {
        let bad = || ParseMoveError {
            token: token.to_string(),
        };
        let bytes = token.as_bytes();
        let Some(&face_char) = bytes.first() else {
            return Err(bad());
        };
        let face = Face::from_char(face_char).ok_or_else(bad)?;
        let amount = match bytes.len() {
            1 => Amount::Clockwise,
            2 => Amount::from_suffix(bytes[1]).ok_or_else(bad)?,
            _ => return Err(bad()),
        };
        Ok(Move { face, amount })
    }

    /// Inverse move (R' -> R, R2 -> R2, M -> M', ...).
    pub fn inverse(self) -> Move {
        Move {
            face: self.face,
            amount: match self.amount {
                Amount::Clockwise => Amount::Counter,
                Amount::Counter => Amount::Clockwise,
                Amount::Double => Amount::Double,
            },
        }
    }
}

impl From<MoveId> for Move {
    fn from(id: MoveId) -> Move {
        Move {
            face: id.face(),
            amount: id.amount(),
        }
    }
}

impl fmt::Display for Move {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.face.to_char(), self.amount.suffix())
    }
}

/// Id of one of the 18 face moves: id = face*3 + amount with faces
/// U,R,F,D,L,B = 0..6 and amounts Clockwise/Counter/Double = 0/1/2, i.e.
/// 0..18 = U, U', U2, R, R', R2, F, F', F2, D, D', D2, L, L', L2, B, B', B2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MoveId(u8);

const FACE_IDS: [Face; 6] = [Face::U, Face::R, Face::F, Face::D, Face::L, Face::B];

impl MoveId {
    pub const COUNT: u8 = 18;

    /// Valid ids are 0..18.
    pub fn new(id: u8) -> Option<MoveId> {
        (id < Self::COUNT).then_some(MoveId(id))
    }

    pub fn face(self) -> Face {
        FACE_IDS[(self.0 / 3) as usize]
    }

    pub fn amount(self) -> Amount {
        match self.0 % 3 {
            0 => Amount::Clockwise,
            1 => Amount::Counter,
            _ => Amount::Double,
        }
    }

    pub fn inverse(self) -> MoveId {
        MoveId(
            (self.0 / 3) * 3
                + match self.0 % 3 {
                    0 => 1,
                    1 => 0,
                    _ => 2,
                },
        )
    }
}

impl fmt::Display for MoveId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Move::from(*self).fmt(f)
    }
}

/// Parse a whitespace-separated move sequence.
pub fn parse_moves(text: &str) -> Result<Vec<Move>, ParseMoveError> {
    text.split_whitespace().map(Move::parse_token).collect()
}

/// Canonical formatting: tokens joined by single spaces.
pub fn format_moves(moves: &[Move]) -> String {
    moves
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The 18 face moves in id order.
pub fn all_face_moves() -> [MoveId; 18] {
    std::array::from_fn(|i| MoveId(i as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_accepted_tokens() {
        let parsed = parse_moves("R U R' U2 M E S x y z").unwrap();
        assert_eq!(parsed.len(), 10, "10 tokens accepted");
        assert_eq!(
            format_moves(&parsed),
            "R U R' U2 M E S x y z",
            "canonical roundtrip"
        );
        assert!(
            parse_moves("").unwrap().is_empty(),
            "empty input -> zero moves"
        );
        assert_eq!(format_moves(&[]), "", "empty formatting");
    }

    #[test]
    fn rejects_bad_tokens() {
        for bad in ["R3", "u", "Uw", "U-1", "RR", "Q", "2U", "'2"] {
            assert!(
                matches!(parse_moves(bad), Err(ParseMoveError { .. })),
                "reject '{bad}'"
            );
        }
        assert!(Move::parse_token("").is_err(), "reject the empty token");
        match Move::parse_token("R3") {
            Err(e) => assert_eq!(e.token, "R3"),
            Ok(_) => panic!("R3 must not parse"),
        }
    }

    #[test]
    fn move_ids_and_inverses() {
        assert_eq!(all_face_moves().len(), 18);
        assert_eq!(
            format_moves(&all_face_moves().map(Move::from)),
            "U U' U2 R R' R2 F F' F2 D D' D2 L L' L2 B B' B2",
            "id order U..B with ', 2 suffixes"
        );
        assert_eq!(MoveId::new(0).unwrap().inverse(), MoveId::new(1).unwrap());
        assert_eq!(MoveId::new(1).unwrap().inverse(), MoveId::new(0).unwrap());
        assert_eq!(
            MoveId::new(2).unwrap().inverse(),
            MoveId::new(2).unwrap(),
            "X2 is its own inverse"
        );
        assert_eq!(
            MoveId::new(16).unwrap().inverse(),
            MoveId::new(15).unwrap(),
            "B' -> B"
        );
        assert_eq!(
            MoveId::new(17).unwrap().inverse(),
            MoveId::new(17).unwrap(),
            "B2 is its own inverse"
        );
        assert!(MoveId::new(18).is_none(), "only 18 ids exist");
        for id in all_face_moves() {
            let m = Move::from(id);
            assert_eq!(format_moves(&[m]), id.to_string(), "Display agreement {id}");
            assert_eq!(
                m.inverse(),
                Move::from(id.inverse()),
                "inverse agreement {id}"
            );
        }
    }
}
