use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, SecondsFormat, Utc};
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

fn save_state(path: &Path, entries: &[StateEntry]) -> Result<()> {
    let text = toml::to_string_pretty(&StateFile {
        entries: entries.to_vec(),
    })
    .context("could not encode sync state")?;
    crate::db::write_atomic(path, &text)
}

fn now_string() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn upsert_state(entries: &mut Vec<StateEntry>, href: &str, etag: &str, uid: &str, hash: &str) {
    entries.retain(|e| !(e.uid == uid && e.href != href));
    let entry = StateEntry {
        href: href.to_string(),
        etag: etag.to_string(),
        uid: uid.to_string(),
        content_hash: hash.to_string(),
        last_synced: now_string(),
    };
    if let Some(existing) = entries.iter_mut().find(|e| e.href == href) {
        *existing = entry;
    } else {
        entries.push(entry);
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
    format!(
        "{}|{}|{}",
        event.start, event.duration_secs, event.summary
    )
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

fn generate_uid(db: &Db, entries: &[StateEntry], seed: &str) -> String {
    let mut used: HashSet<String> = db
        .events()
        .iter()
        .filter_map(|e| e.uid.clone())
        .chain(entries.iter().map(|e| e.uid.clone()))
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

fn parse_remote_datetime(value: &str) -> Option<DateTime<Utc>> {
    // Remote LAST-MODIFIED is kept by ics::parse_ics; this helper exists for
    // comparison defaults only.
    let _ = value;
    None
}

fn resolve_conflict(
    db: &mut Db,
    remote: &mut dyn Remote,
    entries: &mut Vec<StateEntry>,
    local: &LocalInfo,
    remote_item: &RemoteParsed,
    report: &mut SyncReport,
) -> Result<()> {
    let _ = parse_remote_datetime;
    let local_wins = local.event.last_modified >= remote_item.event.last_modified;
    report.conflicts += 1;
    if local_wins {
        let win_ics = ics::export_single(&local.event, local.note.as_deref())?;
        let etag = remote.put(&remote_item.href, &win_ics, Some(&remote_item.etag))?;
        upsert_state(entries, &remote_item.href, &etag, &local.uid, &local.hash);
        report.uploaded += 1;

        let new_uid = generate_uid(
            db,
            entries,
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
        upsert_state(entries, &new_href, &new_etag, &new_uid, &remote_item.hash);
        report.uploaded += 1;
    } else {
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
            entries,
            &remote_item.href,
            &remote_item.etag,
            &local.uid,
            &remote_item.hash,
        );
        report.downloaded += 1;

        let new_uid = generate_uid(db, entries, &format!("{}:{}", local.uid, local.signature));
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
        upsert_state(entries, &new_href, &new_etag, &new_uid, &local.hash);
        report.uploaded += 1;
    }
    Ok(())
}

pub fn sync_with_remote(
    db: &mut Db,
    remote: &mut dyn Remote,
    state_file: &Path,
) -> Result<SyncReport> {
    let all_indices: Vec<usize> = (0..db.events().len()).collect();
    db.ensure_uids(&all_indices)?;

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

    let mut entries = load_state(state_file)?;
    let metas = remote.list()?;
    let meta_etags: HashMap<String, String> = metas
        .iter()
        .map(|m| (m.href.clone(), m.etag.clone()))
        .collect();
    let state_by_href: HashMap<String, StateEntry> = entries
        .iter()
        .map(|e| (e.href.clone(), e.clone()))
        .collect();
    let local_uids: HashSet<String> = locals.iter().map(|l| l.uid.clone()).collect();

    let mut fetch_hrefs: Vec<String> = Vec::new();
    for meta in &metas {
        match state_by_href.get(&meta.href) {
            Some(st) => {
                let local_exists = local_uids.contains(&st.uid);
                if meta.etag != st.etag || !local_exists {
                    fetch_hrefs.push(meta.href.clone());
                }
            }
            None => fetch_hrefs.push(meta.href.clone()),
        }
    }
    let mut seen_fetch = HashSet::new();
    fetch_hrefs.retain(|h| seen_fetch.insert(h.clone()));

    let mut fetched: HashMap<String, RemoteParsed> = HashMap::new();
    for href in fetch_hrefs {
        let obj = remote.get(&href)?;
        if let Some(parsed) = parse_remote(obj)? {
            fetched.insert(href, parsed);
        }
    }

    let mut report = SyncReport::default();
    let mut handled_remote: HashSet<String> = HashSet::new();

    for local in &locals {
        let state_for_uid = entries.iter().find(|e| e.uid == local.uid).cloned();

        // Remote unchanged since the last sync: either no-op or push a
        // local-only edit using the known ETag.
        if let Some(st) = &state_for_uid
            && let Some(etag) = meta_etags.get(&st.href)
            && etag == &st.etag
            && !fetched.contains_key(&st.href)
        {
            handled_remote.insert(st.href.clone());
            if st.content_hash == local.hash {
                report.unchanged += 1;
            } else {
                let out = ics::export_single(&local.event, local.note.as_deref())?;
                let new_etag = remote.put(&st.href, &out, Some(etag.as_str()))?;
                upsert_state(
                    &mut entries,
                    &st.href,
                    &new_etag,
                    &local.uid,
                    &local.hash,
                );
                report.uploaded += 1;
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
        }

        if let Some(href) = matched_href {
            let remote_item = fetched.get(&href).expect("matched href exists").clone();
            handled_remote.insert(href.clone());
            if remote_item.signature == local.signature {
                let remote_hash = remote_item.hash.clone();
                if state_for_uid.as_ref().is_some_and(|st| {
                    st.href == href
                        && st.content_hash == local.hash
                        && st.etag == remote_item.etag
                }) {
                    report.unchanged += 1;
                    continue;
                }
                upsert_state(
                    &mut entries,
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
                if local_changed && remote_changed {
                    resolve_conflict(db, remote, &mut entries, local, &remote_item, &mut report)?;
                } else if remote_changed {
                    // Only the remote side changed since the last sync: accept
                    // it locally without treating it as a conflict.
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
                        &mut entries,
                        &href,
                        &remote_item.etag,
                        &local.uid,
                        &remote_item.hash,
                    );
                    report.downloaded += 1;
                } else {
                    // Only the local side changed: push it to the matched
                    // remote object, guarded by its current ETag.
                    let out = ics::export_single(&local.event, local.note.as_deref())?;
                    let new_etag = remote.put(&href, &out, Some(&remote_item.etag))?;
                    upsert_state(
                        &mut entries,
                        &href,
                        &new_etag,
                        &local.uid,
                        &local.hash,
                    );
                    report.uploaded += 1;
                }
            }
            continue;
        }

        // Only local: upload. Reuse the previous href when the server still
        // has it, otherwise allocate a new one.
        let (href, if_match) = match &state_for_uid {
            Some(st) if meta_etags.contains_key(&st.href) => {
                (st.href.clone(), meta_etags.get(&st.href).cloned())
            }
            _ => (remote.href_for_new(&local.uid), None),
        };
        let out = ics::export_single(&local.event, local.note.as_deref())?;
        let new_etag = remote.put(&href, &out, if_match.as_deref())?;
        upsert_state(&mut entries, &href, &new_etag, &local.uid, &local.hash);
        handled_remote.insert(href);
        report.uploaded += 1;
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
        let uid = match remote_item.uid.clone() {
            Some(uid) if !uid.is_empty() => uid,
            _ => generate_uid(
                db,
                &entries,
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
            &mut entries,
            &remote_item.href,
            &remote_item.etag,
            &uid,
            &remote_item.hash,
        );
        report.downloaded += 1;
    }

    save_state(state_file, &entries)?;
    Ok(report)
}

/// Public helper for tests: parse a state file.
#[cfg(test)]
fn state_entries(path: &Path) -> Result<Vec<StateEntry>> {
    load_state(path)
}

pub fn sync_default(db: &mut Db) -> Result<SyncReport> {
    let cfg = crate::config::load_default()?;
    let caldav = cfg
        .caldav
        .context("config file has no [caldav] section")?;
    let password = caldav.password()?;
    let mut remote = HttpRemote::new(&caldav, &password)?;
    let state_file = state_path(db);
    sync_with_remote(db, &mut remote, &state_file)
}

pub fn run_cli_sync() -> Result<()> {
    let mut db = Db::open_default()?;
    let report = sync_default(&mut db)?;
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
}

fn split_url(url: &str) -> Result<(String, String)> {
    let Some(pos) = url.find("://") else {
        bail!("invalid CalDAV url: {url}");
    };
    let after_scheme = pos + 3;
    let rest = &url[after_scheme..];
    let origin = match rest.find('/') {
        Some(slash) => format!("{}{}", &url[..after_scheme], &rest[..slash]),
        None => url.trim_end_matches('/').to_string(),
    };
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
        })
    }

    fn resolve(&self, href: &str) -> String {
        if href.starts_with("http://") || href.starts_with("https://") {
            href.to_string()
        } else if href.starts_with('/') {
            format!("{}{}", self.origin, href)
        } else {
            format!("{}{}{}", self.origin, self.collection_path, href)
        }
    }

    fn send(
        &self,
        method: &str,
        href: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> Result<ureq::Response> {
        let url = self.resolve(href);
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
            Ok(resp) => Ok(resp),
            Err(ureq::Error::Status(code, resp)) => {
                let status_text = resp.status_text().to_string();
                let body = resp.into_string().unwrap_or_default();
                let first = body.lines().next().unwrap_or("");
                let hint = match code {
                    401 | 403 => " (authentication/authorization failed)",
                    412 => " (ETag precondition failed; remote object changed)",
                    _ => "",
                };
                bail!(
                    "CalDAV server replied HTTP {code} {status_text}{hint} for {method} {url}: {first}"
                )
            }
            Err(ureq::Error::Transport(transport)) => {
                bail!("CalDAV connection error for {method} {url}: {transport}")
            }
        }
    }
}

impl Remote for HttpRemote {
    fn list(&mut self) -> Result<Vec<RemoteMeta>> {
        let body = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<d:propfind xmlns:d=\"DAV:\"><d:prop><d:getetag/></d:prop></d:propfind>";
        let resp = self.send(
            "PROPFIND",
            &self.collection_path,
            &[
                ("Depth", "1"),
                ("Content-Type", "application/xml; charset=utf-8"),
            ],
            Some(body),
        )?;
        let text = resp.into_string().context("could not read PROPFIND response")?;
        let mut out = Vec::new();
        for block in xml_elements(&text, "response") {
            let href = xml_elements(&block, "href").into_iter().next();
            let etag = xml_elements(&block, "getetag").into_iter().next();
            if let (Some(href), Some(etag)) = (href, etag) {
                let href = normalize_href(&href);
                let etag = etag.trim().trim_matches('"').to_string();
                if !etag.is_empty() {
                    out.push(RemoteMeta { href, etag });
                }
            }
        }
        Ok(out)
    }

    fn get(&mut self, href: &str) -> Result<RemoteObject> {
        let resp = self.send("GET", href, &[("Accept", "text/calendar")], None)?;
        let etag = resp
            .header("etag")
            .map(|v| v.trim().trim_matches('"').to_string())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow!("CalDAV response for {href} has no ETag"))?;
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
        let metas = self.list()?;
        let target = normalize_href(href);
        metas
            .into_iter()
            .find(|m| m.href == target)
            .map(|m| m.etag)
            .ok_or_else(|| anyhow!("server did not return ETag for PUT {href}"))
    }

    fn href_for_new(&self, uid: &str) -> String {
        format!("{}{}.ics", self.collection_path, percent_encode_segment(uid))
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
            self.0
                .signature_verification_algorithms
                .supported_schemes()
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
        let summaries: HashSet<String> = db
            .events()
            .iter()
            .map(|e| e.summary.clone())
            .collect();
        assert!(summaries.contains("Remote newer"));
        assert!(summaries.contains("Local version"));
        let uids: HashSet<String> = db
            .events()
            .iter()
            .map(|e| e.uid.clone().unwrap())
            .collect();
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
        let summaries: HashSet<String> = db
            .events()
            .iter()
            .map(|e| e.summary.clone())
            .collect();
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
        let summaries: HashSet<String> = db
            .events()
            .iter()
            .map(|e| e.summary.clone())
            .collect();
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
            if header_end.is_none() {
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = Some(pos + 4);
                }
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
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nETag: \"{etag}\"\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                    etag = format!("etag-{status}")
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
        let etag = remote
            .put("/cal/a.ics", ics_body, Some("etag-1"))
            .unwrap();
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
        assert!(requests[2].to_ascii_lowercase().contains("if-match: \"etag-1\""));
        assert!(requests[2].contains("BEGIN:VCALENDAR"));
        drop(requests);
        server.join.unwrap().join().unwrap();
    }
}
