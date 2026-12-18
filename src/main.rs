//! Binary entry point — Rust port of `zipapp_main.py` + `legendary.cli:main`.
//! Final wiring lands in the integration task (W6); placeholder keeps the crate green.

fn main() {
    eprintln!(
        "legendary {} ({}) — Rust rewrite in progress",
        legendary::version::VERSION,
        legendary::version::CODENAME,
    );
}
