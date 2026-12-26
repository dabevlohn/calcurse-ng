use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::config::CaldavConfig;
use crate::db::Db;
use crate::ics::{self, ParsedEvent, stable_hash};
use crate::model::{Event, ItemKind};
use crate::notes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMeta {
    pub href: String,
    pub etag: String,
}

#[derive(Debug, Clone)]
pub struct RemoteObject {
    pub href: String,
    pub etag: String,
    pub ics: String,
}

pub trait Remote {
    fn list(&mut self) -> Result<Vec<RemoteMeta>>;
    fn get(&mut self, href: &str) -> Result<RemoteObject>;
    fn put(&mut self, href: &str, ics: &str, if_match: Option<&str>) -> Result<String>;
    fn href_for_new(&self, uid: &str) -> String;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    entries: Vec<StateEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StateEntry {
    href: String,
    etag: String,
    uid: String,
    content_hash: String,
    #[serde(default)]
    last_synced: String,
}

/// In-memory view of the sync state with O(1) lookup and replacement by
/// href/uid. Removed slots are tombstoned to keep surviving entries in their
/// original order when the state file is written back.
#[derive(Debug, Clone, Default)]
struct StateStore {
    slots: Vec<Option<StateEntry>>,
    by_href: HashMap<String, usize>,
    by_uid: HashMap<String, Vec<usize>>,
    active: usize,
}

impl StateStore {
    fn from_entries(entries: Vec<StateEntry>) -> Self {
        let mut store = Self {
            slots: Vec::with_capacity(entries.len()),
            ..Self::default()
        };
        for entry in entries {
            let index = store.slots.len();
            store.by_href.entry(entry.href.clone()).or_insert(index);
            store
                .by_uid
                .entry(entry.uid.clone())
                .or_default()
                .push(index);
            store.slots.push(Some(entry));
            store.active += 1;
        }
        store
    }

    fn len(&self) -> usize {
        self.active
    }

    fn iter(&self) -> impl Iterator<Item = &StateEntry> {
        self.slots.iter().filter_map(|entry| entry.as_ref())
    }

    fn first_by_uid(&self, uid: &str) -> Option<&StateEntry> {
        let indices = self.by_uid.get(uid)?;
        indices
            .iter()
            .find_map(|&index| self.slots.get(index).and_then(|entry| entry.as_ref()))
    }

    fn take_slot(&mut self, index: usize) -> Option<StateEntry> {
        let entry = self.slots.get_mut(index)?.take()?;
        self.active -= 1;
        if self.by_href.get(&entry.href) == Some(&index) {
            self.by_href.remove(&entry.href);
        }
        let mut remove_uid = false;
        if let Some(indices) = self.by_uid.get_mut(&entry.uid) {
            indices.retain(|&i| i != index);
            remove_uid = indices.is_empty();
        }
        if remove_uid {
            self.by_uid.remove(&entry.uid);
        }
        Some(entry)
    }

    fn replace_at(&mut self, index: usize, entry: StateEntry) {
        let Some(old) = self
            .slots
            .get_mut(index)
            .and_then(|slot| slot.replace(entry.clone()))
        else {
            return;
        };
        if old.uid != entry.uid {
            let mut remove_old_uid = false;
            if let Some(indices) = self.by_uid.get_mut(&old.uid) {
                indices.retain(|&i| i != index);
                remove_old_uid = indices.is_empty();
            }
            if remove_old_uid {
                self.by_uid.remove(&old.uid);
            }
        }
        if old.href != entry.href && self.by_href.get(&old.href) == Some(&index) {
            self.by_href.remove(&old.href);
        }
        self.by_href.insert(entry.href.clone(), index);
        let indices = self.by_uid.entry(entry.uid.clone()).or_default();
        if !indices.contains(&index) {
            indices.push(index);
        }
    }

    fn push(&mut self, entry: StateEntry) {
        let index = self.slots.len();
        self.by_href.insert(entry.href.clone(), index);
        self.by_uid
            .entry(entry.uid.clone())
            .or_default()
            .push(index);
        self.slots.push(Some(entry));
        self.active += 1;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub uploaded: usize,
    pub downloaded: usize,
    pub conflicts: usize,
    pub unchanged: usize,
}

impl SyncReport {
    pub fn line(&self) -> String {
        format!(
            "uploaded: {}, downloaded: {}, conflicts: {}, unchanged: {}",
            self.uploaded, self.downloaded, self.conflicts, self.unchanged
        )
    }
}

/// Optional live logger for sync progress. The CLI wires this to stderr;
/// the TUI suspends its screen and also logs to the terminal.
type LogSink = Rc<dyn Fn(&str)>;

#[derive(Clone, Default)]
pub struct SyncLog {
    sink: Option<LogSink>,
}

impl SyncLog {
    pub fn silent() -> Self {
        Self::default()
    }

    pub fn stderr() -> Self {
        Self::custom(|line| eprintln!("rcal sync: {line}"))
    }

    pub fn custom<F>(sink: F) -> Self
    where
        F: Fn(&str) + 'static,
    {
        Self {
            sink: Some(Rc::new(sink)),
        }
    }

    pub fn emit(&self, args: fmt::Arguments<'_>) {
        if let Some(sink) = &self.sink {
            sink(&crate::ui::sanitize_line(&args.to_string()));
        }
    }
}

pub fn state_path(db: &Db) -> std::path::PathBuf {
    db.path()
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("caldav-state.toml")
}

fn load_state(path: &Path) -> Result<Vec<StateEntry>> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err).with_context(|| format!("could not read {}", path.display())),
    };
    let file: StateFile =
        toml::from_str(&text).with_context(|| format!("could not parse {}", path.display()))?;
    Ok(file.entries)
}

fn save_state(path: &Path, state: &StateStore) -> Result<()> {
    let entries: Vec<StateEntry> = state.iter().cloned().collect();
    let text =
        toml::to_string_pretty(&StateFile { entries }).context("could not encode sync state")?;
    crate::db::write_atomic(path, &text)
}

fn now_string() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn upsert_state(state: &mut StateStore, href: &str, etag: &str, uid: &str, hash: &str) {
    let stale: Vec<usize> = state
        .by_uid
        .get(uid)
        .map(|indices| {
            indices
                .iter()
                .copied()
                .filter(|&index| {
                    state
                        .slots
                        .get(index)
                        .and_then(|slot| slot.as_ref())
                        .is_some_and(|entry| entry.href != href)
                })
                .collect()
        })
        .unwrap_or_default();
    for index in stale {
        state.take_slot(index);
    }
    let entry = StateEntry {
        href: href.to_string(),
        etag: etag.to_string(),
        uid: uid.to_string(),
        content_hash: hash.to_string(),
        last_synced: now_string(),
    };
    if let Some(&index) = state.by_href.get(href) {
        state.replace_at(index, entry);
    } else {
        state.push(entry);
    }
}

fn read_note(db: &Db, event: &Event) -> Option<Vec<u8>> {
    let token = event.description.as_deref()?;
    if !notes::safe_token(token) {
        return None;
    }
    fs::read(notes::notes_dir(db.path()).join(token)).ok()
}

fn fallback_key(event: &Event) -> String {
    format!("{}|{}|{}", event.start, event.duration_secs, event.summary)
}

fn signature(event: &Event, note: Option<&[u8]>) -> String {
    let note = note
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default();
    format!(
        "all_day={};start={};dur={};summary={:?};note={:?};alarm={};recurrence={:?};exceptions={:?}",
        event.is_all_day(),
        event.start,
        event.duration_secs,
        event.summary,
        note,
        event.alarm,
        event.recurrence,
        event.exceptions
    )
}

#[derive(Clone)]
struct LocalInfo {
    index: usize,
    uid: String,
    event: Event,
    note: Option<Vec<u8>>,
    signature: String,
    hash: String,
}

#[derive(Clone)]
struct RemoteParsed {
    href: String,
    etag: String,
    uid: Option<String>,
    event: Event,
    note: Option<String>,
    signature: String,
    hash: String,
}

fn parse_remote(obj: RemoteObject) -> Result<Option<RemoteParsed>> {
    let parsed = ics::parse_ics(&obj.ics)
        .with_context(|| format!("could not parse remote object {}", obj.href))?;
    let Some(item) = parsed.events.into_iter().next() else {
        return Ok(None);
    };
    let sig = signature(&item.event, item.note.as_deref().map(str::as_bytes));
    let hash = stable_hash(&sig);
    Ok(Some(RemoteParsed {
        href: obj.href,
        etag: obj.etag,
        uid: item.event.uid.clone(),
        event: item.event,
        note: item.note,
        signature: sig,
        hash,
    }))
}

fn generate_uid(db: &Db, state: &StateStore, seed: &str) -> String {
    let mut used: HashSet<String> = db
        .events()
        .iter()
        .filter_map(|e| e.uid.clone())
        .chain(state.iter().map(|e| e.uid.clone()))
        .collect();
    let base = stable_hash(seed);
    let mut n = 0u64;
    loop {
        let uid = format!("rcal-sync-{base}-{n}@rcal");
        if !used.contains(&uid) {
            used.insert(uid.clone());
            return uid;
        }
        n += 1;
    }
}

fn event_label(event: &Event) -> String {
    format!(
        "uid={} summary={:?}",
        event.uid.as_deref().unwrap_or("-"),
        event.summary
    )
}

fn modified_label(event: &Event) -> String {
    event
        .last_modified
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| "-".to_string())
}

fn resolve_conflict(
    db: &mut Db,
    remote: &mut dyn Remote,
    state: &mut StateStore,
    local: &LocalInfo,
    remote_item: &RemoteParsed,
    report: &mut SyncReport,
    log: &SyncLog,
) -> Result<()> {
    log.emit(format_args!(
        "conflict for {} at {}: local LAST-MODIFIED={}, remote LAST-MODIFIED={}",
        local.uid,
        remote_item.href,
        modified_label(&local.event),
        modified_label(&remote_item.event)
    ));
    log.emit(format_args!("  local event: {}", event_label(&local.event)));
    log.emit(format_args!(
        "  remote event: {}",
        event_label(&remote_item.event)
    ));
    let local_wins = local.event.last_modified >= remote_item.event.last_modified;
    report.conflicts += 1;
    if local_wins {
        log.emit(format_args!("  winner: local; pushing it to remote"));
        let win_ics = ics::export_single(&local.event, local.note.as_deref())?;
        let etag = remote.put(&remote_item.href, &win_ics, Some(&remote_item.etag))?;
        upsert_state(state, &remote_item.href, &etag, &local.uid, &local.hash);
        report.uploaded += 1;
        log.emit(format_args!(
            "  uploaded winner to {}: new ETag={etag}",
            remote_item.href
        ));

        let new_uid = generate_uid(
            db,
            state,
            &format!("{}:{}", remote_item.href, remote_item.signature),
        );
        let mut loser_event = remote_item.event.clone();
        loser_event.uid = Some(new_uid.clone());
        let note = remote_item.note.clone();
        ics::add_parsed_event(
            db,
            ParsedEvent {
                event: loser_event,
                note: note.clone(),
            },
        )?;
        let idx = db.events().len() - 1;
        let added = db.events()[idx].clone();
        let new_href = remote.href_for_new(&new_uid);
        let out = ics::export_single(&added, note.as_deref().map(str::as_bytes))?;
        let new_etag = remote.put(&new_href, &out, None)?;
        upsert_state(state, &new_href, &new_etag, &new_uid, &remote_item.hash);
        report.uploaded += 1;
        log.emit(format_args!(
            "  saved remote loser as new local event uid={new_uid}; uploaded to {new_href}: new ETag={new_etag}"
        ));
    } else {
        log.emit(format_args!(
            "  winner: remote; downloading it and preserving local version"
        ));
        let mut winner = remote_item.event.clone();
        winner.uid = Some(local.uid.clone());
        if winner.is_all_day() {
            let id = match local.event.kind {
                ItemKind::AllDay { id } => id,
                ItemKind::Timed => db.next_event_id(),
            };
            winner.kind = ItemKind::AllDay { id };
        }
        ics::attach_note_for_index(db, local.index, &mut winner, remote_item.note.as_deref())?;
        db.replace_with_metadata(local.index, winner)?;
        upsert_state(
            state,
            &remote_item.href,
            &remote_item.etag,
            &local.uid,
            &remote_item.hash,
        );
        report.downloaded += 1;
        log.emit(format_args!(
            "  updated local event {} from {} (ETag={})",
            local.uid, remote_item.href, remote_item.etag
        ));

        let new_uid = generate_uid(db, state, &format!("{}:{}", local.uid, local.signature));
        let mut loser_event = local.event.clone();
        loser_event.uid = Some(new_uid.clone());
        let note = local
            .note
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned());
        ics::add_parsed_event(
            db,
            ParsedEvent {
                event: loser_event,
                note: note.clone(),
            },
        )?;
        let idx = db.events().len() - 1;
        let added = db.events()[idx].clone();
        let new_href = remote.href_for_new(&new_uid);
        let out = ics::export_single(&added, local.note.as_deref())?;
        let new_etag = remote.put(&new_href, &out, None)?;
        upsert_state(state, &new_href, &new_etag, &new_uid, &local.hash);
        report.uploaded += 1;
        log.emit(format_args!(
            "  saved local loser as new event uid={new_uid}; uploaded to {new_href}: new ETag={new_etag}"
        ));
    }
    Ok(())
}

pub fn sync_with_remote(
    db: &mut Db,
    remote: &mut dyn Remote,
    state_file: &Path,
) -> Result<SyncReport> {
    sync_with_remote_logged(db, remote, state_file, &SyncLog::silent())
}

pub fn sync_with_remote_logged(
    db: &mut Db,
    remote: &mut dyn Remote,
    state_file: &Path,
    log: &SyncLog,
) -> Result<SyncReport> {
    log.emit(format_args!(
        "start: local events={}, state file={}",
        db.events().len(),
        state_file.display()
    ));
    let all_indices: Vec<usize> = (0..db.events().len()).collect();
    db.ensure_uids(&all_indices)?;
    log.emit(format_args!(
        "ensured UIDs for {} local event(s)",
        all_indices.len()
    ));

    let locals: Vec<LocalInfo> = db
        .events()
        .iter()
        .enumerate()
        .map(|(index, event)| {
            let uid = event.uid.clone().expect("uid ensured above");
            let note = read_note(db, event);
            let sig = signature(event, note.as_deref());
            let hash = stable_hash(&sig);
            LocalInfo {
                index,
                uid,
                event: event.clone(),
                note,
                signature: sig,
                hash,
            }
        })
        .collect();

    let mut state = StateStore::from_entries(load_state(state_file)?);
    log.emit(format_args!("loaded sync state: {} entries", state.len()));
    log.emit(format_args!("listing remote calendar"));
    let metas = remote.list()?;
    log.emit(format_args!(
        "remote list returned {} calendar object(s)",
        metas.len()
    ));
    for meta in &metas {
        log.emit(format_args!(
            "  remote object: {} (ETag={})",
            meta.href, meta.etag
        ));
    }
    let meta_etags: HashMap<String, String> = metas
        .iter()
        .map(|m| (m.href.clone(), m.etag.clone()))
        .collect();
    let state_by_href: HashMap<String, StateEntry> =
        state.iter().map(|e| (e.href.clone(), e.clone())).collect();
    let local_uids: HashSet<String> = locals.iter().map(|l| l.uid.clone()).collect();

    let mut fetch_hrefs: Vec<String> = Vec::new();
    for meta in &metas {
        match state_by_href.get(&meta.href) {
            Some(st) => {
                let local_exists = local_uids.contains(&st.uid);
                if meta.etag != st.etag || !local_exists {
                    let reason = if meta.etag != st.etag {
                        "remote ETag changed"
                    } else {
                        "local UID no longer exists"
                    };
                    log.emit(format_args!(
                        "fetch {}: {reason} (state ETag={}, remote ETag={})",
                        meta.href, st.etag, meta.etag
                    ));
                    fetch_hrefs.push(meta.href.clone());
                } else {
                    log.emit(format_args!(
                        "skip fetch {}: ETag unchanged and local UID exists",
                        meta.href
                    ));
                }
            }
            None => {
                log.emit(format_args!(
                    "fetch {}: not present in sync state",
                    meta.href
                ));
                fetch_hrefs.push(meta.href.clone());
            }
        }
    }
    let mut seen_fetch = HashSet::new();
    fetch_hrefs.retain(|h| seen_fetch.insert(h.clone()));

    let mut fetched: HashMap<String, RemoteParsed> = HashMap::new();
    for href in fetch_hrefs {
        log.emit(format_args!("GET {}", href));
        let obj = remote.get(&href)?;
        log.emit(format_args!(
            "GET {} succeeded: {} byte(s), ETag={}",
            href,
            obj.ics.len(),
            obj.etag
        ));
        if let Some(parsed) = parse_remote(obj)? {
            log.emit(format_args!(
                "parsed remote event {} at {} (hash={})",
                event_label(&parsed.event),
                href,
                parsed.hash
            ));
            fetched.insert(href, parsed);
        } else {
            log.emit(format_args!(
                "skip remote object {}: it contains no VEVENT",
                href
            ));
        }
    }

    let mut report = SyncReport::default();
    let mut handled_remote: HashSet<String> = HashSet::new();

    for local in &locals {
        log.emit(format_args!(
            "process local event: {} (hash={})",
            event_label(&local.event),
            local.hash
        ));
        let state_for_uid = state.first_by_uid(&local.uid).cloned();

        // Remote unchanged since the last sync: either no-op or push a
        // local-only edit using the known ETag.
        if let Some(st) = &state_for_uid
            && let Some(etag) = meta_etags.get(&st.href)
            && etag == &st.etag
            && !fetched.contains_key(&st.href)
        {
            handled_remote.insert(st.href.clone());
            if st.content_hash == local.hash {
                log.emit(format_args!(
                    "  unchanged: remote {} and local content match",
                    st.href
                ));
                report.unchanged += 1;
            } else {
                log.emit(format_args!(
                    "  local change detected: uploading to {} with If-Match ETag={etag}",
                    st.href
                ));
                let out = ics::export_single(&local.event, local.note.as_deref())?;
                let new_etag = remote.put(&st.href, &out, Some(etag.as_str()))?;
                upsert_state(&mut state, &st.href, &new_etag, &local.uid, &local.hash);
                report.uploaded += 1;
                log.emit(format_args!("  uploaded {}: new ETag={new_etag}", st.href));
            }
            continue;
        }

        // Look for a fetched remote object with the same UID, then fall back
        // to an identical event when no UID match exists.
        let mut matched_href: Option<String> = fetched
            .iter()
            .find(|(href, r)| {
                !handled_remote.contains(*href) && r.uid.as_deref() == Some(local.uid.as_str())
            })
            .map(|(href, _)| href.clone());
        let mut matched_by = "UID";
        if matched_href.is_none() {
            let local_key = fallback_key(&local.event);
            matched_href = fetched
                .iter()
                .find(|(href, r)| {
                    !handled_remote.contains(*href)
                        && r.uid.is_none()
                        && fallback_key(&r.event) == local_key
                })
                .map(|(href, _)| href.clone());
            matched_by = "fallback content";
        }

        if let Some(href) = matched_href {
            log.emit(format_args!(
                "  matched remote object {href} by {matched_by}"
            ));
            let remote_item = fetched.get(&href).expect("matched href exists").clone();
            handled_remote.insert(href.clone());
            if remote_item.signature == local.signature {
                let remote_hash = remote_item.hash.clone();
                if state_for_uid.as_ref().is_some_and(|st| {
                    st.href == href && st.content_hash == local.hash && st.etag == remote_item.etag
                }) {
                    log.emit(format_args!(
                        "  unchanged: remote and local signatures match"
                    ));
                    report.unchanged += 1;
                    continue;
                }
                log.emit(format_args!(
                    "  signatures match: recording remote ETag in sync state"
                ));
                upsert_state(
                    &mut state,
                    &href,
                    &remote_item.etag,
                    &local.uid,
                    &remote_hash,
                );
                report.unchanged += 1;
            } else {
                let local_changed = state_for_uid
                    .as_ref()
                    .is_none_or(|st| st.content_hash != local.hash);
                let remote_changed = state_for_uid
                    .as_ref()
                    .is_none_or(|st| st.href != href || st.etag != remote_item.etag);
                log.emit(format_args!(
                    "  content differs: local_changed={local_changed}, remote_changed={remote_changed}"
                ));
                if local_changed && remote_changed {
                    resolve_conflict(
                        db,
                        remote,
                        &mut state,
                        local,
                        &remote_item,
                        &mut report,
                        log,
                    )?;
                } else if remote_changed {
                    // Only the remote side changed since the last sync: accept
                    // it locally without treating it as a conflict.
                    log.emit(format_args!(
                        "  remote change only: downloading {} (ETag={})",
                        href, remote_item.etag
                    ));
                    let mut winner = remote_item.event.clone();
                    winner.uid = Some(local.uid.clone());
                    if local.event.is_all_day() {
                        let id = match local.event.kind {
                            ItemKind::AllDay { id } => id,
                            ItemKind::Timed => db.next_event_id(),
                        };
                        winner.kind = ItemKind::AllDay { id };
                    }
                    ics::attach_note_for_index(
                        db,
                        local.index,
                        &mut winner,
                        remote_item.note.as_deref(),
                    )?;
                    db.replace_with_metadata(local.index, winner)?;
                    upsert_state(
                        &mut state,
                        &href,
                        &remote_item.etag,
                        &local.uid,
                        &remote_item.hash,
                    );
                    report.downloaded += 1;
                    log.emit(format_args!("  downloaded remote change into local event"));
                } else {
                    // Only the local side changed: push it to the matched
                    // remote object, guarded by its current ETag.
                    log.emit(format_args!(
                        "  local change only: uploading to {} with If-Match ETag={}",
                        href, remote_item.etag
                    ));
                    let out = ics::export_single(&local.event, local.note.as_deref())?;
                    let new_etag = remote.put(&href, &out, Some(&remote_item.etag))?;
                    upsert_state(&mut state, &href, &new_etag, &local.uid, &local.hash);
                    report.uploaded += 1;
                    log.emit(format_args!("  uploaded {href}: new ETag={new_etag}"));
                }
            }
            continue;
        }

        // Only local: upload. Reuse the previous href when the server still
        // has it, otherwise allocate a new one.
        log.emit(format_args!(
            "  no matching remote object: uploading as a new local-only event"
        ));
        let (href, if_match) = match &state_for_uid {
            Some(st) if meta_etags.contains_key(&st.href) => {
                let etag = meta_etags.get(&st.href).cloned();
                log.emit(format_args!(
                    "  reusing previous remote href {} with If-Match ETag={}",
                    st.href,
                    etag.as_deref().unwrap_or("-")
                ));
                (st.href.clone(), etag)
            }
            Some(st) => {
                log.emit(format_args!(
                    "  previous href {} is gone from remote; allocating a new href",
                    st.href
                ));
                (remote.href_for_new(&local.uid), None)
            }
            None => {
                log.emit(format_args!("  no previous href; allocating a new href"));
                (remote.href_for_new(&local.uid), None)
            }
        };
        let out = ics::export_single(&local.event, local.note.as_deref())?;
        let new_etag = remote.put(&href, &out, if_match.as_deref())?;
        upsert_state(&mut state, &href, &new_etag, &local.uid, &local.hash);
        handled_remote.insert(href.clone());
        report.uploaded += 1;
        log.emit(format_args!(
            "  uploaded new object {href}: new ETag={new_etag}"
        ));
    }

    // Any fetched remote object not matched by UID or identical signature is
    // new and downloaded locally.
    let mut leftovers: Vec<RemoteParsed> = fetched
        .values()
        .filter(|r| !handled_remote.contains(&r.href))
        .cloned()
        .collect();
    leftovers.sort_by(|a, b| a.href.cmp(&b.href));
    for remote_item in leftovers {
        log.emit(format_args!(
            "download new remote event {} at {} (ETag={})",
            event_label(&remote_item.event),
            remote_item.href,
            remote_item.etag
        ));
        let uid = match remote_item.uid.clone() {
            Some(uid) if !uid.is_empty() => uid,
            _ => generate_uid(
                db,
                &state,
                &format!("{}:{}", remote_item.href, remote_item.signature),
            ),
        };
        let mut event = remote_item.event.clone();
        event.uid = Some(uid.clone());
        ics::add_parsed_event(
            db,
            ParsedEvent {
                event,
                note: remote_item.note.clone(),
            },
        )?;
        upsert_state(
            &mut state,
            &remote_item.href,
            &remote_item.etag,
            &uid,
            &remote_item.hash,
        );
        report.downloaded += 1;
        log.emit(format_args!("  saved remote event locally with uid={uid}"));
    }

    save_state(state_file, &state)?;
    log.emit(format_args!("saved sync state: {} entries", state.len()));
    log.emit(format_args!("completed: {}", report.line()));
    Ok(report)
}

/// Public helper for tests: parse a state file.
#[cfg(test)]
fn state_entries(path: &Path) -> Result<Vec<StateEntry>> {
    load_state(path)
}

pub fn sync_default(db: &mut Db) -> Result<SyncReport> {
    sync_default_logged(db, SyncLog::silent())
}

pub fn sync_default_logged(db: &mut Db, log: SyncLog) -> Result<SyncReport> {
    log.emit(format_args!("loading configuration"));
    let cfg = crate::config::load_default()?;
    let caldav = cfg.caldav.context("config file has no [caldav] section")?;
    log.emit(format_args!("CalDAV URL: {}", redact_url(&caldav.url)));
    if !caldav.verify_tls {
        log.emit(format_args!(
            "WARNING: TLS certificate verification is disabled (verify_tls = false)"
        ));
    }
    let password = caldav.password()?;
    log.emit(format_args!(
        "credentials resolved for username={:?}",
        caldav.username
    ));
    let mut remote = HttpRemote::new(&caldav, &password)?.with_log(log.clone());
    let state_file = state_path(db);
    log.emit(format_args!("sync state file: {}", state_file.display()));
    let report = sync_with_remote_logged(db, &mut remote, &state_file, &log)?;
    log.emit(format_args!("sync finished: {}", report.line()));
    Ok(report)
}

pub fn run_cli_sync() -> Result<()> {
    let log = SyncLog::stderr();
    let mut db = Db::open_default()?;
    log.emit(format_args!("database opened: {}", db.path().display()));
    let report = sync_default_logged(&mut db, log)?;
    println!("sync completed: {}", report.line());
    Ok(())
}

// ---------------------------------------------------------------------------
// HTTP / CalDAV transport
// ---------------------------------------------------------------------------

pub struct HttpRemote {
    origin: String,
    collection_path: String,
    agent: ureq::Agent,
    auth: Option<String>,
    log: SyncLog,
}

fn is_absolute_http(url: &str) -> bool {
    url.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || url
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn url_origin_parts(url: &str) -> Option<(String, &str)> {
    let pos = url.find("://")?;
    let scheme = url[..pos].to_ascii_lowercase();
    let rest = &url[pos + 3..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() {
        return None;
    }
    Some((scheme, authority))
}

fn http_origin(url: &str) -> Result<(String, &str)> {
    let Some(pos) = url.find("://") else {
        bail!("invalid CalDAV url: missing scheme");
    };
    let scheme = url[..pos].to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        bail!("unsupported CalDAV url scheme {scheme:?}; use http or https");
    }
    let rest = &url[pos + 3..];
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() {
        bail!("invalid CalDAV url: missing host");
    }
    if authority.contains('@') {
        bail!("invalid CalDAV url: userinfo is not supported; use username/password settings");
    }
    let origin = format!("{scheme}://{}", authority.to_ascii_lowercase());
    Ok((origin, rest))
}

fn redact_url(url: &str) -> String {
    let cut = url.find(['?', '#']).unwrap_or(url.len());
    let without_query = &url[..cut];
    let mut redacted = without_query.to_string();
    if let Some(scheme_end) = without_query.find("://") {
        let rest = &without_query[scheme_end + 3..];
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at) = authority.rfind('@') {
            redacted = format!(
                "{}://<redacted>@{}",
                &without_query[..scheme_end],
                &rest[at + 1..]
            );
        }
    }
    if cut != url.len() {
        redacted.push_str("?<redacted>");
    }
    redacted
}

fn split_url(url: &str) -> Result<(String, String)> {
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("invalid CalDAV url: whitespace or control characters are not allowed");
    }
    let (origin, rest) = http_origin(url)?;
    if rest.contains(['?', '#']) {
        bail!("invalid CalDAV url: query and fragment are not supported");
    }
    let path = match rest.find('/') {
        Some(slash) => rest[slash..].to_string(),
        None => "/".to_string(),
    };
    let mut path = path;
    if !path.ends_with('/') {
        path.push('/');
    }
    Ok((origin, path))
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn percent_encode_segment(input: &str) -> String {
    let mut out = String::new();
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'@') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn normalize_href(href: &str) -> String {
    let trimmed = href.trim();
    if let Some(pos) = trimmed.find("://") {
        let rest = &trimmed[pos + 3..];
        if let Some(slash) = rest.find('/') {
            return rest[slash..].to_string();
        }
        return "/".to_string();
    }
    if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    }
}

fn normalize_list_href(href: &str, collection_path: &str) -> String {
    let trimmed = href.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") || trimmed.starts_with('/')
    {
        normalize_href(trimmed)
    } else {
        format!(
            "{}{}",
            collection_path,
            trimmed.strip_prefix("./").unwrap_or(trimmed)
        )
    }
}

fn xml_unescape(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// Find inner text of all XML elements with the given local name.
fn xml_elements(xml: &str, local: &str) -> Vec<String> {
    let bytes = xml.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let Some(open_rel) = xml[i..].find('<') else {
            break;
        };
        let open = i + open_rel;
        i = open + 1;
        if i >= bytes.len() || bytes[i] == b'/' || bytes[i] == b'?' || bytes[i] == b'!' {
            continue;
        }
        let name_start = i;
        while i < bytes.len() && !matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/') {
            i += 1;
        }
        let full_name = &xml[name_start..i];
        let local_name = full_name.rsplit(':').next().unwrap_or(full_name);
        if local_name != local {
            continue;
        }
        let Some(gt_rel) = xml[i..].find('>') else {
            break;
        };
        let gt = i + gt_rel;
        let self_closing = gt > 0 && bytes[gt - 1] == b'/';
        let inner_start = gt + 1;
        if self_closing {
            out.push(String::new());
            i = inner_start;
            continue;
        }
        // Search for the matching closing tag by local name.
        let mut j = inner_start;
        let mut inner_end = None;
        let mut after_close = None;
        while j < bytes.len() {
            let Some(close_rel) = xml[j..].find("</") else {
                break;
            };
            let close = j + close_rel;
            let name_s = close + 2;
            let Some(close_gt_rel) = xml[name_s..].find('>') else {
                break;
            };
            let close_gt = name_s + close_gt_rel;
            let cname = xml[name_s..close_gt].trim();
            let clocal = cname.rsplit(':').next().unwrap_or(cname);
            if clocal == local {
                inner_end = Some(close);
                after_close = Some(close_gt + 1);
                break;
            }
            j = close_gt + 1;
        }
        if let (Some(end), Some(after)) = (inner_end, after_close) {
            out.push(xml_unescape(&xml[inner_start..end]));
            i = after;
        } else {
            break;
        }
    }
    out
}

impl HttpRemote {
    pub fn new(cfg: &CaldavConfig, password: &str) -> Result<Self> {
        let (origin, collection_path) = split_url(&cfg.url)?;
        let mut builder = ureq::AgentBuilder::new().timeout(Duration::from_secs(30));
        if !cfg.verify_tls {
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let verifier = Arc::new(danger::NoCertificateVerification(provider.clone()));
            let tls = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .context("could not configure TLS")?
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth();
            builder = builder.tls_config(Arc::new(tls));
        }
        let agent = builder.build();
        let auth = if !cfg.username.is_empty() || !password.is_empty() {
            let raw = format!("{}:{}", cfg.username, password);
            Some(format!("Basic {}", base64_encode(raw.as_bytes())))
        } else {
            None
        };
        Ok(Self {
            origin,
            collection_path,
            agent,
            auth,
            log: SyncLog::silent(),
        })
    }

    pub fn with_log(mut self, log: SyncLog) -> Self {
        self.log = log;
        self
    }

    fn resolve(&self, href: &str) -> Result<String> {
        if is_absolute_http(href) {
            let Some((scheme, authority)) = url_origin_parts(href) else {
                bail!("invalid CalDAV href");
            };
            let Some((origin_scheme, origin_authority)) = url_origin_parts(&self.origin) else {
                bail!("invalid configured CalDAV origin");
            };
            if scheme != origin_scheme || !authority.eq_ignore_ascii_case(origin_authority) {
                bail!("refusing CalDAV href on a different origin");
            }
            Ok(href.to_string())
        } else if href.starts_with('/') {
            Ok(format!("{}{}", self.origin, href))
        } else {
            Ok(format!("{}{}{}", self.origin, self.collection_path, href))
        }
    }

    fn send(
        &self,
        method: &str,
        href: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<ureq::Response> {
        let url = self.resolve(href)?;
        let display_url = redact_url(&url);
        let header_summary = headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join(", ");
        match body {
            Some(body) => self.log.emit(format_args!(
                "HTTP request: {method} {display_url} ({} byte(s); headers: [{header_summary}])",
                body.len()
            )),
            None => self.log.emit(format_args!(
                "HTTP request: {method} {display_url} (headers: [{header_summary}])"
            )),
        }
        let mut req = self
            .agent
            .request(method, &url)
            .set("User-Agent", concat!("rcal/", env!("CARGO_PKG_VERSION")));
        if let Some(auth) = &self.auth {
            req = req.set("Authorization", auth);
        }
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let result = match body {
            Some(body) => req.send_string(body),
            None => req.call(),
        };
        match result {
            Ok(resp) => {
                let status = resp.status();
                let status_text = resp.status_text().to_string();
                let mut details = Vec::new();
                if let Some(etag) = resp.header("etag") {
                    details.push(format!("ETag={etag}"));
                }
                if let Some(content_type) = resp.header("content-type") {
                    details.push(format!("Content-Type={content_type}"));
                }
                if let Some(len) = resp.header("content-length") {
                    details.push(format!("Content-Length={len}"));
                }
                let suffix = if details.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", details.join(", "))
                };
                self.log.emit(format_args!(
                    "HTTP response: {method} {display_url} -> {status} {status_text}{suffix}"
                ));
                Ok(resp)
            }
            Err(ureq::Error::Status(code, resp)) => {
                let status_text = resp.status_text().to_string();
                self.log.emit(format_args!(
                    "HTTP response: {method} {display_url} -> {code} {status_text}"
                ));
                let body = resp.into_string().unwrap_or_default();
                let first = body.lines().next().unwrap_or("");
                let hint = match code {
                    401 | 403 => " (authentication/authorization failed)",
                    405 => " (method not allowed for this resource)",
                    412 => " (ETag precondition failed; remote object changed)",
                    _ => "",
                };
                bail!(
                    "CalDAV server replied HTTP {code} {status_text}{hint} for {method} {display_url}: {first}"
                )
            }
            Err(ureq::Error::Transport(transport)) => {
                let transport = redact_url(&transport.to_string());
                self.log.emit(format_args!(
                    "HTTP transport error: {method} {display_url}: {transport}"
                ));
                bail!("CalDAV connection error for {method} {display_url}: {transport}")
            }
        }
    }
}

impl Remote for HttpRemote {
    fn list(&mut self) -> Result<Vec<RemoteMeta>> {
        let body = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<d:propfind xmlns:d=\"DAV:\"><d:prop><d:resourcetype/><d:getetag/><d:getcontenttype/></d:prop></d:propfind>";
        let resp = self.send(
            "PROPFIND",
            &self.collection_path,
            &[
                ("Depth", "1"),
                ("Content-Type", "application/xml; charset=utf-8"),
            ],
            Some(body),
        )?;
        let text = resp
            .into_string()
            .context("could not read PROPFIND response")?;
        let blocks = xml_elements(&text, "response");
        self.log.emit(format_args!(
            "PROPFIND response parsed: {} byte(s), {} response block(s)",
            text.len(),
            blocks.len()
        ));
        let collection_key = self.collection_path.trim_end_matches('/');
        let mut out = Vec::new();
        for block in blocks {
            let raw_href = xml_elements(&block, "href").into_iter().next();
            let raw_etag = xml_elements(&block, "getetag").into_iter().next();
            let resourcetype = xml_elements(&block, "resourcetype")
                .into_iter()
                .next()
                .unwrap_or_default();
            let contenttype = xml_elements(&block, "getcontenttype")
                .into_iter()
                .next()
                .unwrap_or_default();
            let Some(raw_href) = raw_href else {
                self.log
                    .emit(format_args!("skip PROPFIND response: missing href"));
                continue;
            };
            let href = normalize_list_href(&raw_href, &self.collection_path);
            let etag = raw_etag
                .unwrap_or_default()
                .trim()
                .trim_matches('"')
                .to_string();
            let resourcetype_lower = resourcetype.to_ascii_lowercase();
            let contenttype_lower = contenttype.trim().to_ascii_lowercase();
            let is_collection = href.trim_end_matches('/') == collection_key
                || href.ends_with('/')
                || resourcetype_lower.contains("collection");
            if is_collection {
                self.log.emit(format_args!(
                    "skip PROPFIND resource {href}: collection (resourcetype={resourcetype:?})"
                ));
                continue;
            }
            if !contenttype_lower.is_empty()
                && !contenttype_lower.starts_with("text/calendar")
                && !href.to_ascii_lowercase().ends_with(".ics")
            {
                self.log.emit(format_args!(
                    "skip PROPFIND resource {href}: non-calendar Content-Type {contenttype:?}"
                ));
                continue;
            }
            if etag.is_empty() {
                self.log.emit(format_args!(
                    "skip PROPFIND resource {href}: missing getetag"
                ));
                continue;
            }
            self.log.emit(format_args!(
                "keep PROPFIND resource {href}: ETag={etag}, Content-Type={contenttype:?}"
            ));
            out.push(RemoteMeta { href, etag });
        }
        Ok(out)
    }

    fn get(&mut self, href: &str) -> Result<RemoteObject> {
        let resp = self.send("GET", href, &[("Accept", "text/calendar")], None)?;
        let etag = resp
            .header("etag")
            .map(|v| v.trim().trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow!("CalDAV response for {} has no ETag", redact_url(href)))?;
        let ics = resp.into_string().context("could not read GET response")?;
        Ok(RemoteObject {
            href: href.to_string(),
            etag,
            ics,
        })
    }

    fn put(&mut self, href: &str, ics: &str, if_match: Option<&str>) -> Result<String> {
        let if_match_quoted;
        let mut headers = vec![("Content-Type", "text/calendar; charset=utf-8")];
        if let Some(etag) = if_match {
            if_match_quoted = format!("\"{}\"", etag.trim_matches('"'));
            headers.push(("If-Match", if_match_quoted.as_str()));
        } else {
            headers.push(("If-None-Match", "*"));
        }
        let resp = self.send("PUT", href, &headers, Some(ics))?;
        if let Some(etag) = resp
            .header("etag")
            .map(|v| v.trim().trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
        {
            return Ok(etag);
        }
        self.log.emit(format_args!(
            "PUT {} returned no ETag; refreshing collection listing",
            redact_url(href)
        ));
        let metas = self.list()?;
        let target = normalize_href(href);
        metas
            .into_iter()
            .find(|m| m.href == target)
            .map(|m| m.etag)
            .ok_or_else(|| anyhow!("server did not return ETag for PUT {}", redact_url(href)))
    }

    fn href_for_new(&self, uid: &str) -> String {
        format!(
            "{}{}.ics",
            self.collection_path,
            percent_encode_segment(uid)
        )
    }
}

mod danger {
    use std::sync::Arc;

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::CryptoProvider;
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, Error, SignatureScheme};

    #[derive(Debug)]
    pub struct NoCertificateVerification(pub Arc<CryptoProvider>);

    impl ServerCertVerifier for NoCertificateVerification {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use chrono::{NaiveDate, TimeZone};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct FakeRemote {
        objects: BTreeMap<String, (String, String)>,
        next_etag: u64,
        list_calls: usize,
        get_calls: usize,
        put_calls: usize,
    }

    impl FakeRemote {
        fn new() -> Self {
            Self {
                objects: BTreeMap::new(),
                next_etag: 1,
                list_calls: 0,
                get_calls: 0,
                put_calls: 0,
            }
        }

        fn insert_raw(&mut self, href: &str, ics: &str) -> String {
            let etag = format!("etag-{}", self.next_etag);
            self.next_etag += 1;
            self.objects
                .insert(href.to_string(), (etag.clone(), ics.to_string()));
            etag
        }

        fn reset_counts(&mut self) {
            self.list_calls = 0;
            self.get_calls = 0;
            self.put_calls = 0;
        }
    }

    impl Remote for FakeRemote {
        fn list(&mut self) -> Result<Vec<RemoteMeta>> {
            self.list_calls += 1;
            Ok(self
                .objects
                .iter()
                .map(|(href, (etag, _))| RemoteMeta {
                    href: href.clone(),
                    etag: etag.clone(),
                })
                .collect())
        }

        fn get(&mut self, href: &str) -> Result<RemoteObject> {
            self.get_calls += 1;
            let (etag, ics) = self
                .objects
                .get(href)
                .ok_or_else(|| anyhow!("HTTP 404 for {href}"))?;
            Ok(RemoteObject {
                href: href.to_string(),
                etag: etag.clone(),
                ics: ics.clone(),
            })
        }

        fn put(&mut self, href: &str, ics: &str, if_match: Option<&str>) -> Result<String> {
            self.put_calls += 1;
            if let Some(expected) = if_match {
                let current = self
                    .objects
                    .get(href)
                    .map(|(e, _)| e.clone())
                    .ok_or_else(|| anyhow!("HTTP 404 for {href}"))?;
                if current != expected {
                    bail!("HTTP 412 for {href}");
                }
            } else if self.objects.contains_key(href) {
                bail!("HTTP 412 for {href}");
            }
            Ok(self.insert_raw(href, ics))
        }

        fn href_for_new(&self, uid: &str) -> String {
            format!("/{uid}.ics")
        }
    }

    fn temp_dir(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rcal-caldav-test-{}-{}-{}",
            name,
            std::process::id(),
            TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let apts = dir.join("apts");
        (apts, dir.join("state.toml"))
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()
    }

    fn timed(summary: &str) -> Event {
        Event::timed(
            day().and_hms_opt(9, 0, 0).unwrap(),
            day().and_hms_opt(10, 0, 0).unwrap(),
            summary,
        )
        .unwrap()
    }

    fn ics_for(event: &Event, note: Option<&str>) -> String {
        ics::export_single(event, note.map(str::as_bytes)).unwrap()
    }

    #[test]
    fn only_local_uploads_and_second_sync_is_noop() {
        let (apts, state) = temp_dir("local");
        let mut db = Db::open(&apts).unwrap();
        db.add(timed("Local one")).unwrap();
        db.add(Event::all_day(day(), 1, "Local all day")).unwrap();
        let mut remote = FakeRemote::new();
        let r1 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r1.uploaded, 2);
        assert_eq!(r1.downloaded, 0);
        assert_eq!(remote.objects.len(), 2);
        assert_eq!(db.events().len(), 2);

        remote.reset_counts();
        let r2 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r2.uploaded, 0);
        assert_eq!(r2.downloaded, 0);
        assert_eq!(r2.conflicts, 0);
        assert_eq!(remote.get_calls, 0);
        assert_eq!(remote.put_calls, 0);
        assert_eq!(db.events().len(), 2);
        assert_eq!(state_entries(&state).unwrap().len(), 2);
    }

    #[test]
    fn only_remote_downloads_once_then_noop() {
        let (apts, state) = temp_dir("remote");
        let mut db = Db::open(&apts).unwrap();
        let mut remote = FakeRemote::new();
        let mut event = timed("Remote one");
        event.uid = Some("remote-uid-1".into());
        let ics_text = ics_for(&event, Some("Remote note"));
        remote.insert_raw("/remote-uid-1.ics", &ics_text);
        let r1 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r1.downloaded, 1);
        assert_eq!(r1.uploaded, 0);
        assert_eq!(db.events().len(), 1);
        assert_eq!(db.events()[0].uid.as_deref(), Some("remote-uid-1"));
        let note_path = notes::notes_dir(&apts).join(db.events()[0].description.clone().unwrap());
        assert_eq!(fs::read_to_string(note_path).unwrap(), "Remote note");

        remote.reset_counts();
        let r2 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r2.uploaded, 0);
        assert_eq!(r2.downloaded, 0);
        assert_eq!(remote.get_calls, 0);
        assert_eq!(remote.put_calls, 0);
        assert_eq!(db.events().len(), 1);
    }

    #[test]
    fn identical_events_do_not_duplicate_and_fallback_matches_missing_uid() {
        let (apts, state) = temp_dir("identical");
        let mut db = Db::open(&apts).unwrap();
        let mut remote = FakeRemote::new();
        let mut local = timed("Same");
        local.uid = Some("same-uid".into());
        let ics_text = ics_for(&local, None);
        remote.insert_raw("/same-uid.ics", &ics_text);
        db.add(local).unwrap();

        // A remote object without UID but identical content also matches.
        let mut no_uid = Event::timed(
            day().and_hms_opt(12, 0, 0).unwrap(),
            day().and_hms_opt(13, 0, 0).unwrap(),
            "No uid",
        )
        .unwrap();
        no_uid.uid = None;
        let no_uid_ics = ics_for(&no_uid, None);
        db.add(no_uid).unwrap();
        remote.insert_raw("/no-uid.ics", &no_uid_ics);

        let r1 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r1.uploaded, 0);
        assert_eq!(r1.downloaded, 0);
        assert_eq!(r1.conflicts, 0);
        assert_eq!(db.events().len(), 2);
        assert_eq!(remote.objects.len(), 2);

        remote.reset_counts();
        let r2 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r2.uploaded, 0);
        assert_eq!(r2.downloaded, 0);
        assert_eq!(remote.put_calls, 0);
        assert_eq!(db.events().len(), 2);
    }

    #[test]
    fn conflict_remote_newer_keeps_both_versions() {
        let (apts, state) = temp_dir("conflict-remote");
        let mut db = Db::open(&apts).unwrap();
        let old_time = Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap();
        let new_time = Utc.with_ymd_and_hms(2026, 12, 21, 10, 0, 0).unwrap();
        let mut local = timed("Local version");
        local.uid = Some("shared-uid".into());
        local.last_modified = Some(old_time);
        db.add(local).unwrap();

        let mut remote = FakeRemote::new();
        let mut remote_event = timed("Remote newer");
        remote_event.uid = Some("shared-uid".into());
        remote_event.last_modified = Some(new_time);
        remote.insert_raw("/shared.ics", &ics_for(&remote_event, None));

        let r1 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r1.conflicts, 1);
        assert!(r1.uploaded >= 1);
        assert_eq!(db.events().len(), 2);
        let summaries: HashSet<String> = db.events().iter().map(|e| e.summary.clone()).collect();
        assert!(summaries.contains("Remote newer"));
        assert!(summaries.contains("Local version"));
        let uids: HashSet<String> = db.events().iter().map(|e| e.uid.clone().unwrap()).collect();
        assert_eq!(uids.len(), 2);
        assert_eq!(remote.objects.len(), 2);

        remote.reset_counts();
        let r2 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r2.uploaded, 0);
        assert_eq!(r2.downloaded, 0);
        assert_eq!(r2.conflicts, 0);
        assert_eq!(remote.put_calls, 0);
    }

    #[test]
    fn conflict_local_newer_keeps_both_versions() {
        let (apts, state) = temp_dir("conflict-local");
        let mut db = Db::open(&apts).unwrap();
        let old_time = Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap();
        let new_time = Utc.with_ymd_and_hms(2026, 12, 22, 10, 0, 0).unwrap();
        let mut local = timed("Local newer");
        local.uid = Some("shared-uid".into());
        local.last_modified = Some(new_time);
        db.add(local).unwrap();

        let mut remote = FakeRemote::new();
        let mut remote_event = timed("Remote older");
        remote_event.uid = Some("shared-uid".into());
        remote_event.last_modified = Some(old_time);
        remote.insert_raw("/shared.ics", &ics_for(&remote_event, None));

        let r1 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r1.conflicts, 1);
        assert_eq!(db.events().len(), 2);
        let summaries: HashSet<String> = db.events().iter().map(|e| e.summary.clone()).collect();
        assert!(summaries.contains("Local newer"));
        assert!(summaries.contains("Remote older"));
        assert_eq!(remote.objects.len(), 2);
        let shared = remote
            .objects
            .get("/shared.ics")
            .map(|(_, ics)| ics.clone())
            .unwrap();
        assert!(shared.contains("SUMMARY:Local newer"));

        remote.reset_counts();
        let r2 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r2.uploaded, 0);
        assert_eq!(r2.downloaded, 0);
        assert_eq!(r2.conflicts, 0);
        assert_eq!(remote.put_calls, 0);
    }

    #[test]
    fn local_edit_after_sync_uploads_and_remote_edit_downloads() {
        let (apts, state) = temp_dir("edits");
        let mut db = Db::open(&apts).unwrap();
        db.add(timed("Original")).unwrap();
        let mut remote = FakeRemote::new();
        sync_with_remote(&mut db, &mut remote, &state).unwrap();

        let mut edited = db.events()[0].clone();
        edited.summary = "Local edit".into();
        db.update(0, edited).unwrap();
        let r = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r.uploaded, 1);
        assert_eq!(r.downloaded, 0);
        let stored = remote.objects.values().next().unwrap().1.clone();
        assert!(stored.contains("SUMMARY:Local edit"));

        // Simulate a remote edit: replace the stored object with changed text
        // and a new ETag.
        let href = remote.objects.keys().next().unwrap().clone();
        let mut remote_event = db.events()[0].clone();
        remote_event.summary = "Remote edit".into();
        let etag = remote.insert_raw(&href, &ics_for(&remote_event, None));
        let _ = etag;
        let r = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r.conflicts, 0);
        assert_eq!(db.events()[0].summary, "Remote edit");
        assert_eq!(r.downloaded, 1);
    }

    #[test]
    fn both_sides_edited_after_sync_resolves_by_last_modified_and_pushes_loser() {
        let (apts, state) = temp_dir("both-edited");
        let mut db = Db::open(&apts).unwrap();
        db.add(timed("Base")).unwrap();
        let mut remote = FakeRemote::new();
        sync_with_remote(&mut db, &mut remote, &state).unwrap();
        let href = remote.objects.keys().next().unwrap().clone();

        let mut local = db.events()[0].clone();
        local.summary = "Local branch".into();
        local.last_modified = Some(Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap());
        db.replace_with_metadata(0, local).unwrap();

        let mut remote_event = db.events()[0].clone();
        remote_event.summary = "Remote branch".into();
        remote_event.last_modified = Some(Utc.with_ymd_and_hms(2026, 12, 21, 10, 0, 0).unwrap());
        remote.insert_raw(&href, &ics_for(&remote_event, None));

        let r = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r.conflicts, 1);
        assert_eq!(r.downloaded, 1);
        assert_eq!(r.uploaded, 1);
        assert_eq!(db.events().len(), 2);
        let summaries: HashSet<String> = db.events().iter().map(|e| e.summary.clone()).collect();
        assert!(summaries.contains("Remote branch"));
        assert!(summaries.contains("Local branch"));
        assert_eq!(remote.objects.len(), 2);

        remote.reset_counts();
        let r2 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r2.uploaded, 0);
        assert_eq!(r2.downloaded, 0);
        assert_eq!(r2.conflicts, 0);
        assert_eq!(remote.put_calls, 0);
        assert_eq!(remote.get_calls, 0);
    }

    #[test]
    fn local_absence_does_not_delete_remote_and_reloads_it() {
        let (apts, state) = temp_dir("deletion");
        let mut db = Db::open(&apts).unwrap();
        db.add(timed("Keep remote")).unwrap();
        let mut remote = FakeRemote::new();
        sync_with_remote(&mut db, &mut remote, &state).unwrap();
        db.remove(0).unwrap();
        let r = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r.downloaded, 1);
        assert_eq!(r.uploaded, 0);
        assert_eq!(db.events().len(), 1);
        assert_eq!(remote.objects.len(), 1);
        remote.reset_counts();
        let r2 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r2.uploaded, 0);
        assert_eq!(r2.downloaded, 0);
    }

    #[test]
    fn put_error_412_is_reported_and_state_not_saved() {
        let (apts, state) = temp_dir("412");
        let mut db = Db::open(&apts).unwrap();
        db.add(timed("One")).unwrap();
        let mut remote = FakeRemote::new();
        sync_with_remote(&mut db, &mut remote, &state).unwrap();
        let before = fs::read_to_string(&state).unwrap();
        let mut edited = db.events()[0].clone();
        edited.summary = "Two".into();
        db.update(0, edited).unwrap();
        // Corrupt the stored remote etag so If-Match fails.
        let href = remote.objects.keys().next().unwrap().clone();
        let ics_text = remote.objects[&href].1.clone();
        let _ = remote.insert_raw(&href, &ics_text);
        // FakeRemote inserts a fresh etag, so state etag no longer matches meta
        // etag and remote is fetched; force a conflict PUT 412 instead by using
        // a mismatching remote etag directly through a tiny wrapper.
        struct BadPut(FakeRemote);
        impl Remote for BadPut {
            fn list(&mut self) -> Result<Vec<RemoteMeta>> {
                self.0.list()
            }
            fn get(&mut self, href: &str) -> Result<RemoteObject> {
                self.0.get(href)
            }
            fn put(&mut self, _href: &str, _ics: &str, _if_match: Option<&str>) -> Result<String> {
                bail!("CalDAV server replied HTTP 412 Precondition Failed")
            }
            fn href_for_new(&self, uid: &str) -> String {
                self.0.href_for_new(uid)
            }
        }
        let mut bad = BadPut(remote);
        let err = sync_with_remote(&mut db, &mut bad, &state).unwrap_err();
        assert!(err.to_string().contains("412"));
        assert_eq!(fs::read_to_string(&state).unwrap(), before);
    }

    #[test]
    fn base64_and_xml_helpers() {
        assert_eq!(base64_encode(b"user:pass"), "dXNlcjpwYXNz");
        let xml = "<D:multistatus><D:response><D:href>/cal/a.ics</D:href><D:propstat><D:prop><D:getetag>\"abc\"</D:getetag></D:prop></D:propstat></D:response><D:response><D:href>/cal/b&amp;c.ics</D:href><d:getetag>\"def\"</d:getetag></D:response></D:multistatus>";
        let blocks = xml_elements(xml, "response");
        assert_eq!(blocks.len(), 2);
        assert_eq!(xml_elements(&blocks[0], "href"), vec!["/cal/a.ics"]);
        assert_eq!(xml_elements(&blocks[0], "getetag"), vec!["\"abc\""]);
        assert_eq!(xml_elements(&blocks[1], "href"), vec!["/cal/b&c.ics"]);
        assert_eq!(normalize_href("http://host:8080/cal/x.ics"), "/cal/x.ics");
        assert_eq!(normalize_list_href("event.ics", "/cal/"), "/cal/event.ics");
    }

    struct MockServer {
        addr: String,
        requests: Arc<Mutex<Vec<String>>>,
        join: Option<std::thread::JoinHandle<()>>,
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let mut header_end = None;
        loop {
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
            }
            if let Some(he) = header_end {
                let headers = String::from_utf8_lossy(&buf[..he]).to_string();
                let content_length = headers
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .and_then(|v| v.trim().parse::<usize>().ok())
                    })
                    .unwrap_or(0);
                if buf.len() >= he + content_length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    fn spawn_mock(responses: Vec<(u16, &'static str, String)>) -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let req_clone = requests.clone();
        let join = std::thread::spawn(move || {
            for (status, reason, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let req = read_http_request(&mut stream);
                req_clone.lock().unwrap().push(req);
                let etag = format!("etag-{status}");
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nETag: \"{etag}\"\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
        });
        MockServer {
            addr,
            requests,
            join: Some(join),
        }
    }

    #[test]
    fn end_to_end_http_sync_uploads_once_then_noops() {
        let (apts, state) = temp_dir("http-e2e");
        let mut db = Db::open(&apts).unwrap();
        db.add(timed("Http event")).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let join = std::thread::spawn(move || {
            let mut stored: Option<(String, String)> = None;
            let mut seen = Vec::new();
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let req = read_http_request(&mut stream);
                let first = req.lines().next().unwrap_or("").to_string();
                seen.push(first.clone());
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                assert!(
                    req.to_ascii_lowercase()
                        .contains("authorization: basic dxnlcjpwyxnz")
                );
                let (status, reason, body, etag) = if method == "PROPFIND" {
                    let entries = match &stored {
                        Some((href, etag)) => format!(
                            "<D:response><D:href>{href}</D:href><D:propstat><D:prop><D:getetag>\"{etag}\"</D:getetag></D:prop></D:propstat></D:response>"
                        ),
                        None => String::new(),
                    };
                    (
                        207,
                        "Multi-Status",
                        format!(
                            "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\">{entries}</D:multistatus>"
                        ),
                        String::new(),
                    )
                } else if method == "PUT" {
                    assert!(req.to_ascii_lowercase().contains("if-none-match: *"));
                    stored = Some((path.to_string(), "etag-1".into()));
                    (201, "Created", String::new(), "etag-1".into())
                } else {
                    panic!("unexpected method: {first}");
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nETag: \"{etag}\"\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.flush().unwrap();
            }
            seen
        });

        let cfg = CaldavConfig {
            url: format!("http://{addr}/cal/"),
            username: "user".into(),
            password: Some("pass".into()),
            password_cmd: None,
            verify_tls: true,
        };
        let mut remote = HttpRemote::new(&cfg, "pass").unwrap();
        let r1 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r1.uploaded, 1);
        assert_eq!(r1.downloaded, 0);
        let r2 = sync_with_remote(&mut db, &mut remote, &state).unwrap();
        assert_eq!(r2.uploaded, 0);
        assert_eq!(r2.downloaded, 0);
        assert_eq!(r2.conflicts, 0);
        assert_eq!(r2.unchanged, 1);
        assert_eq!(db.events().len(), 1);
        let seen = join.join().unwrap();
        assert!(seen[0].starts_with("PROPFIND /cal/"));
        assert!(seen[1].starts_with("PUT /cal/"));
        assert!(seen[2].starts_with("PROPFIND /cal/"));
    }

    #[test]
    fn http_transport_sends_auth_propfind_get_put_and_handles_errors() {
        let ics_body = "BEGIN:VCALENDAR\nVERSION:2.0\nEND:VCALENDAR\n";
        let propfind_body = "<D:multistatus xmlns:D=\"DAV:\"><D:response><D:href>/cal/a.ics</D:href><D:propstat><D:prop><D:getetag>\"etag-1\"</D:getetag></D:prop></D:propstat></D:response></D:multistatus>";
        let server = spawn_mock(vec![
            (207, "Multi-Status", propfind_body.to_string()),
            (200, "OK", ics_body.to_string()),
            (201, "Created", String::new()),
            (401, "Unauthorized", "no".to_string()),
        ]);
        let cfg = CaldavConfig {
            url: format!("http://{}/cal/", server.addr),
            username: "user".into(),
            password: Some("pass".into()),
            password_cmd: None,
            verify_tls: true,
        };
        let mut remote = HttpRemote::new(&cfg, "pass").unwrap();
        let metas = remote.list().unwrap();
        assert_eq!(
            metas,
            vec![RemoteMeta {
                href: "/cal/a.ics".into(),
                etag: "etag-1".into()
            }]
        );
        let obj = remote.get("/cal/a.ics").unwrap();
        assert_eq!(obj.ics, ics_body);
        let etag = remote.put("/cal/a.ics", ics_body, Some("etag-1")).unwrap();
        assert_eq!(etag, "etag-201");
        let err = remote.list().unwrap_err();
        assert!(err.to_string().contains("401"));
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        for req in requests.iter() {
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: basic dxnlcjpwyxnz"),
                "missing auth header in: {}",
                req.lines().next().unwrap_or("")
            );
        }
        assert!(requests[0].starts_with("PROPFIND /cal/ HTTP/1.1"));
        assert!(requests[0].to_ascii_lowercase().contains("depth: 1"));
        assert!(requests[1].starts_with("GET /cal/a.ics HTTP/1.1"));
        assert!(requests[2].starts_with("PUT /cal/a.ics HTTP/1.1"));
        assert!(
            requests[2]
                .to_ascii_lowercase()
                .contains("if-match: \"etag-1\"")
        );
        assert!(requests[2].contains("BEGIN:VCALENDAR"));
        drop(requests);
        server.join.unwrap().join().unwrap();
    }

    #[test]
    fn propfind_skips_collection_resources_and_http_sync_gets_only_events_with_logs() {
        let mut remote_event = timed("Remote over HTTP");
        remote_event.uid = Some("http-remote-uid".into());
        let ics_body = ics_for(&remote_event, None);
        let propfind_body = concat!(
            "<?xml version=\"1.0\"?><D:multistatus xmlns:D=\"DAV:\">",
            "<D:response><D:href>/cal/</D:href><D:propstat><D:prop>",
            "<D:resourcetype><D:collection/></D:resourcetype>",
            "<D:getetag>\"collection-etag\"</D:getetag>",
            "</D:prop></D:propstat></D:response>",
            "<D:response><D:href>/cal/legacy/</D:href><D:propstat><D:prop>",
            "<D:getetag>\"nested-etag\"</D:getetag>",
            "</D:prop></D:propstat></D:response>",
            "<D:response><D:href>/cal/readme.txt</D:href><D:propstat><D:prop>",
            "<D:resourcetype/><D:getcontenttype>text/plain</D:getcontenttype>",
            "<D:getetag>\"txt-etag\"</D:getetag>",
            "</D:prop></D:propstat></D:response>",
            "<D:response><D:href>/cal/event.ics</D:href><D:propstat><D:prop>",
            "<D:resourcetype/><D:getcontenttype>text/calendar; charset=utf-8</D:getcontenttype>",
            "<D:getetag>\"event-etag\"</D:getetag>",
            "</D:prop></D:propstat></D:response>",
            "</D:multistatus>"
        );
        let server = spawn_mock(vec![
            (207, "Multi-Status", propfind_body.to_string()),
            (200, "OK", ics_body.clone()),
        ]);
        let cfg = CaldavConfig {
            url: format!("http://{}/cal/", server.addr),
            username: "user".into(),
            password: Some("pass".into()),
            password_cmd: None,
            verify_tls: true,
        };
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink_lines = lines.clone();
        let log = SyncLog::custom(move |line| sink_lines.lock().unwrap().push(line.to_string()));
        let (apts, state) = temp_dir("http-collection-filter");
        let mut db = Db::open(&apts).unwrap();
        let mut remote = HttpRemote::new(&cfg, "pass").unwrap().with_log(log.clone());
        let report = sync_with_remote_logged(&mut db, &mut remote, &state, &log).unwrap();
        assert_eq!(report.downloaded, 1);
        assert_eq!(report.uploaded, 0);
        assert_eq!(db.events().len(), 1);
        assert_eq!(db.events()[0].uid.as_deref(), Some("http-remote-uid"));

        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "collection must not be GET-ed");
        assert!(requests[0].starts_with("PROPFIND /cal/ HTTP/1.1"));
        assert!(
            requests[0].contains("resourcetype")
                && requests[0].contains("getetag")
                && requests[0].contains("getcontenttype"),
            "PROPFIND must ask for resource type, ETag and content type"
        );
        assert!(requests[1].starts_with("GET /cal/event.ics HTTP/1.1"));
        drop(requests);
        server.join.unwrap().join().unwrap();

        let lines = lines.lock().unwrap();
        assert!(lines.iter().any(|l| l.contains("start: local events=0")));
        assert!(
            lines
                .iter()
                .any(|l| l.contains("skip PROPFIND resource /cal/: collection"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("skip PROPFIND resource /cal/legacy/: collection"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("skip PROPFIND resource /cal/readme.txt"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("HTTP request: GET") && l.contains("/cal/event.ics"))
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("saved remote event locally with uid=http-remote-uid"))
        );
        assert!(lines.iter().any(|l| l.contains("completed: uploaded: 0")));
    }

    #[test]
    fn url_and_href_validation_blocks_unsafe_targets() {
        assert!(split_url("ftp://host/cal/").is_err());
        assert!(split_url("https://user:pass@host/cal/").is_err());
        assert!(split_url("https://host/cal/?token=x").is_err());
        assert!(split_url("https://host/cal /").is_err());
        assert!(split_url("https://host/cal/\x1b").is_err());
        assert_eq!(
            split_url("https://host/cal").unwrap(),
            ("https://host".to_string(), "/cal/".to_string())
        );
        assert_eq!(
            split_url("HTTPS://Host/Cal").unwrap(),
            ("https://host".to_string(), "/Cal/".to_string())
        );
        assert_eq!(
            redact_url("https://user:pass@host/cal/?token=secret#frag"),
            "https://<redacted>@host/cal/?<redacted>"
        );
        assert_eq!(
            redact_url("https://host/cal/a.ics"),
            "https://host/cal/a.ics"
        );
        let cfg = CaldavConfig {
            url: "https://cal.example.com/dav/".into(),
            username: "u".into(),
            password: Some("p".into()),
            password_cmd: None,
            verify_tls: true,
        };
        let remote = HttpRemote::new(&cfg, "p").unwrap();
        assert_eq!(
            remote.resolve("/dav/a.ics").unwrap(),
            "https://cal.example.com/dav/a.ics"
        );
        assert_eq!(
            remote.resolve("a.ics").unwrap(),
            "https://cal.example.com/dav/a.ics"
        );
        assert_eq!(
            remote.resolve("https://cal.example.com/dav/a.ics").unwrap(),
            "https://cal.example.com/dav/a.ics"
        );
        assert_eq!(
            remote
                .resolve("HTTPS://CAL.EXAMPLE.COM/dav/a.ics?token=1")
                .unwrap(),
            "HTTPS://CAL.EXAMPLE.COM/dav/a.ics?token=1"
        );
        assert!(remote.resolve("https://attacker.example/a.ics").is_err());
        assert!(
            remote
                .resolve("https://cal.example.com.evil/a.ics")
                .is_err()
        );
        assert!(remote.resolve("http://cal.example.com/dav/a.ics").is_err());
        assert!(
            remote
                .resolve("https://u:p@cal.example.com/dav/a.ics")
                .is_err()
        );
    }

    #[test]
    fn sync_log_sanitizes_control_characters_from_server_data() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink_lines = lines.clone();
        let log = SyncLog::custom(move |line| sink_lines.lock().unwrap().push(line.to_string()));
        log.emit(format_args!("remote\x1b[31m\nline\r\x07"));
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].contains('\x1b'));
        assert!(!lines[0].contains('\n'));
        assert!(!lines[0].contains('\r'));
        assert!(!lines[0].contains('\x07'));
    }

    #[test]
    fn state_store_upsert_preserves_order_and_removes_stale_uid() {
        let entry = |href: &str, etag: &str, uid: &str| StateEntry {
            href: href.into(),
            etag: etag.into(),
            uid: uid.into(),
            content_hash: "h".into(),
            last_synced: String::new(),
        };
        let mut store = StateStore::from_entries(vec![
            entry("/a.ics", "e1", "uid-a"),
            entry("/b.ics", "e2", "uid-b"),
        ]);
        upsert_state(&mut store, "/a.ics", "e1-new", "uid-a", "h");
        assert_eq!(store.len(), 2);
        assert_eq!(store.first_by_uid("uid-a").unwrap().etag, "e1-new");
        upsert_state(&mut store, "/moved.ics", "e3", "uid-a", "h");
        assert_eq!(store.len(), 2);
        let hrefs: Vec<&str> = store.iter().map(|e| e.href.as_str()).collect();
        assert_eq!(hrefs, vec!["/b.ics", "/moved.ics"]);
        assert_eq!(store.first_by_uid("uid-a").unwrap().href, "/moved.ics");
    }

    #[test]
    fn tui_sync_key_defers_to_terminal_and_reports_result() {
        use crate::app::App;
        let (apts, _state) = temp_dir("tui-sync-key");
        let db = Db::open(&apts).unwrap();
        let mut app = App::new_on(db, day());
        app.set_screen(80, 24);
        let keystroke = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('s'),
            crossterm::event::KeyModifiers::NONE,
        );
        app.handle_key(keystroke);
        assert!(app.take_sync_request());
        assert!(!app.take_sync_request());
        app.finish_sync(Ok(SyncReport {
            uploaded: 1,
            downloaded: 2,
            conflicts: 3,
            unchanged: 4,
        }));
        assert_eq!(
            app.message.as_deref(),
            Some("Синхронизация: uploaded: 1, downloaded: 2, conflicts: 3, unchanged: 4")
        );
        app.handle_key(keystroke);
        assert!(app.take_sync_request());
        app.finish_sync(Err("HTTP 405".into()));
        assert_eq!(
            app.message.as_deref(),
            Some("Синхронизация не удалась: HTTP 405")
        );
    }
}
