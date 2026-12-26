use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::model::Event;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct MetaFile {
    #[serde(default)]
    entries: Vec<MetaEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MetaEntry {
    fingerprint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_modified: Option<String>,
}

pub fn meta_path(apts_path: &Path) -> PathBuf {
    apts_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("meta.toml")
}

/// Canonical representation of an event excluding its volatile metadata.
pub fn fingerprint(event: &Event) -> String {
    format!(
        "{:?}/{:?}/{:?}/{:?}/{:?}/{:?}/{:?}/{:?}/{}",
        event.kind,
        event.start,
        event.duration_secs,
        event.summary,
        event.description,
        event.alarm,
        event.recurrence,
        event.exceptions,
        event.is_all_day()
    )
}

pub fn load(apts_path: &Path, events: &mut [Event]) -> Result<()> {
    let path = meta_path(apts_path);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            for event in events {
                event.uid = None;
                event.last_modified = None;
            }
            return Ok(());
        }
        Err(err) => {
            return Err(err).with_context(|| format!("could not read {}", path.display()));
        }
    };
    let parsed: MetaFile =
        toml::from_str(&text).with_context(|| format!("could not parse {}", path.display()))?;
    let mut by_fingerprint: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, entry) in parsed.entries.iter().enumerate() {
        by_fingerprint
            .entry(entry.fingerprint.as_str())
            .or_default()
            .push(index);
    }
    for indices in by_fingerprint.values_mut() {
        indices.reverse();
    }
    for event in events.iter_mut() {
        event.uid = None;
        event.last_modified = None;
        let fp = fingerprint(event);
        if let Some(pos) = by_fingerprint
            .get_mut(fp.as_str())
            .and_then(|indices| indices.pop())
        {
            let entry = &parsed.entries[pos];
            event.uid = entry.uid.clone();
            event.last_modified = entry
                .last_modified
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.with_timezone(&Utc));
        }
    }
    Ok(())
}

pub fn save(apts_path: &Path, events: &[Event]) -> Result<()> {
    let entries: Vec<MetaEntry> = events
        .iter()
        .filter(|e| e.uid.is_some() || e.last_modified.is_some())
        .map(|event| MetaEntry {
            fingerprint: fingerprint(event),
            uid: event.uid.clone(),
            last_modified: event
                .last_modified
                .map(|dt| dt.to_rfc3339_opts(SecondsFormat::AutoSi, true)),
        })
        .collect();
    if entries.is_empty() {
        // Remove stale metadata when no event carries one.
        let path = meta_path(apts_path);
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        return Ok(());
    }
    let text =
        toml::to_string_pretty(&MetaFile { entries }).context("could not encode metadata")?;
    crate::db::write_atomic(&meta_path(apts_path), &text)
}
