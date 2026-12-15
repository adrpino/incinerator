#![allow(clippy::collapsible_if)]

mod antigravity;
mod claude;
mod cline;
mod codex;
mod colors;
mod config;
mod copilot;
mod eco;
mod format;
mod gemini;
pub mod languages;
mod opencode;
mod pricing;
mod tui;
mod unified;
mod viz;
mod zed;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "incinerator", version)]
#[command(
    about = "🔥 Track how much money you're burning through tokens across Cline, Claude Code, and Gemini CLI",
    long_about = "Incinerator parses your local logs from various AI CLI tools to provide a unified view of token usage and financial costs."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Number of days to show in the daily costs chart (default: 14)
    #[arg(long)]
    daily: Option<usize>,

    /// Launch interactive TUI
    #[arg(long, short)]
    tui: bool,

    /// Additional Claude Code config directory (repeatable; overrides default ~/.claude)
    #[arg(long = "claude-dir", value_name = "PATH", global = true)]
    claude_dirs: Vec<PathBuf>,
}

#[derive(Subcommand)]
enum Commands {
    /// Analyze Cline conversation logs
    Cline {
        /// Exclude Anthropic Claude data
        #[arg(long)]
        exclude_claude: bool,
        /// Exclude Google Gemini data
        #[arg(long)]
        exclude_gemini: bool,
        /// Number of days to show in the daily costs chart
        #[arg(long)]
        daily: Option<usize>,
    },
    /// Analyze Claude Code session logs (~/.claude/projects, CLAUDE_CONFIG_DIR, config.toml, --claude-dir)
    Claude {
        /// Number of days to show in the daily costs chart
        #[arg(long)]
        daily: Option<usize>,
    },
    /// Analyze Gemini CLI usage logs
    Gemini {
        /// Number of days to show in the daily costs chart
        #[arg(long)]
        daily: Option<usize>,
    },
    /// Analyze Zed Editor thread logs
    Zed {
        /// Number of days to show in the daily costs chart
        #[arg(long)]
        daily: Option<usize>,
    },
    /// Analyze GitHub Copilot Chat history logs
    Copilot {
        /// Number of days to show in the daily costs chart
        #[arg(long)]
        daily: Option<usize>,
    },
    /// Analyze Opencode CLI usage logs
    Opencode {
        /// Number of days to show in the daily costs chart
        #[arg(long)]
        daily: Option<usize>,
    },
    /// Analyze Antigravity CLI usage logs (~/.gemini/antigravity-cli)
    Antigravity {
        /// Number of days to show in the daily costs chart
        #[arg(long)]
        daily: Option<usize>,
    },
    /// Analyze OpenAI Codex CLI session logs (~/.codex/sessions)
    Codex {
        /// Number of days to show in the daily costs chart
        #[arg(long)]
        daily: Option<usize>,
    },
    /// Launch interactive TUI (default when no command given)
    Tui,
}

fn main() {
    let cli = Cli::parse();
    config::set_cli_claude_dirs(cli.claude_dirs);
    let default_daily = cli.daily.unwrap_or(14);

    if cli.tui {
        launch_tui();
        return;
    }

    match cli.command {
        Some(Commands::Cline {
            exclude_claude,
            exclude_gemini,
            daily,
        }) => {
            let days = daily.unwrap_or(default_daily);
            if let Some((stats, time)) = cline::run_cline_report(exclude_claude, exclude_gemini) {
                cline::print_cline_report(&stats, time, days);
            }
        }
        Some(Commands::Claude { daily }) => {
            let days = daily.unwrap_or(default_daily);
            if let Some((stats, time)) = claude::run_claude_report() {
                claude::print_claude_report(&stats, time, days);
            }
        }
        Some(Commands::Gemini { daily }) => {
            let days = daily.unwrap_or(default_daily);
            if let Some((stats, time)) = gemini::run_gemini_report() {
                gemini::print_gemini_report(&stats, time, days);
            }
        }
        Some(Commands::Zed { daily }) => {
            let days = daily.unwrap_or(default_daily);
            if let Some((stats, time)) = zed::run_zed_report() {
                zed::print_zed_report(&stats, time, days);
            }
        }
        Some(Commands::Copilot { daily }) => {
            let days = daily.unwrap_or(default_daily);
            if let Some((stats, time)) = copilot::run_copilot_report() {
                copilot::print_copilot_report(&stats, time, days);
            }
        }
        Some(Commands::Opencode { daily }) => {
            let days = daily.unwrap_or(default_daily);
            if let Some((stats, time)) = opencode::run_opencode_report() {
                opencode::print_opencode_report(&stats, time, days);
            }
        }
        Some(Commands::Antigravity { daily }) => {
            let days = daily.unwrap_or(default_daily);
            if let Some((stats, time)) = antigravity::run_antigravity_report() {
                antigravity::print_antigravity_report(&stats, time, days);
            }
        }
        Some(Commands::Codex { daily }) => {
            let days = daily.unwrap_or(default_daily);
            if let Some((stats, time)) = codex::run_codex_report() {
                codex::print_codex_report(&stats, time, days);
            }
        }
        Some(Commands::Tui) => {
            launch_tui();
        }
        None => {
            launch_tui();
        }
    }
}

fn launch_tui() {
    pricing::set_tui_mode(true);
    if let Err(e) = tui::run_tui() {
        eprintln!("Error running TUI: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn test_cli_version_flags() {
        for flag in &["--version", "-V"] {
            let err = Cli::try_parse_from(["incinerator", flag]).err().unwrap();
            assert_eq!(err.kind(), ErrorKind::DisplayVersion);
            assert!(err.to_string().contains(env!("CARGO_PKG_VERSION")));
        }
    }

    #[test]
    fn test_cli_claude_dir_repeatable_global() {
        let parsed = Cli::try_parse_from([
            "incinerator",
            "claude",
            "--claude-dir",
            "/tmp/claude-work",
            "--claude-dir",
            "/tmp/claude-personal",
        ])
        .unwrap();
        assert_eq!(
            parsed.claude_dirs,
            vec![
                PathBuf::from("/tmp/claude-work"),
                PathBuf::from("/tmp/claude-personal"),
            ]
        );
    }
}
