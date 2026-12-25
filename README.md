# rcal
Rust-клон calcurse (ratatui): календарь, события, заметки, ICS и ручная синхронизация CalDAV.
Данные: `~/.local/share/rcal/` (`apts`, `meta.toml`, `notes/`, `caldav-state.toml`).

## Запуск и флаги
```text
rcal                                   # TUI
rcal -i FILE.ics                       # импорт (VTODO пропускается с отчётом)
rcal -x [--all|--id ID...|--date YYYY-MM-DD...] -o FILE.ics
rcal -n | --next                       # ближайшая встреча за 24 часа
rcal --sync                            # ручная синхронизация CalDAV
rcal -h | --help
rcal -v | --version
```

Без селектора `-x` экспортирует все события. `--id` — id события на весь день.
Повторяющиеся события, заметки (`DESCRIPTION`), UID и `LAST-MODIFIED` переживают round-trip.
## Клавиши TUI

- `Tab` — календарь/события; `q` — выход; мышь: клик по дню/событию/заголовку, колесо.
- Календарь: `hjkl`/стрелки, `t/T` день, `w/W` неделя, `m/M` месяц, `y/Y` год, `^G` сегодня.
- События: `a` добавить, `e` изменить, `d` удалить, `v`/`Enter` просмотр заметки.
- `n` заметка (`$EDITOR`), `Space` отметить событие, `i` импорт, `x` экспорт, `s` синхронизация.
- В формах: `Enter` подтвердить, `Esc` отменить, `^U/^K/^W` — редактирование строки.

## CalDAV
`~/.config/rcal/config.toml` (создаётся шаблон `0600`, если файла нет):

```toml
[caldav]
url = "https://example.com/dav/calendar/"
username = "user"
password = "secret"          # или password_cmd = "pass show caldav" (приоритетнее)
verify_tls = true
```
Синк запускается только вручную (`--sync` или `s` в UI). v1 не распространяет удаления;
конфликт UID решается по `LAST-MODIFIED`, проигравшая версия сохраняется с новым UID.
