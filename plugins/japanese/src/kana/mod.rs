//! The kana the tutor teaches: the rows they are taught in, the picture hints that make the
//! shapes memorable, and the tips on how to make the hard sounds.

pub mod hints;
pub mod rows;
pub mod table;
pub mod tips;

pub use table::{Kana, Table, table};
