//! Game name alias generation ported from `legendary/utils/aliasing.py`.
//!
//! `generate_aliases` produces a sorted, de-duplicated list of alias strings
//! for a game name. The port is line-for-line faithful to the Python
//! implementation, including Roman-numeral substitution, the single-`f`
//! "Battlefront -> BF" style splitting, and recursive subtitle/folder
//! handling.
//!
//! Deviations: uses `Vec<String>` and `BTreeSet` instead of Python lists and
//! `set`/`sorted`; behaviour is otherwise identical.
use std::collections::BTreeSet;

/// Characters legal in an alias part: ASCII lowercase + digits.
const ALLOWED_CHARACTERS: &str = "abcdefghijklmnopqrstuvwxyz0123456789";

/// Roman numeral -> digit substitution table (i..xx).
const ROMAN: &[(&str, &str)] = &[
    ("i", "1"), ("ii", "2"), ("iii", "3"), ("iv", "4"), ("v", "5"),
    ("vi", "6"), ("vii", "7"), ("viii", "8"), ("ix", "9"), ("x", "10"),
    ("xi", "11"), ("xii", "12"), ("xiii", "13"), ("xiv", "14"), ("xv", "15"),
    ("xvi", "16"), ("xvii", "17"), ("xviii", "18"), ("xix", "19"), ("xx", "20"),
];

fn roman_get(part: &str) -> &str {
    ROMAN.iter().find(|(k, _)| *k == part).map(|(_, v)| *v).unwrap_or(part)
}

fn roman_contains(part: &str) -> bool {
    ROMAN.iter().any(|(k, _)| *k == part)
}

fn filter_input(input: &str) -> String {
    input.chars().filter(|c| ALLOWED_CHARACTERS.contains(*c)).collect()
}

/// Split and filter a game name into lowercase alias parts.
fn game_parts(game_name: &str) -> Vec<String> {
    game_name
        .to_lowercase()
        .split_whitespace()
        .map(filter_input)
        .filter(|p| !p.is_empty())
        .collect()
}

/// Generate aliases for a game name, mirroring `generate_aliases` from
/// `legendary/utils/aliasing.py`.
pub fn generate_aliases(
    game_name: &str,
    game_folder: Option<&str>,
    split_words: bool,
    app_name: Option<&str>,
) -> Vec<String> {
    let game_parts = game_parts(game_name);

    let mut aliases: Vec<String> = Vec::new();
    aliases.push(game_name.to_lowercase().trim().to_string());
    aliases.push(game_parts.join(" "));
    aliases.push(game_parts.join(""));
    aliases.push(
        game_parts
            .iter()
            .map(|p| roman_get(p).to_string())
            .collect::<String>(),
    );

    // single word abbreviation
    if let Some(first_word) =
        game_parts.iter().find(|p| !matches!(p.as_str(), "for" | "the" | "of"))
    {
        if first_word.len() > 1 {
            aliases.push(first_word.clone());
        }
    }

    // remove subtitle from game
    if game_name.contains(':') {
        let before = game_name.split(':').next().unwrap_or(game_name);
        aliases.extend(generate_aliases(before, None, split_words, None));
    }
    if game_name.contains('-') {
        aliases.extend(generate_aliases(
            &game_name.replace('-', " "),
            None,
            split_words,
            None,
        ));
    }
    // include folder name for alternative short forms
    if let Some(folder) = game_folder {
        aliases.extend(generate_aliases(folder, None, false, None));
    }
    // include lowercase version of app name in aliases
    if let Some(name) = app_name {
        aliases.push(name.to_lowercase());
    }
    // include initialisms
    if game_parts.len() > 1 {
        aliases.push(
            game_parts
                .iter()
                .map(|p| p[0..1].to_string())
                .collect::<String>(),
        );
        aliases.push(
            game_parts
                .iter()
                .map(|p| {
                    if roman_contains(p) {
                        p.to_string()
                    } else {
                        p[0..1].to_string()
                    }
                })
                .collect::<String>(),
        );
        aliases.push(
            game_parts
                .iter()
                .map(|p| {
                    if roman_contains(p) {
                        roman_get(p).to_string()
                    } else {
                        p[0..1].to_string()
                    }
                })
                .collect::<String>(),
        );
    }
    // Attempt to address cases like "Battlefront" being shortened to "BF"
    if split_words {
        let mut new_game_parts: Vec<String> = Vec::new();
        for word in &game_parts {
            if word.len() >= 8
                && word[3..word.len() - 3].chars().filter(|c| *c == 'f').count() == 1
            {
                let word_middle = &word[3..word.len() - 3];
                let word_split = word_middle.split('f').collect::<Vec<_>>().join(" f");
                let new_word =
                    format!("{}{}{}", &word[0..3], word_split, &word[word.len() - 3..]);
                new_game_parts.extend(new_word.split_whitespace().map(|s| s.to_string()));
            } else {
                new_game_parts.push(word.clone());
            }
        }

        if new_game_parts.len() > 1 {
            aliases.push(
                new_game_parts
                    .iter()
                    .map(|p| p[0..1].to_string())
                    .collect::<String>(),
            );
            aliases.push(
                new_game_parts
                    .iter()
                    .map(|p| {
                        if roman_contains(p) {
                            p.to_string()
                        } else {
                            p[0..1].to_string()
                        }
                    })
                    .collect::<String>(),
            );
            aliases.push(
                new_game_parts
                    .iter()
                    .map(|p| {
                        if roman_contains(p) {
                            roman_get(p).to_string()
                        } else {
                            p[0..1].to_string()
                        }
                    })
                    .collect::<String>(),
            );
        }
    }

    // return sorted uniques
    let set: BTreeSet<String> = aliases.into_iter().collect();
    set.into_iter().collect()
}
