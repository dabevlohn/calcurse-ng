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
