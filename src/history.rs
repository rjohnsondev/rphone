//! Recently dialled numbers, persisted to `recent.toml` next to `config.toml`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

const MAX_ENTRIES: usize = 100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub number: String,
    /// RFC 3339 local time of the call.
    pub time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    /// Most recent first.
    #[serde(default)]
    calls: Vec<Entry>,
}

pub struct History {
    path: PathBuf,
    pub entries: Vec<Entry>,
}

impl History {
    pub fn default_path() -> Result<PathBuf> {
        Ok(crate::config::Config::default_path()?.with_file_name("recent.toml"))
    }

    /// Load the history; a missing file is an empty history.
    pub fn load(path: PathBuf) -> Result<Self> {
        let entries = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str::<File>(&text)
                .with_context(|| format!("parsing {}", path.display()))?
                .calls,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Ok(Self { path, entries })
    }

    /// Record a dialled number unless it equals the most recent entry.
    /// Returns whether the list changed.
    pub fn add(&mut self, number: &str, account: Option<&str>) -> Result<bool> {
        let number = number.trim();
        if number.is_empty() || self.entries.first().is_some_and(|e| e.number == number) {
            return Ok(false);
        }
        self.entries.insert(
            0,
            Entry {
                number: number.to_string(),
                time: chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
                account: account.map(str::to_string),
            },
        );
        self.entries.truncate(MAX_ENTRIES);
        self.save()?;
        Ok(true)
    }

    pub fn remove(&mut self, index: usize) -> Result<()> {
        if index < self.entries.len() {
            self.entries.remove(index);
            self.save()?;
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        write_atomic(&self.path, &toml::to_string(&File { calls: self.entries.clone() })?)
            .with_context(|| format!("writing {}", self.path.display()))
    }
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

impl Entry {
    /// Short display time: `HH:MM` today, `DD Mon` otherwise.
    pub fn short_time(&self) -> String {
        match chrono::DateTime::parse_from_rfc3339(&self.time) {
            Ok(t) => {
                let t = t.with_timezone(&chrono::Local);
                if t.date_naive() == chrono::Local::now().date_naive() {
                    t.format("%H:%M").to_string()
                } else {
                    t.format("%d %b").to_string()
                }
            }
            Err(_) => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_repeat_of_last_entry_and_persists() {
        let dir = std::env::temp_dir().join(format!("rphone-test-{}", std::process::id()));
        let path = dir.join("recent.toml");
        let _ = std::fs::remove_file(&path);
        let mut h = History::load(path.clone()).unwrap();
        assert!(h.add("0412", Some("a")).unwrap());
        assert!(!h.add("0412", Some("a")).unwrap());
        assert!(h.add("1234", None).unwrap());
        assert!(h.add("0412", None).unwrap()); // differs from the last entry
        let reloaded = History::load(path).unwrap();
        let numbers: Vec<_> = reloaded.entries.iter().map(|e| e.number.as_str()).collect();
        assert_eq!(numbers, ["0412", "1234", "0412"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
