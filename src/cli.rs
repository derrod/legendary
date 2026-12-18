//! Rust port of legendary/cli.py (the argparse CLI front end), using clap 4 derive.
//!
//! CONTRACT NOTES for later task-11 sections:
//! - Cli holds the global arguments; CliCommand is the subcommand enum (one variant
//!   per Python subparser; kebab-case command names are generated from the variant
//!   names). Each variant carries its own Args struct named after the command.
//! - Dispatch handlers live on LegendaryCLI and take (&mut self, &Args); they need
//!   &mut self because LegendaryCore methods are &mut self in this port.
//! - Global flags that Python handlers read from the argparse namespace (yes,
//!   pretty_json) are mirrored onto LegendaryCLI (fields yes, pretty_json).
//! - LaunchArgs::extra captures the raw trailing arguments Python passes to
//!   launch_game as the parse_known_args extra list.
//!
//! Deviations (detailed inline where they occur):
//! - cli.py:2720-2722 reconfigures stdout to UTF-8 when not a tty; Rust stdout is
//!   UTF-8 by default, so this is a no-op here.
//! - Python logging (basicConfig plus a multiprocessing QueueListener per command)
//!   becomes env_logger initialized at INFO (or DEBUG with -v); the threaded
//!   logging queue is a no-op guard (see setup_threaded_logging).
//! - No webview crate exists in this port, so the auth webview login branch is
//!   unreachable and the manual web-login flow always runs (see utils::webview_login).
//! - clap has no env feature enabled, so env-var defaults (LGDRY_WRAPPER,
//!   LGDRY_WINE_BINARY, LGDRY_WINE_PREFIX, LGDRY_NO_WINE) must be applied by the
//!   launch handler (section 3) via std::env.
//! - Options Python hides per-platform with argparse.SUPPRESS (WINE/crossover args
//!   on Windows, EOS overlay args, some sync args) stay visible on all platforms;
//!   parsing behavior is identical, only help display differs.
//! - Python parse_known_args lets -y/--yes appear after the subcommand for every
//!   command; here only the launch command captures trailing raw arguments (its
//!   extra list is post-processed in main), other commands require global flags
//!   before the subcommand.
//! - logger.fatal maps to error! (the log crate has no fatal level).
//! - KeyboardInterrupt handling (cli.py:3216-3217) has no equivalent (no signal
//!   handling dependency); Ctrl-C terminates the process.
use anyhow::{anyhow, Result};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use log::{debug, error, info, warn};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::io::{self, BufRead, Write as _};
use std::path::{Path, PathBuf};

use crate::core::LegendaryCore;
use crate::lfs::crossover::mac_is_valid_bottle;
use crate::lfs::utils::validate_files;
use crate::lfs::wine_helpers::{case_insensitive_file_search, get_shell_folders, read_registry};
use crate::models::game::{Game, InstalledGame, SaveGameFile, SaveGameStatus, VerifyResult};
use crate::models::json_manifest::JSONManifest;
use crate::models::manifest::Manifest;
use crate::utils::cli::{get_boolean_choice, strtobool};
use crate::utils::env::is_windows_mac_or_pyi;
use crate::version::{CODENAME, VERSION};

/// cli.py:54-57 logging.basicConfig plus cli.py:3146-3151 config-driven level.
///
/// Deviation: Python logger names (%(name)s) become log-crate targets (module
/// paths); WARNING is spelled out to match Python level names. The requests and
/// urllib3 quieting at cli.py:3149-3151 is approximated by filtering reqwest to
/// WARNING (urllib3 has no Rust counterpart), and only when -v triggers init at
/// DEBUG; env_logger filters cannot be added after init, so the config-file
/// debug path (apply_config_log_level) only raises the global max level.
fn init_logging(debug: bool) {
    let mut builder = env_logger::Builder::new();
    builder.format(|buf, record| {
        let level = match record.level() {
            log::Level::Warn => "WARNING",
            other => other.as_str(),
        };
        writeln!(buf, "[{}] {}: {}", record.target(), level, record.args())
    });
    builder.filter_level(if debug {
        log::LevelFilter::Debug
    } else {
        log::LevelFilter::Info
    });
    if debug {
        builder.filter(Some("reqwest"), log::LevelFilter::Warn);
    }
    let _ = builder.try_init();
}

/// cli.py:3146-3151 (second half): a config file log_level of debug raises the
/// global max level after core creation.
fn apply_config_log_level(config_ll: Option<String>) {
    if config_ll.as_deref() == Some("debug") {
        log::set_max_level(log::LevelFilter::Debug);
    }
}

/// No-op stand-in for the Python QueueListener returned by setup_threaded_logging.
pub struct ThreadedLoggingGuard;

impl ThreadedLoggingGuard {
    /// cli.py:3255 ql.stop(); no background listener exists in this port.
    pub fn stop(&self) {}
}

/// Values for the alias command action positional (cli.py:2798-2800).
#[derive(Clone, Debug, PartialEq, ValueEnum)]
pub enum AliasAction {
    Add,
    Rename,
    Remove,
    List,
}

/// Values for the eos-overlay command action positional (cli.py:3071-3074).
#[derive(Clone, Debug, PartialEq, ValueEnum)]
pub enum OverlayAction {
    Install,
    Update,
    Remove,
    Enable,
    Disable,
    Info,
}

/// Top-level CLI: the global arguments (cli.py:2727-2739) plus the subcommand.
///
/// Deviation: the about string is a compile-time expression (clap derive); keep
/// the codename in sync with version::CODENAME.
#[derive(Debug, Parser)]
#[command(about = concat!("Legendary v", env!("CARGO_PKG_VERSION"), " - \"Lowlife\""))]
pub struct Cli {
    /// Show full help (including individual command help)
    #[arg(short = 'H', long = "full-help")]
    pub full_help: bool,
    /// Set loglevel to debug
    #[arg(short = 'v', long = "debug")]
    pub debug: bool,
    /// Default to yes for all prompts
    #[arg(short = 'y', long = "yes")]
    pub yes: bool,
    /// Print version and exit
    #[arg(short = 'V', long = "version")]
    pub version: bool,
    /// cli.py:2733-2734: SUPPRESSed from help, still parsed
    #[arg(short = 'c', long = "config-file", value_name = "<path/name>", hide = true)]
    pub config_file: Option<String>,
    /// Pretty-print JSON
    #[arg(short = 'J', long = "pretty-json")]
    pub pretty_json: bool,
    /// API HTTP request timeout (default: 10 seconds)
    #[arg(short = 'A', long = "api-timeout", value_name = "<seconds>", default_value_t = 10.0)]
    pub api_timeout: f64,
    #[command(subcommand)]
    pub command: Option<CliCommand>,
}

/// Subcommand enum (cli.py:2742-2775). Python hide_aliases maps to clap alias
/// (hidden), visible aliases map to visible_alias, and the help-less get-token
/// command is hidden.
#[derive(Debug, Subcommand)]
pub enum CliCommand {
    #[command(about = "Activate games on third party launchers")]
    Activate(ActivateArgs),
    #[command(about = "Manage aliases")]
    Alias(AliasArgs),
    #[command(about = "Authenticate with the Epic Games Store")]
    Auth(AuthArgs),
    #[command(about = "Clean cloud saves")]
    CleanSaves(CleanSavesArgs),
    #[command(about = "Remove old temporary, metadata, and manifest files")]
    Cleanup(CleanupArgs),
    #[command(about = "Setup CrossOver for launching games (macOS only)")]
    Crossover(CrossoverArgs),
    #[command(about = "Download all cloud saves")]
    DownloadSaves(DownloadSavesArgs),
    #[command(about = "Setup or run Epic Games Launcher sync")]
    EglSync(EglSyncArgs),
    #[command(about = "Manage EOS Overlay install")]
    EosOverlay(EosOverlayArgs),
    // cli.py:2752-2753: import-game is a hidden alias
    #[command(about = "Import an already installed game", alias = "import-game")]
    Import(ImportArgs),
    #[command(about = "Prints info about specified app name or manifest")]
    Info(InfoArgs),
    // cli.py:2755-2758: download/update/repair are visible aliases of install
    #[command(
        about = "Install/download/update/repair a game",
        long_about = "Aliases: download, update",
        visible_alias = "download",
        visible_alias = "update",
        visible_alias = "repair"
    )]
    Install(InstallArgs),
    #[command(about = "Launch a game", long_about = "Note: additional arguments are passed to the game")]
    Launch(LaunchArgs),
    #[command(about = "List available (installable) games", alias = "list-games")]
    List(ListArgs),
    #[command(about = "List files in manifest")]
    ListFiles(ListFilesArgs),
    #[command(about = "List installed games")]
    ListInstalled(ListInstalledArgs),
    #[command(about = "List available cloud saves")]
    ListSaves(ListSavesArgs),
    #[command(about = "Move specified app name to a new location")]
    Move(MoveArgs),
    #[command(about = "Show legendary status information")]
    Status(StatusArgs),
    #[command(about = "Sync cloud saves")]
    SyncSaves(SyncSavesArgs),
    #[command(about = "Uninstall (delete) a game")]
    Uninstall(UninstallArgs),
    #[command(about = "Verify a game's local files", alias = "verify-game")]
    Verify(VerifyArgs),
    #[command(about = "List achievement status for a given game")]
    Achievements(AchievementsArgs),
    // cli.py:2774-2775: hidden command with no help text
    #[command(hide = true)]
    GetToken(GetTokenArgs),
}

/// cli.py:3058-3064: mutually exclusive group with one store flag required.
/// Python add_mutually_exclusive_group(required=True) maps to required_unless_present
/// plus conflicts_with on both flags (exactly one must be given).
#[derive(Args, Debug)]
pub struct ActivateArgs {
    /// Activate Uplay/Ubisoft Connect titles on your Ubisoft account (Uplay install not required)
    #[arg(short = 'U', long = "uplay", required_unless_present = "origin", conflicts_with = "origin")]
    pub uplay: bool,
    /// Activate Origin/EA App managed titles on your EA account (requires Origin to be installed)
    #[arg(short = 'O', long = "origin", required_unless_present = "uplay", conflicts_with = "uplay")]
    pub origin: bool,
}

/// cli.py:2798-2805 positionals.
#[derive(Args, Debug)]
pub struct AliasArgs {
    /// Action: Add, rename, remove, or list alias(es)
    #[arg(value_name = "<add|rename|remove|list>")]
    pub action: AliasAction,
    /// App name when using the add or list action, existing alias when using the rename or remove action
    #[arg(value_name = "<App name/Old alias>")]
    pub app_or_alias: Option<String>,
    /// New alias when using the add action
    #[arg(value_name = "<New alias>")]
    pub alias: Option<String>,
}

/// cli.py:2814-2825 auth flags (Python dest names kept).
#[derive(Args, Debug)]
pub struct AuthArgs {
    /// Import Epic Games Launcher authentication data (logs out of EGL)
    #[arg(long = "import")]
    pub import_egs_auth: bool,
    /// Use specified authorization code instead of interactive authentication
    #[arg(long = "code", value_name = "<authorization code>")]
    pub auth_code: Option<String>,
    /// Use specified exchange token instead of interactive authentication
    #[arg(long = "token", value_name = "<exchange token>")]
    pub ex_token: Option<String>,
    /// Use specified session id instead of interactive authentication
    #[arg(long = "sid", value_name = "<session id>")]
    pub session_id: Option<String>,
    /// Remove existing authentication (log out)
    #[arg(long = "delete")]
    pub auth_delete: bool,
    /// Do not use embedded browser for login (inert in this port: no webview crate)
    #[arg(long = "disable-webview")]
    pub no_webview: bool,
}

/// cli.py:2787-2788, 3009-3010.
#[derive(Args, Debug)]
pub struct CleanSavesArgs {
    /// Name of the app (optional)
    #[arg(value_name = "<App Name>", default_value = "")]
    pub app_name: String,
    /// Delete incomplete save files
    #[arg(long = "delete-incomplete")]
    pub delete_incomplete: bool,
}

/// cli.py:3048-3049.
#[derive(Args, Debug)]
pub struct CleanupArgs {
    /// Do not delete old manifests
    #[arg(long = "keep-manifests")]
    pub keep_manifests: bool,
}

/// cli.py:2807-2808, 3094-3103.
#[derive(Args, Debug)]
pub struct CrossoverArgs {
    /// App name to configure, will configure defaults if ommited
    #[arg(value_name = "<App Name>")]
    pub app_name: Option<String>,
    /// Reset default/app-specific crossover configuration
    #[arg(long = "reset")]
    pub reset: bool,
    /// Automatically download and set up a preconfigured bottle (experimental)
    #[arg(long = "download")]
    pub download: bool,
    /// Disable version check for available bottles when using --download
    #[arg(long = "ignore-version")]
    pub disable_version_check: bool,
    /// Specify app to skip interactive selection
    #[arg(long = "crossover-app", value_name = "<path to .app>")]
    pub crossover_app: Option<String>,
    /// Specify bottle to skip interactive selection
    #[arg(long = "crossover-bottle", value_name = "<bottle name>")]
    pub crossover_bottle: Option<String>,
}

/// cli.py:2785-2786.
#[derive(Args, Debug)]
pub struct DownloadSavesArgs {
    /// Name of the app (optional)
    #[arg(value_name = "<App Name>", default_value = "")]
    pub app_name: String,
}

/// cli.py:3022-3041.
#[derive(Args, Debug)]
pub struct EglSyncArgs {
    /// Path to the Epic Games Launcher's Manifests folder, should point to /ProgramData/Epic/EpicGamesLauncher/Data/Manifests
    #[arg(long = "egl-manifest-path")]
    pub egl_manifest_path: Option<String>,
    /// Path to the WINE prefix the Epic Games Launcher is installed in
    #[arg(long = "egl-wine-prefix")]
    pub egl_wine_prefix: Option<String>,
    /// Enable automatic EGL <-> Legendary sync
    #[arg(long = "enable-sync")]
    pub enable_sync: bool,
    /// Disable automatic sync and exit
    #[arg(long = "disable-sync")]
    pub disable_sync: bool,
    /// Sync once, do not ask to setup automatic sync
    #[arg(long = "one-shot")]
    pub one_shot: bool,
    /// Only import games from EGL (no export)
    #[arg(long = "import-only")]
    pub import_only: bool,
    /// Only export games to EGL (no import)
    #[arg(long = "export-only")]
    pub export_only: bool,
    /// Import games into legendary, then remove them from EGL (implies --import-only --one-shot --unlink)
    #[arg(long = "migrate")]
    pub migrate: bool,
    /// Disable sync and remove EGL metadata from installed games
    #[arg(long = "unlink")]
    pub unlink: bool,
}

/// cli.py:3071-3092. Deviation: --prefix/--app/--bottle stay visible on all
/// platforms (Python hides some of them per platform via SUPPRESS).
#[derive(Args, Debug)]
pub struct EosOverlayArgs {
    /// Action: install, remove, enable, disable, or print info about the overlay
    #[arg(value_name = "<install|update|remove|enable|disable|info>")]
    pub action: OverlayAction,
    /// Path to the EOS overlay folder to be enabled/installed to.
    #[arg(long = "path")]
    pub path: Option<String>,
    /// WINE prefix to install the overlay in
    #[arg(long = "prefix")]
    pub prefix: Option<String>,
    /// Use this app's wine prefix (if configured in config)
    #[arg(long = "app")]
    pub app: Option<String>,
    /// WINE prefix to install the overlay in
    #[arg(long = "bottle")]
    pub bottle: Option<String>,
}

/// cli.py:2792-2794, 3012-3020.
#[derive(Args, Debug)]
pub struct ImportArgs {
    /// Name of the app
    #[arg(value_name = "<App Name>")]
    pub app_name: String,
    /// Path where the game is installed
    #[arg(value_name = "<Installation directory>")]
    pub app_path: String,
    /// Disables completeness check of the to-be-imported game installation (useful if the imported game is a much older version or missing files)
    #[arg(long = "disable-check")]
    pub disable_check: bool,
    /// Automatically attempt to import all DLCs with the base game
    #[arg(long = "with-dlcs")]
    pub with_dlcs: bool,
    /// Do not ask about importing DLCs.
    #[arg(long = "skip-dlcs")]
    pub skip_dlcs: bool,
    /// Platform for import (default: Mac on macOS, otherwise Windows)
    #[arg(long = "platform", value_name = "<Platform>")]
    pub platform: Option<String>,
}

/// cli.py:2795-2796, 3051-3056.
#[derive(Args, Debug)]
pub struct InfoArgs {
    /// App name or manifest path/URI
    #[arg(value_name = "<App Name/Manifest URI>")]
    pub app_name_or_manifest: String,
    /// Only print info available offline
    #[arg(long = "offline")]
    pub offline: bool,
    /// Output information in JSON format
    #[arg(long = "json")]
    pub json: bool,
    /// Platform to fetch info for (default: installed or Mac on macOS, Windows otherwise)
    #[arg(long = "platform", value_name = "<Platform>")]
    pub platform: Option<String>,
}

/// cli.py:2778, 2827-2891.
#[derive(Args, Debug)]
pub struct InstallArgs {
    /// Name of the app
    #[arg(value_name = "<App Name>")]
    pub app_name: String,
    /// Path for game installations (defaults to ~/Games)
    #[arg(long = "base-path", value_name = "<path>")]
    pub base_path: Option<String>,
    /// Folder for game installation (defaults to folder specified in metadata)
    #[arg(long = "game-folder", value_name = "<path>")]
    pub game_folder: Option<String>,
    /// Maximum amount of shared memory to use (in MiB), default: 1 GiB
    #[arg(long = "max-shared-memory", value_name = "<size>")]
    pub shared_memory: Option<i32>,
    /// Maximum amount of download workers, default: min(2 * CPUs, 16)
    #[arg(long = "max-workers", value_name = "<num>")]
    pub max_workers: Option<i32>,
    /// Manifest URL or path to use instead of the CDN one (e.g. for downgrading)
    #[arg(long = "manifest", value_name = "<uri>")]
    pub override_manifest: Option<String>,
    /// Manifest URL or path to use as the old one (e.g. for testing patching)
    #[arg(long = "old-manifest", value_name = "<uri>")]
    pub override_old_manifest: Option<String>,
    /// Manifest URL or path to use as the delta one (e.g. for testing)
    #[arg(long = "delta-manifest", value_name = "<uri>")]
    pub override_delta_manifest: Option<String>,
    /// Base URL to download from (e.g. to test or switch to a different CDNs)
    #[arg(long = "base-url", value_name = "<url>")]
    pub override_base_url: Option<String>,
    /// Download all files / ignore existing (overwrite)
    #[arg(long = "force")]
    pub force: bool,
    /// Do not attempt to patch existing installation (download entire changed files)
    #[arg(long = "disable-patching")]
    pub disable_patching: bool,
    /// Do not install app and do not run prerequisite installers after download
    #[arg(long = "download-only", visible_alias = "no-install")]
    pub no_install: bool,
    /// Only update, do not do anything if specified app is not installed
    #[arg(long = "update-only")]
    pub update_only: bool,
    /// Set download manager and worker processes' loglevel to debug
    #[arg(long = "dlm-debug")]
    pub dlm_debug: bool,
    /// Platform for install (default: installed or Windows)
    #[arg(long = "platform", value_name = "<Platform>")]
    pub platform: Option<String>,
    /// Only fetch files whose path starts with <prefix> (case insensitive)
    #[arg(long = "prefix", value_name = "<prefix>")]
    pub prefix: Vec<String>,
    /// Exclude files starting with <prefix> (case insensitive)
    #[arg(long = "exclude", value_name = "<prefix>")]
    pub file_exclude_prefix: Vec<String>,
    /// Only download files with the specified install tag
    #[arg(long = "install-tag", value_name = "<tag>")]
    pub install_tag: Vec<String>,
    /// Enable reordering optimization to reduce RAM requirements during download (may have adverse results for some titles)
    #[arg(long = "enable-reordering")]
    pub order_opt: bool,
    /// Connection timeout for downloader (default: 10 seconds)
    #[arg(long = "dl-timeout", value_name = "<sec>")]
    pub dl_timeout: Option<i32>,
    /// Set save game path to be used for sync-saves
    #[arg(long = "save-path", value_name = "<path>")]
    pub save_path: Option<String>,
    /// Repair installed game by checking and redownloading corrupted/missing files
    #[arg(long = "repair")]
    pub repair_mode: bool,
    /// Update game to the latest version when repairing
    #[arg(long = "repair-and-update")]
    pub repair_and_update: bool,
    /// Do not abort if not enough free space is available
    #[arg(long = "ignore-free-space")]
    pub ignore_space: bool,
    /// Do not use delta manifests when updating (may increase download size)
    #[arg(long = "disable-delta-manifests")]
    pub disable_delta: bool,
    /// Reset selective downloading choices (requires repair to download new components)
    #[arg(long = "reset-sdl")]
    pub reset_sdl: bool,
    /// Skip SDL prompt and continue with defaults (only required game data)
    #[arg(long = "skip-sdl")]
    pub skip_sdl: bool,
    /// Disable selective downloading for title, reset existing configuration (if any)
    #[arg(long = "disable-sdl")]
    pub disable_sdl: bool,
    /// Set the hostname of the preferred CDN to use when available
    #[arg(long = "preferred-cdn", value_name = "<hostname>")]
    pub preferred_cdn: Option<String>,
    /// Download games via plaintext HTTP (like EGS), e.g. for use with a lan cache
    #[arg(long = "no-https")]
    pub disable_https: bool,
    /// Automatically install all DLCs with the base game
    #[arg(long = "with-dlcs")]
    pub with_dlcs: bool,
    /// Do not ask about installing DLCs.
    #[arg(long = "skip-dlcs")]
    pub skip_dlcs: bool,
    /// Comma-separated list of IPs to bind to for downloading
    #[arg(long = "bind", value_name = "<IPs>")]
    pub bind_ip: Option<String>,
}

/// cli.py:2780, 2898-2954 plus the parse_known_args extra arguments.
///
/// Deviations:
/// - Python applies env-var defaults for wrapper/wine_bin/wine_pfx/no_wine
///   (LGDRY_WRAPPER, LGDRY_WINE_BINARY, LGDRY_WINE_PREFIX, LGDRY_NO_WINE); clap
///   has no env feature enabled, so the launch handler (section 3) must apply
///   them via std::env. On Windows Python also defaults no_wine to true and
///   hides the wine/crossover options; they stay visible here.
/// - Python parse_known_args keeps known subparser options working after the
///   app name; clap trailing_var_arg captures everything after app_name raw
///   into extra (known options must come before the app name, or be passed to
///   the game as-is).
#[derive(Args, Debug)]
pub struct LaunchArgs {
    /// Name of the app
    #[arg(value_name = "<App Name>")]
    pub app_name: String,
    /// Skip login and launch game without online authentication
    #[arg(long = "offline")]
    pub offline: bool,
    /// Skip version check when launching game in online mode
    #[arg(long = "skip-version-check")]
    pub skip_version_check: bool,
    /// Override username used when launching the game (only works with some titles)
    #[arg(long = "override-username", value_name = "<username>")]
    pub user_name_override: Option<String>,
    /// Print the command line that would have been used to launch the game and exit
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// Override language for game launch (defaults to system locale)
    #[arg(long = "language", value_name = "<two letter language code>")]
    pub language: Option<String>,
    /// Wrapper command to launch game with
    #[arg(long = "wrapper", value_name = "<wrapper command>")]
    pub wrapper: Option<String>,
    /// Save parameters used to launch to config (does not include env vars)
    #[arg(long = "set-defaults")]
    pub set_defaults: bool,
    /// Reset config settings for app and exit
    #[arg(long = "reset-defaults")]
    pub reset_defaults: bool,
    /// Override executable to launch (relative path)
    #[arg(long = "override-exe", value_name = "<exe path>")]
    pub executable_override: Option<String>,
    /// Launch Origin to activate or run the game.
    #[arg(long = "origin")]
    pub origin: bool,
    /// Launch Ubisoft to install and run the game.
    #[arg(long = "ubisoft")]
    pub ubisoft: bool,
    /// Print launch information as JSON and exit
    #[arg(long = "json")]
    pub json: bool,
    /// Set WINE binary to use to launch the app
    #[arg(long = "wine", value_name = "<wine binary>")]
    pub wine_bin: Option<String>,
    /// Set WINE prefix to use
    #[arg(long = "wine-prefix", value_name = "<wine pfx path>")]
    pub wine_pfx: Option<String>,
    /// Do not run game with WINE (e.g. if a wrapper is used)
    #[arg(long = "no-wine")]
    pub no_wine: bool,
    /// Interactively configure CrossOver for this application.
    #[arg(long = "crossover")]
    pub crossover: bool,
    /// Specify which App to use for CrossOver (e.g. the /Applications/CrossOver.app bundle)
    #[arg(long = "crossover-app", value_name = "<path to .app>")]
    pub crossover_app: Option<String>,
    /// Specify which bottle to use for CrossOver
    #[arg(long = "crossover-bottle", value_name = "<bottle name>")]
    pub crossover_bottle: Option<String>,
    /// Raw trailing arguments passed to the game (Python parse_known_args extra)
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true, num_args = 0..)]
    pub extra: Vec<String>,
}

/// cli.py:2956-2967.
#[derive(Args, Debug)]
pub struct ListArgs {
    /// Platform to fetch game list for (default: Mac on macOS, otherwise Windows)
    #[arg(long = "platform", value_name = "<Platform>")]
    pub platform: Option<String>,
    /// Also include Unreal Engine content (Engine/Marketplace) in list
    #[arg(long = "include-ue")]
    pub include_ue: bool,
    /// Include apps that are not installable (e.g. that have to be activated on Origin)
    #[arg(short = 'T', long = "third-party", visible_alias = "include-non-installable")]
    pub include_noasset: bool,
    /// List games in CSV format
    #[arg(long = "csv")]
    pub csv: bool,
    /// List games in TSV format
    #[arg(long = "tsv")]
    pub tsv: bool,
    /// List games in JSON format
    #[arg(long = "json")]
    pub json: bool,
    /// Force a refresh of all game metadata
    #[arg(long = "force-refresh")]
    pub force_refresh: bool,
}

/// cli.py:2781-2782, 2980-2992.
#[derive(Args, Debug)]
pub struct ListFilesArgs {
    /// Name of the app (optional)
    #[arg(value_name = "<App Name>")]
    pub app_name: Option<String>,
    /// Always download instead of using on-disk manifest
    #[arg(long = "force-download")]
    pub force_download: bool,
    /// Platform (default: Mac on macOS, otherwise Windows)
    #[arg(long = "platform", value_name = "<Platform>")]
    pub platform: Option<String>,
    /// Manifest URL or path to use instead of the CDN one
    #[arg(long = "manifest", value_name = "<uri>")]
    pub override_manifest: Option<String>,
    /// Output in CSV format
    #[arg(long = "csv")]
    pub csv: bool,
    /// Output in TSV format
    #[arg(long = "tsv")]
    pub tsv: bool,
    /// Output in JSON format
    #[arg(long = "json")]
    pub json: bool,
    /// Output file hash list in hashcheck/sha1sum -c compatible format
    #[arg(long = "hashlist")]
    pub hashlist: bool,
    /// Show only files with specified install tag
    #[arg(long = "install-tag", value_name = "<tag>")]
    pub install_tag: Option<String>,
}

/// cli.py:2969-2978.
#[derive(Args, Debug)]
pub struct ListInstalledArgs {
    /// Check for updates for installed games
    #[arg(long = "check-updates")]
    pub check_updates: bool,
    /// List games in CSV format
    #[arg(long = "csv")]
    pub csv: bool,
    /// List games in TSV format
    #[arg(long = "tsv")]
    pub tsv: bool,
    /// List games in JSON format
    #[arg(long = "json")]
    pub json: bool,
    /// Print installation directory in output
    #[arg(long = "show-dirs")]
    pub include_dir: bool,
}

/// cli.py:2783-2784.
#[derive(Args, Debug)]
pub struct ListSavesArgs {
    /// Name of the app (optional)
    #[arg(value_name = "<App Name>", default_value = "")]
    pub app_name: String,
}

/// cli.py:2810-2811, 3105-3106.
#[derive(Args, Debug)]
pub struct MoveArgs {
    /// Name of the app
    #[arg(value_name = "<App Name>")]
    pub app_name: String,
    /// Directory to move game folder to
    #[arg(value_name = "<New Base Path>")]
    pub new_path: String,
    /// Only change legendary database, do not move files (e.g. if already moved)
    #[arg(long = "skip-move")]
    pub skip_move: bool,
}

/// cli.py:3043-3046.
#[derive(Args, Debug)]
pub struct StatusArgs {
    /// Only print offline status information, do not login
    #[arg(long = "offline")]
    pub offline: bool,
    /// Show status in JSON format
    #[arg(long = "json")]
    pub json: bool,
}

/// cli.py:2789-2790, 2994-3007.
#[derive(Args, Debug)]
pub struct SyncSavesArgs {
    /// Name of the app (optional)
    #[arg(value_name = "<App Name>", default_value = "")]
    pub app_name: String,
    /// Only download new saves from cloud, don't upload
    #[arg(long = "skip-upload")]
    pub download_only: bool,
    /// Only upload new saves from cloud, don't download
    #[arg(long = "skip-download")]
    pub upload_only: bool,
    /// Force upload even if local saves are older
    #[arg(long = "force-upload")]
    pub force_upload: bool,
    /// Force download even if local saves are newer
    #[arg(long = "force-download")]
    pub force_download: bool,
    /// Override savegame path (requires single app name to be specified)
    #[arg(long = "save-path", value_name = "<path>")]
    pub save_path: Option<String>,
    /// Disable save game file filtering
    #[arg(long = "disable-filters")]
    pub disable_filters: bool,
    /// cli.py:3006-3007: SUPPRESSed from help, still parsed
    #[arg(long = "accept-path", hide = true)]
    pub accept_path: bool,
}

/// cli.py:2779, 2893-2896.
#[derive(Args, Debug)]
pub struct UninstallArgs {
    /// Name of the app
    #[arg(value_name = "<App Name>")]
    pub app_name: String,
    /// Keep files but remove game from Legendary database
    #[arg(long = "keep-files")]
    pub keep_files: bool,
    /// Skip running the uninstaller
    #[arg(long = "skip-uninstaller")]
    pub skip_uninstaller: bool,
}

/// cli.py:2791.
#[derive(Args, Debug)]
pub struct VerifyArgs {
    /// Name of the app
    #[arg(value_name = "<App Name>")]
    pub app_name: String,
}

/// cli.py:3108-3112.
#[derive(Args, Debug)]
pub struct AchievementsArgs {
    /// Name of the app
    #[arg(value_name = "<App Name>")]
    pub app_name: String,
    /// Show undiscovered achievements (may contain spoilers)
    #[arg(long = "hidden")]
    pub show_hidden: bool,
    /// Output information in JSON format
    #[arg(long = "json")]
    pub json: bool,
}

/// cli.py:3066-3069 (hidden get-token command).
#[derive(Args, Debug)]
pub struct GetTokenArgs {
    /// Output information in JSON format
    #[arg(long = "json")]
    pub json: bool,
    /// Return fresh bearer token rather than an exchange code
    #[arg(long = "bearer")]
    pub bearer: bool,
}

/// Port of the Python LegendaryCLI class (cli.py:61-66).
///
/// Deviations from cli.py:62-65:
/// - self.logger (logging.getLogger) is replaced by the log crate macros.
/// - self.logging_queue (multiprocessing Queue for the QueueListener) is
///   replaced by the no-op ThreadedLoggingGuard from setup_threaded_logging.
/// - yes and pretty_json mirror the global flags that Python handlers read
///   from the argparse namespace (args.yes, args.pretty_json).
pub struct LegendaryCLI {
    pub core: LegendaryCore,
    /// Mirrors the global -y/--yes flag for handler prompts.
    pub yes: bool,
    /// Mirrors the global -J/--pretty-json flag for JSON output.
    pub pretty_json: bool,
}

impl LegendaryCLI {
    /// Port of LegendaryCLI.__init__ (cli.py:62-65).
    pub fn new(override_config: Option<&str>, api_timeout: Option<f64>) -> Result<Self> {
        Ok(Self {
            core: LegendaryCore::new(override_config, api_timeout)?,
            yes: false,
            pretty_json: false,
        })
    }

    /// Port of setup_threaded_logging (cli.py:67-74).
    ///
    /// Deviation: Python builds a multiprocessing Queue plus QueueListener so
    /// worker threads can log asynchronously. The log crate with env_logger is
    /// synchronous and no worker-thread logging bridge exists in this port yet,
    /// so this returns a no-op guard (main still calls stop(), as Python does).
    pub fn setup_threaded_logging(&self) -> ThreadedLoggingGuard {
        ThreadedLoggingGuard
    }

    /// Port of _resolve_aliases (cli.py:76-84): make sure aliases exist, then
    /// resolve the name via the config file first, then the cached alias map,
    /// falling back to the name itself.
    pub fn resolve_aliases(&mut self, name: &str) -> String {
        self.core.update_aliases(false);
        let name = name.trim();
        self.core
            .lgd
            .config
            .get("Legendary.aliases", name)
            .or_else(|| self.core.lgd.aliases.get(&name.to_lowercase()).cloned())
            .unwrap_or_else(|| name.to_string())
    }

    /// Port of _print_json (cli.py:86-91). Pretty output uses 2-space indent
    /// with sorted keys (serde_json Map is a BTreeMap, so keys sort by default).
    ///
    /// Deviation: Python default=str stringifies non-serializable values; here
    /// the data is already a serde Value.
    pub fn print_json(data: &Value, pretty: bool) {
        let out = if pretty {
            serde_json::to_string_pretty(data)
        } else {
            serde_json::to_string(data)
        };
        match out {
            Ok(text) => println!("{text}"),
            Err(err) => error!("Failed to serialize JSON output: {err:?}"),
        }
    }

    /// Port of the auth handler (cli.py:93-208).
    ///
    /// Deviations:
    /// - cli.py:174 branches on webview_available; this port has no webview
    ///   crate (see utils::webview_login), so the manual web-login flow is the
    ///   only reachable branch. no_webview and the core webview kill switch are
    ///   parsed but inert here.
    /// - cli.py:105-109 distinguishes ValueError (no saved credentials, ignored)
    ///   from InvalidCredentialsError (invalidate and continue). core.rs _login
    ///   already logs invalid credentials/HTTP errors and returns false, so only
    ///   the no-credentials case arrives as Err, ignored as in Python.
    /// - cli.py:131 contains a bug (not-exists AND is-dir is always false); it
    ///   is preserved verbatim.
    /// - cli.py:137 os.path.realpath becomes canonicalize with a fallback to the
    ///   literal join when the path does not exist (Python realpath does not
    ///   fail on missing paths).
    /// - logger.fatal (cli.py:202) maps to error! (the log crate has no fatal).
    /// - Empty stdin at the interactive prompt: Python raises EOFError; here the
    ///   empty line follows the quit path.
    pub fn auth(&mut self, args: &AuthArgs) -> Result<()> {
        // cli.py:94-97
        if args.auth_delete {
            self.core.lgd.invalidate_userdata();
            info!("User data deleted.");
            return Ok(());
        }

        // cli.py:99-109
        info!("Testing existing login data if present...");
        match self.core.login(false) {
            Ok(true) => {
                info!(
                    "Stored credentials are still valid, if you wish to switch to a different account, run {:?} and try again.",
                    "legendary auth --delete"
                );
                return Ok(());
            }
            Ok(false) => {}
            // ValueError in Python: no saved credentials; ignored.
            Err(_) => {}
        }

        // cli.py:111-113: force an update check and notice for API changes
        self.core.check_for_updates(true)?;
        self.core.force_show_update = true;

        // cli.py:115-163: import from the Epic Games Launcher
        if args.import_egs_auth {
            // cli.py:116-150: locate the EGL appdata path (Wine prefix on Linux)
            if self.core.egl.appdata_path.is_none() {
                let mut egl_wine_pfx: Option<PathBuf> = None;
                let lutris_wine_pfx = expanduser("~/Games/epic-games-store");
                if lutris_wine_pfx.exists() {
                    info!("Found Lutris EGL WINE prefix at {:?}", lutris_wine_pfx);
                    // cli.py:122: get_boolean_choice has no default in Python;
                    // empty input is falsy there, false is the closest mapping.
                    if self.yes
                        || get_boolean_choice("Do you want to use the Lutris install?", false)
                            .unwrap_or(false)
                    {
                        egl_wine_pfx = Some(lutris_wine_pfx);
                    }
                }

                let egl_wine_pfx = match egl_wine_pfx {
                    Some(prefix) => prefix,
                    None => {
                        info!("Please enter the path to the Wine prefix that has EGL installed");
                        let mut input = String::new();
                        io::stdin().read_line(&mut input)?;
                        let input = input.trim();
                        if input.is_empty() {
                            println!("Empty input, quitting...");
                            std::process::exit(0);
                        }
                        // cli.py:131 bug preserved: not-exists AND is-dir never holds.
                        let path = Path::new(input);
                        if !path.exists() && path.is_dir() {
                            println!("Path is invalid (does not exist)!");
                            std::process::exit(1);
                        }
                        path.to_path_buf()
                    }
                };

                // cli.py:135-143
                let egl_appdata = (|| -> Result<PathBuf> {
                    let registry = read_registry(&egl_wine_pfx.to_string_lossy());
                    let wine_folders = get_shell_folders(&registry, &egl_wine_pfx.to_string_lossy());
                    let local_appdata = wine_folders
                        .get("Local AppData")
                        .ok_or_else(|| anyhow!("wine folders have no Local AppData"))?;
                    let joined = Path::new(local_appdata)
                        .join("EpicGamesLauncher")
                        .join("Saved")
                        .join("Config")
                        .join("Windows");
                    // realpath does not fail on missing paths in Python; fall back
                    // to the literal join when canonicalize fails.
                    Ok(std::fs::canonicalize(&joined).unwrap_or(joined))
                })();
                let egl_appdata = match egl_appdata {
                    Ok(path) => path,
                    Err(err) => {
                        error!("Got exception when trying to read WINE registry: {err:?}");
                        error!("Make sure you are specifying a valid wine prefix.");
                        std::process::exit(1);
                    }
                };

                // cli.py:145-150
                if !egl_appdata.exists() {
                    error!("Wine prefix does not have EGL appdata path at {:?}", egl_appdata);
                    std::process::exit(0);
                }
                info!("Using EGL appdata path at {:?}", egl_appdata);
                self.core.egl.appdata_path = Some(egl_appdata);
            }

            // cli.py:152-163
            info!("Importing login session from the Epic Launcher...");
            match self.core.auth_import() {
                Ok(true) => {
                    info!("Successfully imported login session from EGS!");
                    let display = self
                        .core
                        .lgd
                        .userdata()
                        .and_then(|userdata| userdata.get("displayName"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    info!("Now logged in as user {:?}", display);
                    return Ok(());
                }
                Ok(false) => {
                    warn!("Login session from EGS seems to no longer be valid.");
                    std::process::exit(1);
                }
                Err(err) => {
                    error!("No EGS login session found, please login manually. (Exception: {err:?})");
                    std::process::exit(1);
                }
            }
        }

        // cli.py:165-199: gather an exchange token or authorization code.
        // The cli.py:169-193 webview branch is omitted: no webview crate in this
        // port, so the manual flow below is always used (see module docs).
        let mut exchange_token = String::new();
        let mut auth_code = String::new();
        if args.auth_code.is_none() && args.session_id.is_none() && args.ex_token.is_none() {
            println!("Please login via the epic web login!");
            let url = "https://legendary.gl/epiclogin";
            // cli.py:178 webbrowser.open
            let _ = open::that(url);
            println!("If the web page did not open automatically, please manually open the following URL: {url}");
            let mut input = String::new();
            io::stdin().read_line(&mut input)?;
            auth_code = input.trim().to_string();
            // cli.py:182-186: accept a pasted JSON body or a quoted code value.
            // (Python would raise IndexError on empty input; empty falls through
            // to the missing-code check below instead.)
            if auth_code.starts_with('{') {
                let parsed: Value = serde_json::from_str(&auth_code)?;
                auth_code = parsed
                    .get("authorizationCode")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("JSON response has no authorizationCode"))?
                    .to_string();
            } else {
                auth_code = auth_code.trim_matches('"').to_string();
            }
        } else if let Some(session_id) = &args.session_id {
            // cli.py:194-195
            exchange_token = self.core.auth_sid(session_id)?;
        } else if let Some(code) = &args.auth_code {
            // cli.py:196-197
            auth_code = code.clone();
        } else if let Some(token) = &args.ex_token {
            // cli.py:198-199
            exchange_token = token.clone();
        }

        // cli.py:201-203
        if exchange_token.is_empty() && auth_code.is_empty() {
            error!("No exchange token/authorization code, cannot login.");
            return Ok(());
        }

        // cli.py:205-208
        let logged_in = (!exchange_token.is_empty()
            && self.core.auth_ex_token(&exchange_token))
            || (!auth_code.is_empty() && self.core.auth_code(&auth_code));
        if logged_in {
            let display = self
                .core
                .lgd
                .userdata()
                .and_then(|userdata| userdata.get("displayName"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            info!("Successfully logged in as {:?}", display);
        } else {
            error!("Login attempt failed, please see log for details.");
        }
        Ok(())
    }
}

/// Mirrors Python os.path.expanduser for the ~ prefix. The lgndry.rs home_dir
/// helper is private, so this local copy follows the same HOME/USERPROFILE logic.
fn expanduser(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .unwrap_or_default();
        return Path::new(&home).join(rest);
    }
    Path::new(path).to_path_buf()
}

/// cli.py:3153-3158: fill in the platform default or warn about an invalid one.
fn normalize_platform(config_default: Option<&str>, platform: &mut Option<String>) {
    let os_default = if cfg!(target_os = "macos") {
        "Mac"
    } else {
        "Windows"
    };
    match platform.as_deref() {
        None | Some("") => {
            *platform = Some(config_default.unwrap_or(os_default).to_string());
        }
        Some(value) if value != "Win32" && value != "Windows" && value != "Mac" => {
            warn!(
                "Platform {:?} may be invalid. Valid ones are: Windows, Win32, Mac.",
                value
            );
        }
        Some(_) => {}
    }
}

/// cli.py:3120-3134: top-level help, plus per-command help for -H/--full-help.
/// Python skips alias commands and get-token in full help; in the clap mapping
/// only get-token is a separate hidden subcommand (aliases belong to their
/// parent command), so skipping hidden subcommands matches Python.
fn print_help(full: bool) {
    let mut cmd = Cli::command();
    let _ = cmd.print_help();
    if !full {
        return;
    }
    println!("Individual command help:");
    let names: Vec<String> = cmd
        .get_subcommands()
        .filter(|sub| !sub.is_hide_set())
        .map(|sub| sub.get_name().to_string())
        .collect();
    for name in names {
        println!();
        println!("Command: {name}");
        if let Some(sub) = cmd.find_subcommand_mut(&name) {
            let _ = sub.print_help();
        }
    }
}

/// cli.py:3135-3140: Windows double-click notice (no-op on other platforms).
#[cfg(windows)]
fn show_double_clicked_notice() {
    if crate::lfs::windows_helpers::double_clicked() {
        println!("Please note that this is not the intended way to run Legendary.");
        println!("Follow https://github.com/derrod/legendary/wiki/Setup-Instructions to set it up properly");
        let _ = std::process::Command::new("cmd")
            .args(["/K", "echo>nul"])
            .spawn();
    }
}

#[cfg(not(windows))]
fn show_double_clicked_notice() {}

/// Binary entry equivalent of cli.py main() (cli.py:2719-3256).
///
/// Deviations: see module docs (UTF-8 stdout reconfigure, KeyboardInterrupt,
/// env-var defaults, per-platform option visibility, -y placement). Errors are
/// printed and exit with code 1, mirroring an uncaught Python exception.
pub fn main() {
    if let Err(err) = run() {
        eprintln!("Error: {err:?}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    // cli.py:2720-2722: stdout is UTF-8 by default in Rust; no reconfigure.
    let mut cli = Cli::parse();

    // cli.py:54-57: basicConfig equivalent, raised to DEBUG by -v.
    init_logging(cli.debug);

    // cli.py:3116-3118
    if cli.version {
        println!("legendary version {:?}, codename {:?}", VERSION, CODENAME);
        return Ok(());
    }

    // cli.py:3120-3141
    if cli.command.is_none() || cli.full_help {
        print_help(cli.full_help);
        if !cli.full_help {
            show_double_clicked_notice();
        }
        return Ok(());
    }

    // cli.py:3160-3163: -y/--yes captured in the launch extra arguments.
    if let Some(CliCommand::Launch(launch)) = &mut cli.command {
        let had_yes = launch.extra.iter().any(|arg| arg == "-y" || arg == "--yes");
        launch.extra.retain(|arg| arg != "-y" && arg != "--yes");
        if had_yes {
            cli.yes = true;
        }
    }

    // cli.py:3143-3144
    let mut cli_app = LegendaryCLI::new(cli.config_file.as_deref(), Some(cli.api_timeout))?;
    cli_app.yes = cli.yes;
    cli_app.pretty_json = cli.pretty_json;
    let logging_queue = cli_app.setup_threaded_logging();

    // cli.py:3146-3151
    apply_config_log_level(cli_app.core.lgd.config.get("Legendary", "log_level"));

    // cli.py:3153-3158
    let default_platform = cli_app.core.lgd.config.get("Legendary", "default_platform");
    match &mut cli.command {
        Some(CliCommand::Install(args)) => normalize_platform(default_platform.as_deref(), &mut args.platform),
        Some(CliCommand::List(args)) => normalize_platform(default_platform.as_deref(), &mut args.platform),
        Some(CliCommand::ListFiles(args)) => normalize_platform(default_platform.as_deref(), &mut args.platform),
        Some(CliCommand::Import(args)) => normalize_platform(default_platform.as_deref(), &mut args.platform),
        Some(CliCommand::Info(args)) => normalize_platform(default_platform.as_deref(), &mut args.platform),
        _ => {}
    }

    // cli.py:3219-3226: suppress the update note for machine-readable output.
    let disable_update_message = match &cli.command {
        Some(CliCommand::Launch(args)) => args.json,
        Some(CliCommand::List(args)) => args.json || args.tsv || args.csv,
        Some(CliCommand::ListInstalled(args)) => args.json || args.tsv || args.csv,
        Some(CliCommand::ListFiles(args)) => args.json || args.tsv || args.csv,
        Some(CliCommand::Status(args)) => args.json,
        Some(CliCommand::Info(args)) => args.json,
        Some(CliCommand::GetToken(args)) => args.json,
        Some(CliCommand::Achievements(args)) => args.json,
        _ => false,
    };

    // cli.py:3167-3215: dispatch. Python catches KeyboardInterrupt here; this
    // port has no signal handling (see module docs).
    match &cli.command {
        Some(CliCommand::Auth(args)) => cli_app.auth(args)?,
        Some(CliCommand::List(args)) => cli_app.list_games(args)?,
        Some(CliCommand::ListInstalled(args)) => cli_app.list_installed(args)?,
        Some(CliCommand::Launch(args)) => cli_app.launch_game(args)?,
        Some(CliCommand::Install(args)) => cli_app.install_game(args)?,
        Some(CliCommand::Uninstall(args)) => cli_app.uninstall_game(args)?,
        Some(CliCommand::ListFiles(args)) => cli_app.list_files(args)?,
        Some(CliCommand::ListSaves(args)) => cli_app.list_saves(args)?,
        Some(CliCommand::DownloadSaves(args)) => cli_app.download_saves(args)?,
        Some(CliCommand::SyncSaves(args)) => cli_app.sync_saves(args)?,
        Some(CliCommand::CleanSaves(args)) => cli_app.clean_saves(args)?,
        Some(CliCommand::Verify(args)) => cli_app.verify_game(args, true, false, false)?,
        Some(CliCommand::Import(args)) => cli_app.import_game(args)?,
        Some(CliCommand::EglSync(args)) => cli_app.egs_sync(args)?,
        Some(CliCommand::Status(args)) => cli_app.status(args)?,
        Some(CliCommand::Info(args)) => cli_app.info(args)?,
        Some(CliCommand::Alias(args)) => cli_app.alias(args)?,
        Some(CliCommand::Cleanup(args)) => cli_app.cleanup(args)?,
        Some(CliCommand::Activate(args)) => cli_app.activate(args)?,
        Some(CliCommand::GetToken(args)) => cli_app.get_token(args)?,
        Some(CliCommand::EosOverlay(args)) => cli_app.manage_eos_overlay(args)?,
        Some(CliCommand::Crossover(args)) => cli_app.crossover_setup(args)?,
        Some(CliCommand::Move(args)) => cli_app.r#move(args)?,
        Some(CliCommand::Achievements(args)) => cli_app.achievements(args)?,
        None => return Ok(()),
    }

    // cli.py:3228-3247: LGD update notice.
    if !disable_update_message
        && cli_app.core.update_available
        && cli_app.core.update_notice_enabled()
    {
        if let Some(update_info) = cli_app.core.get_update_info()? {
            println!();
            println!("Legendary update available!");
            let version = update_info
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let name = update_info.get("name").and_then(Value::as_str).unwrap_or_default();
            println!("- New version: {version} - {name:?}");
            let summary = update_info
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let gh_url = update_info
                .get("gh_url")
                .and_then(Value::as_str)
                .unwrap_or_default();
            println!("- Release summary:");
            println!("{summary}");
            println!("- Release URL: {gh_url}");
            if update_info.get("critical").and_then(Value::as_bool).unwrap_or(false) {
                println!("! This update is recommended as it fixes major issues.");
            }
            if !is_windows_mac_or_pyi() {
                println!("If you installed legendary via a package manager it may take some time for the update to become available.");
            } else if let Some(downloads) = update_info.get("downloads").and_then(Value::as_object) {
                let dl_platform = if cfg!(target_os = "macos") {
                    "macos"
                } else if cfg!(target_os = "linux") {
                    "linux"
                } else {
                    "windows"
                };
                if let Some(url) = downloads.get(dl_platform).and_then(Value::as_str) {
                    println!();
                    println!("- Download URL: {url}");
                }
            }
        }
    }

    // cli.py:3248-3252: EOS overlay update notice.
    if !disable_update_message && cli_app.core.overlay_update_available {
        let old_version = cli_app
            .core
            .lgd
            .get_overlay_install_info()
            .map(|info| info.version.clone())
            .unwrap_or_default();
        let new_version = cli_app
            .core
            .lgd
            .get_cached_overlay_version()
            .get("data")
            .and_then(|data| data.get("buildVersion"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        println!();
        println!("EOS Overlay update available: {new_version} (Current: {old_version}).");
        println!("Run {:?} to update to the latest version.", "legendary eos-overlay update");
    }

    // cli.py:3254-3256
    cli_app.core.exit()?;
    logging_queue.stop();
    Ok(())
}

// ============================================================================
// TEMPORARY STUBS - replaced by task-11 sections 2-8.
//
// Dispatch-target stubs only. Private Python helpers (_launch_third_party in
// section 3, _handle_postinstall in section 4, _handle_uninstaller in section
// 5) are stubbed by their own sections, not here.
//
// Signature note: handlers take &mut self (not &self) because LegendaryCore
// methods are &mut self in this port.
// ============================================================================

/// Render one CSV/TSV line with Python csv QUOTE_MINIMAL quoting: a field
/// is quoted when it contains the delimiter, a double quote, or a newline;
/// embedded double quotes are doubled (cli.py csv.writer, excel/excel-tab
/// dialects; line endings come from println!, matching the lineterminator
/// override in cli.py).
fn csv_quote(field: &str, delimiter: char) -> String {
    if field.contains(delimiter) || field.contains('"') || field.contains('\n') || field.contains('\r') {
        let mut quoted = String::with_capacity(field.len() + 2);
        quoted.push('"');
        for ch in field.chars() {
            if ch == '"' {
                quoted.push('"');
            }
            quoted.push(ch);
        }
        quoted.push('"');
        quoted
    } else {
        field.to_string()
    }
}

/// Join already-quoted fields with the CSV/TSV delimiter.
fn csv_row(fields: &[&str], delimiter: char) -> String {
    fields
        .iter()
        .map(|field| csv_quote(field, delimiter))
        .collect::<Vec<String>>()
        .join(&delimiter.to_string())
}

/// Mirror of the private LegendaryCore.load_manifest dispatch (Python
/// core.py:1386-1390): JSON manifests (leading brace) go through
/// JSONManifest::read_all, binary ones through Manifest::read_all. The core
/// method is private, so the CLI repeats the dispatch.
fn load_cli_manifest(data: &[u8]) -> Result<Manifest> {
    if data.first() == Some(&b'{') {
        JSONManifest::read_all(data)
    } else {
        Manifest::read_all(data)
    }
}

impl LegendaryCLI {
    /// Port of list_games (cli.py:210-289).
    ///
    /// Deviations:
    /// - The --json branch serializes Game with serde (the field set matches
    ///   Python vars(game): app_name, app_title, asset_infos, base_urls,
    ///   metadata, sidecar, achievements) plus a dlcs array. Python json.dumps
    ///   (default=str) stringifies the nested GameAsset/Sidecar/Achievements
    ///   dataclasses via repr; this port emits proper nested JSON instead
    ///   (same accepted difference the print_json helper documents).
    /// - app_version(platform) returns None when the platform has no asset;
    ///   Python prints that as None in the plain output and as an empty CSV
    ///   field, which the Option mapping below preserves.
    pub fn list_games(&mut self, args: &ListArgs) -> Result<()> {
        // cli.py:211-214
        info!("Logging in...");
        if !self.core.login(false)? {
            error!("Login failed, cannot continue!");
            std::process::exit(1);
        }

        // cli.py:216-219
        if args.force_refresh {
            info!("Refreshing game list, this may take a while...");
        } else {
            info!("Getting game list... (this may take a while)");
        }

        // cli.py:221-224
        let (mut games, mut dlc_list) = self.core.get_game_and_dlc_list(
            true,
            args.platform.as_deref(),
            args.force_refresh,
            !args.include_ue,
        )?;

        // cli.py:225-231: games that cannot be installed through legendary
        let na_dlcs: HashMap<String, Vec<Game>> = if args.include_noasset {
            let (na_games, na_dlcs) = self.core.get_non_asset_library_items(false, !args.include_ue)?;
            games.extend(na_games);
            na_dlcs
        } else {
            HashMap::new()
        };

        // cli.py:233-238: sort games and dlc by name (stable, as Python sorted)
        games.sort_by(|a, b| a.app_title.to_lowercase().cmp(&b.app_title.to_lowercase()));
        for (citem_id, list) in dlc_list.iter_mut() {
            if let Some(na) = na_dlcs.get(citem_id) {
                list.extend(na.iter().cloned());
            }
            list.sort_by(|a, b| a.app_title.to_lowercase().cmp(&b.app_title.to_lowercase()));
        }

        // cli.py:240-247: csv/tsv output
        let platform = args.platform.as_deref().unwrap_or("None");
        if args.csv || args.tsv {
            let delimiter = if args.tsv { '\t' } else { ',' };
            println!("{}", csv_row(&["App name", "App title", "Version", "Is DLC"], delimiter));
            for game in &games {
                let version = game.app_version(platform).unwrap_or("");
                println!(
                    "{}",
                    csv_row(&[game.app_name.as_str(), game.app_title.as_str(), version, "False"], delimiter)
                );
                if let Some(cid) = game.catalog_item_id() {
                    if let Some(dlcs) = dlc_list.get(&cid) {
                        for dlc in dlcs {
                            let version = dlc.app_version(platform).unwrap_or("");
                            println!(
                                "{}",
                                csv_row(&[dlc.app_name.as_str(), dlc.app_title.as_str(), version, "True"], delimiter)
                            );
                        }
                    }
                }
            }
            return Ok(());
        }

        // cli.py:249-256: json output
        if args.json {
            let mut out: Vec<Value> = Vec::new();
            for game in &games {
                let mut game_value = serde_json::to_value(game).unwrap_or_default();
                let mut dlcs: Vec<Value> = Vec::new();
                if let Some(cid) = game.catalog_item_id() {
                    if let Some(list) = dlc_list.get(&cid) {
                        dlcs = list
                            .iter()
                            .map(|dlc| serde_json::to_value(dlc).unwrap_or_default())
                            .collect();
                    }
                }
                if let Some(map) = game_value.as_object_mut() {
                    map.insert("dlcs".to_string(), Value::Array(dlcs));
                }
                out.push(game_value);
            }
            Self::print_json(&Value::Array(out), self.pretty_json);
            return Ok(());
        }

        // cli.py:258-289: plain output
        println!("\nAvailable games:");
        for game in &games {
            let version = game.app_version(platform);
            println!(
                " * {} (App name: {} | Version: {})",
                game.app_title.trim(),
                game.app_name,
                version.unwrap_or("None")
            );
            // cli.py:262-272: games managed through a third-party store
            if version.map_or(true, |v| v.is_empty()) {
                if game.is_origin_game() {
                    let command = format!("legendary launch --origin {}", game.app_name);
                    println!(
                        "  - This game has to be activated, installed, and launched via Origin, use {:?} to activate and/or run the game.",
                        command
                    );
                } else if let Some(store) = game.third_party_store().filter(|s| !s.is_empty()) {
                    println!(
                        "  ! This game has to be installed through a third-party store ({}, not supported)",
                        store
                    );
                } else {
                    println!("  ! No version information (unknown cause)");
                }
            }
            // cli.py:273-282: one-time activation titles (e.g. Uplay)
            if let Some(link_type) = game.partner_link_type().filter(|t| !t.is_empty()) {
                if link_type == "ubisoft" {
                    println!(
                        "  - This game can be activated directly on your Ubisoft account and does not require legendary to install/run. This game requires Ubisoft Connect to be installed. Use {:?} and follow the instructions.",
                        "legendary activate --uplay"
                    );
                } else {
                    println!(
                        "  ! This app requires linking to a third-party account (name: {:?}, not supported)",
                        link_type
                    );
                }
            }
            // cli.py:284-287: DLCs of this game
            if let Some(cid) = game.catalog_item_id() {
                if let Some(dlcs) = dlc_list.get(&cid) {
                    for dlc in dlcs {
                        let dlc_version = dlc.app_version(platform);
                        println!(
                            "  + {} (App name: {} | Version: {})",
                            dlc.app_title,
                            dlc.app_name,
                            dlc_version.unwrap_or("None")
                        );
                        if dlc_version.map_or(true, |v| v.is_empty()) {
                            println!(
                                "   ! This DLC is either included in the base game, or not available for {}",
                                platform
                            );
                        }
                    }
                }
            }
        }

        println!("\nTotal: {}", games.len());
        Ok(())
    }

    /// Port of list_installed (cli.py:291-361).
    ///
    /// Deviations:
    /// - Python catches only ValueError from get_asset; the port warns on any
    ///   error (same pattern as the ported asset_available).
    /// - The install-size backfill skips games whose manifest file is missing
    ///   instead of crashing on load_manifest(None).
    /// - CSV booleans print True/False like the Python csv writer.
    pub fn list_installed(&mut self, args: &ListInstalledArgs) -> Result<()> {
        // cli.py:292-299
        if args.check_updates {
            info!("Logging in to check for updates...");
            if !self.core.login(false)? {
                error!("Login failed! Not checking for updates.");
            } else {
                // Update assets for all platforms currently installed
                for app_platform in self.core.get_installed_platforms() {
                    self.core.get_assets(true, Some(app_platform.as_str()))?;
                }
            }
        }

        // cli.py:301-302
        let mut games = self.core.get_installed_list(true);
        games.sort_by(|a, b| a.title.to_lowercase().cmp(&b.title.to_lowercase()));

        // cli.py:304-311
        let mut versions: HashMap<String, String> = HashMap::new();
        for game in &games {
            match self.core.get_asset(&game.app_name, Some(game.platform.as_str()), false) {
                Ok(asset) => {
                    versions.insert(game.app_name.clone(), asset.build_version);
                }
                Err(_) => {
                    warn!(
                        "Metadata for {:?} is missing, the game may have been removed from your account or not be in legendary's database yet, try rerunning the command with {:?}.",
                        game.app_name,
                        "--check-updates"
                    );
                }
            }
        }

        // cli.py:313-321: csv/tsv (only games with metadata are written)
        if args.csv || args.tsv {
            let delimiter = if args.tsv { '\t' } else { ',' };
            println!(
                "{}",
                csv_row(
                    &[
                        "App name",
                        "App title",
                        "Installed version",
                        "Available version",
                        "Update available",
                        "Install size",
                        "Install path",
                        "Platform",
                    ],
                    delimiter
                )
            );
            for game in &games {
                if let Some(available) = versions.get(&game.app_name) {
                    let update_available = if *available != game.version { "True" } else { "False" };
                    let size = game.install_size.to_string();
                    println!(
                        "{}",
                        csv_row(
                            &[
                                game.app_name.as_str(),
                                game.title.as_str(),
                                game.version.as_str(),
                                available.as_str(),
                                update_available,
                                size.as_str(),
                                game.install_path.as_str(),
                                game.platform.as_str(),
                            ],
                            delimiter
                        )
                    );
                }
            }
            return Ok(());
        }

        // cli.py:323-324: json (all installed games, DLC included)
        if args.json {
            let out: Vec<Value> = games
                .iter()
                .map(|game| serde_json::to_value(game).unwrap_or_default())
                .collect();
            Self::print_json(&Value::Array(out), self.pretty_json);
            return Ok(());
        }

        // cli.py:326-337: split DLCs off the list and group by main game
        let mut installed_dlcs: HashMap<String, Vec<InstalledGame>> = HashMap::new();
        let mut base_games: Vec<InstalledGame> = Vec::new();
        for mut game in games {
            if !game.is_dlc {
                base_games.push(game);
                continue;
            }
            let dlc = self.core.get_game(&game.app_name, false, None)?;
            let main_app = dlc.as_ref().and_then(|game| {
                game.metadata
                    .get("mainGameItem")?
                    .get("releaseInfo")?
                    .get(0)?
                    .get("appId")?
                    .as_str()
            });
            match main_app {
                Some(main_app) => installed_dlcs
                    .entry(main_app.to_string())
                    .or_default()
                    .push(game),
                None => {
                    warn!(
                        "DLC {:?} is missing metadata for some reason. Running {:?} may fix this.",
                        game.app_name,
                        "legendary list-games"
                    );
                }
            }
        }

        // cli.py:339-359
        println!("\nInstalled games:");
        for game in base_games.iter_mut() {
            // cli.py:341-345: backfill a missing install size
            if game.install_size == 0 && self.core.lgd.lock_installed() {
                debug!("Updating missing size for {}", game.app_name);
                if let Some(data) = self.core.get_installed_manifest(&game.app_name)?.0 {
                    let manifest = load_cli_manifest(&data)?;
                    let total: u64 = manifest
                        .file_manifest_list
                        .elements
                        .iter()
                        .map(|fm| fm.file_size)
                        .sum();
                    game.install_size = total as i64;
                    self.core.install_game(game)?;
                }
            }

            println!(
                " * {} (App name: {} | Version: {} | Platform: {} | {:.2} GiB)",
                game.title,
                game.app_name,
                game.version,
                game.platform,
                game.install_size as f64 / (1024.0 * 1024.0 * 1024.0)
            );
            if args.include_dir {
                println!("  + Location: {}", game.install_path);
            }
            if !Path::new(&game.install_path).exists() {
                println!(
                    "  ! Game does no longer appear to be installed (directory {:?} missing)!",
                    game.install_path
                );
            } else if let Some(available) = versions.get(&game.app_name) {
                if *available != game.version {
                    println!(
                        "  -> Update available! Installed: {}, Latest: {}",
                        game.version,
                        available
                    );
                }
            }
            if let Some(dlcs) = installed_dlcs.get(&game.app_name) {
                for dlc in dlcs {
                    println!(
                        "  + {} (App name: {} | Version: {}) | {:.2} GiB)",
                        dlc.title,
                        dlc.app_name,
                        dlc.version,
                        dlc.install_size as f64 / (1024.0 * 1024.0 * 1024.0)
                    );
                    if let Some(available) = versions.get(&dlc.app_name) {
                        if *available != dlc.version {
                            println!(
                                "   -> Update available! Installed: {}, Latest: {}",
                                dlc.version,
                                available
                            );
                        }
                    }
                }
            }
        }

        println!("\nTotal: {}", base_games.len());
        Ok(())
    }

    /// Port of list_files (cli.py:363-430).
    ///
    /// Deviations:
    /// - A missing installed manifest file logs an error and exits instead of
    ///   crashing in load_manifest(None).
    /// - --platform stays None only when no config default exists; the port
    ///   then requests the None platform like Python's f-string URL would.
    pub fn list_files(&mut self, args: &ListFilesArgs) -> Result<()> {
        // cli.py:364-365
        let mut force_download = args.force_download;
        if args.platform.is_some() {
            force_download = true;
        }

        // cli.py:367-371
        if args.override_manifest.is_none() && args.app_name.is_none() {
            println!("You must provide either a manifest url/path or app name!");
            return Ok(());
        }
        let app_name = match &args.app_name {
            Some(name) => Some(self.resolve_aliases(name)),
            None => None,
        };
        let app_name = app_name.as_deref().unwrap_or("");

        // cli.py:372-389: fetch the manifest data
        let mut manifest_secrets: HashMap<String, String> = HashMap::new();
        let manifest_data: Option<Vec<u8>> = if let Some(uri) = args.override_manifest.as_deref() {
            // cli.py:374-376
            info!("Loading manifest from {:?}", uri);
            let (data, _base_urls) = self.core.get_uri_manifest(uri)?;
            Some(data)
        } else if self.core.is_installed(app_name) && !force_download {
            // cli.py:377-379
            info!("Loading installed manifest for {:?}", app_name);
            self.core.get_installed_manifest(app_name)?.0
        } else {
            // cli.py:380-389
            info!("Logging in and downloading manifest for {:?}", app_name);
            if !self.core.login(false)? {
                error!("Login failed! Cannot continue with download process.");
                std::process::exit(1);
            }
            let game = match self.core.get_game(app_name, true, None)? {
                Some(game) => game,
                None => {
                    error!(
                        "Could not fetch metadata for {:?} (check spelling/account ownership)",
                        app_name
                    );
                    std::process::exit(1);
                }
            };
            let platform = args.platform.as_deref().unwrap_or("None");
            let (data, _base_urls, _is_preloaded, secrets) =
                self.core.get_cdn_manifest(&game, platform, false)?;
            manifest_secrets = secrets;
            Some(data)
        };

        // cli.py:391-393
        let data = match manifest_data {
            Some(data) => data,
            None => {
                error!("Installed manifest is missing for {:?}", app_name);
                std::process::exit(1);
            }
        };
        let mut manifest = load_cli_manifest(&data)?;
        if !manifest.decrypt(&manifest_secrets) {
            warn!("Manifest key wasn't found. File names will be obfuscated");
        }

        // cli.py:395-396
        let mut files = manifest.file_manifest_list.elements;
        files.sort_by(|a, b| a.filename.to_lowercase().cmp(&b.filename.to_lowercase()));

        // cli.py:398-401: an empty --install-tag keeps only tagless files
        match &args.install_tag {
            Some(tag) if !tag.is_empty() => {
                files.retain(|fm| fm.install_tags.iter().any(|t| t == tag));
            }
            Some(_) => {
                files.retain(|fm| fm.install_tags.is_empty());
            }
            None => {}
        }

        // cli.py:403-405: hashlist output
        if args.hashlist {
            for fm in &files {
                println!("{} *{}", hex::encode(&fm.hash), fm.filename);
            }
            return Ok(());
        }

        // cli.py:406-409: csv/tsv output
        if args.csv || args.tsv {
            let delimiter = if args.tsv { '\t' } else { ',' };
            println!("{}", csv_row(&["path", "hash", "size", "install_tags"], delimiter));
            for fm in &files {
                let hash_hex = hex::encode(&fm.hash);
                let size = fm.file_size.to_string();
                let tags = fm.install_tags.join("|");
                println!(
                    "{}",
                    csv_row(
                        &[fm.filename.as_str(), hash_hex.as_str(), size.as_str(), tags.as_str()],
                        delimiter
                    )
                );
            }
            return Ok(());
        }

        // cli.py:410-421: json output
        if args.json {
            let out: Vec<Value> = files
                .iter()
                .map(|fm| {
                    serde_json::json!({
                        "filename": fm.filename,
                        "sha_hash": hex::encode(&fm.hash),
                        "install_tags": fm.install_tags,
                        "file_size": fm.file_size,
                        "flags": fm.flags,
                    })
                })
                .collect();
            Self::print_json(&Value::Array(out), self.pretty_json);
            return Ok(());
        }

        // cli.py:422-430: plain output; the tag summary goes to the log so
        // it is not included when piping the file list into a file.
        let mut install_tags: BTreeSet<String> = BTreeSet::new();
        for fm in &files {
            println!("{}", fm.filename);
            for tag in &fm.install_tags {
                install_tags.insert(tag.clone());
            }
        }
        if !install_tags.is_empty() {
            info!(
                "Install tags: {}",
                install_tags.into_iter().collect::<Vec<String>>().join(", ")
            );
        }
        Ok(())
    }

    /// Port of list_saves (cli.py:432-453).
    pub fn list_saves(&mut self, args: &ListSavesArgs) -> Result<()> {
        // cli.py:433-435
        if !self.core.login(false)? {
            error!("Login failed! Cannot continue with download process.");
            std::process::exit(1);
        }
        // cli.py:436-438: update game metadata
        debug!("Refreshing games list...");
        let _ = self.core.get_game_and_dlc_list(true, None, false, true)?;
        // cli.py:439-441
        info!("Getting list of saves...");
        let app_name = self.resolve_aliases(&args.app_name);
        let saves = self.core.get_save_games(&app_name)?;

        // cli.py:442-453
        println!("Save games:");
        let mut last_app = String::new();
        let mut sorted: Vec<&SaveGameFile> = saves.iter().collect();
        sorted.sort_by(|a, b| {
            format!("{}{}", a.app_name, a.manifest_name)
                .cmp(&format!("{}{}", b.app_name, b.manifest_name))
        });
        for save in sorted {
            if save.app_name != last_app {
                let game_title = match self.core.get_game(&save.app_name, false, None)? {
                    Some(game) => game.app_title,
                    None => "Unknown".to_string(),
                };

                last_app = save.app_name.clone();
                println!("- {} ({:?})", game_title, save.app_name);
            }
            println!(" + {}", save.manifest_name);
        }
        Ok(())
    }

    /// Port of download_saves (cli.py:455-460): thin wrapper over the core
    /// method; the empty manifest_name/save_dir arguments mean all manifests
    /// into the default per-game subfolder, matching the Python defaults.
    pub fn download_saves(&mut self, args: &DownloadSavesArgs) -> Result<()> {
        // cli.py:456-458
        if !self.core.login(false)? {
            error!("Login failed! Cannot continue with download process.");
            std::process::exit(1);
        }
        // cli.py:459
        let install_dir = self.core.get_default_install_dir("Windows");
        info!("Downloading saves to {:?}", install_dir);
        // cli.py:460
        let app_name = self.resolve_aliases(&args.app_name);
        self.core.download_saves(&app_name, "", "", false)?;
        Ok(())
    }

    /// Port of clean_saves (cli.py:462-467).
    pub fn clean_saves(&mut self, args: &CleanSavesArgs) -> Result<()> {
        // cli.py:463-465
        if !self.core.login(false)? {
            error!("Login failed! Cannot continue with download process.");
            std::process::exit(1);
        }
        // cli.py:466-467
        info!("Cleaning saves...");
        let app_name = self.resolve_aliases(&args.app_name);
        self.core.clean_saves(&app_name, args.delete_incomplete)?;
        Ok(())
    }

    /// Port of sync_saves (cli.py:469-592).
    ///
    /// Deviations:
    /// - igame.save_path is None only when the install-data lock could not be
    ///   acquired; Python would crash in os.walk(None) there, the port passes
    ///   an empty path (no local files found).
    /// - A forced download without a remote save warns and skips instead of
    ///   raising the Python KeyError from latest_save[app_name].
    /// - create_dir_all stands in for os.makedirs (idempotent; the exists()
    ///   guard above already mirrors Python).
    pub fn sync_saves(&mut self, args: &SyncSavesArgs) -> Result<()> {
        // cli.py:470-472
        if !self.core.login(false)? {
            error!("Login failed! Cannot continue with download process.");
            std::process::exit(1);
        }

        // cli.py:474-481
        let mut igames = self.core.get_installed_list(false);
        let app_name: Option<String> = if args.app_name.is_empty() {
            None
        } else {
            let resolved = self.resolve_aliases(&args.app_name);
            match self.core.get_installed_game(&resolved, false) {
                Some(igame) => {
                    igames = vec![igame];
                    Some(resolved)
                }
                None => {
                    error!("Game not installed: {:?}", resolved);
                    std::process::exit(1);
                }
            }
        };

        // cli.py:483-489: available saves, the newest per game wins
        let saves = self.core.get_save_games(app_name.as_deref().unwrap_or(""))?;
        let mut saves_sorted: Vec<&SaveGameFile> = saves.iter().collect();
        saves_sorted.sort_by_key(|save| save.datetime);
        let mut latest_save: HashMap<String, SaveGameFile> = HashMap::new();
        for save in saves_sorted {
            latest_save.insert(save.app_name.clone(), save.clone());
        }
        info!("Got {} remote save game(s)", latest_save.len());

        // cli.py:491-592: evaluate the current save state for each game
        for mut igame in igames {
            let game = self.core.get_game(&igame.app_name, false, None)?;
            let supports_cloud_saves = game.as_ref().map_or(
                false,
                |game| game.supports_cloud_saves() || game.supports_mac_cloud_saves(),
            );
            if !supports_cloud_saves {
                // cli.py:495-497: should never happen unless support was removed
                if latest_save.contains_key(&igame.app_name) {
                    warn!(
                        "{:?} has remote save(s) but does not support cloud saves?!",
                        igame.app_name
                    );
                }
                continue;
            }

            info!("Checking {:?} ({:?})", igame.title, igame.app_name);

            // cli.py:501-508: override save path only in single-app mode
            let save_path_override = args.save_path.as_deref().filter(|path| !path.is_empty());
            if app_name.is_some() && save_path_override.is_some() {
                if !self.core.lgd.lock_installed() {
                    error!("Unable to lock install data, cannot modify save path.");
                    break;
                }
                info!(
                    "Overriding save path with {:?}...",
                    save_path_override.unwrap_or("")
                );
                igame.save_path = args.save_path.clone();
                let _ = self.core.lgd.set_installed_game(&igame.app_name, &igame);
            }

            // cli.py:510-541: compute/confirm the save path when unset
            if igame.save_path.is_none() && self.core.lgd.lock_installed() {
                if self.yes && !args.accept_path {
                    info!("Save path for this title has not been set, skipping due to --yes");
                    continue;
                }

                let computed = self.core.get_save_path(&igame.app_name, &igame.platform)?;
                info!("Computed save path: {:?}", computed);

                // cli.py:521-530
                let mut yn = false;
                if computed.contains('%') || computed.contains('{') {
                    warn!("Path contains unprocessed variables, please enter the correct path manually.");
                    // When accept_path is set we do not fall back to interactive mode.
                    if args.accept_path {
                        continue;
                    }
                } else if args.accept_path {
                    yn = true;
                } else {
                    yn = get_boolean_choice("Is this correct?", true).unwrap_or(false);
                }

                let mut save_path = computed;
                if !yn {
                    // cli.py:533: input() strips only the trailing newline.
                    let mut line = String::new();
                    io::stdin().read_line(&mut line)?;
                    let line = line.trim_end_matches(['\r', '\n']).to_string();
                    if line.is_empty() {
                        info!("Empty input, skipping...");
                        continue;
                    }
                    save_path = line;
                }

                // cli.py:538-541
                if !Path::new(&save_path).exists() {
                    std::fs::create_dir_all(&save_path)?;
                }
                igame.save_path = Some(save_path);
                let _ = self.core.lgd.set_installed_game(&igame.app_name, &igame);
            }

            // cli.py:543
            let save_path = igame.save_path.as_deref().unwrap_or("");
            let (res, (dt_l, dt_r)) =
                self.core.check_savegame_state(save_path, latest_save.get(&igame.app_name))?;

            // cli.py:545-547
            if res == SaveGameStatus::NoSave {
                info!("No cloud or local savegame found.");
                continue;
            }

            // cli.py:549-551
            if res == SaveGameStatus::SameAge && !(args.force_upload || args.force_download) {
                info!(
                    "Save game for {:?} is up to date, skipping...",
                    igame.title
                );
                continue;
            }

            // cli.py:553-573: remote newer, or download forced
            if (res == SaveGameStatus::RemoteNewer && !args.force_upload) || args.force_download {
                if res == SaveGameStatus::RemoteNewer {
                    info!("Cloud save for {:?} is newer:", igame.title);
                    match &dt_r {
                        Some(dt) => info!("- Cloud save date: {}", dt.format("%Y-%m-%d %H:%M:%S")),
                        None => info!("- Cloud save date: N/A"),
                    }
                    match &dt_l {
                        Some(dt) => info!("- Local save date: {}", dt.format("%Y-%m-%d %H:%M:%S")),
                        None => info!("- Local save date: N/A"),
                    }
                }

                if args.upload_only {
                    info!("Save game downloading is disabled, skipping...");
                    continue;
                }

                if !self.yes && !args.force_download {
                    if !get_boolean_choice("Download cloud save?", true).unwrap_or(false) {
                        info!("Not downloading...");
                        continue;
                    }
                }

                info!("Downloading remote savegame...");
                // Python indexes latest_save here (KeyError when there is no
                // remote save); the port warns and skips instead.
                let manifest_name = match latest_save.get(&igame.app_name) {
                    Some(save) => save.manifest_name.clone(),
                    None => {
                        warn!(
                            "No remote save for {:?} to download; skipping",
                            igame.app_name
                        );
                        continue;
                    }
                };
                self.core.download_saves(
                    &igame.app_name,
                    &manifest_name,
                    igame.save_path.as_deref().unwrap_or(""),
                    true,
                )?;
            } else if res == SaveGameStatus::LocalNewer || args.force_upload {
                // cli.py:574-592: local newer, or upload forced
                if res == SaveGameStatus::LocalNewer {
                    info!("Local save for {:?} is newer", igame.title);
                    match &dt_r {
                        Some(dt) => info!("- Cloud save date: {}", dt.format("%Y-%m-%d %H:%M:%S")),
                        None => info!("- Cloud save date: N/A"),
                    }
                    match &dt_l {
                        Some(dt) => info!("- Local save date: {}", dt.format("%Y-%m-%d %H:%M:%S")),
                        None => info!("- Local save date: N/A"),
                    }
                }

                if args.download_only {
                    info!("Save game uploading is disabled, skipping...");
                    continue;
                }

                if !self.yes && !args.force_upload {
                    if !get_boolean_choice("Upload local save?", true).unwrap_or(false) {
                        info!("Not uploading...");
                        continue;
                    }
                }
                info!("Uploading local savegame...");
                self.core.upload_save(
                    &igame.app_name,
                    igame.save_path.as_deref().unwrap_or(""),
                    dt_l.map(|dt| dt.timestamp()),
                    args.disable_filters,
                )?;
            }
        }

        Ok(())
    }
}

impl LegendaryCLI {

    /// Port of the launch handler (cli.py:594-744).
    ///
    /// Deviations:
    /// - The LGDRY_* environment defaults (cli.py:2909, 2926, 2929, 2932) are
    ///   applied here via std::env because clap has no env feature (module
    ///   docs). An invalid LGDRY_NO_WINE value exits 1; Python raises
    ///   ValueError from strtobool while building the parser.
    /// - cli.py:599-601 assigns reset/download/disable_version_check onto the
    ///   argparse namespace (Namespace accepts arbitrary attributes) and
    ///   passes it to crossover_setup; the port builds the equivalent
    ///   CrossoverArgs with the intended false flags. crossover_setup is the
    ///   section 8 stub until that section lands.
    /// - Python exit(1) calls are kept as std::process::exit(1) so the
    ///   process state matches.
    /// - get_asset failures cover the ValueError of cli.py:643-645 (anyhow
    ///   errors are not matchable); login and get_launch_parameters errors
    ///   propagate to main (error + exit 1) where Python would raise.
    /// - The addon metadata chain of cli.py:611 raises KeyError when the
    ///   mainGameItem appId is missing; the port reports and exits 1.
    /// - cli.py:744 spawns the game with subprocess.Popen without waiting and
    ///   shell=True on Windows. Per the task instructions this port waits
    ///   with std::process::Command::status and propagates a non-zero exit
    ///   status, launching the executable directly (no cmd.exe wrapper).
    /// - The merged environment is rebuilt from std::env::vars plus the
    ///   parameter environment. Because std inherits the parent environment,
    ///   the popped WINEPREFIX of the CrossOver case (cli.py:705) is
    ///   mirrored with Command::env_remove.
    /// - Environment override listings render with sorted keys (serde_json
    ///   maps) instead of Python dict insertion order.
    pub fn launch_game(&mut self, args: &LaunchArgs) -> Result<()> {
        // cli.py:595: resolve aliases (including the update_aliases effect).
        let mut app_name = self.resolve_aliases(&args.app_name);
        let mut addon_app_name: Option<String> = None;

        // cli.py:598-601: interactive CrossOver setup on macOS.
        if args.crossover && cfg!(target_os = "macos") {
            let cx_args = CrossoverArgs {
                app_name: Some(args.app_name.clone()),
                reset: false,
                download: false,
                disable_version_check: false,
                crossover_app: args.crossover_app.clone(),
                crossover_bottle: args.crossover_bottle.clone(),
            };
            self.crossover_setup(&cx_args)?;
        }

        // cli.py:2909, 2926, 2929, 2932: LGDRY_* environment defaults that
        // Python argparse resolves when building the parser.
        let wrapper = args
            .wrapper
            .clone()
            .or_else(|| std::env::var("LGDRY_WRAPPER").ok())
            .filter(|value| !value.is_empty());
        let wine_bin = args
            .wine_bin
            .clone()
            .or_else(|| std::env::var("LGDRY_WINE_BINARY").ok())
            .filter(|value| !value.is_empty());
        let wine_pfx = args
            .wine_pfx
            .clone()
            .or_else(|| std::env::var("LGDRY_WINE_PREFIX").ok())
            .filter(|value| !value.is_empty());
        let no_wine = args.no_wine
            || match std::env::var("LGDRY_NO_WINE") {
                Ok(value) => match strtobool(&value) {
                    Ok(parsed) => parsed != 0,
                    Err(reason) => {
                        error!("Invalid LGDRY_NO_WINE value: {:?}", reason);
                        std::process::exit(1);
                    }
                },
                Err(_) => false,
            };

        // cli.py:603-604: Origin/Ubisoft titles launch through the URI path.
        if args.origin || args.ubisoft {
            return self._launch_third_party(
                args,
                wrapper.as_deref(),
                wine_bin.as_deref(),
                wine_pfx.as_deref(),
                no_wine,
            );
        }

        // cli.py:606-612: a launchable addon launches its base game instead.
        let mut igame = self.core.get_installed_game(&app_name, false);
        if igame.as_ref().map_or(true, |game| game.executable.is_empty()) {
            if let Some(game) = self.core.get_game(&app_name, false, None)? {
                if game.is_launchable_addon() {
                    // cli.py:611 raises KeyError when the chain is missing.
                    let main_app = game
                        .metadata
                        .get("mainGameItem")
                        .and_then(|item| item.get("releaseInfo"))
                        .and_then(|release| release.get(0))
                        .and_then(|info| info.get("appId"))
                        .and_then(|app_id| app_id.as_str());
                    match main_app {
                        Some(main_app) => {
                            addon_app_name = Some(app_name.clone());
                            app_name = main_app.to_string();
                            igame = self.core.get_installed_game(&app_name, false);
                        }
                        None => {
                            error!(
                                "Game {:?} is a launchable addon but its metadata has no mainGameItem appId",
                                app_name
                            );
                            std::process::exit(1);
                        }
                    }
                }
            }
        }

        // cli.py:614-616
        let igame = match igame {
            Some(igame) => igame,
            None => {
                error!("Game {} is not currently installed!", app_name);
                std::process::exit(1);
            }
        };

        // cli.py:618-620
        if igame.is_dlc && igame.executable.is_empty() {
            error!(
                "{} is DLC without an executable; please launch the base game instead!",
                app_name
            );
            std::process::exit(1);
        }

        // cli.py:622-624 (logger.fatal maps to error!, module docs)
        if !Path::new(&igame.install_path).exists() {
            error!(
                "Install directory {:?} appears to be deleted, cannot launch {}!",
                igame.install_path, app_name
            );
            std::process::exit(1);
        }

        // cli.py:626-629: remove the config section and return. Python never
        // writes the config in launch_game, so the change stays in memory;
        // ConfigParser.remove_section has no read_only guard.
        if args.reset_defaults {
            info!("Removing configuration section for {:?}...", app_name);
            let _ = self.core.lgd.config.ini.remove_section(&app_name);
            return Ok(());
        }

        // cli.py:632: the offline flag ORs with the per-game config.
        let offline = args.offline || self.core.is_offline_game(&app_name);

        // cli.py:633-649: login and version check for online launches.
        if !offline {
            info!("Logging in...");
            if !self.core.login(false)? {
                error!("Login failed, cannot continue!");
                std::process::exit(1);
            }

            if !args.skip_version_check && !self.core.is_noupdate_game(&app_name) {
                info!("Checking for updates...");
                // cli.py:642-645: ValueError means missing metadata; anyhow
                // errors are not matchable, so every failure is treated the
                // same way.
                let latest = match self.core.get_asset(&app_name, Some(igame.platform.as_str()), true) {
                    Ok(asset) => asset,
                    Err(_) => {
                        error!("Metadata for {:?} does not exist, cannot launch!", app_name);
                        std::process::exit(1);
                    }
                };

                if latest.build_version != igame.version {
                    error!("Game is out of date, please update or launch with update check skipping!");
                    std::process::exit(1);
                }
            }
        }

        // cli.py:651-659
        let params = self.core.get_launch_parameters(
            &app_name,
            offline,
            args.user_name_override.as_deref(),
            Some(args.extra.clone()),
            wine_bin.as_deref(),
            wine_pfx.as_deref(),
            args.language.as_deref(),
            wrapper.as_deref(),
            no_wine,
            args.executable_override.as_deref(),
            args.crossover_app.as_deref(),
            args.crossover_bottle.as_deref(),
            addon_app_name.as_deref(),
        )?;

        // cli.py:661-685: store launch defaults in the per-app config.
        // Python config[app_name] = dict() replaces the section contents
        // (configparser __setitem__), mirrored by removing the section
        // first; LGDConf.set recreates it per key. Nothing reaches disk:
        // Python never calls config.write in launch_game.
        if args.set_defaults {
            let config = &mut self.core.lgd.config;
            if !config.read_only {
                config.ini.remove_section(&app_name);
                config.modified = true;
            }
            if offline {
                config.set(&app_name, "offline", Some("true"));
            }
            if args.skip_version_check {
                config.set(&app_name, "skip_update_check", Some("true"));
            }
            if !args.extra.is_empty() {
                let start_params = shlex_join(&args.extra);
                config.set(&app_name, "start_params", Some(start_params.as_str()));
            }
            if let Some(wine_bin) = wine_bin.as_deref() {
                config.set(&app_name, "wine_executable", Some(wine_bin));
            }
            if let Some(wine_pfx) = wine_pfx.as_deref() {
                config.set(&app_name, "wine_prefix", Some(wine_pfx));
            }
            if no_wine {
                config.set(&app_name, "no_wine", Some("true"));
            }
            if let Some(language) = args.language.as_deref().filter(|value| !value.is_empty()) {
                config.set(&app_name, "language", Some(language));
            }
            if let Some(wrapper) = wrapper.as_deref() {
                config.set(&app_name, "wrapper", Some(wrapper));
            }
            if cfg!(target_os = "macos") {
                if let Some(cx_app) = args.crossover_app.as_deref().filter(|value| !value.is_empty()) {
                    config.set(&app_name, "crossover_app", Some(cx_app));
                }
                if let Some(cx_bottle) = args.crossover_bottle.as_deref().filter(|value| !value.is_empty()) {
                    config.set(&app_name, "crossover_bottle", Some(cx_bottle));
                }
            }
        }

        // cli.py:687-688: JSON output of the launch parameters.
        if args.json {
            match serde_json::to_value(&params) {
                Ok(value) => Self::print_json(&value, self.pretty_json),
                Err(err) => error!("Failed to serialize launch parameters: {:?}", err),
            }
            return Ok(());
        }

        // cli.py:690-701: assemble the full command line and environment.
        let mut full_env: HashMap<String, String> = std::env::vars().collect();
        if let Some(environment) = params.environment.as_object() {
            for (key, value) in environment {
                full_env.insert(
                    key.clone(),
                    value
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| value.to_string()),
                );
            }
        }

        let mut full_params: Vec<String> = json_list_to_strings(&params.launch_command);
        if let Some(wrapper_exe) = full_env.get("LEGENDARY_WRAPPER_EXE") {
            full_params.push(wrapper_exe.trim().to_string());
        }
        full_params.push(
            Path::new(&params.game_directory)
                .join(&params.game_executable)
                .to_string_lossy()
                .into_owned(),
        );
        full_params.extend(json_list_to_strings(&params.game_parameters));
        full_params.extend(json_list_to_strings(&params.user_parameters));
        full_params.extend(json_list_to_strings(&params.egl_parameters));

        // cli.py:703-716: CrossOver bottle validation when the launch command
        // points into a CrossOver install; WINEPREFIX is unset for the child.
        let mut crossover_wine = false;
        if let Some(cx_bottle) = full_env.get("CX_BOTTLE").cloned() {
            let uses_crossover = params.launch_command.iter().any(|part| {
                part.as_str().map_or(false, |text| text.contains("SharedSupport/CrossOver"))
            });
            if uses_crossover {
                full_env.remove("WINEPREFIX");
                crossover_wine = true;
                let bottle_name = cx_bottle.trim().to_string();
                if !mac_is_valid_bottle(&bottle_name) {
                    if bottle_name == "Legendary" {
                        error!(
                            "Attempted to use default CrossOver bottle (\"Legendary\"), but it does not exist, see https://legendary.gl/crossover-setup for setup instructions."
                        );
                    } else {
                        error!(
                            "Specified CrossOver bottle {} does not exist, cannot launch.",
                            bottle_name
                        );
                    }
                    std::process::exit(1);
                } else {
                    info!("Using CrossOver Bottle {:?}", bottle_name);
                }
            }
        }

        // cli.py:718-744: dry run prints the assembled command; otherwise the
        // game is launched.
        if args.dry_run {
            info!("Not Launching {} (dry run)", app_name);
            if !params.pre_launch_command.is_empty() {
                info!("Pre-Launch Command: {}", params.pre_launch_command);
            }
            info!("Launch parameters: {}", shlex_join(&full_params));
            info!("Working directory: {}", params.working_directory);
            if let Some(overrides) = format_env_overrides(&params.environment) {
                info!("Environment overrides: {}", overrides);
            }
        } else {
            info!("Launching {}...", app_name);

            // cli.py:729-737: pre-launch command.
            if !params.pre_launch_command.is_empty() {
                run_pre_launch_command(
                    &params.pre_launch_command,
                    params.pre_launch_wait,
                    Some(&full_env),
                    crossover_wine,
                );
            }

            debug!("Launch parameters: {}", shlex_join(&full_params));
            debug!("Working directory: {}", params.working_directory);
            if let Some(overrides) = format_env_overrides(&params.environment) {
                debug!("Environment overrides: {}", overrides);
            }

            // cli.py:744: wait-and-propagate deviation (see method docs).
            let mut launch_cmd = std::process::Command::new(&full_params[0]);
            launch_cmd
                .args(&full_params[1..])
                .current_dir(&params.working_directory)
                .envs(&full_env);
            if crossover_wine {
                launch_cmd.env_remove("WINEPREFIX");
            }
            match launch_cmd.status() {
                Ok(status) => match status.code() {
                    Some(0) => {}
                    Some(code) => {
                        error!("Game exited with status {}", code);
                        std::process::exit(code);
                    }
                    None => {
                        error!("Game was terminated by a signal");
                        std::process::exit(1);
                    }
                },
                Err(err) => {
                    error!("Failed to launch {}: {:?}", app_name, err);
                    std::process::exit(1);
                }
            }
        }

        Ok(())
    }

    /// Port of _launch_third_party (cli.py:746-843): launch an Origin or
    /// Ubisoft title through its store URI. wrapper/wine_bin/wine_pfx/no_wine
    /// carry the LGDRY-adjusted effective values resolved in launch_game
    /// (Python reads them from the argparse namespace where the environment
    /// defaults already applied).
    ///
    /// Deviations:
    /// - cli.py:747 looks the game up by the raw args.app_name: launch_game
    ///   resolves aliases into a local that is never written back, so
    ///   third-party launches use the raw name (kept verbatim).
    /// - Unknown games and non-Origin/Ubisoft titles: Python logs an error
    ///   and returns (cli.py:748-755); the port returns Ok(()).
    /// - get_origin_uri/get_ubisoft_uri and get_app_launch_command failures:
    ///   Python propagates exceptions; the port returns anyhow errors that
    ///   main prints before exiting 1.
    /// - cli.py:758 uses the raw args.offline (no per-game config merge,
    ///   unlike launch_game); kept verbatim.
    /// - cli.py:796-797 calls get_app_environment without disable_wine even
    ///   when no_wine is set (the Python default is False); kept verbatim.
    /// - The wine launch of cli.py:842 follows the same wait-and-propagate
    ///   deviation as launch_game; cwd comes from WINEPREFIX in the merged
    ///   environment.
    fn _launch_third_party(
        &mut self,
        args: &LaunchArgs,
        wrapper: Option<&str>,
        wine_bin: Option<&str>,
        wine_pfx: Option<&str>,
        no_wine: bool,
    ) -> Result<()> {
        // cli.py:747-751
        let game = match self.core.get_game(&args.app_name, false, None)? {
            Some(game) => game,
            None => {
                error!(
                    "Unknown game {:?}, run {:?} to fetch data for Origin titles before using this command.",
                    args.app_name,
                    "legendary list-games --third-party"
                );
                return Ok(());
            }
        };

        // cli.py:753-755
        if !game.is_origin_game() && !game.is_ubisoft_game() {
            error!("The specified game is not an Origin or Ubisoft title.");
            return Ok(());
        }

        // cli.py:757-762: login is not required to launch, but linking is.
        if !args.offline {
            info!("Logging in...");
            if !self.core.login(false)? {
                error!("Login failed, cannot continue!");
                std::process::exit(1);
            }
        }

        // cli.py:764
        let uri = if game.is_origin_game() {
            self.core.get_origin_uri(&args.app_name, args.offline)?
        } else {
            self.core.get_ubisoft_uri(&args.app_name, args.offline)?
        };

        // cli.py:765-767
        if args.json {
            let value = serde_json::json!({ "uri": uri });
            Self::print_json(&value, self.pretty_json);
            return Ok(());
        }

        // cli.py:769-789: Windows opens the URI through the default browser.
        if cfg!(target_os = "windows") {
            let (cmd, wait_for_exit) = self.core.get_pre_launch_command(&args.app_name);

            if args.dry_run {
                if let Some(cmd) = cmd.as_deref() {
                    info!("Pre-launch command: {}", cmd);
                }
                info!("URI: {}", uri);
            } else {
                if let Some(cmd) = cmd.as_deref() {
                    run_pre_launch_command(cmd, wait_for_exit, None, false);
                }
                debug!("Opening URI: {}", uri);
                // cli.py:788: webbrowser.open
                let _ = open::that(&uri);
            }
            return Ok(());
        }

        // cli.py:791-798: on other platforms the wine command and the
        // environment come from the wrapper/wine configuration.
        let mut command = self.core.get_app_launch_command(
            &args.app_name,
            wrapper,
            wine_bin,
            args.crossover_app.as_deref(),
            no_wine,
        )?;
        let env = self.core.get_app_environment(
            &args.app_name,
            wine_pfx,
            args.crossover_bottle.as_deref(),
            false,
        );
        let (cmd, wait_for_exit) = self.core.get_pre_launch_command(&args.app_name);

        let mut full_env: HashMap<String, String> = std::env::vars().collect();
        if let Some(environment) = env.as_object() {
            for (key, value) in environment {
                full_env.insert(
                    key.clone(),
                    value
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| value.to_string()),
                );
            }
        }

        // cli.py:803-816: the CrossOver bottle check shared with launch_game.
        let mut crossover_wine = false;
        if let Some(cx_bottle) = full_env.get("CX_BOTTLE").cloned() {
            if command.iter().any(|part| part.contains("SharedSupport/CrossOver")) {
                full_env.remove("WINEPREFIX");
                crossover_wine = true;
                let bottle_name = cx_bottle.trim().to_string();
                if !mac_is_valid_bottle(&bottle_name) {
                    if bottle_name == "Legendary" {
                        error!(
                            "Attempted to use default CrossOver bottle (\"Legendary\"), but it does not exist, see https://legendary.gl/crossover-setup for setup instructions."
                        );
                    } else {
                        error!(
                            "Specified CrossOver bottle {} does not exist, cannot launch.",
                            bottle_name
                        );
                    }
                    std::process::exit(1);
                } else {
                    info!("Using CrossOver Bottle {:?}", bottle_name);
                }
            }
        }

        // cli.py:818-821
        if command.is_empty() {
            error!(
                "In order to launch correctly you must specify a prefix and wine binary or wrapper in the configuration file or command line. See the README for details."
            );
            return Ok(());
        }

        // cli.py:823-825: a URI cannot be launched without start.exe.
        command.push("start".to_string());
        command.push(uri);

        // cli.py:826-842
        if args.dry_run {
            if let Some(cmd) = cmd.as_deref() {
                info!("Pre-launch command: {}", cmd);
            }
            info!("Launch command: {}", shlex_join(&command));
        } else {
            if let Some(cmd) = cmd.as_deref() {
                run_pre_launch_command(cmd, wait_for_exit, Some(&full_env), crossover_wine);
            }
            debug!("Opening URI with command: {}", shlex_join(&command));
            let mut launch_cmd = std::process::Command::new(&command[0]);
            launch_cmd.args(&command[1..]).envs(&full_env);
            if crossover_wine {
                launch_cmd.env_remove("WINEPREFIX");
            }
            // cli.py:842: cwd is WINEPREFIX from the merged environment.
            if let Some(prefix) = full_env.get("WINEPREFIX") {
                launch_cmd.current_dir(prefix);
            }
            match launch_cmd.status() {
                Ok(status) => match status.code() {
                    Some(0) => {}
                    Some(code) => {
                        error!("Third-party launcher exited with status {}", code);
                        std::process::exit(code);
                    }
                    None => {
                        error!("Third-party launcher was terminated by a signal");
                        std::process::exit(1);
                    }
                },
                Err(err) => {
                    error!("Failed to launch {:?}: {:?}", args.app_name, err);
                    std::process::exit(1);
                }
            }
        }

        Ok(())
    }

    /// Port of cli.py:844-1156 install_game, covering the install, download,
    /// update and repair subcommands (the latter three are clap aliases; see
    /// invoked_install_subcommand).
    ///
    /// Deviations:
    /// - Python mutates the argparse namespace (app_name, platform,
    ///   no_install, repair_mode, install_tag, yes) and recurses into itself
    ///   for DLC installs. This port keeps InstallArgs immutable and threads
    ///   the effective values through install_game_impl (input name and yes)
    ///   plus local mutable copies (no_install, repair_mode, platform,
    ///   install_tag).
    /// - clap does not report which alias matched, so the invoked subcommand
    ///   is detected from argv (invoked_install_subcommand).
    /// - The installed-data lock is reentrant per process
    ///   (LGDLFS::lock_installed returns true while held), so recursive DLC
    ///   installs do not fail on it.
    /// - Malformed DLC metadata (missing mainGameItem/releaseInfo/appId)
    ///   raises KeyError/IndexError in Python; here it is error + exit(1).
    /// - cli.py:1031 dereferences old_igame without a None check
    ///   (AttributeError in Python); guarded here.
    /// - verify_game (section 5) now takes print_command/repair_mode/
    ///   repair_online parameters and the call below passes the cli.py:933
    ///   values (print_command=false, repair_mode=true, repair_online=
    ///   args.repair_and_update). Any verify error is mapped to the
    ///   cli.py:935 missing-manifest message (Python catches only
    ///   ValueError).
    /// - dlm.logging_queue (cli.py:1083) has no counterpart (see
    ///   setup_threaded_logging); DLManager logs through the DLM target.
    /// - Python never consumes the status queue (cli.py:989 todo). It is
    ///   wired here anyway and drained by a background thread that logs
    ///   UIUpdate at debug level; user-visible progress comes from
    ///   DLManager itself (info-level DLM logs).
    /// - --dl-timeout defaults to 10 s here (Python passes None, i.e. no
    ///   timeout, despite the documented default).
    /// - The compression-savings division guards against a zero
    ///   uncompressed size (Python raises ZeroDivisionError).
    /// - exit(0)/exit(1) stay std::process::exit (module docs).
    pub fn install_game(&mut self, args: &InstallArgs) -> Result<()> {
        self.install_game_impl(args, &args.app_name, self.yes)
    }

    /// The install/download/update/repair flow. app_name_input is the
    /// effective args.app_name for this invocation (the aliased name at the
    /// top level, a DLC app name for the recursive DLC installs) and yes
    /// mirrors the global -y/--yes flag Python reads from the namespace.
    fn install_game_impl(&mut self, args: &InstallArgs, app_name_input: &str, yes: bool) -> Result<()> {
        // cli.py:850: resolve aliases on every invocation, as Python does.
        let app_name = self.resolve_aliases(app_name_input);

        // cli.py:845-848
        if !self.core.lgd.lock_installed() {
            error!("Failed to acquire installed data lock, only one instance of Legendary may install/import/move applications at a time.");
            return Ok(());
        }

        let mut no_install = args.no_install;
        let mut repair_mode = args.repair_mode;
        let mut platform = args.platform.clone();
        let mut repair_file: Option<PathBuf> = None;

        // cli.py:851-856: adopt the installed platform and force repair mode
        // for games that still need verification.
        if self.core.is_installed(&app_name) {
            if let Some(installed) = self.core.get_installed_game(&app_name, false) {
                platform = Some(installed.platform);
                if installed.needs_verification && !args.repair_mode {
                    info!("Game needs to be verified before updating, switching to repair mode...");
                    repair_mode = true;
                }
            }
        }

        // cli.py:858-865: download implies --no-install; repair (alias or
        // flag) switches into repair mode.
        let subcommand = Self::invoked_install_subcommand();
        if subcommand.as_deref() == Some("download") {
            info!("Setting --no-install flag since {:?} command was used", "download");
            no_install = true;
        } else if subcommand.as_deref() == Some("repair") || repair_mode {
            repair_mode = true;
            // cli.py:864: args.no_install = args.repair_and_update is False
            no_install = !args.repair_and_update;
            repair_file = Some(self.core.lgd.get_tmp_path().join(format!("{}.repair", app_name)));
        }

        // cli.py:867-869
        if !self.core.login(false)? {
            error!("Login failed! Cannot continue with download process.");
            std::process::exit(1);
        }

        // cli.py:871-872: file filters imply a download-only run.
        if !args.prefix.is_empty() || !args.file_exclude_prefix.is_empty() {
            no_install = true;
        }

        // cli.py:874-877
        if args.update_only && !self.core.is_installed(&app_name) {
            error!("Update requested for {:?}, but app not installed!", app_name);
            std::process::exit(1);
        }

        // cli.py:879-884
        let mut game = match self.core.get_game(&app_name, true, platform.as_deref())? {
            Some(game) => game,
            None => {
                error!("Could not find {:?} in list of available games, did you type the name correctly?", app_name);
                std::process::exit(1);
            }
        };

        // cli.py:886-891: third-party store titles are not installable here.
        if let Some(store) = game.third_party_store() {
            error!("The selected title has to be installed via a third-party store: {}", store);
            if game.is_origin_game() {
                info!("For Origin games use {:?} to activate and/or run the game.", format!("legendary launch --origin {}", app_name));
            }
            std::process::exit(0);
        }

        // cli.py:893-905: platform fallback handling.
        let platform_label = platform.clone().unwrap_or_else(|| "None".to_string());
        let platform_available = platform
            .as_deref()
            .map_or(false, |value| game.asset_infos.contains_key(value));
        if !platform_available {
            if !no_install {
                let fallback_enabled = self
                    .core
                    .lgd
                    .config
                    .get("Legendary", "install_platform_fallback")
                    .and_then(|value| strtobool(&value).ok())
                    .map_or(true, |value| value == 1);
                if fallback_enabled {
                    warn!("App has no asset for platform {:?}, falling back to {:?}.", platform_label, "Windows");
                    platform = Some("Windows".to_string());
                } else {
                    error!("No app asset found for platform {:?}, run {:?} and make sure the app is available for the specified platform.", platform_label, format!("legendary info --platform {}", platform_label));
                    std::process::exit(1);
                }
            } else {
                warn!("No asset found for platform {:?}, trying anyway since --no-install is set.", platform_label);
            }
        }

        // cli.py:907-918: DLC installs need their base game.
        let mut base_game: Option<Game> = None;
        if game.is_dlc() {
            info!("Install candidate is DLC");
            let base_app = game
                .metadata
                .get("mainGameItem")
                .and_then(|item| item.get("releaseInfo"))
                .and_then(|release| release.as_array())
                .and_then(|releases| releases.first())
                .and_then(|release| release.get("appId"))
                .and_then(|app_id| app_id.as_str())
                .map(|value| value.to_string());
            let base_app = match base_app {
                Some(name) => name,
                None => {
                    // Python raises KeyError/IndexError on malformed metadata.
                    error!("DLC {:?} has no mainGameItem.releaseInfo[0].appId in its metadata.", game.app_name);
                    std::process::exit(1);
                }
            };
            // cli.py:910: no platform passed, so Python defaults to Windows.
            base_game = self.core.get_game(&base_app, false, Some("Windows"))?;
            // cli.py:912-916: download mode does not care about the base game.
            if !self.core.is_installed(&base_app) && !no_install {
                error!("Base game {:?} is not installed!", base_app);
                std::process::exit(1);
            }
        }

        // cli.py:920-940: repair-mode prerequisites.
        if repair_mode {
            if !self.core.is_installed(&game.app_name) {
                error!("Game {:?} ({:?}) is not installed!", game.app_title, game.app_name);
                std::process::exit(0);
            }

            let repair_path = repair_file.clone().unwrap_or_default();
            if !repair_path.exists() {
                info!("Game has not been verified yet.");
                if !yes {
                    let prompt = format!("Verify {:?} now ({:?} will abort repair)?", game.app_name, "no");
                    if !get_boolean_choice(&prompt, true).unwrap_or(false) {
                        println!("Aborting...");
                        std::process::exit(0);
                    }
                }

                // cli.py:932-938: Python passes print_command=False,
                // repair_mode=True and repair_online=args.repair_and_update
                // (section 5 extended the verify_game signature to carry
                // these; see the verify_game doc comment).
                let verify_args = VerifyArgs {
                    app_name: game.app_name.clone(),
                };
                if self
                    .verify_game(&verify_args, false, true, args.repair_and_update)
                    .is_err()
                {
                    error!("To repair a game with a missing manifest you must run the command with {:?}. However this will redownload any file that does not match the current hash in its entirety.", "--repair-and-update");
                    return Ok(());
                }
            } else {
                info!("Using existing repair file: {}", repair_path.display());
            }
        }

        // cli.py:942-986: selective download (SDL) handling.
        let mut install_tag = args.install_tag.clone();
        let mut sdl_enabled = install_tag.is_empty() && !game.is_dlc();
        let mut config_tags = self.core.lgd.config.get(&game.app_name, "install_tags");
        let config_disable_sdl = self
            .core
            .lgd
            .config
            .get(&game.app_name, "disable_sdl")
            .and_then(|value| strtobool(&value).ok())
            .map_or(false, |value| value == 1);

        // cli.py:946-959: config flag management.
        if config_disable_sdl && args.reset_sdl && !args.disable_sdl {
            self.core.lgd.config.remove_option(&game.app_name, "disable_sdl");
        } else if !config_disable_sdl && args.disable_sdl {
            info!("Clearing install tags from config and disabling SDL for title.");
            if config_tags.is_some() {
                self.core.lgd.config.remove_option(&game.app_name, "install_tags");
                config_tags = None;
            }
            self.core.lgd.config.set(&game.app_name, "disable_sdl", Some("true"));
            sdl_enabled = false;
        } else if config_disable_sdl || args.disable_sdl {
            sdl_enabled = false;
        }

        // cli.py:961-986: prompt for, save, or reuse install tags.
        let sdl_name = if sdl_enabled {
            crate::utils::selective_dl::get_sdl_appname(&game.app_name).map(|value| value.to_string())
        } else {
            None
        };
        if sdl_name.is_some() {
            let sdl_name = sdl_name.unwrap_or_default();
            if !self.core.is_installed(&game.app_name) || config_tags.is_none() || args.reset_sdl {
                let sdl_data = self.core.get_sdl_data(&sdl_name, platform.as_deref())?;
                // cli.py:964: a falsy (empty) dict means no data.
                let sdl_data = sdl_data.filter(|data| data.as_object().map_or(false, |object| !object.is_empty()));
                if let Some(sdl_data) = sdl_data {
                    if args.skip_sdl {
                        install_tag = vec![String::new()];
                        if let Some(required) = sdl_data
                            .get("__required")
                            .and_then(|required| required.get("tags"))
                            .and_then(|tags| tags.as_array())
                        {
                            install_tag.extend(json_list_to_strings(required));
                        }
                    } else {
                        install_tag = crate::utils::cli::sdl_prompt(&sdl_data, &game.app_title);
                    }
                    self.core.lgd
                        .config
                        .set(&game.app_name, "install_tags", Some(&install_tag.join(",")));
                } else {
                    error!("Unable to get SDL data for {}", sdl_name);
                }
            } else if let Some(tags) = config_tags.as_deref() {
                install_tag = tags.split(',').map(|tag| tag.to_string()).collect();
            }
        } else if !install_tag.is_empty() && !game.is_dlc() && !no_install {
            // cli.py:976-979
            let joined = install_tag.join(",");
            info!("Saving install tags for {:?} to config: {}", game.app_name, joined);
            self.core.lgd.config.set(&game.app_name, "install_tags", Some(&joined));
        } else if !game.is_dlc() {
            // cli.py:980-986 (Python truthiness: an empty config value is skipped)
            let tags = config_tags.as_deref().unwrap_or("");
            if !tags.is_empty() && args.reset_sdl {
                info!("Clearing install tags from config.");
                self.core.lgd.config.remove_option(&game.app_name, "install_tags");
            } else if !tags.is_empty() {
                info!("Using install tags from config: {}", tags);
                install_tag = tags.split(',').map(|tag| tag.to_string()).collect();
            }
        }

        // cli.py:988-1010: prepare the download (analysis + manager).
        info!("Preparing download for {:?} ({})...", game.app_title, game.app_name);

        // The status queue is unwired in Python (cli.py:989 todo); wire it
        // anyway and drain updates in the background at debug level.
        let (status_tx, status_rx) = std::sync::mpsc::channel::<crate::models::downloading::UIUpdate>();
        let status_handle = std::thread::spawn(move || {
            while let Ok(update) = status_rx.recv() {
                debug!(
                    target: "DLM",
                    "Status update: {:.2}%, download {:.2} MiB/s (decompressed), write {:.2} MiB/s, read {:.2} MiB/s, memory {:.2} MiB, current file {:?}",
                    update.progress,
                    update.download_speed / 1024.0 / 1024.0,
                    update.write_speed / 1024.0 / 1024.0,
                    update.read_speed / 1024.0 / 1024.0,
                    update.memory_usage / 1024.0 / 1024.0,
                    update.current_filename
                );
            }
        });

        let file_prefix_filter = if args.prefix.is_empty() {
            None
        } else {
            Some(args.prefix.clone())
        };
        let file_exclude_filter = if args.file_exclude_prefix.is_empty() {
            None
        } else {
            Some(args.file_exclude_prefix.clone())
        };
        let file_install_tag = if install_tag.is_empty() {
            None
        } else {
            Some(install_tag.clone())
        };

        let (mut dlm, analysis, mut igame) = self.core.prepare_download(
            &mut game,
            base_game.as_ref(),
            args.base_path.as_deref().unwrap_or(""),
            args.shared_memory.unwrap_or(0) as i64,
            args.max_workers.unwrap_or(0) as usize,
            args.force,
            args.disable_patching,
            args.game_folder.as_deref().unwrap_or(""),
            args.override_manifest.as_deref().unwrap_or(""),
            args.override_old_manifest.as_deref().unwrap_or(""),
            args.override_base_url.as_deref().unwrap_or(""),
            platform.as_deref().unwrap_or("Windows"),
            file_prefix_filter,
            file_exclude_filter,
            file_install_tag,
            args.order_opt,
            args.dl_timeout.unwrap_or(10) as f64,
            repair_mode,
            args.repair_and_update,
            args.disable_delta,
            args.override_delta_manifest.as_deref().unwrap_or(""),
            "", // egl_guid: cli.py:991 passes none (the core default is empty).
            args.preferred_cdn.as_deref(),
            args.disable_https,
            args.bind_ip.as_deref(),
            Some(status_tx),
        )?;

        // cli.py:1012-1040: nothing to download.
        if analysis.dl_size == 0 {
            let mut old_igame = self.core.get_installed_game(&game.app_name, false);
            info!("Download size is 0, the game is either already up to date or has not changed. Exiting...");
            if let Some(ref mut old) = old_igame {
                // cli.py:1016-1022
                if repair_mode {
                    if let Some(ref path) = repair_file {
                        if path.exists() {
                            if old.needs_verification {
                                old.needs_verification = false;
                                self.core.install_game(old)?;
                            }
                            debug!("Removing repair file.");
                            if let Err(err) = std::fs::remove_file(path) {
                                warn!("Failed to remove repair file {:?}: {:?}", path, err);
                            }
                        }
                    }
                }
            }
            // cli.py:1024-1029: reinstall when install tags changed.
            if let Some(ref mut old) = old_igame {
                if old.install_tags != igame.install_tags {
                    old.install_tags = igame.install_tags.clone();
                    info!("Deleting now untagged files.");
                    self.core.uninstall_tag(old)?;
                    self.core.install_game(old)?;
                }
            }
            // cli.py:1031-1033 (Python lacks the None check; guarded here).
            if let Some(ref old) = old_igame {
                if !old.install_tags.is_empty() {
                    self.core.lgd.config
                        .set(&game.app_name, "install_tags", Some(&old.install_tags.join(",")));
                    self.core.lgd.save_config()?;
                }
            }
            // cli.py:1035-1038: version-only bumps still need a reinstall.
            if let Some(ref mut old) = old_igame {
                if old.version != igame.version {
                    old.version = igame.version.clone();
                    self.core.install_game(old)?;
                }
            }
            std::process::exit(0);
        }

        // cli.py:1042-1049: size report.
        info!(
            "Install size: {:.2} MiB",
            analysis.install_size as f64 / 1024.0 / 1024.0
        );
        // cli.py:1043: Python raises ZeroDivisionError on a zero size.
        let compression = if analysis.uncompressed_dl_size > 0 {
            (1.0 - analysis.dl_size as f64 / analysis.uncompressed_dl_size as f64) * 100.0
        } else {
            0.0
        };
        info!(
            "Download size: {:.2} MiB (Compression savings: {:.1}%)",
            analysis.dl_size as f64 / 1024.0 / 1024.0,
            compression
        );
        info!(
            "Reusable size: {:.2} MiB (chunks) / {:.2} MiB (unchanged / skipped)",
            analysis.reuse_size as f64 / 1024.0 / 1024.0,
            analysis.unchanged as f64 / 1024.0 / 1024.0
        );
        info!("Downloads are resumable, you can interrupt the download with CTRL-C and resume it using the same command later on.");

        // cli.py:1051-1053
        let res = LegendaryCore::check_installation_conditions(
            &analysis,
            &igame,
            &game,
            self.core.is_installed(&app_name),
            args.ignore_space,
        )?;

        // cli.py:1055-1069: print and act on the condition results.
        let mut warnings: Vec<String> = res.warnings.unwrap_or_default().into_iter().collect();
        let mut failures: Vec<String> = res.failures.unwrap_or_default().into_iter().collect();
        warnings.sort();
        failures.sort();
        if !warnings.is_empty() || !failures.is_empty() {
            println!("\nInstallation requirements check returned the following results:");
        }
        if !warnings.is_empty() {
            for warning in &warnings {
                println!(" - Warning: {}", warning);
            }
            if failures.is_empty() {
                println!();
            }
        }
        if !failures.is_empty() {
            for failure in &failures {
                println!(" ! Failure: {}", failure);
            }
            println!();
            error!("Installation cannot proceed, exiting.");
            std::process::exit(1);
        }

        // cli.py:1071-1072
        if let Some(tip_text) = Self::format_game_tip(self.core.get_game_tip(&igame.app_name)?) {
            println!("\nThis game may have compatibility issues or require additional setup, see: {}\n", tip_text);
        }

        // cli.py:1074-1077
        if !yes {
            let prompt = format!("Do you wish to install {:?}?", igame.title);
            if !get_boolean_choice(&prompt, true).unwrap_or(false) {
                println!("Aborting...");
                std::process::exit(0);
            }
        }

        // cli.py:1079-1093: run the download manager.
        let start_time = std::time::Instant::now();
        // cli.py:1083: dlm.logging_queue has no counterpart in this port.
        dlm.proc_debug = args.dlm_debug;
        if let Err(err) = dlm.run() {
            let elapsed = start_time.elapsed().as_secs_f64();
            info!("Installation failed after {:.2} seconds.", elapsed);
            warn!("The following exception occurred while waiting for the downloader to finish: {:?}. Try restarting the process, the resume file will be used to start where it failed. If it continues to fail please open an issue on GitHub.", err);
            // Python falls through without a nonzero exit code here.
            drop(dlm);
            let _ = status_handle.join();
            return Ok(());
        }
        let end_time = start_time.elapsed();

        // cli.py:1094-1155: post-install work.
        if !no_install {
            // cli.py:1097-1099
            if game.supports_cloud_saves() || game.supports_mac_cloud_saves() {
                if let Some(save_path) = args.save_path.clone() {
                    igame.save_path = Some(save_path);
                }
            }

            // cli.py:1101-1103
            let postinstall = self.core.install_game(&mut igame)?;
            if postinstall.as_object().map_or(false, |object| !object.is_empty()) {
                self.handle_postinstall(&postinstall, &igame, yes)?;
            }

            // cli.py:1105-1126: offer the DLCs. Python passes no platform,
            // so core.get_dlc_for_game defaults to Windows.
            let dlcs = self.core.get_dlc_for_game(&game.app_name, Some("Windows"))?;
            if !dlcs.is_empty() && !args.skip_dlcs {
                println!("\nThe following DLCs are available for this game:");
                for dlc in &dlcs {
                    let version = platform
                        .as_deref()
                        .and_then(|value| dlc.app_version(value))
                        .unwrap_or("None");
                    println!(" - {} (App name: {}, version: {})", dlc.app_title, dlc.app_name, version);
                }
                println!("\nYou can manually install these later by running this command with the DLC's app name.");

                let mut install_dlcs = true;
                if !yes && !args.with_dlcs {
                    if !get_boolean_choice("Do you wish to automatically install DLCs?", true).unwrap_or(false) {
                        install_dlcs = false;
                    }
                }

                if install_dlcs {
                    // cli.py:1119-1124: Python sets args.yes/args.app_name
                    // for the recursive installs and restores them after.
                    for dlc in &dlcs {
                        self.install_game_impl(args, &dlc.app_name, true)?;
                    }
                } else {
                    println!("");
                }
            }

            // cli.py:1128-1133
            if (game.supports_cloud_saves() || game.supports_mac_cloud_saves()) && !game.is_dlc() {
                info!(
                    "This game supports cloud saves, syncing is handled by the {:?} command. To download saves for this game run {:?}",
                    "sync-saves",
                    format!("legendary sync-saves {}", app_name)
                );
            }

            // cli.py:1135-1137: show the tip again after installation.
            if let Some(tip_text) = Self::format_game_tip(self.core.get_game_tip(&igame.app_name)?) {
                println!("\nThis game may require additional setup, see: {}\n", tip_text);
            }
        }

        // cli.py:1139-1153
        let mut old_igame = self.core.get_installed_game(&game.app_name, false);
        if let Some(ref mut old) = old_igame {
            if repair_mode {
                if let Some(ref path) = repair_file {
                    if path.exists() {
                        if old.needs_verification {
                            old.needs_verification = false;
                            self.core.install_game(old)?;
                        }
                        debug!("Removing repair file.");
                        if let Err(err) = std::fs::remove_file(path) {
                            warn!("Failed to remove repair file {:?}: {:?}", path, err);
                        }
                    }
                }
            }
        }
        if let Some(ref mut old) = old_igame {
            if old.install_tags != igame.install_tags {
                old.install_tags = igame.install_tags.clone();
                info!("Deleting now untagged files.");
                self.core.uninstall_tag(old)?;
                self.core.install_game(old)?;
            }
        }

        // cli.py:1155
        info!(
            "Finished installation process in {:.2} seconds.",
            end_time.as_secs_f64()
        );

        drop(dlm);
        let _ = status_handle.join();
        Ok(())
    }

    /// Port of cli.py:1157-1186 _handle_postinstall.
    ///
    /// Deviations:
    /// - Python input() raises IndexError on empty input (choice.lower()[0]);
    ///   empty input is treated as 'n' here.
    /// - Missing name/path/args keys raise KeyError in Python; they default
    ///   to empty strings here.
    /// - Python spawns the prerequisite with shell=True (platform-dependent
    ///   list handling); this port spawns the executable directly with the
    ///   args string as a single argument and the working directory set to
    ///   the prerequisite path parent (the intent of the Python call).
    fn handle_postinstall(&mut self, postinstall: &Value, igame: &InstalledGame, skip_prereqs: bool) -> Result<()> {
        let name = postinstall.get("name").and_then(Value::as_str).unwrap_or("");
        let req_path = postinstall.get("path").and_then(Value::as_str).unwrap_or("");
        let req_args = postinstall.get("args").and_then(Value::as_str).unwrap_or("");

        println!("\nThis game lists the following prerequisites to be installed:");
        println!("- {}: {}", name, format!("{} {}", req_path, req_args));
        println!("");

        if cfg!(windows) {
            let choice = if skip_prereqs {
                // cli.py:1163-1164: silent install, launch nothing.
                'n'
            } else {
                print!("Do you wish to install the prerequisites? ([y]es, [n]o, [i]gnore): ");
                let _ = io::stdout().flush();
                let mut line = String::new();
                let _ = io::stdin().read_line(&mut line);
                let choice = line.to_lowercase().chars().next().unwrap_or('n');
                println!("");
                choice
            };

            if choice == 'i' {
                info!("Marking prerequisites as installed...");
                self.core.prereq_installed(&igame.app_name)?;
            } else if choice == 'y' {
                info!("Launching prerequisite executable..");
                self.core.prereq_installed(&igame.app_name)?;
                // cli.py:1176-1178: os.path.split on the prereq path.
                let prereq = Path::new(req_path);
                let req_dir = prereq.parent().filter(|dir| !dir.as_os_str().is_empty());
                let req_exec = prereq.file_name().and_then(|name| name.to_str()).unwrap_or("");
                let work_dir = match req_dir {
                    Some(dir) => Path::new(&igame.install_path).join(dir),
                    None => PathBuf::from(&igame.install_path),
                };
                let fullpath = work_dir.join(req_exec);
                if let Err(err) = std::process::Command::new(&fullpath)
                    .arg(req_args)
                    .current_dir(&work_dir)
                    .status()
                {
                    error!("Failed to run prereq executable with: {:?}", err);
                }
            }
        } else {
            info!("Automatic installation not available on Linux.");
        }

        Ok(())
    }

    /// Render a game tip for display; Python truthiness (cli.py:1071, 1136)
    /// maps null/empty-string/empty-object tips to None.
    fn format_game_tip(tip: Option<Value>) -> Option<String> {
        match tip {
            Some(Value::Null) => None,
            Some(Value::String(text)) if text.is_empty() => None,
            Some(Value::Object(object)) if object.is_empty() => None,
            Some(Value::String(text)) => Some(text),
            Some(other) => Some(other.to_string()),
            None => None,
        }
    }

    /// Detect the invoked install subcommand (or alias). clap does not report
    /// which alias matched, so the first non-flag argv element is compared
    /// against the four install names (cli.py:2756; Python reads
    /// args.subparser_name). Values of the value-taking global flags are
    /// skipped. Residual edge cases: a subcommand name appearing as a bare
    /// value of an unmodeled flag, or combined short flags with values,
    /// could mislead the detection.
    fn invoked_install_subcommand() -> Option<String> {
        const INSTALL_COMMANDS: [&str; 4] = ["install", "download", "update", "repair"];
        const VALUE_FLAGS: [&str; 4] = ["-c", "--config-file", "-A", "--api-timeout"];
        let mut args = std::env::args().skip(1);
        let mut skip_next = false;
        while let Some(arg) = args.next() {
            if skip_next {
                skip_next = false;
                continue;
            }
            if VALUE_FLAGS.contains(&arg.as_str()) {
                skip_next = true;
                continue;
            }
            if arg.starts_with('-') {
                continue;
            }
            if INSTALL_COMMANDS.contains(&arg.as_str()) {
                return Some(arg);
            }
            // The first positional argument is the subcommand; anything
            // after it is the app name and cannot be the subcommand.
            break;
        }
        None
    }

    /// Port of Python uninstall_game (cli.py:1187-1222).
    ///
    /// Deviations:
    /// - exit(0) stays std::process::exit (module docs).
    /// - Python os.name == 'nt' becomes the compile-time cfg!(windows)
    ///   check (the binary is built per platform, matching core.rs usage).
    /// - Python wraps the removal in try/except; here the DLC loop and the
    ///   main removal thread a Result and log the same warning on the first
    ///   failure, skipping the remaining steps (as the Python exception
    ///   would jump over them).
    /// - get_boolean_choice io errors are treated as a no (unwrap_or).
    pub fn uninstall_game(&mut self, args: &UninstallArgs) -> Result<()> {
        // cli.py:1188-1191: logger.fatal maps to error! (module docs).
        if !self.core.lgd.lock_installed() {
            error!("Failed to acquire installed data lock, only one instance of Legendary may install/import/move applications at a time.");
            return Ok(());
        }

        // cli.py:1193
        let app_name = self.resolve_aliases(&args.app_name);

        // cli.py:1194-1197
        let Some(igame) = self.core.get_installed_game(&app_name, false) else {
            error!("Game {} not installed, cannot uninstall!", app_name);
            std::process::exit(0);
        };

        // cli.py:1199-1202: args.yes mirrors the global -y flag (module docs).
        if !self.yes {
            let prompt = format!("Do you wish to uninstall {:?}?", igame.title);
            if !get_boolean_choice(&prompt, false).unwrap_or(false) {
                println!("Aborting...");
                std::process::exit(0);
            }
        }

        // cli.py:1204-1205
        if cfg!(windows) && !args.skip_uninstaller && igame.uninstaller.is_some() {
            self.handle_uninstaller(&igame, self.yes);
        }

        // cli.py:1207-1221: removal guarded by try/except (warning on fail).
        let mut removal: Result<()> = Ok(());
        if !igame.is_dlc {
            // Remove DLC first so directory is empty when game uninstall runs
            match self.core.get_dlc_for_game(&igame.app_name, Some("Windows")) {
                Ok(dlcs) => {
                    for dlc in &dlcs {
                        if let Some(idlc) = self.core.get_installed_game(&dlc.app_name, false) {
                            info!("Uninstalling DLC {:?}...", dlc.app_name);
                            // cli.py:1214 passes only delete_files; the
                            // delete_root_directory default (False) is
                            // spelled out for the port 3-arg signature.
                            if let Err(e) = self.core.uninstall_game(&idlc, !args.keep_files, false) {
                                removal = Err(e);
                                break;
                            }
                        }
                    }
                }
                Err(e) => removal = Err(e),
            }
        }

        if removal.is_ok() {
            // cli.py:1216-1218
            info!("Removing {:?} from {:?}...", igame.title, igame.install_path);
            if let Err(e) = self.core.uninstall_game(&igame, !args.keep_files, !igame.is_dlc) {
                removal = Err(e);
            }
        }

        match removal {
            Ok(()) => info!("Game has been uninstalled."),
            Err(e) => warn!(
                "Removing game failed: {:?}, please remove {} manually.",
                e, igame.install_path
            ),
        }

        Ok(())
    }

    /// Port of Python _handle_uninstaller (cli.py:1223-1239).
    ///
    /// Shows the uninstaller the game provides and, when confirmed (or -y),
    /// runs it from the game directory and waits for it to finish.
    ///
    /// Deviations:
    /// - Python Popen([...], cwd=work_dir, shell=True) has shell quirks (on
    ///   Windows the list is flattened through cmd.exe); the port runs the
    ///   uninstaller executable directly without a shell, passing string
    ///   args as one argument and array args as multiple arguments.
    /// - Python prints the raw uninstaller["args"] value (list repr for
    ///   arrays); strings print verbatim here, other JSON prints as JSON.
    /// - Missing path/args keys raise KeyError in Python; here they default
    ///   to empty strings and a failed process spawn is logged.
    fn handle_uninstaller(&mut self, igame: &InstalledGame, yes: bool) {
        let Some(uninstaller) = &igame.uninstaller else {
            return;
        };
        let path = uninstaller.get("path").and_then(Value::as_str).unwrap_or("");
        let args_value = uninstaller.get("args");

        println!("\nThis game provides the following uninstaller:");
        let args_display = match args_value {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        };
        println!("- {} {}\n", path, args_display);

        let run = yes || get_boolean_choice("Do you wish to run the uninstaller?", true).unwrap_or(false);
        if !run {
            return;
        }

        info!("Running uninstaller...");
        // cli.py:1231-1233: os.path.split + join (joining an absolute
        // component replaces the prefix in both Python and Rust).
        let path_obj = Path::new(path);
        let req_path = path_obj.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let req_exec = path_obj.file_name().map(|f| f.to_os_string()).unwrap_or_default();
        let work_dir = Path::new(&igame.install_path).join(&req_path);
        let fullpath = work_dir.join(&req_exec);

        let mut command = std::process::Command::new(&fullpath);
        match args_value {
            Some(Value::String(s)) => {
                command.arg(s);
            }
            Some(Value::Array(items)) => {
                for item in items {
                    if let Some(s) = item.as_str() {
                        command.arg(s);
                    }
                }
            }
            _ => {}
        }
        command.current_dir(&work_dir);

        // cli.py:1235-1238: Popen + wait; spawn/wait errors are logged.
        if let Err(e) = command.status() {
            error!("Failed to run uninstaller: {:?}", e);
        }
    }

    /// Port of Python verify_game (cli.py:1240-1347).
    ///
    /// Signature note (repair-flow reconciliation): Python verify_game takes
    /// print_command=True, repair_mode=False and repair_online=False keyword
    /// arguments (cli.py:1240), and the install/repair flow (cli.py:933)
    /// calls it with print_command=False, repair_mode=True and
    /// repair_online=args.repair_and_update. Rather than hiding those values
    /// in VerifyArgs (the verify CLI subcommand only carries app_name), they
    /// are explicit parameters here: the normal dispatch passes (true,
    /// false, false) and install_game_impl passes (false, true,
    /// args.repair_and_update).
    ///
    /// Deviations:
    /// - Python get_installed_game could return None after is_installed
    ///   (never observed); guarded with a graceful return.
    /// - Python logger.critical maps to error! (the log crate has no
    ///   critical level; extends the module docs fatal mapping).
    /// - Python raises ValueError('Local manifest is missing') for the
    ///   offline repair case; the port returns anyhow! with the same text
    ///   (install_game_impl maps any Err to the cli.py:935 message).
    /// - Python get_game returning None for the online repair path crashes
    ///   in get_cdn_manifest; the port propagates an error instead.
    /// - LegendaryCore::load_manifest is private in this port, so the
    ///   leading-byte JSON/binary dispatch (core.rs:3925-3931) is repeated
    ///   here with the public model readers.
    /// - A zero total_size would raise ZeroDivisionError in Python; the
    ///   percentage stays 0.0 here.
    pub fn verify_game(
        &mut self,
        args: &VerifyArgs,
        print_command: bool,
        repair_mode: bool,
        repair_online: bool,
    ) -> Result<()> {
        // cli.py:1241
        let app_name = self.resolve_aliases(&args.app_name);

        // cli.py:1242-1244
        if !self.core.is_installed(&app_name) {
            error!("Game {:?} is not installed", app_name);
            return Ok(());
        }

        // cli.py:1246-1252
        info!("Loading installed manifest for {:?}", app_name);
        let Some(igame) = self.core.get_installed_game(&app_name, false) else {
            // Unreachable in practice: is_installed() just returned true.
            return Ok(());
        };
        if !Path::new(&igame.install_path).exists() {
            error!(
                "Install path {:?} does not exist, make sure all necessary mounts are available. If you previously deleted the game folder without uninstalling, run {:?} and reinstall from scratch.",
                igame.install_path,
                format!("legendary uninstall -y {}", igame.app_name)
            );
            return Ok(());
        }

        // cli.py:1254-1270: load the local manifest, or refetch/download it
        // in repair mode.
        let (manifest_data, _base_urls) = self.core.get_installed_manifest(&app_name)?;
        let mut manifest_secrets: HashMap<String, String> = HashMap::new();
        let manifest_data = match manifest_data {
            Some(data) => data,
            None if repair_mode && repair_online => {
                // cli.py:1263-1265
                warn!("No manifest could be loaded, the file may be missing. Downloading the latest manifest.");
                let game = self
                    .core
                    .get_game(&app_name, false, Some(igame.platform.as_str()))?
                    .ok_or_else(|| anyhow!("Game {} metadata not found", app_name))?;
                let (data, _, _, secrets) =
                    self.core.get_cdn_manifest(&game, igame.platform.as_str(), false)?;
                manifest_secrets = secrets;
                data
            }
            None if repair_mode => {
                // cli.py:1259-1261: critical maps to error!; the ValueError
                // becomes the anyhow error below.
                error!("No manifest could be loaded, the manifest file may be missing!");
                return Err(anyhow!("Local manifest is missing"));
            }
            None => {
                // cli.py:1266-1270
                error!(
                    "Manifest appears to be missing! To repair, run {:?}, this will however redownload all files that do not match the latest manifest in their entirety.",
                    format!("legendary repair {} --repair-and-update", app_name)
                );
                return Ok(());
            }
        };

        // cli.py:1272-1275: parse and decrypt the manifest (the load
        // dispatch repeats the private core helper, see doc comment).
        let mut manifest = if manifest_data.first() == Some(&b'{') {
            JSONManifest::read_all(&manifest_data)?
        } else {
            Manifest::read_all(&manifest_data)?
        };
        if !manifest.decrypt(&manifest_secrets) {
            error!("Unable to decrypt the manifest. The key appears to be missing. Please report this on GitHub.");
            return Ok(());
        }

        // cli.py:1277-1278: sort by lowercase filename.
        manifest
            .file_manifest_list
            .elements
            .sort_by(|a, b| a.filename.to_lowercase().cmp(&b.filename.to_lowercase()));

        // cli.py:1280-1289: build the (filename, hash) list, optionally
        // filtered by the per-game install_tags config value.
        let file_list: Vec<(String, String)> =
            match self.core.lgd.config.get(&app_name, "install_tags") {
                Some(config_tags) => {
                    let install_tags: BTreeSet<String> = config_tags
                        .split(',')
                        .map(|tag| tag.trim().to_string())
                        .collect();
                    manifest
                        .file_manifest_list
                        .elements
                        .iter()
                        .filter(|f| {
                            f.install_tags.iter().any(|it| install_tags.contains(it))
                                || f.install_tags.is_empty()
                        })
                        .map(|f| (f.filename.clone(), hex::encode(&f.hash)))
                        .collect()
                }
                None => manifest
                    .file_manifest_list
                    .elements
                    .iter()
                    .map(|f| (f.filename.clone(), hex::encode(&f.hash)))
                    .collect(),
            };

        // cli.py:1291-1296
        let total = file_list.len();
        let mut total_size: u64 = 0;
        for (filename, _) in &file_list {
            total_size += manifest.file_manifest_list.get_file_by_path(filename)?.file_size;
        }
        let mut num = 0u64;
        let mut processed = 0u64;
        let mut last_processed = 0u64;
        let mut speed = 0.0f64;
        let mut percentage = 0.0f64;
        let mut last_update = std::time::Instant::now();
        let mut failed: Vec<String> = Vec::new();
        let mut missing: Vec<String> = Vec::new();
        // cli.py:1303: written even when every file matches.
        let mut repair_file: Vec<String> = Vec::new();

        // cli.py:1302-1316: verification loop with progress output.
        info!(
            "Verifying {:?} version {:?}",
            igame.title, manifest.meta.build_version
        );
        let case_insensitive = igame.platform.starts_with("Win");
        let validator = validate_files(&igame.install_path, &file_list, None, None, case_insensitive)?;
        for (result, path, result_hash, bytes_read) in validator {
            processed += bytes_read;
            percentage = if total_size > 0 {
                (processed as f64 / total_size as f64) * 100.0
            } else {
                0.0
            };
            num += 1;

            // cli.py:1310-1313: speed update at most once per second.
            let delta = last_update.elapsed().as_secs_f64();
            if delta > 1.0 {
                speed = (processed - last_processed) as f64 / 1024.0 / 1024.0 / delta;
                last_processed = processed;
                last_update = std::time::Instant::now();
            }

            print!(
                "Verification progress: {}/{} ({:.1}%) [{:.1} MiB/s]\t\r",
                num, total, percentage, speed
            );
            let _ = io::stdout().flush();

            // cli.py:1318-1330
            match result {
                VerifyResult::HashMatch => {
                    repair_file.push(format!("{}:{}", result_hash, path));
                }
                VerifyResult::HashMismatch => {
                    error!("File does not match hash: {:?}", path);
                    repair_file.push(format!("{}:{}", result_hash, path));
                    failed.push(path);
                }
                VerifyResult::FileMissing => {
                    error!("File is missing: {:?}", path);
                    missing.push(path);
                }
                VerifyResult::OtherError => {
                    error!("Other failure (see log), treating file as missing: {:?}", path);
                    missing.push(path);
                }
            }
        }

        print!(
            "Verification progress: {}/{} ({:.1}%) [{:.1} MiB/s]\t\n",
            num, total, percentage, speed
        );
        let _ = io::stdout().flush();

        // cli.py:1334-1339: always write the repair file, even if all match.
        if !repair_file.is_empty() {
            let repair_filename = self
                .core
                .lgd
                .get_tmp_path()
                .join(format!("{}.repair", app_name));
            std::fs::write(&repair_filename, repair_file.join("\n"))?;
            debug!("Written repair file to {:?}", repair_filename);
        }

        // cli.py:1341-1346
        if missing.is_empty() && failed.is_empty() {
            info!("Verification finished successfully.");
        } else {
            error!(
                "Verification failed, {} file(s) corrupted, {} file(s) are missing.",
                failed.len(),
                missing.len()
            );
            if print_command {
                info!(
                    "Run {:?} to repair your game installation.",
                    format!("legendary repair {}", app_name)
                );
            }
        }

        Ok(())
    }

    /// Port of Python import_game (cli.py:1348-1447).
    ///
    /// Deviations:
    /// - Python mutates the argparse namespace (args.app_path, args.app_name)
    ///   across the recursive DLC import; the port keeps ImportArgs
    ///   immutable, resolves the absolute path locally and rebuilds an
    ///   ImportArgs per DLC (mirroring the namespace mutation).
    /// - Python os.path.abspath is normalized against the cwd; here the path
    ///   is made absolute by joining the cwd (no dot-segment normalization;
    ///   the existence check below rejects broken paths anyway).
    /// - Python os.name != nt becomes the compile-time cfg!(windows) check.
    /// - Python raises KeyError/IndexError on malformed DLC metadata; here
    ///   missing appId/title values degrade to empty strings (the base-game
    ///   is_installed check then fails with the normal error message).
    /// - args.yes is the global -y flag (module docs), not an ImportArgs
    ///   field; a DLC prompt io error is treated as a no (unwrap_or).
    /// - Python computes the found/total ratio before the found == 0 early
    ///   return, raising ZeroDivisionError for an empty manifest; here the
    ///   ratio is computed after the early return (unreachable for
    ///   total == 0) and defaults to 1.0.
    pub fn import_game(&mut self, args: &ImportArgs) -> Result<()> {
        // cli.py:1349-1352: logger.fatal maps to error! (module docs).
        if !self.core.lgd.lock_installed() {
            error!("Failed to acquire installed data lock, only one instance of Legendary may install/import/move applications at a time.");
            return Ok(());
        }

        // cli.py:1354-1356: abspath + alias resolution.
        let raw_path = Path::new(&args.app_path);
        let app_path = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(raw_path))
                .unwrap_or_else(|_| raw_path.to_path_buf())
        };
        let app_name = self.resolve_aliases(&args.app_name);
        let app_path_str = app_path.to_string_lossy().to_string();

        // cli.py:1358-1360
        if !app_path.exists() {
            error!("Specified path {:?} does not exist!", app_path_str);
            return Ok(());
        }

        // cli.py:1362-1364
        if self.core.is_installed(&app_name) {
            error!("Game is already installed!");
            return Ok(());
        }

        // cli.py:1366-1368
        if !self.core.login(false)? {
            error!("Log in failed!");
            return Ok(());
        }

        // cli.py:1370-1374: logger.fatal maps to error! (module docs).
        let game = match self.core.get_game(&app_name, true, args.platform.as_deref())? {
            Some(game) => game,
            None => {
                error!("Did not find game {:?} on account.", app_name);
                return Ok(());
            }
        };
        let kind = if game.is_dlc() { "DLC" } else { "Game" };

        // cli.py:1376-1387: DLCs need their base game installed.
        if game.is_dlc() {
            let release_info = game
                .metadata
                .get("mainGameItem")
                .and_then(|item| item.get("releaseInfo"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if release_info.is_empty() {
                error!("Unable to get base game information for DLC, cannot continue.");
                return Ok(());
            }
            let main_game_appname = release_info
                .first()
                .and_then(|item| item.get("appId"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let main_game_title = game
                .metadata
                .get("mainGameItem")
                .and_then(|item| item.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !self.core.is_installed(&main_game_appname) {
                error!(
                    "Import candidate is DLC but base game {:?} (App name: {:?}) is not installed!",
                    main_game_title, main_game_appname
                );
                return Ok(());
            }
        }

        // cli.py:1389-1390: core import. Python passes platform=args.platform
        // (None when unset) and egl_guid defaults to empty; the port requires
        // concrete strings, so an unset platform resolves to Windows (the
        // InstalledGame JSON default, game.rs:390).
        let platform = args.platform.as_deref().unwrap_or("Windows");
        let (manifest, mut igame) = self.core.import_game(&game, &app_path_str, "", platform)?;

        // cli.py:1391-1393
        let mut exe_path = app_path.join(manifest.meta.launch_exe.trim_start_matches('/'));
        if !cfg!(windows) {
            exe_path = PathBuf::from(case_insensitive_file_search(&exe_path.to_string_lossy()));
        }

        // cli.py:1394-1398: existence ratio of the manifest files.
        let total = manifest.file_manifest_list.elements.len();
        let found = manifest
            .file_manifest_list
            .elements
            .iter()
            .filter(|f| app_path.join(&f.filename).exists())
            .count();

        // cli.py:1400-1409
        if found == 0 {
            error!(
                "No files belonging to {} {:?} ({}) found in the specified location, please verify that the path is correct.",
                kind, game.app_title, game.app_name
            );
            if !game.is_dlc() {
                // Check if the game folder is in the path, suggest alternative.
                let folder = game
                    .metadata
                    .get("customAttributes")
                    .and_then(|attrs| attrs.get("FolderName"))
                    .and_then(|folder_item| folder_item.get("value"))
                    .and_then(Value::as_str)
                    .unwrap_or(&game.app_name);
                if !folder.is_empty() && !app_path_str.contains(folder) {
                    let new_path = app_path.join(folder);
                    info!("Did you mean {:?}?", new_path.to_string_lossy());
                }
            }
            return Ok(());
        }
        let ratio = if total == 0 { 1.0 } else { found as f64 / total as f64 };

        // cli.py:1411-1414
        if !game.is_dlc() && !exe_path.exists() && !args.disable_check {
            error!(
                "Game executable could not be found at {:?}, please verify that the specified path is correct.",
                exe_path.to_string_lossy()
            );
            return Ok(());
        }

        // cli.py:1416-1420
        if ratio < 0.95 {
            warn!(
                "Some files are missing from the game installation, install may not match latest Epic Games Store version or might be corrupted."
            );
        } else {
            info!("{} install appears to be complete.", kind);
        }

        // cli.py:1422
        self.core.install_game(&mut igame)?;

        // cli.py:1423-1429
        if igame.needs_verification {
            info!(
                "NOTE: The {} installation will have to be verified before it can be updated with legendary.",
                kind
            );
            info!("Run {:?} to do so.", format!("legendary repair {}", app_name));
        } else {
            info!(
                "Installation had Epic Games Launcher metadata for version {:?}, verification will not be required.",
                igame.version
            );
        }

        // cli.py:1431-1444: offer to import the DLCs of this game.
        if !args.skip_dlcs {
            let dlcs = self.core.get_dlc_for_game(&game.app_name, Some("Windows"))?;
            if !dlcs.is_empty() {
                info!("Found {} items of DLC that could be imported.", dlcs.len());
                let mut import_dlc = true;
                if !self.yes && !args.with_dlcs {
                    if !get_boolean_choice(
                        "Do you wish to automatically attempt to import all DLCs?",
                        true,
                    )
                    .unwrap_or(false)
                    {
                        import_dlc = false;
                    }
                }

                if import_dlc {
                    for dlc in &dlcs {
                        // cli.py:1443-1444: Python mutates args.app_name and
                        // re-enters import_game for each DLC.
                        let dlc_args = ImportArgs {
                            app_name: dlc.app_name.clone(),
                            app_path: args.app_path.clone(),
                            disable_check: args.disable_check,
                            with_dlcs: args.with_dlcs,
                            skip_dlcs: args.skip_dlcs,
                            platform: args.platform.clone(),
                        };
                        self.import_game(&dlc_args)?;
                    }
                }
            }
        }

        // cli.py:1446
        info!("{} {:?} has been imported.", kind, game.app_title);

        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 6 (egl-sync).
    pub fn egs_sync(&mut self, _args: &EglSyncArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 6 (status).
    pub fn status(&mut self, _args: &StatusArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 6 (info).
    pub fn info(&mut self, _args: &InfoArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 7 (alias).
    pub fn alias(&mut self, _args: &AliasArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 7 (cleanup).
    pub fn cleanup(&mut self, _args: &CleanupArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 7 (activate).
    pub fn activate(&mut self, _args: &ActivateArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 7 (get-token).
    pub fn get_token(&mut self, _args: &GetTokenArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 8 (eos-overlay).
    pub fn manage_eos_overlay(&mut self, _args: &EosOverlayArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 8 (crossover).
    pub fn crossover_setup(&mut self, _args: &CrossoverArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 8 (move).
    pub fn r#move(&mut self, _args: &MoveArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 8 (achievements).
    pub fn achievements(&mut self, _args: &AchievementsArgs) -> Result<()> {
        Ok(())
    }
}

/// Port of Python shlex.quote (used by shlex.join at cli.py:670, 722, 829,
/// 841): an argument is returned unchanged when it consists only of ASCII
/// word characters plus @%+=:,./- (the re.ASCII \w set); otherwise it is
/// wrapped in single quotes with embedded single quotes replaced by the
/// four-character sequence double, single, double, single.
fn shlex_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    let safe = arg.chars().all(|ch| {
        ch.is_ascii_alphanumeric()
            || matches!(ch, '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-')
    });
    if safe {
        arg.to_string()
    } else {
        let mut quoted = String::with_capacity(arg.len() + 2);
        quoted.push('\'');
        for ch in arg.chars() {
            if ch == '\'' {
                // Matches Python: an embedded quote becomes double, single,
                // double, single (close the quoted segment, add a quoted
                // single quote, reopen).
                quoted.push_str("\"'\"'");
            } else {
                quoted.push(ch);
            }
        }
        quoted.push('\'');
        quoted
    }
}

/// Port of Python shlex.join: quoted arguments joined with single spaces.
fn shlex_join(args: &[String]) -> String {
    args.iter()
        .map(|arg| shlex_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Convert a launch parameter list to owned strings. The lists hold plain
/// strings in practice (core.rs builds them from strings); non-string
/// values are stringified via Display as a graceful superset (Python
/// subprocess would reject non-strings).
fn json_list_to_strings(values: &[Value]) -> Vec<String> {
    values
        .iter()
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .collect()
}

/// Render the environment overrides the way cli.py:724-726 and 741-743 do:
/// k=v pairs joined with comma-space, None when the environment is empty.
/// Deviation: serde_json maps iterate in sorted key order; Python dicts keep
/// insertion order.
fn format_env_overrides(environment: &Value) -> Option<String> {
    let object = environment.as_object().filter(|object| !object.is_empty())?;
    let pairs: Vec<String> = object
        .iter()
        .map(|(key, value)| match value {
            Value::String(text) => format!("{}={}", key, text),
            other => format!("{}={}", key, other),
        })
        .collect();
    Some(pairs.join(", "))
}

/// Port of the repeated Python pre-launch subprocess block (cli.py:730-737,
/// 778-785, 832-839): debug-log the command, shlex-split it, spawn with or
/// without the merged environment, wait when configured, and warn on any
/// failure; Python wraps the whole block in try/except Exception.
///
/// Deviations:
/// - std::process::Command inherits the parent environment, so a key popped
///   from the merged map (WINEPREFIX in the CrossOver case, cli.py:705, 805)
///   must be removed explicitly via env_remove (drop_wineprefix).
/// - Python repr() of the exception becomes the Debug formatting of the
///   shlex/IO error.
fn run_pre_launch_command(
    command: &str,
    wait: bool,
    env: Option<&HashMap<String, String>>,
    drop_wineprefix: bool,
) {
    debug!("Running pre-launch command: {}", command);
    let parts: Vec<String> = match shlex::split(command) {
        Some(parts) => parts,
        None => {
            // Python shlex.split raises ValueError on unbalanced quotes.
            warn!("Pre-launch command failed: shlex parse error (unbalanced quotes)");
            return;
        }
    };
    if parts.is_empty() {
        // Python Popen raises IndexError on an empty command list.
        warn!("Pre-launch command failed: empty command");
        return;
    }

    let mut cmd = std::process::Command::new(&parts[0]);
    cmd.args(&parts[1..]);
    if let Some(env) = env {
        cmd.envs(env);
    }
    if drop_wineprefix {
        cmd.env_remove("WINEPREFIX");
    }

    let result = if wait {
        debug!("Waiting for pre-launch command to finish...");
        cmd.status().map(|_| ())
    } else {
        cmd.spawn().map(|_| ())
    };
    if let Err(err) = result {
        warn!("Pre-launch command failed: {:?}", err);
    }
}
