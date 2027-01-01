//! Independent 54-sticker reference simulator (port of the C++
//! `tests/core/reference_sim.hpp`). Hand-written facelet cycles that
//! deliberately share no derivation code with `tables_gen` — the two
//! implementations cross-check each other in the tests.
//!
//! Facelet layout: faces U R F D L B, each 9 stickers row-major.
//! Index = face*9 + pos, faces in that order, pos (r,c) -> r*3+c.

pub const U: usize = 0;
pub const R: usize = 1;
pub const F: usize = 2;
pub const D: usize = 3;
pub const L: usize = 4;
pub const B: usize = 5;

pub const SOLVED: [u8; 54] = *b"UUUUUUUUURRRRRRRRRFFFFFFFFFDDDDDDDDDLLLLLLLLLBBBBBBBBB";

pub fn idx(face: usize, pos: usize) -> usize {
    face * 9 + pos
}

/// Apply one 4-cycle of facelet indices: stickers move c0->c1->c2->c3->c0.
fn cycle4(s: &mut [u8; 54], c: [usize; 4]) {
    let (v0, v1, v2, v3) = (s[c[0]], s[c[1]], s[c[2]], s[c[3]]);
    s[c[1]] = v0;
    s[c[2]] = v1;
    s[c[3]] = v2;
    s[c[0]] = v3;
}

/// Sticker at (r,c) moves to (c, 2-r).
fn rotate_face_cw(s: &mut [u8; 54], face: usize) {
    let mut old = [0u8; 9];
    for (i, o) in old.iter_mut().enumerate() {
        *o = s[idx(face, i)];
    }
    for r in 0..3 {
        for c in 0..3 {
            s[idx(face, c * 3 + (2 - r))] = old[r * 3 + c];
        }
    }
}

/// One clockwise quarter turn of a base face/slice. Err for any base
/// outside `U R F D L B M E S` — refsim is the test oracle and must never
/// silently pass bad input through.
pub fn apply_base(mut s: [u8; 54], base: u8) -> Result<[u8; 54], String> {
    // Columns/rows/cycles below were traced cubie-by-cubie for each face.
    match base {
        b'U' => {
            rotate_face_cw(&mut s, U);
            for k in 0..3 {
                cycle4(&mut s, [idx(B, k), idx(R, k), idx(F, k), idx(L, k)]);
            }
        }
        b'D' => {
            rotate_face_cw(&mut s, D);
            for k in 0..3 {
                cycle4(
                    &mut s,
                    [idx(F, 6 + k), idx(R, 6 + k), idx(B, 6 + k), idx(L, 6 + k)],
                );
            }
        }
        b'R' => {
            rotate_face_cw(&mut s, R);
            cycle4(&mut s, [idx(U, 2), idx(B, 6), idx(D, 2), idx(F, 2)]);
            cycle4(&mut s, [idx(U, 5), idx(B, 3), idx(D, 5), idx(F, 5)]);
            cycle4(&mut s, [idx(U, 8), idx(B, 0), idx(D, 8), idx(F, 8)]);
        }
        b'L' => {
            rotate_face_cw(&mut s, L);
            cycle4(&mut s, [idx(U, 0), idx(F, 0), idx(D, 0), idx(B, 8)]);
            cycle4(&mut s, [idx(U, 3), idx(F, 3), idx(D, 3), idx(B, 5)]);
            cycle4(&mut s, [idx(U, 6), idx(F, 6), idx(D, 6), idx(B, 2)]);
        }
        b'F' => {
            rotate_face_cw(&mut s, F);
            cycle4(&mut s, [idx(U, 6), idx(R, 0), idx(D, 2), idx(L, 8)]);
            cycle4(&mut s, [idx(U, 7), idx(R, 3), idx(D, 1), idx(L, 5)]);
            cycle4(&mut s, [idx(U, 8), idx(R, 6), idx(D, 0), idx(L, 2)]);
        }
        b'B' => {
            rotate_face_cw(&mut s, B);
            cycle4(&mut s, [idx(U, 0), idx(L, 6), idx(D, 8), idx(R, 2)]);
            cycle4(&mut s, [idx(U, 1), idx(L, 3), idx(D, 7), idx(R, 5)]);
            cycle4(&mut s, [idx(U, 2), idx(L, 0), idx(D, 6), idx(R, 8)]);
        }
        b'M' => {
            cycle4(&mut s, [idx(U, 1), idx(F, 1), idx(D, 1), idx(B, 7)]);
            cycle4(&mut s, [idx(U, 4), idx(F, 4), idx(D, 4), idx(B, 4)]);
            cycle4(&mut s, [idx(U, 7), idx(F, 7), idx(D, 7), idx(B, 1)]);
        }
        b'E' => {
            cycle4(&mut s, [idx(F, 3), idx(R, 3), idx(B, 3), idx(L, 3)]);
            cycle4(&mut s, [idx(F, 4), idx(R, 4), idx(B, 4), idx(L, 4)]);
            cycle4(&mut s, [idx(F, 5), idx(R, 5), idx(B, 5), idx(L, 5)]);
        }
        b'S' => {
            cycle4(&mut s, [idx(U, 3), idx(R, 1), idx(D, 5), idx(L, 7)]);
            cycle4(&mut s, [idx(U, 4), idx(R, 4), idx(D, 4), idx(L, 4)]);
            cycle4(&mut s, [idx(U, 5), idx(R, 7), idx(D, 3), idx(L, 1)]);
        }
        _ => return Err(format!("refsim: unknown base '{}'", base as char)),
    }
    Ok(s)
}

/// Apply one token (base face/slice/rotation with optional ' or 2 suffix).
/// Err on an empty token, unknown base or a bad suffix — the oracle must
/// not fall back silently (a swallowed token could hide a table bug).
pub fn apply_token(mut s: [u8; 54], token: &str) -> Result<[u8; 54], String> {
    let mut chars = token.chars();
    let Some(base) = chars.next() else {
        return Err("refsim: empty token".to_string());
    };
    let base = base as u8;
    let n = match chars.as_str() {
        "" => 1,
        "'" => 3,
        "2" => 2,
        _ => return Err(format!("refsim: invalid token '{token}'")),
    };
    // Rotations as face+slice combinations (independently written here).
    if base == b'x' {
        // x = R M' L'
        for _ in 0..n {
            s = apply_base(s, b'R')?;
            for _ in 0..3 {
                s = apply_base(s, b'M')?; // M'
            }
            for _ in 0..3 {
                s = apply_base(s, b'L')?; // L'
            }
        }
        return Ok(s);
    }
    if base == b'y' {
        // y = U E' D'
        for _ in 0..n {
            s = apply_base(s, b'U')?;
            for _ in 0..3 {
                s = apply_base(s, b'E')?; // E'
            }
            for _ in 0..3 {
                s = apply_base(s, b'D')?; // D'
            }
        }
        return Ok(s);
    }
    if base == b'z' {
        // z = F S B'
        for _ in 0..n {
            s = apply_base(s, b'F')?;
            s = apply_base(s, b'S')?; // S (like F)
            for _ in 0..3 {
                s = apply_base(s, b'B')?; // B'
            }
        }
        return Ok(s);
    }
    for _ in 0..n {
        s = apply_base(s, base)?;
    }
    Ok(s)
}

pub fn apply_sequence(mut s: [u8; 54], tokens: &[&str]) -> Result<[u8; 54], String> {
    for t in tokens {
        s = apply_token(s, t)?;
    }
    Ok(s)
}

pub fn inverse_token(token: &str) -> String {
    if let Some(base) = token.strip_suffix('\'') {
        base.to_string()
    } else if token.ends_with('2') {
        token.to_string()
    } else {
        format!("{token}'")
    }
}

pub fn inverse_sequence(tokens: &[&str]) -> Vec<String> {
    tokens.iter().rev().map(|t| inverse_token(t)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_input_is_loud_and_valid_input_round_trips() {
        assert!(apply_base(SOLVED, b'Q').is_err());
        assert!(apply_token(SOLVED, "").is_err());
        assert!(apply_token(SOLVED, "R3").is_err());
        assert!(apply_sequence(SOLVED, &["R", "Q2"]).is_err());
        assert_eq!(
            apply_sequence(SOLVED, &["R", "R'", "U2", "U2"]).unwrap(),
            SOLVED
        );
    }
}
