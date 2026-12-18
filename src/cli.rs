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
use log::{error, info, warn};
use serde_json::Value;
use std::fmt::Write as _;
use std::io::{self, BufRead, Write as _};
use std::path::{Path, PathBuf};

use crate::core::LegendaryCore;
use crate::lfs::wine_helpers::{get_shell_folders, read_registry};
use crate::utils::cli::get_boolean_choice;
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
        Some(CliCommand::Verify(args)) => cli_app.verify_game(args)?,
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

impl LegendaryCLI {
    /// TEMPORARY STUB - replaced by task-11 section 2 (list / list-games).
    pub fn list_games(&mut self, _args: &ListArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 2 (list-installed).
    pub fn list_installed(&mut self, _args: &ListInstalledArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 2 (list-files).
    pub fn list_files(&mut self, _args: &ListFilesArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 2 (list-saves).
    pub fn list_saves(&mut self, _args: &ListSavesArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 2 (download-saves).
    pub fn download_saves(&mut self, _args: &DownloadSavesArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 2 (clean-saves).
    pub fn clean_saves(&mut self, _args: &CleanSavesArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 2 (sync-saves).
    pub fn sync_saves(&mut self, _args: &SyncSavesArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 3 (launch).
    pub fn launch_game(&mut self, _args: &LaunchArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 4 (install/download/update/repair).
    pub fn install_game(&mut self, _args: &InstallArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 5 (uninstall).
    pub fn uninstall_game(&mut self, _args: &UninstallArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 5 (verify / verify-game).
    pub fn verify_game(&mut self, _args: &VerifyArgs) -> Result<()> {
        Ok(())
    }

    /// TEMPORARY STUB - replaced by task-11 section 5 (import / import-game).
    pub fn import_game(&mut self, _args: &ImportArgs) -> Result<()> {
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
