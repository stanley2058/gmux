//! Shared wire protocol and presentation encoding code.

mod cell_symbol;
mod frame;
pub(crate) mod render_ansi;
mod wire;
#[cfg(test)]
mod wire_property_tests;

pub use cell_symbol::CellSymbol;
pub use frame::*;
pub use wire::*;
