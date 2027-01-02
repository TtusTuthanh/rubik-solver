//! # rubik-solver — Rust cube core (std-only)
//!
//! Rust crate with two deliberate fixes over the originally audited design:
//! errors are typed `Result`s (the original silently ignored invalid
//! moves/states), and `apply` works on cubie arrays via derived tables
//! (the original round-tripped 54-char facelet strings per move).
//!
//! ## Conventions (maintenance contract)
//!
//! * Faces `U R F D L B` = `0..6`. Facelet string: 54 chars, index
//!   `face * 9 + row-major-from-outside` (each face viewed from outside,
//!   cube held U up / F front).
//! * Corners `cp 0..8` = URF, UFL, ULB, UBR, DFR, DLF, DBL, DRB.
//! * Edges `ep 0..12` = UR, UF, UL, UB, DR, DF, DL, DB, FR, FL, BL, BR.
//! * `co` = index within the position's clockwise facelet triple (primary
//!   U/D facelet first) of the cubie's primary colour; `eo` = 0 iff the
//!   primary colour (U/D for U/D edges, F/B for middle edges) sits on the
//!   primary facelet.
//! * Move ids `0..18` = U, U', U2, R, R', R2, F, F', F2, D, D', D2, L, L',
//!   L2, B, B', B2 ([`moves::MoveId`], face = id/3, amount = id%3). The
//!   parser also accepts M/E/S and x/y/z tokens with `'`/`2` suffixes;
//!   these are `Move`s outside the 18-id face-move space.
//! * Directions: R/U/F clockwise viewed from that face; L/D/B/M/E are +90
//!   right-handed (M~L, E~D), S~F, x/y/z~R/U/F.
//! * Composition ([`cube::CubeState::compose(first, second)`]) applies
//!   `first`'s transformation, then `second`'s — `apply(state, m) ==
//!   compose(state, move_state(m))`. This is pinned by tests.
//! * All 18 base move tables are derived at runtime from a 3D
//!   sticker-coordinate model (`tables_gen`, private) and cross-checked in
//!   tests against `refsim`, an independently hand-written facelet
//!   simulator. No permutation table is hand-copied anywhere.
//! * Validation: construction (`try_new`) enforces the numeric invariants
//!   (bijections, co in 0..2, eo in 0..1, twist/flip sums, total parity).
//!   `parse_facelets` additionally demands the identity centre frame: the
//!   24 whole-cube-rotation arrangements give
//!   [`error::InvalidStateError::Frame`]`(`[`error::FrameKind::Rotated`]`)`,
//!   other numerically valid centre arrangements give
//!   [`error::FrameKind::Unreachable`] (the original core silently accepted both).
//! * Stage-based method solvers live in flat modules: [`twophase`],
//!   [`roux`], and the face-move methods [`cfop`], [`zz`], [`heise`] and
//!   [`zb`] (the last three share the private `staged` helper module for
//!   derived move tables and pattern ranking; each solver verifies every
//!   stage and the full solution before reporting it, and never returns a
//!   solution that does not restore the cube).

pub mod cfop;
pub mod cube;
pub mod error;
pub mod heise;
pub mod moves;
pub mod pdb;
pub mod pruning;
pub mod refsim;
pub mod roux;
pub mod search;
mod staged;
mod tables_gen;
pub mod tempcache;
pub mod twophase;
pub mod validation;
pub mod zb;
pub mod zz;
