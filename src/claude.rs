use chrono::DateTime;
use rayon::prelude::*;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Instant;
use walkdir::WalkDir;

use crate::colors::*;
use crate::config::{expand_dir_entry, get_cli_claude_dirs, get_config};
use crate::format::{format_float_with_commas, format_int_with_commas};
use crate::languages::LanguageAnalyzer;
use crate::pricing::get_pricing;
use crate::viz::{TokenStats, print_cost_bar, print_token_bar};

#[derive(Deserialize)]
struct ClaudeUsage {
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_creation_input_tokens: Option<i64>,
    cache_read_input_tokens: Option<i64>,
}

#[derive(Deserialize)]
struct ClaudeAssistantMessage {
    model: Option<String>,
    usage: Option<ClaudeUsage>,
    content: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct ClaudeLogEntry {
    #[serde(rename = "type")]
    msg_type: Option<String>,
    timestamp: Option<String>,
    message: Option<ClaudeAssistantMessage>,
}

#[derive(Default, Clone)]
pub struct ClaudeStats {
    pub daily_stats: BTreeMap<String, TokenStats>,
    pub daily_costs: BTreeMap<String, f64>,
    pub monthly_stats: BTreeMap<String, TokenStats>,
    pub monthly_costs: BTreeMap<String, f64>,
    pub model_stats: HashMap<String, TokenStats>,
    pub monthly_model_usage: BTreeMap<String, HashMap<String, TokenStats>>,
    pub total_messages: usize,
    pub sessions_found: usize,
    pub languages: LanguageAnalyzer,
}

fn merge_claude_stats(mut a: ClaudeStats, b: ClaudeStats) -> ClaudeStats {
    a.total_messages += b.total_messages;
    a.sessions_found += b.sessions_found;
    a.languages.merge(&b.languages);

    for (k, v) in b.daily_stats {
        a.daily_stats.entry(k).or_default().add(&v);
    }
    for (k, v) in b.daily_costs {
        *a.daily_costs.entry(k).or_insert(0.0) += v;
    }
    for (k, v) in b.monthly_stats {
        a.monthly_stats.entry(k).or_default().add(&v);
    }
    for (k, v) in b.monthly_costs {
        *a.monthly_costs.entry(k).or_insert(0.0) += v;
    }
    for (model, v) in b.model_stats {
        a.model_stats.entry(model).or_default().add(&v);
    }
    for (month, models) in b.monthly_model_usage {
        let a_models = a.monthly_model_usage.entry(month).or_default();
        for (model, v) in models {
            a_models.entry(model).or_default().add(&v);
        }
    }
    a
}

fn to_projects_dir(dir: PathBuf) -> PathBuf {
    if dir.file_name() == Some(OsStr::new("projects")) {
        dir
    } else {
        dir.join("projects")
    }
}

pub fn resolve_claude_storage_paths(
    cli_dirs: &[PathBuf],
    env_val: Option<&str>,
    config_dirs: &[String],
    home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut raw_entries: Vec<String> = Vec::new();

    for p in cli_dirs {
        let s = p.to_string_lossy().trim().to_string();
        if !s.is_empty() {
            raw_entries.push(s);
        }
    }

    if let Some(env_str) = env_val {
        for part in env_str.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                raw_entries.push(trimmed.to_string());
            }
        }
    }

    for entry in config_dirs {
        let trimmed = entry.trim();
        if !trimmed.is_empty() {
            raw_entries.push(trimmed.to_string());
        }
    }

    if raw_entries.is_empty() {
        if let Some(h) = home {
            let default_dir = h.join(".claude/projects");
            if default_dir.is_dir() {
                return vec![default_dir];
            }
        }
        return Vec::new();
    }

    let mut seen = HashSet::new();
    let mut resolved = Vec::new();

    for raw in raw_entries {
        for expanded in expand_dir_entry(&raw, home) {
            let projects_dir = to_projects_dir(expanded);
            if !projects_dir.is_dir() {
                continue;
            }
            let dedup_key =
                fs::canonicalize(&projects_dir).unwrap_or_else(|_| projects_dir.clone());
            if seen.insert(dedup_key) {
                resolved.push(projects_dir);
            }
        }
    }

    resolved
}

pub fn get_claude_storage_paths() -> Vec<PathBuf> {
    let cli_dirs = get_cli_claude_dirs();
    let env_val = std::env::var("CLAUDE_CONFIG_DIR").ok();
    let cfg = get_config();
    let home = dirs::home_dir();

    resolve_claude_storage_paths(
        &cli_dirs,
        env_val.as_deref(),
        &cfg.claude.dirs,
        home.as_deref(),
    )
}

/// Returns true if a configured Claude directory entry (possibly with tilde or glob)
/// resolves to at least one existing `projects/` directory.
pub fn claude_dir_entry_exists(entry: &str) -> bool {
    let home = dirs::home_dir();
    expand_dir_entry(entry, home.as_deref())
        .into_iter()
        .any(|p| to_projects_dir(p).is_dir())
}

/// Inspect the `content` array of an assistant message and record any file
/// edits performed by Claude Code's built-in tools (`Write`, `Edit`,
/// `MultiEdit`, `NotebookEdit`). The byte count attributed to each edit is the
/// length of the freshly written text, never the file as a whole.
fn extract_file_edits(content: &serde_json::Value, languages: &mut LanguageAnalyzer) {
    let Some(arr) = content.as_array() else {
        return;
    };

    for item in arr {
        if item.get("type").and_then(|t| t.as_str()) != Some("tool_use") {
            continue;
        }
        let Some(name) = item.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        let Some(input) = item.get("input") else {
            continue;
        };

        match name {
            "Write" => {
                if let Some(path) = input.get("file_path").and_then(|p| p.as_str()) {
                    let len = input
                        .get("content")
                        .and_then(|c| c.as_str())
                        .map_or(0, |c| c.len());
                    languages.record_file_edit(path, len);
                }
            }
            "Edit" => {
                if let Some(path) = input.get("file_path").and_then(|p| p.as_str()) {
                    let len = input
                        .get("new_string")
                        .and_then(|c| c.as_str())
                        .map_or(0, |c| c.len());
                    languages.record_file_edit(path, len);
                }
            }
            "MultiEdit" => {
                let Some(path) = input.get("file_path").and_then(|p| p.as_str()) else {
                    continue;
                };
                let Some(edits) = input.get("edits").and_then(|e| e.as_array()) else {
                    continue;
                };
                for edit in edits {
                    let len = edit
                        .get("new_string")
                        .and_then(|c| c.as_str())
                        .map_or(0, |c| c.len());
                    languages.record_file_edit(path, len);
                }
            }
            "NotebookEdit" => {
                if let Some(path) = input.get("notebook_path").and_then(|p| p.as_str()) {
                    let len = input
                        .get("new_source")
                        .and_then(|c| c.as_str())
                        .map_or(0, |c| c.len());
                    languages.record_file_edit(path, len);
                }
            }
            _ => {}
        }
    }
}

pub fn parse_claude_file(file_path: &std::path::Path) -> ClaudeStats {
    parse_claude_file_incremental(file_path, None).1
}

pub fn parse_claude_file_incremental(
    file_path: &std::path::Path,
    prev: Option<(u64, &ClaudeStats)>,
) -> (u64, ClaudeStats) {
    use std::io::Seek;

    let mut file = match fs::File::open(file_path) {
        Ok(f) => f,
        Err(_) => return (0, ClaudeStats::default()),
    };

    let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let (seek_pos, mut local) = match prev {
        Some((prev_len, prev_stats)) if file_len >= prev_len => (prev_len, (*prev_stats).clone()),
        _ => (
            0,
            ClaudeStats {
                sessions_found: 1,
                ..Default::default()
            },
        ),
    };

    if seek_pos > 0 && seek_pos == file_len {
        return (file_len, local);
    }

    if seek_pos > 0 {
        if file.seek(std::io::SeekFrom::Start(seek_pos)).is_err() {
            local = ClaudeStats::default();
            local.sessions_found = 1;
            let _ = file.seek(std::io::SeekFrom::Start(0));
        }
    }

    let reader = BufReader::new(file);
    for line in reader.lines().map_while(Result::ok) {
        let entry = match serde_json::from_str::<ClaudeLogEntry>(&line) {
            Ok(e) => e,
            Err(_) => continue,
        };
        if entry.msg_type.as_deref() != Some("assistant") {
            continue;
        }
        let assistant_msg = match entry.message {
            Some(m) => m,
            None => continue,
        };

        if let Some(content) = &assistant_msg.content {
            extract_file_edits(content, &mut local.languages);
        }

        let usage = match assistant_msg.usage {
            Some(u) => u,
            None => continue,
        };
        let model = assistant_msg.model.unwrap_or_else(|| "unknown".to_string());

        let (date_str, month_str) = match entry.timestamp {
            Some(ts) => match DateTime::parse_from_rfc3339(&ts.replace('Z', "+00:00")) {
                Ok(dt) => (
                    dt.format("%Y-%m-%d").to_string(),
                    dt.format("%Y-%m").to_string(),
                ),
                Err(_) => ("Unknown".to_string(), "Unknown".to_string()),
            },
            None => ("Unknown".to_string(), "Unknown".to_string()),
        };

        let in_tokens = usage.input_tokens.unwrap_or(0);
        let out_tokens = usage.output_tokens.unwrap_or(0);
        let cache_create = usage.cache_creation_input_tokens.unwrap_or(0);
        let cache_read = usage.cache_read_input_tokens.unwrap_or(0);

        if in_tokens + out_tokens + cache_create + cache_read == 0 {
            continue;
        }

        let pricing = get_pricing(&model, 0);
        let turn_cost = (in_tokens as f64 / 1_000_000.0 * pricing.input)
            + (out_tokens as f64 / 1_000_000.0 * pricing.output)
            + (cache_create as f64 / 1_000_000.0 * pricing.cache_write)
            + (cache_read as f64 / 1_000_000.0 * pricing.cache_read);

        let entry = TokenStats {
            in_tokens,
            out_tokens,
            cache_read_tokens: cache_read,
            cache_create_tokens: cache_create,
        };

        local
            .daily_stats
            .entry(date_str.clone())
            .or_default()
            .add(&entry);
        *local.daily_costs.entry(date_str).or_insert(0.0) += turn_cost;

        local
            .monthly_stats
            .entry(month_str.clone())
            .or_default()
            .add(&entry);
        *local.monthly_costs.entry(month_str.clone()).or_insert(0.0) += turn_cost;

        local
            .model_stats
            .entry(model.clone())
            .or_default()
            .add(&entry);
        local
            .monthly_model_usage
            .entry(month_str)
            .or_default()
            .entry(model)
            .or_default()
            .add(&entry);

        local.total_messages += 1;
    }
    (file_len, local)
}

fn collect_claude_files_from_dirs(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut files = Vec::new();
    for target_path in dirs {
        if !target_path.is_dir() {
            continue;
        }
        for entry in WalkDir::new(target_path).into_iter().filter_map(|e| e.ok()) {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "jsonl") {
                let dedup_key = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
                if seen.insert(dedup_key) {
                    files.push(path.to_path_buf());
                }
            }
        }
    }
    files
}

pub fn get_claude_files() -> Vec<PathBuf> {
    let dirs = get_claude_storage_paths();
    collect_claude_files_from_dirs(&dirs)
}

pub fn run_claude_report() -> Option<(ClaudeStats, f64)> {
    let start_time = Instant::now();
    let session_files = get_claude_files();
    if session_files.is_empty() {
        return None;
    }

    let global_stats = session_files
        .par_iter()
        .map(|file_path| parse_claude_file(file_path))
        .reduce(ClaudeStats::default, merge_claude_stats);

    let parsing_time = start_time.elapsed().as_secs_f64();
    if global_stats.total_messages == 0 {
        return None;
    }
    Some((global_stats, parsing_time))
}

pub fn print_claude_report(global_stats: &ClaudeStats, parsing_time: f64, daily_days: usize) {
    println!("\n{}", "=".repeat(105));
    println!(
        "{}📊 CLAUDE CLI USAGE & COST ESTIMATE{}",
        TERM_HEADER, TERM_RESET
    );
    println!("{}", "=".repeat(105));
    println!(
        "{}Sessions Scanned:{} {}",
        TERM_BOLD, TERM_RESET, global_stats.sessions_found
    );
    println!(
        "{}Total Messages:{}   {}",
        TERM_BOLD,
        TERM_RESET,
        format_int_with_commas(global_stats.total_messages as i64)
    );
    println!("{}", "-".repeat(105));

    if !global_stats.model_stats.is_empty() {
        println!(
            "\n{}=== TOKEN USAGE (STACKED) ==={}",
            TERM_HEADER, TERM_RESET
        );
        println!(
            "Legend: {}█ Input{} | {}█ Output{} | {}▒ Cache Read{} | {}░ Cache Create{}",
            TERM_BLUE,
            TERM_RESET,
            TERM_GREEN,
            TERM_RESET,
            TERM_YELLOW,
            TERM_RESET,
            TERM_ORANGE,
            TERM_RESET
        );

        let max_model_len = global_stats
            .model_stats
            .keys()
            .map(|m| m.len())
            .max()
            .unwrap_or(20)
            .min(30);

        println!(
            "\n{}--- Overall Usage by Model ---{}",
            TERM_BOLD, TERM_RESET
        );
        let all_max_tokens = global_stats
            .model_stats
            .values()
            .map(|s| s.total())
            .max()
            .unwrap_or(0);
        let mut sorted_models: Vec<_> = global_stats.model_stats.iter().collect();
        sorted_models.sort_by_key(|b| std::cmp::Reverse(b.1.total()));
        for (model, stats) in sorted_models {
            print_token_bar(
                &format!(
                    "{:<width$}",
                    model.get(..30).unwrap_or(model),
                    width = max_model_len
                ),
                stats,
                all_max_tokens,
                35,
                true,
            );
        }

        println!(
            "\n{}--- Monthly Breakdown by Model ---{}",
            TERM_BOLD, TERM_RESET
        );
        for (month, models) in global_stats.monthly_model_usage.iter().rev() {
            if month == "Unknown" {
                continue;
            }
            println!("\n{}{}{}", TERM_CYAN, month, TERM_RESET);
            let month_max = models.values().map(|s| s.total()).max().unwrap_or(1);
            let mut sorted_m: Vec<_> = models.iter().collect();
            sorted_m.sort_by_key(|b| std::cmp::Reverse(b.1.total()));
            for (model, stats) in sorted_m {
                print_token_bar(
                    &format!(
                        "  {:<width$}",
                        model.get(..30).unwrap_or(model),
                        width = max_model_len
                    ),
                    stats,
                    month_max,
                    35,
                    true,
                );
            }
        }
    }

    println!("\n{}=== FINANCIAL COSTS ==={}", TERM_HEADER, TERM_RESET);

    if !global_stats.monthly_costs.is_empty() {
        println!("\n{}--- Monthly Costs ---{}", TERM_BOLD, TERM_RESET);
        let max_month_cost = global_stats
            .monthly_costs
            .values()
            .copied()
            .fold(0.0_f64, |a, b| a.max(b));
        for (month, cost) in global_stats.monthly_costs.iter().rev() {
            if month == "Unknown" {
                continue;
            }
            print_cost_bar(&format!("{:^12}", month), *cost, max_month_cost, 35);
        }
    }

    if !global_stats.daily_costs.is_empty() {
        println!(
            "\n{}--- Daily Costs (Last {} days) ---{}",
            TERM_BOLD, daily_days, TERM_RESET
        );
        let max_day_cost = global_stats
            .daily_costs
            .values()
            .copied()
            .fold(0.0_f64, |a, b| a.max(b));
        let mut sorted_days: Vec<_> = global_stats.daily_costs.iter().collect();
        sorted_days.sort_by_key(|a| a.0);
        for (day, cost) in sorted_days.into_iter().rev().take(daily_days) {
            if day == "Unknown" {
                continue;
            }
            print_cost_bar(&format!("{:<12}", day), *cost, max_day_cost, 35);
        }
    }

    let total_cost: f64 = global_stats.monthly_costs.values().sum();
    let mut total_tokens = TokenStats::default();
    for s in global_stats.model_stats.values() {
        total_tokens.add(s);
    }

    println!("\n{}", "=".repeat(50));
    println!("{}GRAND TOTALS (CLAUDE CLI){}", TERM_HEADER, TERM_RESET);
    println!("{}", "-".repeat(50));
    println!("{}Tokens:{}", TERM_BOLD, TERM_RESET);
    println!(
        "  {}Input:        {:>12}{}",
        TERM_BLUE,
        format_int_with_commas(total_tokens.in_tokens),
        TERM_RESET
    );
    println!(
        "  {}Output:       {:>12}{}",
        TERM_GREEN,
        format_int_with_commas(total_tokens.out_tokens),
        TERM_RESET
    );
    println!(
        "  {}Cache Read:   {:>12}{}",
        TERM_YELLOW,
        format_int_with_commas(total_tokens.cache_read_tokens),
        TERM_RESET
    );
    println!(
        "  {}Cache Create: {:>12}{}",
        TERM_ORANGE,
        format_int_with_commas(total_tokens.cache_create_tokens),
        TERM_RESET
    );
    println!(
        "  {}Total:        {:>12}{}",
        TERM_BOLD,
        format_int_with_commas(total_tokens.total()),
        TERM_RESET
    );
    println!("{}", "-".repeat(50));
    println!("{}Cost:{}", TERM_BOLD, TERM_RESET);
    println!(
        "  {}${}{}",
        TERM_RED,
        format_float_with_commas(total_cost),
        TERM_RESET
    );
    println!("{}", "-".repeat(50));
    println!("{}Performance:{}", TERM_BOLD, TERM_RESET);
    println!("  Sessions Parsed: {}", global_stats.sessions_found);
    println!("  Parse Time:      {:.2} seconds", parsing_time);
    println!("{}", "=".repeat(50));

    if !global_stats.languages.stats.is_empty() {
        println!("\n{}=== LANGUAGES ==={}", TERM_HEADER, TERM_RESET);
        let mut sorted_langs: Vec<_> = global_stats.languages.stats.iter().collect();
        sorted_langs.sort_by_key(|b| std::cmp::Reverse(b.1.bytes));
        for (lang, stat) in sorted_langs {
            println!(
                "  {:<14} {:>5} occurrences ({:>8} bytes)",
                lang, stat.occurrences, stat.bytes
            );
        }
        println!("{}", "=".repeat(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::languages::LanguageAnalyzer;
    use crate::pricing::get_claude_pricing;
    use serde_json::json;

    #[test]
    fn test_claude_pricing() {
        let pricing = get_claude_pricing("claude-sonnet-4-6-20251001");
        assert_eq!(pricing.input, 3.00);
        assert_eq!(pricing.output, 15.00);
        assert_eq!(pricing.cache_write, 3.75);
        assert_eq!(pricing.cache_read, 0.30);

        let pricing = get_claude_pricing("claude-opus-4-7");
        assert_eq!(pricing.input, 5.00);
        assert_eq!(pricing.output, 25.00);

        let pricing = get_claude_pricing("claude-opus-5");
        assert_eq!(pricing.input, 5.00);
        assert_eq!(pricing.output, 25.00);
        assert_eq!(pricing.cache_write, 6.25);
        assert_eq!(pricing.cache_read, 0.50);

        let pricing = get_claude_pricing("claude-fable-5.1");
        assert_eq!(pricing.input, 10.00);
        assert_eq!(pricing.output, 50.00);
        assert_eq!(pricing.cache_write, 12.50);
        assert_eq!(pricing.cache_read, 0.25);

        let pricing = get_claude_pricing("claude-opus-5.5");
        assert_eq!(pricing.input, 4.00);
        assert_eq!(pricing.output, 20.00);
        assert_eq!(pricing.cache_write, 5.00);
        assert_eq!(pricing.cache_read, 0.20);

        let pricing = get_claude_pricing("claude-sonnet-5.5");
        assert_eq!(pricing.input, 2.00);
        assert_eq!(pricing.output, 10.00);
        assert_eq!(pricing.cache_write, 2.50);
        assert_eq!(pricing.cache_read, 0.10);

        let pricing = get_claude_pricing("claude-haiku-5.5");
        assert_eq!(pricing.input, 0.10);
        assert_eq!(pricing.output, 0.50);
        assert_eq!(pricing.cache_write, 0.125);
        assert_eq!(pricing.cache_read, 0.01);

        let pricing = get_claude_pricing("claude-mythos-5");
        assert_eq!(pricing.input, 10.00);
        assert_eq!(pricing.output, 50.00);
        assert_eq!(pricing.cache_write, 12.50);
        assert_eq!(pricing.cache_read, 0.25);

        let pricing = get_claude_pricing("claude-haiku-4-5-20251001");
        assert_eq!(pricing.input, 1.00);
        assert_eq!(pricing.output, 5.00);

        // fallback
        let pricing = get_claude_pricing("some-unknown-model");
        assert_eq!(pricing.input, 3.00);
    }

    fn run_extract(content: serde_json::Value) -> LanguageAnalyzer {
        let mut analyzer = LanguageAnalyzer::new();
        extract_file_edits(&content, &mut analyzer);
        analyzer
    }

    #[test]
    fn extract_write_tool_records_content_length() {
        let content = json!([
            {
                "type": "tool_use",
                "name": "Write",
                "input": {
                    "file_path": "src/lib.rs",
                    "content": "fn hello() {}\n"
                }
            }
        ]);
        let analyzer = run_extract(content);
        let rust = analyzer.stats.get("Rust").expect("rust recorded");
        assert_eq!(rust.occurrences, 1);
        assert_eq!(rust.bytes, "fn hello() {}\n".len());
    }

    #[test]
    fn extract_edit_tool_uses_new_string_for_bytes() {
        let new_string = "replacement";
        let content = json!([
            {
                "type": "tool_use",
                "name": "Edit",
                "input": {
                    "file_path": "scripts/run.sh",
                    "old_string": "echo old",
                    "new_string": new_string,
                    "replace_all": false
                }
            }
        ]);
        let analyzer = run_extract(content);
        let shell = analyzer.stats.get("Shell").expect("shell recorded");
        assert_eq!(shell.occurrences, 1);
        assert_eq!(shell.bytes, new_string.len());
    }

    #[test]
    fn extract_multi_edit_records_each_edit() {
        let content = json!([
            {
                "type": "tool_use",
                "name": "MultiEdit",
                "input": {
                    "file_path": "src/app.py",
                    "edits": [
                        {"old_string": "a", "new_string": "xx"},
                        {"old_string": "b", "new_string": "yyyy"},
                        {"old_string": "c", "new_string": ""}
                    ]
                }
            }
        ]);
        let analyzer = run_extract(content);
        let py = analyzer.stats.get("Python").expect("python recorded");
        assert_eq!(py.occurrences, 3);
        assert_eq!(py.bytes, 2 + 4);
    }

    #[test]
    fn extract_notebook_edit_uses_new_source() {
        let content = json!([
            {
                "type": "tool_use",
                "name": "NotebookEdit",
                "input": {
                    "notebook_path": "analysis.ipynb",
                    "new_source": "print('hi')"
                }
            }
        ]);
        let analyzer = run_extract(content);
        // .ipynb is not in the extension map → ignored (unknown language)
        assert!(analyzer.stats.is_empty());
    }

    #[test]
    fn extract_skips_non_tool_use_items() {
        let content = json!([
            {"type": "text", "text": "some assistant prose"},
            {
                "type": "tool_use",
                "name": "Bash",
                "input": {"command": "ls"}
            },
            {
                "type": "tool_use",
                "name": "Read",
                "input": {"file_path": "src/main.rs"}
            }
        ]);
        let analyzer = run_extract(content);
        assert!(
            analyzer.stats.is_empty(),
            "Read/Bash/text should not record file edits"
        );
    }

    #[test]
    fn extract_handles_missing_fields() {
        // Tool calls in flight (no file_path / no content yet) must not panic
        // and must not record bogus edits.
        let content = json!([
            {"type": "tool_use", "name": "Write", "input": {}},
            {"type": "tool_use", "name": "Edit", "input": {"file_path": "x.rs"}},
            {"type": "tool_use", "name": "MultiEdit", "input": {"file_path": "x.rs"}},
            {"type": "tool_use", "name": "Write", "input": {"file_path": "x.rs"}}
        ]);
        let analyzer = run_extract(content);
        // The last Write has a path but no content → record as 0 bytes occurrence.
        // Edit with no new_string → record as 0 bytes occurrence.
        let rust = analyzer.stats.get("Rust").expect("rust recorded");
        assert_eq!(rust.occurrences, 2);
        assert_eq!(rust.bytes, 0);
    }

    #[test]
    fn extract_handles_non_array_content() {
        // Some assistant messages carry content as a plain string. Should not
        // panic and should record nothing.
        let analyzer = run_extract(json!("just a string"));
        assert!(analyzer.stats.is_empty());

        let analyzer = run_extract(json!(null));
        assert!(analyzer.stats.is_empty());
    }

    #[test]
    fn extract_handles_multiple_languages_in_one_message() {
        let content = json!([
            {"type": "tool_use", "name": "Write", "input": {"file_path": "a.py", "content": "x"}},
            {"type": "tool_use", "name": "Edit", "input": {"file_path": "b.ts", "new_string": "yy"}},
            {"type": "tool_use", "name": "Write", "input": {"file_path": "Dockerfile", "content": "FROM scratch"}}
        ]);
        let analyzer = run_extract(content);
        assert_eq!(analyzer.stats.get("Python").unwrap().occurrences, 1);
        assert_eq!(analyzer.stats.get("TypeScript").unwrap().occurrences, 1);
        assert_eq!(analyzer.stats.get("Dockerfile").unwrap().occurrences, 1);
    }

    #[test]
    fn parse_claude_file_end_to_end() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("session.jsonl");
        let mut f = std::fs::File::create(&path).expect("create");

        // assistant message with a Write tool call and a usage block
        let line1 = json!({
            "type": "assistant",
            "timestamp": "2026-05-19T10:00:00Z",
            "message": {
                "model": "claude-sonnet-4-6-20251001",
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 50,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": 10
                },
                "content": [
                    {"type": "tool_use", "name": "Write", "input": {
                        "file_path": "src/main.rs",
                        "content": "fn main() {}\n"
                    }}
                ]
            }
        });
        // user message — must be skipped
        let line2 = json!({"type": "user", "message": {"content": "hi"}});
        // malformed line — must be skipped without panicking
        let line3 = "{not json";
        // assistant with usage but no tool calls — should still record tokens
        let line4 = json!({
            "type": "assistant",
            "timestamp": "2026-05-19T11:00:00Z",
            "message": {
                "model": "claude-sonnet-4-6-20251001",
                "usage": {"input_tokens": 5, "output_tokens": 5},
                "content": [{"type": "text", "text": "ok"}]
            }
        });

        for line in [
            line1.to_string(),
            line2.to_string(),
            line3.to_string(),
            line4.to_string(),
        ] {
            writeln!(f, "{}", line).unwrap();
        }
        drop(f);

        let stats = parse_claude_file(&path);
        assert_eq!(stats.sessions_found, 1);
        assert_eq!(stats.total_messages, 2);

        let rust = stats.languages.stats.get("Rust").expect("rust recorded");
        assert_eq!(rust.occurrences, 1);
        assert_eq!(rust.bytes, "fn main() {}\n".len());

        // Tokens & costs were aggregated under the right day/month buckets.
        assert!(stats.daily_stats.contains_key("2026-05-19"));
        assert!(stats.monthly_stats.contains_key("2026-05"));
        let day = stats.daily_stats.get("2026-05-19").unwrap();
        assert_eq!(day.in_tokens, 105);
        assert_eq!(day.out_tokens, 55);
    }

    #[test]
    fn parse_claude_file_incremental_append_and_truncate() {
        use std::io::Write;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("session.jsonl");

        let line1 = json!({
            "type": "assistant",
            "timestamp": "2026-05-19T10:00:00Z",
            "message": {
                "model": "claude-sonnet-4-6-20251001",
                "usage": {"input_tokens": 100, "output_tokens": 50},
                "content": [{"type": "tool_use", "name": "Write", "input": {"file_path": "a.rs", "content": "12345"}}]
            }
        }).to_string();

        let line2 = json!({
            "type": "assistant",
            "timestamp": "2026-05-19T10:05:00Z",
            "message": {
                "model": "claude-sonnet-4-6-20251001",
                "usage": {"input_tokens": 200, "output_tokens": 80},
                "content": [{"type": "tool_use", "name": "Write", "input": {"file_path": "b.py", "content": "123"}}]
            }
        }).to_string();

        // 1. Initial write of line 1
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "{}", line1).unwrap();
        drop(f);

        let (len1, stats1) = parse_claude_file_incremental(&path, None);
        assert_eq!(stats1.total_messages, 1);
        let day1 = stats1.daily_stats.get("2026-05-19").unwrap();
        assert_eq!(day1.in_tokens, 100);

        // 2. Append line 2
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        writeln!(f, "{}", line2).unwrap();
        drop(f);

        let (len2, stats2) = parse_claude_file_incremental(&path, Some((len1, &stats1)));
        assert!(len2 > len1);
        assert_eq!(stats2.total_messages, 2);
        let day2 = stats2.daily_stats.get("2026-05-19").unwrap();
        assert_eq!(day2.in_tokens, 300);
        assert_eq!(day2.out_tokens, 130);
        assert!(stats2.languages.stats.contains_key("Rust"));
        assert!(stats2.languages.stats.contains_key("Python"));

        // Must match a cold parse
        let full_stats = parse_claude_file(&path);
        assert_eq!(full_stats.total_messages, stats2.total_messages);
        assert_eq!(
            full_stats.daily_stats.get("2026-05-19").unwrap().in_tokens,
            300
        );

        // 3. Truncate file and ensure it resets safely
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "{}", line2).unwrap();
        drop(f);

        let (len3, stats3) = parse_claude_file_incremental(&path, Some((len2, &stats2)));
        assert_eq!(stats3.total_messages, 1);
        assert_eq!(stats3.daily_stats.get("2026-05-19").unwrap().in_tokens, 200);
        assert_eq!(len3, std::fs::metadata(&path).unwrap().len());
    }

    #[test]
    fn resolve_claude_storage_paths_fallback_default() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let default_projects = home.join(".claude/projects");
        fs::create_dir_all(&default_projects).unwrap();

        let paths = resolve_claude_storage_paths(&[], None, &[], Some(home));
        assert_eq!(paths, vec![default_projects]);
    }

    #[test]
    fn resolve_claude_storage_paths_merges_dedups_and_skips_missing() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let work = home.join(".claude-work");
        let personal = home.join(".claude-personal");
        let extra = home.join("custom-claude");
        fs::create_dir_all(work.join("projects")).unwrap();
        fs::create_dir_all(personal.join("projects")).unwrap();
        fs::create_dir_all(extra.join("projects")).unwrap();

        // CLI includes extra and a missing dir; env includes comma-separated work + personal + duplicate extra/projects;
        // config includes a glob matching ~/.claude-* (which duplicates work & personal).
        let cli_dirs = vec![extra.clone(), home.join("does-not-exist")];
        let env_str = format!(
            " {} , {}, {} , ",
            work.display(),
            personal.display(),
            extra.join("projects").display()
        );
        let config_dirs = vec!["~/.claude-*".to_string(), "~/.missing-dir".to_string()];

        let paths =
            resolve_claude_storage_paths(&cli_dirs, Some(&env_str), &config_dirs, Some(home));
        assert_eq!(paths.len(), 3);
        assert_eq!(paths[0], extra.join("projects"));
        assert_eq!(paths[1], work.join("projects"));
        assert_eq!(paths[2], personal.join("projects"));
    }

    #[test]
    fn collect_claude_files_from_multiple_dirs_deduplicates() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = dir.path().join("prof1/projects/projA");
        let p2 = dir.path().join("prof2/projects/projB");
        fs::create_dir_all(&p1).unwrap();
        fs::create_dir_all(&p2).unwrap();

        let f1 = p1.join("s1.jsonl");
        let f2 = p2.join("s2.jsonl");
        fs::write(&f1, "{}\n").unwrap();
        fs::write(&f2, "{}\n").unwrap();

        // Pass p1 twice to ensure canonical deduplication prevents double-counting
        let files = collect_claude_files_from_dirs(&[
            dir.path().join("prof1/projects"),
            dir.path().join("prof2/projects"),
            dir.path().join("prof1/projects"),
        ]);
        assert_eq!(files.len(), 2);
    }
}
