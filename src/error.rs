//! Typed error types (hand-written `Display`/`Error` impls; the crate is
//! std-only and takes no dependencies).

use std::fmt;

/// A move token that is not part of the accepted notation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseMoveError {
    pub token: String,
}

impl fmt::Display for ParseMoveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid move token '{}'", self.token)
    }
}

impl std::error::Error for ParseMoveError {}

/// Facelet-string shape errors: length, characters, colour counts, centre
/// duplicates and cubie identification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseFaceletsError {
    WrongLength { got: usize },
    BadChar { c: char },
    BadCentres,
    ColourCount { c: char, got: usize },
    UnknownCubie { corner: bool, position: u8 },
    DuplicateCubie { corner: bool, id: u8 },
}

impl fmt::Display for ParseFaceletsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseFaceletsError::WrongLength { got } => {
                write!(f, "facelet string length {got} != 54")
            }
            ParseFaceletsError::BadChar { c } => write!(f, "invalid facelet character '{c}'"),
            ParseFaceletsError::BadCentres => write!(f, "duplicate centre colour"),
            ParseFaceletsError::ColourCount { c, got } => {
                write!(f, "colour '{c}' count {got} != 9")
            }
            ParseFaceletsError::UnknownCubie { corner, position } => write!(
                f,
                "no {} cubie matches colours at position {position}",
                if *corner { "corner" } else { "edge" }
            ),
            ParseFaceletsError::DuplicateCubie { corner, id } => write!(
                f,
                "duplicate {} cubie {id}",
                if *corner { "corner" } else { "edge" }
            ),
        }
    }
}

impl std::error::Error for ParseFaceletsError {}

/// Kind of a rejected centre frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// One of the 24 whole-cube-rotation centre arrangements (non-identity).
    Rotated,
    /// Numerically valid but physically unreachable centre arrangement.
    Unreachable,
}

impl fmt::Display for FrameKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameKind::Rotated => f.write_str("whole-cube-rotated"),
            FrameKind::Unreachable => f.write_str("unreachable"),
        }
    }
}

/// Violations of the numeric state invariants or the centre-frame policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidStateError {
    /// `cp`/`ep` is not a bijection (`corner` selects which array).
    DuplicateCubie { corner: bool },
    /// `centers` is not a permutation.
    DuplicateCentre,
    /// A `co` value > 2 or an `eo` value > 1.
    InvalidOrientation { corner: bool },
    /// Sum of `co` is not divisible by 3.
    CornerTwist { sum: u8 },
    /// Sum of `eo` is not divisible by 2.
    EdgeFlip { sum: u8 },
    /// Total permutation parity (corners xor edges xor centres) is odd.
    Parity,
    /// Non-identity centre frame (parse-time policy, see `validation`).
    Frame(FrameKind),
}

impl fmt::Display for InvalidStateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InvalidStateError::DuplicateCubie { corner } => write!(
                f,
                "{} permutation is not a bijection (duplicate cubie)",
                if *corner { "corner" } else { "edge" }
            ),
            InvalidStateError::DuplicateCentre => {
                f.write_str("centre cubies are not a permutation")
            }
            InvalidStateError::InvalidOrientation { corner } => write!(
                f,
                "{} orientation value out of range",
                if *corner { "corner" } else { "edge" }
            ),
            InvalidStateError::CornerTwist { sum } => {
                write!(
                    f,
                    "corner twist sum {sum} not divisible by 3 (twisted corner)"
                )
            }
            InvalidStateError::EdgeFlip { sum } => {
                write!(f, "edge flip sum {sum} not divisible by 2 (flipped edge)")
            }
            InvalidStateError::Parity => {
                f.write_str("corner/edge/centre permutation parity is odd (parity swap)")
            }
            InvalidStateError::Frame(kind) => match kind {
                FrameKind::Rotated => {
                    f.write_str("centre frame is a whole-cube rotation, not the identity frame")
                }
                FrameKind::Unreachable => f.write_str(
                    "centre arrangement is numerically valid but physically unreachable",
                ),
            },
        }
    }
}

impl std::error::Error for InvalidStateError {}

/// Combined error of `parse_facelets`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaceletError {
    Parse(ParseFaceletsError),
    State(InvalidStateError),
}

impl fmt::Display for FaceletError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FaceletError::Parse(e) => e.fmt(f),
            FaceletError::State(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FaceletError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FaceletError::Parse(e) => Some(e),
            FaceletError::State(e) => Some(e),
        }
    }
}

/// Errors the solver layer reports (defined now so callers can match on
/// them from day one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SolveError {
    InvalidInput,
    Unsolvable,
    Timeout,
}

impl fmt::Display for SolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SolveError::InvalidInput => f.write_str("invalid input"),
            SolveError::Unsolvable => f.write_str("cube is unsolvable"),
            SolveError::Timeout => f.write_str("search timed out"),
        }
    }
}

impl std::error::Error for SolveError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn facelet_error_source_is_the_wrapped_cause() {
        let src = FaceletError::State(InvalidStateError::Parity)
            .source()
            .expect("State wraps a cause");
        assert!(src.downcast_ref::<InvalidStateError>().is_some());
        let src = FaceletError::Parse(ParseFaceletsError::BadCentres)
            .source()
            .expect("Parse wraps a cause");
        assert!(src.downcast_ref::<ParseFaceletsError>().is_some());
    }
}
