//! Selective-download definitions ported from `legendary/utils/selective_dl.py`.
//!
//! Static per-game downloadable-content dictionaries plus [`get_sdl_appname`]
//! which resolves a game's `app_name` to the key in [`GAMES`].
//!
//! The original data is ported verbatim. `GAMES` preserves insertion order so
//! [`get_sdl_appname`] matches the same game as the Python iteration order.
use serde_json::{json, Value};
use std::sync::OnceLock;

/// Cyberpunk 2077 ("Ginger") voice-language packs.
fn cyberpunk_sdl() -> Value {
    json!({
        "de": {"tags": ["voice_de_de"], "name": "Deutsch"},
        "es": {"tags": ["voice_es_es"], "name": "español (España)"},
        "fr": {"tags": ["voice_fr_fr"], "name": "français"},
        "it": {"tags": ["voice_it_it"], "name": "italiano"},
        "ja": {"tags": ["voice_ja_jp"], "name": "日本語"},
        "ko": {"tags": ["voice_ko_kr"], "name": "한국어"},
        "pl": {"tags": ["voice_pl_pl"], "name": "polski"},
        "pt": {"tags": ["voice_pt_br"], "name": "português brasileiro"},
        "ru": {"tags": ["voice_ru_ru"], "name": "русский"},
        "cn": {"tags": ["voice_zh_cn"], "name": "中文（中国）"}
    })
}

/// Fortnite chunk / language packs.
fn fortnite_sdl() -> Value {
    json!({
        "__required": {"tags": ["chunk0", "chunk10"], "name": "Fortnite Core"},
        "stw": {"tags": ["chunk11", "chunk11optional"], "name": "Fortnite Save the World"},
        "hd_textures": {"tags": ["chunk10optional"], "name": "High Resolution Textures"},
        "lang_de": {"tags": ["chunk2"], "name": "(Language Pack) Deutsch"},
        "lang_fr": {"tags": ["chunk5"], "name": "(Language Pack) français"},
        "lang_pl": {"tags": ["chunk7"], "name": "(Language Pack) polski"},
        "lang_ru": {"tags": ["chunk8"], "name": "(Language Pack) русский"},
        "lang_cn": {"tags": ["chunk9"], "name": "(Language Pack) 中文（中国）"}
    })
}

/// `games` from the Python module: `app_name` key → SDL definitions.
/// Insertion order is preserved (`Fortnite` before `Ginger`).
pub fn games() -> &'static [(&'static str, Value)] {
    static GAMES: OnceLock<Vec<(&'static str, Value)>> = OnceLock::new();
    GAMES.get_or_init(|| vec![(
        "Fortnite",
        fortnite_sdl(),
    ), (
        "Ginger",
        cyberpunk_sdl(),
    )])
}

/// Resolve `app_name` to the selective-download game key, mirroring
/// `get_sdl_appname` from `legendary/utils/selective_dl.py`.
/// Returns `None` when no game key is a prefix of `app_name`.
pub fn get_sdl_appname(app_name: &str) -> Option<&str> {
    for (key, _) in games() {
        if key.ends_with("_Mac") {
            continue;
        }
        if app_name.starts_with(key) {
            return Some(key);
        }
    }
    None
}
