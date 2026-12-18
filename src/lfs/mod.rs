//! Rust port of the `legendary.lfs` package (launcher-filesystem helpers).

pub mod crossover;
pub mod egl;
pub mod eos;
pub mod lgndry;
pub mod utils;
#[cfg(windows)]
pub mod windows_helpers;
pub mod wine_helpers;
