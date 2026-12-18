//! CLI helper prompts ported from `legendary/utils/cli.py`.
//!
//! `get_boolean_choice`, `get_int_choice`, `sdl_prompt` and `strtobool` are
//! ported faithfully. `strtobool` keeps the Python truth table (including the
//! empty-string -> 0 case) and returns `i32`.
use std::io::{self, Write};

/// Convert a string representation of truth to true (1) or false (0).
///
/// True values are `y`, `yes`, `t`, `true`, `on`, and `1`; false values are
/// `n`, `no`, `f`, `false`, `off`, `0`, and `''`.
///
/// Returns an error if `val` is anything else, mirroring Python's
/// `ValueError`.
pub fn strtobool(val: &str) -> Result<i32, String> {
    let val = val.to_lowercase();
    match val.as_str() {
        "y" | "yes" | "t" | "true" | "on" | "1" => Ok(1),
        "n" | "no" | "f" | "false" | "off" | "0" | "" => Ok(0),
        _ => Err(format!("invalid truth value {:?}", val)),
    }
}

pub fn get_boolean_choice(prompt: &str, default: bool) -> Result<bool, io::Error> {
    let yn = if default { "Y/n" } else { "y/N" };
    print!("{} [{}]: ", prompt, yn);
    io::stdout().flush()?;

    let mut choice = String::new();
    io::stdin().read_line(&mut choice)?;
    let choice = choice.trim();

    if choice.is_empty() {
        return Ok(default);
    }
    Ok(choice.chars().next().unwrap_or('n').to_ascii_lowercase() == 'y')
}

pub fn get_int_choice(
    prompt: &str,
    default: Option<i64>,
    min_choice: Option<i64>,
    max_choice: Option<i64>,
    return_on_invalid: bool,
) -> Result<Option<i64>, io::Error> {
    let prompt = match default {
        Some(d) => format!("{} [{}]: ", prompt, d),
        None => format!("{}: ", prompt),
    };

    let mut return_on_invalid = return_on_invalid;
    loop {
        print!("{}", prompt);
        io::stdout().flush()?;

        let mut inp = String::new();
        io::stdin().read_line(&mut inp)?;
        let inp = inp.trim();

        if !inp.is_empty() {
            match inp.parse::<i64>() {
                Ok(choice) => {
                    if let Some(min) = min_choice {
                        if choice < min {
                            println!("Number must be greater than {}", min);
                            if return_on_invalid {
                                return Ok(None);
                            }
                            return_on_invalid = true;
                            continue;
                        }
                    }
                    if let Some(max) = max_choice {
                        if choice > max {
                            println!("Number must be less than {}", max);
                            if return_on_invalid {
                                return Ok(None);
                            }
                            return_on_invalid = true;
                            continue;
                        }
                    }
                    return Ok(Some(choice));
                }
                Err(_) => {
                    if return_on_invalid {
                        return Ok(None);
                    }
                    return_on_invalid = true;
                    continue;
                }
            }
        } else {
            return Ok(default);
        }
    }
}

pub fn sdl_prompt(sdl_data: &serde_json::Value, title: &str) -> Vec<String> {
    let mut tags: Vec<String> = vec![String::new()];

    if let Some(required) = sdl_data.get("__required") {
        if let Some(req_tags) = required.get("tags").and_then(|t| t.as_array()) {
            for tag in req_tags {
                if let Some(tag) = tag.as_str() {
                    tags.push(tag.to_string());
                }
            }
        }
    }

    println!(
        "You are about to install {}, this application supports selective downloads.",
        title
    );
    println!("The following optional packs are available (tag - name):");

    let mut first_two: Vec<&str> = Vec::new();
    if let Some(obj) = sdl_data.as_object() {
        for (tag, info) in obj {
            if tag == "__required" {
                continue;
            }
            if let Some(info) = info.as_object() {
                if let Some(name) = info.get("name").and_then(|n| n.as_str()) {
                    println!(" * {} - {}", tag, name);
                }
            }
            if first_two.len() < 2 {
                first_two.push(tag.as_str());
            }
        }
    }

    let examples = first_two.join(", ");
    println!(
        "Please enter tags of pack(s) to install (space/comma-separated, e.g. \"{}\")",
        examples
    );
    println!("Leave blank to use defaults (only required data will be downloaded).");
    print!("Additional packs [Enter to confirm]: ");
    io::stdout().flush().ok();

    let mut choices = String::new();
    let _ = io::stdin().read_line(&mut choices);
    let choices = choices.trim();

    if choices.is_empty() {
        return tags;
    }

    let choices = choices.trim_matches('"').replace(',', " ");
    for c in choices.split_whitespace() {
        let c = c.trim();
        if sdl_data.get(c).is_some() {
            if let Some(info) = sdl_data.get(c).and_then(|v| v.get("tags")) {
                if let Some(tags_arr) = info.as_array() {
                    for tag in tags_arr {
                        if let Some(tag) = tag.as_str() {
                            tags.push(tag.to_string());
                        }
                    }
                }
            }
        } else {
            println!("Invalid tag: {}", c);
        }
    }

    tags
}
