//! Shared wire protocol and presentation encoding code.

pub(crate) mod render_ansi;
mod wire;
#[cfg(test)]
mod wire_property_tests;

pub use wire::*;
