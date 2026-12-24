use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::model::{Event, ItemKind};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn notes_dir(apts_path: &Path) -> PathBuf {
    apts_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("notes")
}

pub fn safe_token(token: &str) -> bool {
    !token.is_empty() && token != "." && token != ".." && !token.contains(['/', '\\', '\0'])
}

/// All-day events use their `apts` `[id]`; timed appointments have no id in
/// the native format, so they use an `apt-N` fallback token.
pub fn event_note_token(event: &Event, event_index: usize) -> String {
    match event.kind {
        ItemKind::AllDay { id } => id.to_string(),
        ItemKind::Timed => format!("apt-{}", event_index + 1),
    }
}

pub struct PendingNote {
    pub event_index: usize,
    pub token: String,
    pub notes_dir: PathBuf,
    pub edit_path: PathBuf,
}

impl PendingNote {
    pub fn target_path(&self) -> PathBuf {
        self.notes_dir.join(&self.token)
    }
}

impl Drop for PendingNote {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.edit_path);
    }
}

fn temp_note_path() -> PathBuf {
    let name = format!(
        "rcal-note-{}-{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    env::temp_dir().join(name)
}

pub fn prepare_note_edit(
    notes_dir: &Path,
    existing_token: Option<&str>,
    token: &str,
    event_index: usize,
) -> io::Result<PendingNote> {
    if !safe_token(token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid note file name",
        ));
    }
    let contents = match existing_token.filter(|t| safe_token(t)) {
        Some(old) => {
            let path = notes_dir.join(old);
            if path.is_file() {
                fs::read(path)?
            } else {
                Vec::new()
            }
        }
        None => Vec::new(),
    };
    let edit_path = temp_note_path();
    fs::write(&edit_path, contents)?;
    Ok(PendingNote {
        event_index,
        token: token.to_string(),
        notes_dir: notes_dir.to_path_buf(),
        edit_path,
    })
}

pub fn save_note(notes_dir: &Path, token: &str, contents: &[u8]) -> io::Result<PathBuf> {
    if !safe_token(token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid note file name",
        ));
    }
    fs::create_dir_all(notes_dir)?;
    let target = notes_dir.join(token);
    let tmp = notes_dir.join(format!(
        ".{}.{}.{}.tmp",
        token,
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    fs::write(&tmp, contents)?;
    if let Err(err) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(target)
}

fn editor_command() -> String {
    for name in ["EDITOR", "CALCURSE_EDITOR", "VISUAL"] {
        if let Ok(value) = env::var(name) {
            if !value.trim().is_empty() {
                return value;
            }
        }
    }
    "vi".to_string()
}

pub fn run_editor(path: &Path) -> Result<(), String> {
    let editor = editor_command();
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("{editor} \"$1\""))
        .arg("rcal-editor")
        .arg(path)
        .status()
        .map_err(|err| format!("не удалось запустить редактор: {err}"))?;
    if !status.success() {
        return Err(format!("редактор завершился с ошибкой: {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Event;
    use chrono::NaiveDate;

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "rcal-notes-test-{}-{}-{}",
            name,
            std::process::id(),
            TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn note_token_uses_event_id_and_timed_fallback() {
        let date = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        let all_day = Event::all_day(date, 42, "Событие");
        assert_eq!(event_note_token(&all_day, 0), "42");

        let start = date.and_hms_opt(9, 0, 0).unwrap();
        let end = date.and_hms_opt(10, 0, 0).unwrap();
        let timed = Event::timed(start, end, "Встреча").unwrap();
        assert_eq!(event_note_token(&timed, 3), "apt-4");
    }

    #[test]
    fn prepare_and_save_note_roundtrip() {
        let dir = temp_dir("roundtrip");
        let notes = dir.join("notes");
        fs::create_dir_all(&notes).unwrap();
        fs::write(notes.join("old"), "старый текст").unwrap();

        let pending = prepare_note_edit(&notes, Some("old"), "7", 0).unwrap();
        assert_eq!(
            fs::read_to_string(&pending.edit_path).unwrap(),
            "старый текст"
        );
        let edit_path = pending.edit_path.clone();
        fs::write(&edit_path, "новый текст").unwrap();

        let target = save_note(
            &pending.notes_dir,
            &pending.token,
            &fs::read(&edit_path).unwrap(),
        )
        .unwrap();
        assert_eq!(target, notes.join("7"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "новый текст");
        drop(pending);
        assert!(!edit_path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsafe_tokens_are_rejected() {
        assert!(safe_token("7"));
        assert!(safe_token("apt-1"));
        assert!(!safe_token("../escape"));
        assert!(!safe_token("dir/file"));
        assert!(!safe_token(".."));
        let dir = temp_dir("unsafe");
        assert!(save_note(&dir.join("notes"), "../escape", b"x").is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
