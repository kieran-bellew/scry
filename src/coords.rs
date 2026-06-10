//! Distinct line-coordinate newtypes for the two spaces scry juggles.
//!
//! scry constantly converts between two line-coordinate spaces that are both
//! "a `usize`" and so silently mix when left bare:
//!
//! - [`RawLine`] — a 0-based index into the actual file/diff row space (what
//!   `UnifiedRow` / `aligned_rows` index, what hunk starts and search matches
//!   live in).
//! - [`DisplayRow`] — a 0-based index into the *folded* display (folding
//!   collapses unchanged runs, so a display row is not a raw line). The body
//!   scroll offset is a display row.
//!
//! `fold.rs` is the single source of truth for the mapping between them
//! (`display_row_for_line` : `RawLine -> DisplayRow`, `raw_line_at` :
//! `DisplayRow -> RawLine`). With these as separate types the compiler forbids
//! adding a `DisplayRow` to a `RawLine`, or feeding a raw line where a display
//! row is expected — the conversion must go through the fold mapping.
//!
//! The arithmetic surface is deliberately lean: only the operations scry
//! actually performs on each coordinate (offset by a `usize` count, saturating
//! subtraction for clamping, ordering, and `Display` for the footer) are
//! implemented. Anything mixing the two spaces simply does not type-check.

use std::fmt;
use std::ops::{Add, Sub};

/// Generates a coordinate newtype wrapping a `usize`, with the minimal
/// arithmetic surface scry uses. The wrapped value is offset/clamped by a bare
/// `usize` count (rows are counted in their own space), but the two coordinate
/// newtypes never mix with each other.
macro_rules! line_coord {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Default)]
        pub(crate) struct $name(usize);

        impl $name {
            /// Wrap a bare index in this coordinate space.
            pub(crate) const fn new(value: usize) -> Self {
                Self(value)
            }

            /// The underlying index, for the true boundaries: slice indexing,
            /// ratatui cell coordinates, and serialization.
            pub(crate) const fn get(self) -> usize {
                self.0
            }

            /// Saturating subtraction by a count (clamping toward the top).
            /// `#[allow(dead_code)]`: the macro defines this symmetrically for
            /// both spaces, but only `DisplayRow` clamps with it today.
            #[allow(dead_code)]
            pub(crate) const fn saturating_sub(self, count: usize) -> Self {
                Self(self.0.saturating_sub(count))
            }

            /// The smaller of two coordinates in the same space (clamping).
            /// `#[allow(dead_code)]`: symmetric across both spaces; only
            /// `DisplayRow` is clamped against a `max_scroll` today.
            #[allow(dead_code)]
            pub(crate) fn min(self, other: Self) -> Self {
                Self(self.0.min(other.0))
            }
        }

        impl From<usize> for $name {
            fn from(value: usize) -> Self {
                Self(value)
            }
        }

        /// Offset forward by a count of rows (same space).
        impl Add<usize> for $name {
            type Output = Self;
            fn add(self, count: usize) -> Self {
                Self(self.0 + count)
            }
        }

        /// Offset backward by a count of rows (same space).
        impl Sub<usize> for $name {
            type Output = Self;
            fn sub(self, count: usize) -> Self {
                Self(self.0 - count)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

line_coord! {
    /// A 0-based index into the raw file/diff row space (pre-folding). Hunk
    /// starts, search-match lines, and `UnifiedRow` indices live here.
    RawLine
}

line_coord! {
    /// A 0-based index into the folded display. The body scroll offset and the
    /// per-frame `max_scroll` are display rows.
    DisplayRow
}
