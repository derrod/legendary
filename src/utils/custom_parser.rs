//! `HiddenAliasSubparsersAction` ported from `legendary/utils/custom_parser.py`.
//!
//! The Python class customises `argparse`'s sub-parser registration so that
//! subcommands can be registered under aliases (optionally hidden from help).
//!
//! Clap-native equivalent: subcommand aliases, expressed with
//! [`clap::Command::alias`] (and `hide` for hidden aliases). That is handled
//! in the CLI task, so this module is a compiling stub that preserves the name
//! and documents the mapping.

/// Compiling stub — no runtime behaviour is required here because clap handles
/// aliases natively at command-construction time.
pub struct HiddenAliasSubparsersAction;

impl HiddenAliasSubparsersAction {
    /// Placeholder constructor kept for API-name compatibility.
    pub fn new() -> Self {
        Self
    }
}
