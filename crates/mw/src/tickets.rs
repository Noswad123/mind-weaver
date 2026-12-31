use std::{io::Write, path::Path};

use anyhow::Result;
use clap::Subcommand;
use mw_core::config;
use mw_notes::tickets::{ArchiveAllResult, ArchiveContext, archive_all};

#[derive(Debug, Subcommand)]
pub enum TicketsCommand {
    /// Archive all dated done, completed, or closed tickets. Does not refresh SQLite.
    Archive {
        /// Override the configured archive directory, relative to the notes root.
        #[arg(long)]
        archive_root: Option<String>,
        /// Print only the archive summary as JSON.
        #[arg(long)]
        json: bool,
    },
}

pub fn run(command: TicketsCommand) -> Result<()> {
    let TicketsCommand::Archive { archive_root, json } = command;
    let cfg = config::load()?;
    // Configured paths follow the CLI's process-CWD convention, not the
    // notes-root-relative convention used by ArchiveContext's library API.
    let dashboard_path = std::env::current_dir()?.join(&cfg.dashboard_path);
    let context = ArchiveContext::new(Path::new(&cfg.notes_dir), &dashboard_path)?;
    let result = archive_all(
        &context,
        archive_root.as_deref().unwrap_or(&cfg.ticket_archive_root),
    )?;
    let mut stdout = std::io::stdout().lock();
    if json {
        serde_json::to_writer(&mut stdout, &result)?;
        writeln!(stdout)?;
    } else {
        write_human(&mut stdout, &result)?;
    }
    Ok(())
}

fn write_human(out: &mut impl Write, result: &ArchiveAllResult) -> std::io::Result<()> {
    if result.archived.is_empty() {
        writeln!(out, "Archived 0 tickets (no eligible completed tickets).")?;
    } else {
        writeln!(out, "Archived {} tickets", result.archived.len())?;
    }
    for skip in &result.skipped {
        let reason = skip.reason.to_ascii_lowercase();
        let reason = if reason.contains("completed_at") || reason.contains("date") {
            if reason.contains("missing") || reason.contains("requires explicit") {
                "missing explicit completed_at date (YYYY-MM-DD)"
            } else {
                "invalid completed_at date (expected a real Gregorian YYYY-MM-DD)"
            }
        } else if reason.contains("id")
            && (reason.contains("missing") || reason.contains("explicit"))
        {
            "missing explicit ticket ID"
        } else if reason.contains("task") {
            "mixed ticket/task source"
        } else if reason.contains("structural")
            || reason.contains("hub")
            || reason.contains("readme")
        {
            "structural note cannot be archived"
        } else {
            "not eligible for archival"
        };
        writeln!(
            out,
            "Skipped {} ({}): {reason}",
            safe_label(skip.ticket_id.as_deref().unwrap_or("unidentified ticket")),
            safe_label(&skip.path),
        )?;
    }
    if result.resumed_operations > 0 {
        writeln!(
            out,
            "Resumed {} interrupted archive operations.",
            result.resumed_operations
        )?;
    }
    if result.index_refresh_required {
        writeln!(out, "Index refresh required; SQLite was not refreshed.")?;
    }
    Ok(())
}

fn safe_label(value: &str) -> String {
    let mut label = String::new();
    for (index, ch) in value.chars().enumerate() {
        if index == 160 {
            label.push_str("...");
            break;
        }
        if ch.is_control()
            || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            label.extend(ch.escape_unicode());
        } else {
            label.push(ch);
        }
    }
    label
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use mw_notes::tickets::{ArchiveSkip, TicketMove};
    use serde_json::json;

    fn parse(args: &[&str]) -> Result<crate::Cli, clap::Error> {
        crate::Cli::try_parse_from(std::iter::once("mw").chain(args.iter().copied()))
    }

    #[test]
    fn archive_is_one_command_with_optional_root_and_json() {
        for args in [
            vec!["tickets", "archive"],
            vec!["tickets", "archive", "--json"],
            vec![
                "tickets",
                "archive",
                "--archive-root",
                "archive/closed",
                "--json",
            ],
        ] {
            let cli = parse(&args).unwrap();
            let Some(crate::Command::Tickets {
                command: TicketsCommand::Archive { archive_root, json },
            }) = cli.command
            else {
                panic!("expected archive command");
            };
            assert_eq!(json, args.contains(&"--json"));
            assert_eq!(
                archive_root.as_deref(),
                if args.contains(&"--archive-root") {
                    Some("archive/closed")
                } else {
                    None
                }
            );
        }
    }

    #[test]
    fn removed_workflows_and_selectors_are_parser_errors() {
        for args in [
            vec!["plan"],
            vec!["commit"],
            vec!["inspect"],
            vec!["recover"],
            vec!["--id", "ARC-1"],
            vec!["--plan", "plan.json"],
            vec!["--dry-run"],
            vec!["--review"],
        ] {
            let mut command = vec!["tickets", "archive"];
            command.extend(&args);
            assert!(parse(&command).is_err(), "{args:?}");
        }
    }

    #[test]
    fn archive_help_exposes_only_the_one_command_options() {
        let help = parse(&["tickets", "archive", "--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        let help = help.to_string();
        assert!(help.contains("Usage: mw tickets archive [OPTIONS]"));
        assert!(help.contains("--archive-root <ARCHIVE_ROOT>"));
        assert!(help.contains("--json"));
        assert!(help.contains("done, completed, or closed"));
        assert!(!help.contains("Commands:"));
        for removed in [
            "--id",
            "--plan",
            "--dry-run",
            "inspect",
            "recover",
            "commit",
        ] {
            assert!(!help.contains(removed), "{removed}");
        }
    }

    fn summary() -> ArchiveAllResult {
        ArchiveAllResult {
            version: 1,
            archived: vec![],
            skipped: vec![],
            resumed_operations: 0,
            index_refresh_required: false,
        }
    }

    #[test]
    fn human_output_is_concise_safe_and_explains_dates() {
        let mut result = summary();
        let mut out = Vec::new();
        write_human(&mut out, &result).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Archived 0 tickets (no eligible completed tickets).\n"
        );
        result.skipped = vec![
            ArchiveSkip {
                ticket_id: Some("ARC\n\u{202e}".into()),
                path: "a".repeat(1000),
                reason: "missing_completed_at".into(),
            },
            ArchiveSkip {
                ticket_id: None,
                path: "bad.md".into(),
                reason: "invalid_completed_at".into(),
            },
            ArchiveSkip {
                ticket_id: None,
                path: "other.md".into(),
                reason: "private note contents\u{1b}".into(),
            },
        ];
        result.resumed_operations = 1;
        let mut out = Vec::new();
        write_human(&mut out, &result).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("missing explicit completed_at"));
        assert!(text.contains("invalid completed_at"));
        assert!(text.contains("Resumed 1 interrupted"));
        assert!(!text.contains("private note contents"));
        assert!(!text.contains('\u{202e}'));
        assert!(!text.contains('\u{1b}'));
        assert!(text.contains("ARC\\u{a}\\u{202e}"));
        assert!(text.len() < 800);
    }

    #[test]
    fn json_is_only_public_summary_metadata() {
        let mut result = summary();
        result.archived.push(TicketMove {
            ticket_id: "ARC-1".into(),
            completed_at: "2024-02-29".into(),
            source: "project/ticket.md".into(),
            destination: "archive/y2024/completed-tickets/ticket.md".into(),
            project_hub: "project/hub.md".into(),
        });
        result.index_refresh_required = true;
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(
            value,
            json!({
                "version": 1,
                "archived": [{"ticket_id": "ARC-1", "completed_at": "2024-02-29", "source": "project/ticket.md", "destination": "archive/y2024/completed-tickets/ticket.md", "project_hub": "project/hub.md"}],
                "skipped": [], "resumed_operations": 0, "index_refresh_required": true
            })
        );
        assert!(serde_json::to_vec(&result).unwrap().len() < 512);
        let mut out = Vec::new();
        write_human(&mut out, &result).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("Archived 1 tickets\n"));
        assert!(text.contains("Index refresh required"));
        assert!(!text.contains("Resumed"));
    }
}
