use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::db::Db;
use crate::ics;
use crate::next;
use crate::recurrence::occurrence_dates;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportSelect {
    All,
    Ids(Vec<i64>),
    Dates(Vec<chrono::NaiveDate>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Tui,
    Help,
    Version,
    Import { file: PathBuf },
    Export { select: ExportSelect, out: PathBuf },
    Next,
    Sync,
}

pub const USAGE: &str = "Usage: rcal [OPTIONS]\n\
  -i FILE        import events from an iCalendar file\n\
  -x             export events to iCalendar (-o FILE required)\n\
  --all          export all events (default for -x)\n\
  --id ID        export all-day event with this apts id\n\
  --date DATE    export events occurring on DATE (YYYY-MM-DD)\n\
  -o FILE        output file for -x\n\
  -n, --next     print the next appointment within 24 hours\n\
  --sync         synchronize with CalDAV\n\
  -h, --help     print this help\n\
  -v, --version  print version\n";

fn parse_date_arg(value: &str) -> Result<chrono::NaiveDate> {
    let mut parts = value.split('-');
    let y: i32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid date: {value}"))?;
    let m: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid date: {value}"))?;
    let d: u32 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid date: {value}"))?;
    if parts.next().is_some() {
        bail!("invalid date: {value}");
    }
    chrono::NaiveDate::from_ymd_opt(y, m, d).ok_or_else(|| anyhow::anyhow!("invalid date: {value}"))
}

pub fn parse_args(args: &[String]) -> Result<Command> {
    if args.is_empty() {
        return Ok(Command::Tui);
    }
    let mut import: Option<PathBuf> = None;
    let mut export = false;
    let mut out: Option<PathBuf> = None;
    let mut all = false;
    let mut ids = Vec::new();
    let mut dates = Vec::new();
    let mut next_flag = false;
    let mut sync_flag = false;
    let mut help = false;
    let mut version = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "-h" | "--help" => help = true,
            "-v" | "--version" => version = true,
            "-n" | "--next" => next_flag = true,
            "--sync" => sync_flag = true,
            "-i" | "--import" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    bail!("option {arg} requires a file");
                };
                import = Some(PathBuf::from(v));
            }
            "-x" | "--export" => export = true,
            "--all" => all = true,
            "-o" | "--output" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    bail!("option {arg} requires a file");
                };
                out = Some(PathBuf::from(v));
            }
            "--id" => {
                let mut consumed = false;
                while i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    let id: i64 = args[i]
                        .parse()
                        .map_err(|_| anyhow::anyhow!("invalid id: {}", args[i]))?;
                    ids.push(id);
                    consumed = true;
                }
                if !consumed {
                    bail!("option --id requires a value");
                }
            }
            "--date" => {
                let mut consumed = false;
                while i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    dates.push(parse_date_arg(&args[i])?);
                    consumed = true;
                }
                if !consumed {
                    bail!("option --date requires a value");
                }
            }
            _ if arg.starts_with("--id=") => {
                let v = &arg[5..];
                ids.push(v.parse().map_err(|_| anyhow::anyhow!("invalid id: {v}"))?);
            }
            _ if arg.starts_with("--date=") => {
                dates.push(parse_date_arg(&arg[7..])?);
            }
            _ => bail!("unknown option: {arg}\n{USAGE}"),
        }
        i += 1;
    }
    if help {
        return Ok(Command::Help);
    }
    if version {
        return Ok(Command::Version);
    }
    let modes = [import.is_some(), export, next_flag, sync_flag]
        .into_iter()
        .filter(|v| *v)
        .count();
    if modes > 1 {
        bail!("options -i, -x, -n and --sync are mutually exclusive");
    }
    if let Some(file) = import {
        return Ok(Command::Import { file });
    }
    if export {
        let selectors = (all as usize) + (!ids.is_empty() as usize) + (!dates.is_empty() as usize);
        if selectors > 1 {
            bail!("--all, --id and --date are mutually exclusive");
        }
        let select = if !ids.is_empty() {
            ExportSelect::Ids(ids)
        } else if !dates.is_empty() {
            ExportSelect::Dates(dates)
        } else {
            ExportSelect::All
        };
        let out = out.ok_or_else(|| anyhow::anyhow!("export requires -o FILE"))?;
        return Ok(Command::Export { select, out });
    }
    if out.is_some() {
        bail!("-o requires -x");
    }
    if next_flag {
        return Ok(Command::Next);
    }
    if sync_flag {
        return Ok(Command::Sync);
    }
    Ok(Command::Tui)
}

pub fn export_indices(db: &Db, select: &ExportSelect) -> Vec<usize> {
    match select {
        ExportSelect::All => (0..db.events().len()).collect(),
        ExportSelect::Ids(ids) => db
            .events()
            .iter()
            .enumerate()
            .filter_map(|(i, event)| match event.kind {
                crate::model::ItemKind::AllDay { id } if ids.contains(&id) => Some(i),
                _ => None,
            })
            .collect(),
        ExportSelect::Dates(dates) => db
            .events()
            .iter()
            .enumerate()
            .filter_map(|(i, event)| {
                dates
                    .iter()
                    .any(|date| !occurrence_dates(event, *date, *date).is_empty())
                    .then_some(i)
            })
            .collect(),
    }
}

pub fn run_command(command: Command) -> Result<()> {
    match command {
        Command::Tui => unreachable!("TUI handled by main"),
        Command::Help => {
            print!("{USAGE}");
            Ok(())
        }
        Command::Version => {
            println!("rcal {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Command::Import { file } => {
            let text = std::fs::read_to_string(&file)
                .map_err(|err| anyhow::anyhow!("could not read {}: {err}", file.display()))?;
            let mut db = Db::open_default()?;
            let summary = ics::import_into_db(&mut db, &text)?;
            print!("{}", crate::ui::sanitize_terminal(&summary.report()));
            Ok(())
        }
        Command::Export { select, out } => {
            let mut db = Db::open_default()?;
            let indices = export_indices(&db, &select);
            ics::export_to_file(&mut db, &indices, &out)
        }
        Command::Next => {
            let db = Db::open_default()?;
            let now = chrono::Local::now().naive_local();
            print!(
                "{}",
                next::format_next(now, next::next_appointment(&db, now))
            );
            Ok(())
        }
        Command::Sync => crate::caldav::run_cli_sync(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_cli_modes_and_rejects_conflicts() {
        assert_eq!(parse_args(&args(&[])).unwrap(), Command::Tui);
        assert_eq!(
            parse_args(&args(&["-i", "in.ics"])).unwrap(),
            Command::Import {
                file: PathBuf::from("in.ics")
            }
        );
        assert_eq!(
            parse_args(&args(&["-x", "--id", "1", "2", "-o", "out.ics"])).unwrap(),
            Command::Export {
                select: ExportSelect::Ids(vec![1, 2]),
                out: PathBuf::from("out.ics")
            }
        );
        assert_eq!(
            parse_args(&args(&["-x", "--date", "2026-12-24", "-o", "out.ics"])).unwrap(),
            Command::Export {
                select: ExportSelect::Dates(vec![
                    chrono::NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()
                ]),
                out: PathBuf::from("out.ics")
            }
        );
        assert!(parse_args(&args(&["-x"])).is_err());
        assert!(parse_args(&args(&["-x", "--all", "--date", "2026-12-24", "-o", "a"])).is_err());
        assert!(parse_args(&args(&["-n", "--sync"])).is_err());
        assert_eq!(parse_args(&args(&["-n"])).unwrap(), Command::Next);
    }
}
