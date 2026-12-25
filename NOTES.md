# rcal notes

- M0/M2: the crate lives in `rcal/`; the reference checkouts stay outside this repository.
- M2: fixed monochrome theme (gray foreground, terminal default background), no config.
- M2: calendar week numbers match `ncal -w` (`%U` of the Sunday ending each Monday-start week).
- M2: successful mutations are saved immediately; the calcurse explicit-save step is omitted.
- M2: edit/delete/view act only in the events panel, add works in both, matching calcurse; the
  recurrence editor and notes viewer are deferred (`r`/`>` ignored), only recurrence-aware delete.
- M2: `n` in events edits a note via `$EDITOR`; all-day notes use `notes/<apts id>`, timed ones
  `notes/apt-<n>` because apts has no appointment id.
- M2: add with an empty summary cancels creation; edit start keeps the end fixed, move keeps duration.
- M1: `uid` and `last-modified` stay in the model only; M3 will persist them in a sidecar file.
- M3: UID/LAST-MODIFIED live in `meta.toml` next to `apts`, keyed by event fingerprint; `Db::update` keeps UID and bumps mtime.
- M3: custom minimal RFC 5545 subset in `src/ics.rs`; VTODO skipped, TZID parsed as local time with a report line, Z converted to local.
- M3: `rcal -x` without selector exports all; `--id` matches all-day apts ids, `--date` matches events occurring that day.
- M3: `DESCRIPTION` is the note content (notes stored in `notes/<token>`); export reads and import writes it back.
- M4: `-n/--next` ported as pure `next_appointment` (timed-only, >now, 24h window, minutes rounded up) with golden tests; verified against `/usr/bin/calcurse -n`.
- M4: other non-interactive calcurse flags (query/format/filter/purge/grep/dump/status/daemon) were skipped as each exceeds the <30-line rule.
