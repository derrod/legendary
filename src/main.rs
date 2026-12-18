//! Binary entry point — Rust port of `zipapp_main.py` + `legendary.cli:main`.
//!
//! The Python zipapp bootstrap vendored packages at runtime into a cache
//! directory; the Rust binary is statically linked and needs no bootstrap.
//! `legendary::cli::main()` handles its own error reporting and exit codes.

fn main() {
    legendary::cli::main();
}
