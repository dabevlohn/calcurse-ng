# Аудит безопасности rcal

Дата: 2026-12-26. Базовая ревизия: `a40befc` (тег `v0.1.6`), ~9.4 тыс. строк Rust в `src/` (9 380).
Аудит ручной + статический; внешний пентест CalDAV-сервера и аудит исходников сторонних
крейтов не выполнялись.

## Область и методика

- Проверены точки входа: CLI (`main.rs`, `cli.rs`), конфиг и секреты (`config.rs`),
  CalDAV/HTTP (`caldav.rs`), парсеры `apts`/`meta`/`ics`/`input`/`recurrence`, заметки и
  временные файлы (`notes.rs`), атомарная запись (`db.rs`), вывод TUI/CLI (`ui.rs`, `next.rs`).
- Инструменты: чтение кода, `cargo audit`, `cargo deny`, `cargo tree`, собственный
  детерминированный фаззер/пробник парсеров (180 тыс. входов, `/tmp/opencode/rcal-profile`),
  регрессионные тесты в `cargo test`.
- В `src/` нет `unsafe`-блоков. Все исправления покрыты тестами; итог: `cargo test -q`
  — 89 тестов, `cargo clippy --all-targets -- -D warnings` и `cargo fmt --check` чистые.

## Сводка находок

| ID | Критичность | Файл:строка | Сценарий и влияние | PoC / тест | Рекомендация | Статус |
|---|---|---|---|---|---|---|
| SEC-01 | Medium | `notes.rs:53` | Предсказуемый временный файл в общем `/tmp` + `fs::write`: symlink traversal к файлу жертвы, чтение заметки другими (umask) | `prepare_note_edit` symlink/права; `temp_note_files_are_private` | `create_new` + `0600` + уникальное имя + очистка | fixed |
| SEC-02 | Medium | `caldav.rs:939`, `:960`, `:982`, `:1179` | Абсолютный `href` с чужого origin уходил с `Authorization: Basic`; `split_url` принимал userinfo/чужие схемы, query попадал в логи/ошибки | unit: `resolve` на чужой origin, `split_url`, `redact_url`; `url_and_href_validation_blocks_unsafe_targets` | allowlist scheme/origin, запрет userinfo/query, редактирование URL | fixed |
| SEC-03 | Medium/Low | `caldav.rs:202`, `ui.rs:252`, `ui.rs:265`, `next.rs:50`, `cli.rs:219`, `main.rs:169` | Управляющие символы из ответа сервера/ICS/ошибок шли в терминал: подмена строк лога, ANSI/OSC escape injection | `sync_log_sanitizes_control_characters_from_server_data`, `format_next_sanitizes_terminal_control_characters`, `terminal_sanitizers_strip_control_characters` | санитизация на всех CLI/лог-выходах | fixed |
| SEC-04 | Medium | `ics.rs:185`, `ics.rs:367`, `ics.rs:654`, `model.rs:64`, `input.rs:169` | Паники/переполнения при разборе вредоносного ICS и длительностей (DoS локально или через CalDAV) | `probe`/`fuzz`; `malformed_unicode_datetime_and_byday_are_rejected_without_panic`, `absurd_duration_is_rejected_and_add_seconds_is_overflow_safe`, `rejects_overflowing_duration_and_date_shift` | проверка UTF-8 границ, checked/try-арифметика | fixed |
| SEC-05 | Low | `config.rs:50` | `#[derive(Debug)]` для `CaldavConfig` печатал `password`/`password_cmd` | `caldav_config_debug_redacts_secrets` | ручной `Debug` с `<redacted>` | fixed |
| SEC-06 | Low | `caldav.rs:882` | `verify_tls = false` молча отключал проверку сертификата | `verify_tls` warning в логе синхронизации | явное предупреждение + документирование | fixed (warning) |
| SEC-07 | Low | `db.rs:278` | Файлы данных (`apts`, `meta.toml`, `caldav-state.toml`) создавались с правами по umask | `write_atomic_creates_private_data_files` | `create_new` + `0600` на временном файле | fixed (`0600`) |
| SEC-08 | Info | `Cargo.lock`: `chrono 0.4.46` | Unmaintained `RUSTSEC-2026-0543`, исправленной версии нет | `cargo audit`, `cargo deny check advisories` | следить за заменой `chrono` при крупной миграции | accepted / tracked |
| SEC-09 | Info | `caldav.rs`, `notes.rs`, `db.rs` | Проверенные меры: лимит ответа 10 MiB, таймаут 30 с, редиректы без переноса auth, `safe_token`, атомарная запись | ревью исходников `ureq 2.12.1`, `cargo tree`, тесты | поддерживать при изменениях | verified |

## Детали находок

### SEC-01. Предсказуемые временные файлы заметок (Medium) — fixed

- **Где:** `src/notes.rs`, до исправления `temp_note_path()` + `fs::write` в
  `prepare_note_edit()` и временный файл в `save_note()`.
- **Сценарий:** имя `rcal-note-<pid>-<counter>.tmp` в общем `/tmp` предсказуемо. Локальный
  атакующий мог заранее создать там symlink на файл жертвы; `fs::write` следовал по ссылке
  и перезаписывал цель с правами пользователя. Созданный файл заметки также получал права
  по umask (обычно `0644`) и был читаем другими пользователями до удаления.
- **PoC (мысленный):** `ln -s ~/.bashrc /tmp/rcal-note-<pid>-0.tmp`, затем `n` в TUI.
- **Исправление:** `create_private_temp()` (`src/notes.rs:53`) использует
  `OpenOptions::create_new(true)` (O_EXCL, не следует по symlink), режим `0600` на Unix,
  уникальное имя с pid/счётчиком/наносекундами и до 32 попыток при коллизии; при ошибке
  записи файл удаляется. Используется и для редактора, и для `save_note()`.
- **Тесты:** `notes::tests::temp_note_files_are_private` (права `0600` и удаление при Drop),
  `notes::tests::unsafe_tokens_are_rejected`.

### SEC-02. Утечка Basic-auth на чужой origin / небезопасные URL (Medium) — fixed

- **Где:** `src/caldav.rs`, до исправления `HttpRemote::resolve`, `split_url`, `send`,
  `sync_default_logged`.
- **Сценарий:** `resolve()` возвращал любой абсолютный `http(s)://...` `href` без проверки
  origin, а `send()` всегда добавлял заголовок `Authorization: Basic ...`. Любой вызов
  `Remote::get/put` с абсолютным `href` с чужого хоста (например, из ответа сервера или
  будущего кода) отправлял учётные данные на этот хост. `split_url()` принимал
  `ftp://`, `https://user:pass@host/...` и query/fragment; URL с userinfo мог попасть в
  лог `CalDAV URL: ...` до валидации.
- **PoC (unit):** до исправления `HttpRemote::new(&cfg, ...).get("https://attacker.example/a.ics")`
  выполнял запрос с `Authorization`; `split_url("https://user:pass@host/cal/")` возвращал
  URL с паролем, который логировался.
- **Исправление:**
  - `http_origin()`/`split_url()` (`src/caldav.rs:939`, `:982`) допускают только `http`/`https`,
    запрещают `userinfo`, query, fragment, пробелы и управляющие символы; origin
    нормализуется (схема/authority к нижнему регистру).
  - `HttpRemote::resolve()` (`src/caldav.rs:1179`) сравнивает схему и authority абсолютного
    `href` с настроенным origin (case-insensitive) и отклоняет чужой origin, включая
    `https://host.evil` и смену `http`/`https`.
  - `redact_url()` (`src/caldav.rs:960`) удаляет userinfo и query/fragment из URL в логах,
    сообщениях об ошибках и `CalDAV URL:`; `send()` логирует и возвращает только
    отредактированный URL.
- **Тесты:** `url_and_href_validation_blocks_unsafe_targets` (схемы, userinfo, query,
  контрольные символы, чужой origin, `host.evil`, смена схемы, редактирование URL).

### SEC-03. Terminal/log injection из недоверенных данных (Medium/Low) — fixed

- **Где:** `SyncLog::stderr`/`emit`, `main.rs` (печать ошибок), `cli.rs` (отчёт импорта ICS),
  `next.rs` (`rcal -n`), `ui.rs`.
- **Сценарий:** ответ CalDAV-сервера (строка тела ошибки, `href`, ETag), импортированный
  ICS или summary события с `ESC`/`\r`/`\n`/C1-управлением выводились в терминал как есть:
  возможны подмена строк лога, перекрытие экрана, OSC-последовательности (буфер обмена) в
  зависимых терминалах.
- **Исправление:** `ui::sanitize_terminal()` (сохраняет `\n`/`\t`, заменяет остальные
  управляющие символы пробелом, `src/ui.rs:252`) для отчёта импорта; `ui::sanitize_line()`
  (`src/ui.rs:265`) в `SyncLog::emit()` (централизованно для всех sink'ов), в `main.rs` для
  ошибок и в `next.rs` для summary. TUI-рендер дополнительно фильтрует управляющие
  символы внутри `ratatui::Buffer`, но CLI/лог теперь защищены независимо.
- **Тесты:** `caldav::tests::sync_log_sanitizes_control_characters_from_server_data`,
  `next::tests::format_next_sanitizes_terminal_control_characters`,
  `ui::tests::terminal_sanitizers_strip_control_characters`.

### SEC-04. Паники и переполнения в парсерах (Medium) — fixed

- **Где:** `src/ics.rs` (`parse_datetime_value`, разбор `BYDAY`, `DURATION`),
  `src/model.rs::add_seconds`, `src/input.rs::parse_duration`/`days_shift`.
- **Сценарий:** вредоносный или повреждённый ICS (локальный импорт или объект с CalDAV)
  вызывал panic:
  - `DTSTART:12345678é12345` — срез `&core[8..9]` не по границе UTF-8;
  - `BYDAY=éa` — `split_at(rest.len().saturating_sub(2))` не по границе UTF-8;
  - `DURATION:PT999999999999H` — переполнение `DateTime + TimeDelta`;
  - `parse_duration("9223372036854775807h")` — переполнение умножения;
  - `days_shift(NaiveDate::MAX, 1)` — переполнение даты.
  В release часть арифметики могла оборачиваться, но паники UTF-8 срабатывали и в release.
- **PoC:** прогон `/tmp/opencode/rcal-profile` (`probe`/`fuzz`): до фикса
  `dtstart multibyte panic = true`, `byday split panic = true`,
  `huge duration panic = true`.
- **Исправление:** проверка байта `T` через `as_bytes().get(8)`, безопасный разбор
  последних двух символов `BYDAY` по `char_indices()`, проверка
  `Duration::try_seconds` + `checked_add_signed` при разборе `DURATION` и в `add_seconds`,
  checked-арифметика в `parse_duration`/`days_shift`.
- **Тесты/фаззинг:** `ics::tests::malformed_unicode_datetime_and_byday_are_rejected_without_panic`,
  `ics::tests::absurd_duration_is_rejected_and_add_seconds_is_overflow_safe`,
  `input::tests::rejects_overflowing_duration_and_date_shift`; фаззер 120k byte-soup +
  60k структурированных мутаций ICS завершился `fuzz ok`, все probe-кейсы `panic = false`.

### SEC-05. Секреты в `Debug` конфигурации (Low) — fixed

- `CaldavConfig` теперь имеет ручной `impl fmt::Debug` (`src/config.rs:50`), заменяющий
  `password`/`password_cmd` на `<redacted>`. Значения по-прежнему не логируются.
- **Тест:** `config::tests::caldav_config_debug_redacts_secrets`.

### SEC-06. Отключение проверки TLS без предупреждения (Low) — fixed

- `verify_tls = false` по-прежнему поддерживается как осознанная настройка, но
  `sync_default_logged()` (`src/caldav.rs:882`) пишет в лог
  `WARNING: TLS certificate verification is disabled (verify_tls = false)`.
  `HttpRemote::new()` использует кастомный verifier только в этом режиме.

### SEC-07. Права файлов данных (Low) — fixed

- `db::write_atomic()` (`src/db.rs:278`) создаёт временный файл с
  `create_new` + `mode(0o600)` (Unix) перед `sync_all` и `rename`, поэтому `apts`,
  `meta.toml` и `caldav-state.toml` создаются приватно. Шаблон конфига уже создавался с
  `0600`; существующий конфиг также принудительно `chmod 0600`.
- **Тест:** `db::tests::write_atomic_creates_private_data_files`.

### SEC-08. Зависимости — accepted / tracked

- `cargo audit` (267 крейтов): уязвимостей не найдено; одно предупреждение
  `chrono 0.4.46` — unmaintained, `RUSTSEC-2026-0543` (2026-09-14), исправленной версии
  нет. Принято в эксплуатацию как известный риск; рекомендация — следить за заменой
  `chrono` (например, `jiff`/`time`) при следующей крупной миграции.
- `cargo deny check advisories bans licenses sources`: advisories — тот же `chrono`;
  bans — предупреждения о дубликатах версий (например, `syn 2`/`3`, `windows-link`);
  sources — ok; licenses — ошибки, потому что в репозитории нет `deny.toml` с явным
  allowlist (все лицензии помечаются «not explicitly allowed», включая MIT/Apache-2.0).
  Это ограничение конфигурации инструмента, а не найденная уязвимость; рекомендуется
  добавить `deny.toml` с allowlist разрешённых лицензий в CI.

### SEC-09. Проверенные/подтверждённые меры (Info)

- `ureq 2.12.1`: `into_string()` ограничивает ответ 10 MiB (`INTO_STRING_LIMIT`), таймаут
  агента 30 с; по умолчанию `RedirectAuthHeaders::Never` (заголовок `Authorization` не
  переносится на редирект), лимит редиректов стандартный (5). Это проверено по исходникам
  установленного крейта.
- `notes::safe_token()` не пропускает пустое имя, `.`, `..`, `/`, `\`, NUL; заметки и
  временные файлы создаются/удаляются без выхода за `notes/`.
- `password_cmd` исполняется через `sh -c` — документированная граница доверия
  (пользователь контролирует свой конфиг); в логи попадает только имя пользователя, не
  пароль и не команда. `Authorization` в `SyncLog` не пишется.
- `write_atomic`: `create_new` временный файл в целевом каталоге, `sync_all`, `rename`,
  удаление временного файла при ошибке; частично записанные данные не подменяют цель.
- XML-разбор PROPFIND не рекурсивный, использует локальные имена и ограничен лимитом
  ответа; `href` нормализуются в путь и проходят проверку origin при запросе.
- TUI-рендер (`ratatui`) отбрасывает управляющие символы в буфере; дополнительно введена
  явная санитизация CLI/логов.

## Вне рамок аудита: известный функциональный дефект CalDAV

При настроенном URL calendar-home вида `https://cal.example.com/dav/cal/yid%40example.com`
синхронизация делает `PUT` в коллекцию `/` и получает `409 Conflict`; реальная коллекция
находится в `/default/`. Это функциональная проблема discovery/выбора календарной
коллекции, не относящаяся к безопасности и не смешиваемая с находками выше.

## Проверка

```text
cargo test -q                                     # 89 passed
cargo clippy --all-targets -- -D warnings         # чисто
cargo fmt --check                                 # чисто
cargo build --release                             # успешно
cargo audit                                       # 0 vuln, 1 allowed warning (chrono)
/tmp/opencode/rcal-profile probe                  # все panic = false
/tmp/opencode/rcal-profile fuzz                   # fuzz ok
```
