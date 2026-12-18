//! Configuration file handling, ported from legendary/models/config.py.
//!
//! LGDConf wraps ini::configparser::Ini (re-exported by the ini crate)
//! and mirrors configparser.ConfigParser subclass behaviour:
//! case-preserving option names, modified/read_only/modtime tracking,
//! mtime capture on read, and an updated mtime on write.
//!
//! Deviations:
//! * configparser 1.x lowercases section and key names, so exact case
//!   preservation (Python's optionxform = str) cannot be guaranteed —
//!   lookups are case-insensitive.
//! * Ini::load replaces the loaded config on every call, whereas Python's
//!   ConfigParser.read() accumulates sections across calls.
//! * Missing config files are ignored on read, mirroring Python's
//!   ConfigParser.read().
//! * Python's __setitem__ is not ported; use set.

use anyhow::{Context, Result};
use log::debug;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use ini::configparser::ini::Ini;

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// legendary.conf handle, port of Python's LGDConf.
pub struct LGDConf {
    pub ini: Ini,
    pub modified: bool,
    pub read_only: bool,
    pub modtime: Option<i64>,
}

impl Default for LGDConf {
    fn default() -> Self {
        Self::new()
    }
}

impl LGDConf {
    pub fn new() -> Self {
        Self {
            ini: Ini::new(),
            modified: false,
            read_only: false,
            modtime: None,
        }
    }

    /// Load filename, capturing its modification time first (if it exists).
    /// Missing files are ignored, mirroring ConfigParser.read().
    pub fn read<P: AsRef<Path>>(&mut self, filename: P) -> Result<()> {
        let path = filename.as_ref();
        if path.exists() {
            if let Ok(meta) = fs::metadata(path) {
                if let Ok(modified) = meta.modified() {
                    if let Ok(dur) = modified.duration_since(UNIX_EPOCH) {
                        self.modtime = Some(dur.as_secs() as i64);
                    }
                }
            }
        }
        let text = path.to_string_lossy();
        match self.ini.load(&text) {
            Ok(_) => {}
            Err(_) if !path.exists() => {}
            Err(e) => {
                anyhow::bail!("failed to read config {}: {}", text, e)
            }
        }
        Ok(())
    }

    /// Write the config to filename, clearing modified and refreshing
    /// modtime, mirroring LGDConf.write().
    pub fn write<P: AsRef<Path>>(&mut self, filename: P) -> Result<()> {
        self.modified = false;
        let text = filename.as_ref().to_string_lossy();
        self.ini
            .write(&text)
            .with_context(|| format!("failed to write config {text}"))?;
        self.modtime = Some(now_seconds());
        Ok(())
    }

    /// Set option on section to value, creating the section if needed.
    /// No-op when read_only, mirroring LGDConf.set().
    pub fn set(&mut self, section: &str, option: &str, value: Option<&str>) {
        if self.read_only {
            debug!("LGDConf is read-only, ignoring set on [{section}] {option}", section = section, option = option);
            return;
        }
        self.modified = true;
        self.ini.set(section, option, value.map(|v| v.to_string()));
    }

    /// Remove option from section. No-op when read_only, mirroring
    /// LGDConf.remove_option().
    pub fn remove_option(&mut self, section: &str, option: &str) -> bool {
        if self.read_only {
            debug!("LGDConf is read-only, ignoring remove_option on [{section}] {option}", section = section, option = option);
            return false;
        }
        self.modified = true;
        self.ini.remove_key(section, option).is_some()
    }

    /// Convenience getter mirroring conf.get(section, option).
    pub fn get(&self, section: &str, option: &str) -> Option<String> {
        self.ini.get(section, option)
    }
}
