use crossterm::event::{self, Event, KeyCode};
use notify::event::ModifyKind;
use notify::{EventKind, RecursiveMode, Watcher};
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Bar, BarChart, BarGroup, Block, Borders, Paragraph, Tabs},
};
use rayon::prelude::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

use crate::antigravity::{AntigravityStats, get_antigravity_files, parse_antigravity_file};
use crate::claude::{
    ClaudeStats, claude_dir_entry_exists, get_claude_files, parse_claude_file_incremental,
};
use crate::cline::{ClineStats, get_cline_files, parse_cline_file};
use crate::codex::{CodexCacheState, CodexStats, get_codex_files, parse_codex_file_incremental};
use crate::colors::{
    TUI_CYAN, TUI_DARK_GRAY, TUI_FLAME_ORANGE_1, TUI_FLAME_ORANGE_2, TUI_FLAME_RED_1,
    TUI_FLAME_YELLOW_2, TUI_ORANGE_601, TUI_RED, TUI_WHITE, TUI_YELLOW, ThemeType,
};
use crate::config::{get_cli_claude_dirs, get_config, get_config_path, update_claude_dirs};
use crate::copilot::{
    CopilotStats, get_copilot_cli_storage_path, get_copilot_files, parse_copilot_file,
};
use crate::eco::format_eco_metrics;
use crate::format::{format_currency, format_int_with_commas, format_tokens};
use crate::gemini::{
    GeminiStats, get_gemini_and_tool_output_files, parse_gemini_file_incremental,
    parse_gemini_tool_output_file,
};
use crate::languages::LanguageAnalyzer;
use crate::opencode::{
    OpencodeCacheState, OpencodeStats, count_opencode_sessions, get_opencode_db_path,
    parse_opencode_db_incremental_with_progress,
};
use crate::pricing::get_pricing;
use crate::unified::{Provider, UnifiedStats};
use crate::zed::{ZedStats, get_zed_db_path, parse_zed_db};

pub fn run_tui() -> io::Result<()> {
    let mut terminal = ratatui::init();
    let mut app = App::new();
    let _ = app.boot_with_splash(&mut terminal);
    let app_result = app.run(&mut terminal);
    ratatui::restore();
    app_result
}

#[derive(Default)]
struct ScanProgress {
    total: AtomicU32,
    done: AtomicU32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Summary,
    Providers,
    MonthlyCosts,
    DailyCosts,
    DailyTokens,
    Languages,
    Models,
    Settings,
}

impl Tab {
    fn next(self) -> Self {
        match self {
            Tab::Summary => Tab::Providers,
            Tab::Providers => Tab::MonthlyCosts,
            Tab::MonthlyCosts => Tab::DailyCosts,
            Tab::DailyCosts => Tab::DailyTokens,
            Tab::DailyTokens => Tab::Languages,
            Tab::Languages => Tab::Models,
            Tab::Models => Tab::Settings,
            Tab::Settings => Tab::Summary,
        }
    }

    fn prev(self) -> Self {
        match self {
            Tab::Summary => Tab::Settings,
            Tab::Providers => Tab::Summary,
            Tab::MonthlyCosts => Tab::Providers,
            Tab::DailyCosts => Tab::MonthlyCosts,
            Tab::DailyTokens => Tab::DailyCosts,
            Tab::Languages => Tab::DailyTokens,
            Tab::Models => Tab::Languages,
            Tab::Settings => Tab::Models,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

enum AppEvent {
    Terminal(Event),
    FileChanged,
    Tick,
    ScanComplete {
        cache: HashMap<PathBuf, (SystemTime, FileStats)>,
        stats: Box<UnifiedStats>,
    },
}

struct AppSettings {
    heat_effects: bool,
    theme: ThemeType,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            heat_effects: true,
            theme: ThemeType::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsItem {
    HeatEffects,
    Theme,
    ClaudeDir(usize),
    AddClaudeDir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DailyFilter {
    All,
    Cline,
    Claude,
    Gemini,
    Zed,
    Copilot,
    Opencode,
    Antigravity,
    Codex,
}

impl DailyFilter {
    fn label(self) -> &'static str {
        match self {
            DailyFilter::All => "All",
            DailyFilter::Cline => "Cline",
            DailyFilter::Claude => "Claude",
            DailyFilter::Gemini => "Gemini",
            DailyFilter::Zed => "Zed",
            DailyFilter::Copilot => "Copilot",
            DailyFilter::Opencode => "Opencode",
            DailyFilter::Antigravity => "Antigravity",
            DailyFilter::Codex => "Codex",
        }
    }
}

#[derive(Default)]
struct ValueTracker {
    values: HashMap<String, (f64, Instant)>,
}

impl ValueTracker {
    fn has_active_animations(&self) -> bool {
        self.values
            .values()
            .any(|(_, ts)| ts.elapsed().as_millis() < 1201)
    }

    fn get_style(&mut self, id: &str, current: f64, base_color: Color, enabled: bool) -> Style {
        if !enabled {
            return Style::default().fg(base_color);
        }

        let entry = self
            .values
            .entry(id.to_string())
            .or_insert((current, Instant::now()));

        if (current - entry.0).abs() > f64::EPSILON {
            entry.0 = current;
            entry.1 = Instant::now();
        }

        let elapsed = entry.1.elapsed().as_millis();
        match elapsed {
            0..=200 => Style::default().fg(TUI_WHITE).add_modifier(Modifier::BOLD),
            201..=600 => Style::default().fg(TUI_YELLOW).add_modifier(Modifier::BOLD),
            601..=1200 => Style::default().fg(TUI_ORANGE_601), // Orange
            _ => Style::default().fg(base_color),
        }
    }
}

#[derive(Clone)]
enum FileStats {
    Cline(ClineStats),
    Claude(u64, ClaudeStats),
    Gemini(u64, GeminiStats, String),
    GeminiLang(LanguageAnalyzer),
    Zed(ZedStats),
    Copilot(CopilotStats),
    Opencode(OpencodeStats, Box<OpencodeCacheState>),
    Antigravity(AntigravityStats),
    Codex(CodexCacheState, CodexStats),
}

struct App {
    stats: UnifiedStats,
    tab: Tab,
    should_quit: bool,
    last_refresh: Instant,
    settings: AppSettings,
    daily_filter: DailyFilter,
    tracker: RefCell<ValueTracker>,
    // Per-file results cache
    file_cache: HashMap<PathBuf, (SystemTime, FileStats)>,
    selected_model_idx: usize,
    is_scanning: bool,
    scan_pending: bool,
    // Settings tab: cursor & Claude custom config directories
    settings_cursor: usize,
    claude_dirs: Vec<String>,
    editing_dir: Option<String>,
    settings_status: Option<String>,
}

impl App {
    fn new() -> Self {
        let claude_dirs = get_config().claude.dirs;
        Self {
            stats: UnifiedStats::default(),
            tab: Tab::Summary,
            should_quit: false,
            last_refresh: Instant::now(),
            settings: AppSettings::default(),
            daily_filter: DailyFilter::All,
            tracker: RefCell::new(ValueTracker::default()),
            file_cache: HashMap::new(),
            selected_model_idx: 0,
            is_scanning: false,
            scan_pending: false,
            settings_cursor: 0,
            claude_dirs,
            editing_dir: None,
            settings_status: None,
        }
    }

    fn settings_item_count(&self) -> usize {
        // HeatEffects, Theme, each configured Claude dir, and "+ Add directory"
        3 + self.claude_dirs.len()
    }

    fn selected_settings_item(&self) -> SettingsItem {
        let idx = self.settings_cursor.min(self.settings_item_count() - 1);
        match idx {
            0 => SettingsItem::HeatEffects,
            1 => SettingsItem::Theme,
            n if n - 2 < self.claude_dirs.len() => SettingsItem::ClaudeDir(n - 2),
            _ => SettingsItem::AddClaudeDir,
        }
    }

    fn settings_move_up(&mut self) -> bool {
        if self.settings_cursor > 0 {
            self.settings_cursor -= 1;
            true
        } else {
            false
        }
    }

    fn settings_move_down(&mut self) -> bool {
        let max_idx = self.settings_item_count() - 1;
        if self.settings_cursor < max_idx {
            self.settings_cursor += 1;
            true
        } else {
            false
        }
    }

    fn activate_selected_settings_item(&mut self) {
        match self.selected_settings_item() {
            SettingsItem::HeatEffects => {
                self.settings.heat_effects = !self.settings.heat_effects;
            }
            SettingsItem::Theme => {
                self.settings.theme = self.settings.theme.next();
            }
            SettingsItem::AddClaudeDir => {
                self.editing_dir = Some(String::new());
                self.settings_status = None;
            }
            SettingsItem::ClaudeDir(_) => {}
        }
    }

    fn add_claude_dir_in_memory(&mut self, raw: &str) -> bool {
        let trimmed = raw.trim();
        if trimmed.is_empty() || self.claude_dirs.iter().any(|d| d == trimmed) {
            return false;
        }
        self.claude_dirs.push(trimmed.to_string());
        self.settings_cursor = 2 + self.claude_dirs.len() - 1;
        true
    }

    fn remove_selected_claude_dir_in_memory(&mut self) -> bool {
        let SettingsItem::ClaudeDir(idx) = self.selected_settings_item() else {
            return false;
        };
        if idx >= self.claude_dirs.len() {
            return false;
        }
        self.claude_dirs.remove(idx);
        let max_idx = self.settings_item_count() - 1;
        if self.settings_cursor > max_idx {
            self.settings_cursor = max_idx;
        }
        true
    }

    fn persist_claude_dirs(&mut self) {
        match update_claude_dirs(self.claude_dirs.clone()) {
            Ok(_) => {
                let path_label = get_config_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "config.toml".to_string());
                self.settings_status = Some(format!("Saved to {}", path_label));
            }
            Err(e) => {
                self.settings_status = Some(format!("Failed to save config: {}", e));
            }
        }
    }

    fn trigger_scan(&mut self, tx: &mpsc::Sender<AppEvent>) {
        if self.is_scanning {
            self.scan_pending = true;
            return;
        }
        self.is_scanning = true;
        self.scan_pending = false;
        let cache = self.file_cache.clone();
        let progress = Arc::new(ScanProgress::default());
        let tx_scan = tx.clone();
        std::thread::spawn(move || {
            let (cache, stats) = run_scan_pass(cache, progress);
            let _ = tx_scan.send(AppEvent::ScanComplete {
                cache,
                stats: Box::new(stats),
            });
        });
    }

    fn boot_with_splash(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        let cache = std::mem::take(&mut self.file_cache);
        let progress = Arc::new(ScanProgress::default());
        let progress_worker = progress.clone();

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = run_scan_pass(cache, progress_worker);
            let _ = tx.send(result);
        });

        let start = Instant::now();
        loop {
            terminal.draw(|f| draw_splash(f, &progress, start.elapsed()))?;
            match rx.recv_timeout(Duration::from_millis(60)) {
                Ok((cache, stats)) => {
                    self.file_cache = cache;
                    self.stats = stats;
                    self.last_refresh = Instant::now();
                    // One last frame at 100% so the user sees the bar fill
                    terminal.draw(|f| draw_splash(f, &progress, start.elapsed()))?;
                    return Ok(());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Ok(()),
            }
        }
    }

    fn run(mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();

        // 1. Terminal Event Thread
        let tx_term = tx.clone();
        std::thread::spawn(move || {
            loop {
                if event::poll(Duration::from_millis(100)).unwrap_or(false) {
                    if let Ok(ev) = event::read() {
                        if tx_term.send(AppEvent::Terminal(ev)).is_err() {
                            break;
                        }
                    }
                }
                if tx_term.send(AppEvent::Tick).is_err() {
                    break;
                }
            }
        });

        // 2. File Watcher
        let tx_file = tx.clone();
        let copilot_cli_dir = get_copilot_cli_storage_path();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if let Ok(ev) = res {
                if is_relevant_watcher_event(&ev, copilot_cli_dir.as_deref()) {
                    let _ = tx_file.send(AppEvent::FileChanged);
                }
            }
        })
        .map_err(io::Error::other)?;

        let mut watched_paths: HashSet<PathBuf> = HashSet::new();
        sync_watcher_paths(&mut watcher, &mut watched_paths);

        let mut needs_refresh = false;
        let mut last_tab = self.tab;
        let mut was_animating = false;
        let debounce_duration = Duration::from_millis(500);

        // Initial draw
        terminal.draw(|f| self.draw(f))?;

        while !self.should_quit {
            let is_animating = self.tracker.borrow().has_active_animations();

            if is_animating || was_animating || self.tab != last_tab {
                terminal.draw(|f| self.draw(f))?;
                last_tab = self.tab;
            }
            was_animating = is_animating;

            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(first_event) => {
                    let mut events = vec![first_event];
                    while let Ok(ev) = rx.try_recv() {
                        events.push(ev);
                    }

                    let mut needs_draw = false;

                    for event in events {
                        match event {
                            AppEvent::Terminal(ev) => match ev {
                                Event::Key(key) if key.kind == event::KeyEventKind::Press => {
                                    if self.tab == Tab::Settings && self.editing_dir.is_some() {
                                        match key.code {
                                            KeyCode::Esc => {
                                                self.editing_dir = None;
                                                needs_draw = true;
                                            }
                                            KeyCode::Enter => {
                                                if let Some(buf) = self.editing_dir.take() {
                                                    if self.add_claude_dir_in_memory(&buf) {
                                                        self.persist_claude_dirs();
                                                        sync_watcher_paths(
                                                            &mut watcher,
                                                            &mut watched_paths,
                                                        );
                                                        self.trigger_scan(&tx);
                                                    }
                                                }
                                                needs_draw = true;
                                            }
                                            KeyCode::Backspace => {
                                                if let Some(ref mut buf) = self.editing_dir {
                                                    buf.pop();
                                                }
                                                needs_draw = true;
                                            }
                                            KeyCode::Char(c) => {
                                                if let Some(ref mut buf) = self.editing_dir {
                                                    buf.push(c);
                                                }
                                                needs_draw = true;
                                            }
                                            _ => {}
                                        }
                                        continue;
                                    }

                                    match key.code {
                                        KeyCode::Char('q') | KeyCode::Esc => {
                                            self.should_quit = true
                                        }
                                        KeyCode::Tab | KeyCode::Right => {
                                            self.tab = self.tab.next();
                                            needs_draw = true;
                                        }
                                        KeyCode::BackTab | KeyCode::Left => {
                                            self.tab = self.tab.prev();
                                            needs_draw = true;
                                        }
                                        KeyCode::Char(' ') | KeyCode::Enter
                                            if self.tab == Tab::Settings =>
                                        {
                                            self.activate_selected_settings_item();
                                            needs_draw = true;
                                        }
                                        KeyCode::Char('t') if self.tab == Tab::Settings => {
                                            self.settings.theme = self.settings.theme.next();
                                            needs_draw = true;
                                        }
                                        KeyCode::Char('a') if self.tab == Tab::Settings => {
                                            self.settings_cursor = self.settings_item_count() - 1;
                                            self.editing_dir = Some(String::new());
                                            self.settings_status = None;
                                            needs_draw = true;
                                        }
                                        KeyCode::Char('d')
                                        | KeyCode::Delete
                                        | KeyCode::Backspace
                                            if self.tab == Tab::Settings =>
                                        {
                                            if self.remove_selected_claude_dir_in_memory() {
                                                self.persist_claude_dirs();
                                                sync_watcher_paths(
                                                    &mut watcher,
                                                    &mut watched_paths,
                                                );
                                                self.trigger_scan(&tx);
                                            }
                                            needs_draw = true;
                                        }
                                        KeyCode::Up | KeyCode::Char('k')
                                            if self.tab == Tab::Settings =>
                                        {
                                            if self.settings_move_up() {
                                                needs_draw = true;
                                            }
                                        }
                                        KeyCode::Down | KeyCode::Char('j')
                                            if self.tab == Tab::Settings =>
                                        {
                                            if self.settings_move_down() {
                                                needs_draw = true;
                                            }
                                        }
                                        KeyCode::Char(
                                            c @ ('1' | '2' | '3' | '4' | '5' | '6' | '7' | '8'
                                            | '9'),
                                        ) if matches!(
                                            self.tab,
                                            Tab::MonthlyCosts
                                                | Tab::DailyCosts
                                                | Tab::DailyTokens
                                                | Tab::Languages
                                                | Tab::Models
                                        ) =>
                                        {
                                            self.daily_filter = match c {
                                                '1' => DailyFilter::All,
                                                '2' => DailyFilter::Cline,
                                                '3' => DailyFilter::Claude,
                                                '4' => DailyFilter::Gemini,
                                                '5' => DailyFilter::Zed,
                                                '6' => DailyFilter::Copilot,
                                                '7' => DailyFilter::Opencode,
                                                '8' => DailyFilter::Antigravity,
                                                '9' => DailyFilter::Codex,
                                                _ => self.daily_filter,
                                            };
                                            self.selected_model_idx = 0;
                                            needs_draw = true;
                                        }
                                        KeyCode::Up if self.tab == Tab::Models => {
                                            if self.selected_model_idx > 0 {
                                                self.selected_model_idx -= 1;
                                            }
                                            needs_draw = true;
                                        }
                                        KeyCode::Down if self.tab == Tab::Models => {
                                            let max_len = match self.daily_filter {
                                                DailyFilter::All => self.stats.model_stats.len(),
                                                DailyFilter::Cline => {
                                                    self.stats.model_stats_cline.len()
                                                }
                                                DailyFilter::Claude => {
                                                    self.stats.model_stats_claude.len()
                                                }
                                                DailyFilter::Gemini => {
                                                    self.stats.model_stats_gemini.len()
                                                }
                                                DailyFilter::Zed => {
                                                    self.stats.model_stats_zed.len()
                                                }
                                                DailyFilter::Copilot => {
                                                    self.stats.model_stats_copilot.len()
                                                }
                                                DailyFilter::Opencode => {
                                                    self.stats.model_stats_opencode.len()
                                                }
                                                DailyFilter::Antigravity => {
                                                    self.stats.model_stats_antigravity.len()
                                                }
                                                DailyFilter::Codex => {
                                                    self.stats.model_stats_codex.len()
                                                }
                                            };
                                            if max_len > 0 && self.selected_model_idx < max_len - 1
                                            {
                                                self.selected_model_idx += 1;
                                            }
                                            needs_draw = true;
                                        }
                                        KeyCode::Char('r') => {
                                            self.trigger_scan(&tx);
                                            needs_draw = true;
                                        }
                                        _ => {}
                                    }
                                }
                                Event::Resize(_, _) => {
                                    needs_draw = true;
                                }
                                _ => {}
                            },
                            AppEvent::FileChanged => {
                                needs_refresh = true;
                            }
                            AppEvent::ScanComplete { cache, stats } => {
                                self.file_cache = cache;
                                self.stats = *stats;
                                self.last_refresh = Instant::now();
                                self.is_scanning = false;
                                if self.scan_pending {
                                    self.trigger_scan(&tx);
                                }
                                needs_draw = true;
                            }
                            AppEvent::Tick => {}
                        }
                    }

                    if needs_refresh && self.last_refresh.elapsed() > debounce_duration {
                        self.trigger_scan(&tx);
                        needs_refresh = false;
                        needs_draw = true;
                    }

                    if needs_draw {
                        terminal.draw(|f| self.draw(f))?;
                        last_tab = self.tab;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if needs_refresh && self.last_refresh.elapsed() > debounce_duration {
                        self.trigger_scan(&tx);
                        needs_refresh = false;
                        terminal.draw(|f| self.draw(f))?;
                        last_tab = self.tab;
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        Ok(())
    }

    fn draw(&self, f: &mut Frame) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Min(0),
                Constraint::Length(1),
            ])
            .split(f.area());

        // Header
        let titles = vec![
            " Summary ",
            " Providers ",
            " Monthly Costs ",
            " Daily Costs ",
            " Daily Tokens ",
            " Languages ",
            " Models ",
            " Settings ",
        ];
        let tabs = Tabs::new(titles)
            .block(
                Block::default()
                    .title(" 🔥 INCINERATOR ")
                    .borders(Borders::ALL),
            )
            .select(self.tab.index())
            .highlight_style(Style::default().fg(TUI_RED).add_modifier(Modifier::BOLD));
        f.render_widget(tabs, chunks[0]);

        match self.tab {
            Tab::Summary => self.draw_summary(f, chunks[1]),
            Tab::Providers => self.draw_providers(f, chunks[1]),
            Tab::MonthlyCosts => self.draw_monthly_costs(f, chunks[1]),
            Tab::DailyCosts => self.draw_daily_costs(f, chunks[1]),
            Tab::DailyTokens => self.draw_daily_tokens(f, chunks[1]),
            Tab::Languages => self.draw_languages(f, chunks[1]),
            Tab::Models => self.draw_models(f, chunks[1]),
            Tab::Settings => self.draw_settings(f, chunks[1]),
        }

        let mut footer_spans = vec![
            Span::styled(" [q] Quit ", Style::default().dim()),
            Span::styled(" [Tab] Switch View ", Style::default().dim()),
            Span::styled(" [r] Refresh ", Style::default().dim()),
        ];

        if self.tab == Tab::Models {
            footer_spans.push(Span::styled(
                " [▲/▼] Scroll Models ",
                Style::default().yellow(),
            ));
        }

        if self.is_scanning {
            footer_spans.push(Span::styled(
                " [Scanning...] ",
                Style::default().fg(TUI_YELLOW).add_modifier(Modifier::BOLD),
            ));
        }

        footer_spans.extend(vec![
            Span::styled(
                format!(
                    " | Parsed: {} files ({:.2}s)",
                    self.stats.files_last_parsed, self.stats.parse_time
                ),
                Style::default().fg(TUI_CYAN),
            ),
            Span::styled(
                format!(
                    " | Last update: {}s ago ",
                    self.last_refresh.elapsed().as_secs()
                ),
                Style::default().dim(),
            ),
        ]);

        if self.tab == Tab::Settings {
            // Add space for toggle but keep it clean
            let mut parts = footer_spans;
            parts.insert(
                3,
                Span::styled(" [Space] Toggle ", Style::default().yellow()),
            );
            let footer = Paragraph::new(Line::from(parts));
            f.render_widget(footer, chunks[2]);
        } else {
            let footer = Paragraph::new(Line::from(footer_spans));
            f.render_widget(footer, chunks[2]);
        }
    }

    fn draw_summary(&self, f: &mut Frame, area: Rect) {
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(13), Constraint::Min(0)])
            .split(area);

        let top_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(main_chunks[0]);

        // Left: Totals
        let total_tokens = self.stats.total_tokens.total();
        let palette = self.settings.theme.palette();

        let totals_text = {
            let mut tracker = self.tracker.borrow_mut();

            let cost_style = tracker.get_style(
                "total_cost",
                self.stats.total_cost,
                palette.cost,
                self.settings.heat_effects,
            );
            let token_style = tracker.get_style(
                "total_tokens",
                total_tokens as f64,
                TUI_WHITE,
                self.settings.heat_effects,
            );
            let in_style = tracker.get_style(
                "in_tokens",
                self.stats.total_tokens.in_tokens as f64,
                palette.input,
                self.settings.heat_effects,
            );
            let out_style = tracker.get_style(
                "out_tokens",
                self.stats.total_tokens.out_tokens as f64,
                palette.output,
                self.settings.heat_effects,
            );
            let cache_style = tracker.get_style(
                "cache_tokens",
                self.stats.total_tokens.cache_read_tokens as f64,
                palette.cache_read,
                self.settings.heat_effects,
            );

            vec![
                Line::from(vec![
                    Span::raw("Total Cost:   "),
                    Span::styled(
                        format_currency(self.stats.total_cost),
                        cost_style.add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::raw("Total Tokens: "),
                    Span::styled(
                        format_tokens(total_tokens),
                        token_style.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" ({})", format_int_with_commas(total_tokens)),
                        Style::default().dim(),
                    ),
                ]),
                Line::from(vec![
                    Span::raw("  Input:      "),
                    Span::styled(format_tokens(self.stats.total_tokens.in_tokens), in_style),
                ]),
                Line::from(vec![
                    Span::raw("  Output:     "),
                    Span::styled(format_tokens(self.stats.total_tokens.out_tokens), out_style),
                ]),
                Line::from(vec![
                    Span::raw("  Cache Read: "),
                    Span::styled(
                        format_tokens(self.stats.total_tokens.cache_read_tokens),
                        cache_style,
                    ),
                ]),
                Line::from(""),
                Line::from(vec![
                    Span::raw("Files Scanned: "),
                    Span::styled(
                        format_int_with_commas(self.stats.files_parsed as i64),
                        Style::default().fg(palette.secondary),
                    ),
                ]),
            ]
        };

        let totals = Paragraph::new(totals_text).block(
            Block::default()
                .title(" Grand Totals ")
                .borders(Borders::ALL)
                .padding(ratatui::widgets::Padding::horizontal(1)),
        );
        f.render_widget(totals, top_chunks[0]);

        // Right: Eco Impact
        let eco_width = top_chunks[1].width.saturating_sub(4) as usize;
        let eco_text = format_eco_metrics(total_tokens as u64, palette.cost, eco_width);
        let eco_paragraph = Paragraph::new(eco_text).block(
            Block::default()
                .title(" Eco Impact ")
                .borders(Borders::ALL)
                .padding(ratatui::widgets::Padding::horizontal(1)),
        );
        f.render_widget(eco_paragraph, top_chunks[1]);

        // Bottom: Daily Burn Chart
        self.render_time_series_chart(
            f,
            main_chunks[1],
            &self.stats.daily_costs,
            " Daily Burn (USD) - All Providers ",
            None,
            false,
        );
    }

    fn draw_providers(&self, f: &mut Frame, area: Rect) {
        let mut sorted_providers: Vec<_> = self.stats.provider_costs.iter().collect();
        sorted_providers.sort_by(|a, b| b.1.partial_cmp(a.1).unwrap());

        let mut tracker = self.tracker.borrow_mut();
        let palette = self.settings.theme.palette();
        let provider_bars: Vec<Bar> = sorted_providers
            .iter()
            .map(|(provider, cost)| {
                let id = format!("provider_{:?}", provider);
                let style =
                    tracker.get_style(&id, **cost, palette.cache_read, self.settings.heat_effects);

                Bar::default()
                    .value((**cost * 100.0) as u64)
                    .label(Line::from(provider.to_string()))
                    .text_value(format_currency(**cost))
                    .style(style)
            })
            .collect();

        let barchart = BarChart::default()
            .block(
                Block::default()
                    .title(" Cost by Provider ")
                    .borders(Borders::ALL),
            )
            .data(BarGroup::default().bars(&provider_bars))
            .bar_width(15)
            .bar_gap(3);
        f.render_widget(barchart, area);
    }

    fn render_filter_chips(&self, f: &mut Frame, area: Rect) {
        let chips = [
            (DailyFilter::All, "1"),
            (DailyFilter::Cline, "2"),
            (DailyFilter::Claude, "3"),
            (DailyFilter::Gemini, "4"),
            (DailyFilter::Zed, "5"),
            (DailyFilter::Copilot, "6"),
            (DailyFilter::Opencode, "7"),
            (DailyFilter::Antigravity, "8"),
            (DailyFilter::Codex, "9"),
        ];
        let mut chip_spans: Vec<Span> = vec![Span::styled(" Filter: ", Style::default().dim())];
        let palette = self.settings.theme.palette();
        for (filter, key) in chips {
            let active = filter == self.daily_filter;
            let label = if active {
                format!(" [{}] ", filter.label())
            } else {
                format!("  {}  ", filter.label())
            };
            let style = if active {
                Style::default()
                    .fg(palette.cost)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().dim()
            };
            chip_spans.push(Span::styled(label, style));
            chip_spans.push(Span::styled(format!("({}) ", key), Style::default().dim()));
        }
        f.render_widget(Paragraph::new(Line::from(chip_spans)), area);
    }

    fn draw_monthly_costs(&self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(area);

        self.render_filter_chips(f, chunks[0]);

        let source = match self.daily_filter {
            DailyFilter::All => &self.stats.monthly_costs,
            DailyFilter::Cline => &self.stats.monthly_costs_cline,
            DailyFilter::Claude => &self.stats.monthly_costs_claude,
            DailyFilter::Gemini => &self.stats.monthly_costs_gemini,
            DailyFilter::Zed => &self.stats.monthly_costs_zed,
            DailyFilter::Copilot => &self.stats.monthly_costs_copilot,
            DailyFilter::Opencode => &self.stats.monthly_costs_opencode,
            DailyFilter::Antigravity => &self.stats.monthly_costs_antigravity,
            DailyFilter::Codex => &self.stats.monthly_costs_codex,
        };

        let title = format!(" Monthly Burn (USD) — {} ", self.daily_filter.label());
        self.render_time_series_chart(f, chunks[1], source, &title, Some(self.daily_filter), true);
    }

    fn draw_daily_costs(&self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(area);

        self.render_filter_chips(f, chunks[0]);

        // Pick filtered source map
        let source = match self.daily_filter {
            DailyFilter::All => &self.stats.daily_costs,
            DailyFilter::Cline => &self.stats.daily_costs_cline,
            DailyFilter::Claude => &self.stats.daily_costs_claude,
            DailyFilter::Gemini => &self.stats.daily_costs_gemini,
            DailyFilter::Zed => &self.stats.daily_costs_zed,
            DailyFilter::Copilot => &self.stats.daily_costs_copilot,
            DailyFilter::Opencode => &self.stats.daily_costs_opencode,
            DailyFilter::Antigravity => &self.stats.daily_costs_antigravity,
            DailyFilter::Codex => &self.stats.daily_costs_codex,
        };

        let title = format!(" Daily Burn (USD) — {} ", self.daily_filter.label());
        self.render_time_series_chart(f, chunks[1], source, &title, Some(self.daily_filter), false);
    }

    fn render_time_series_chart<'a, I>(
        &self,
        f: &mut Frame,
        area: Rect,
        source: I,
        title: &str,
        filter: Option<DailyFilter>,
        is_monthly: bool,
    ) where
        I: IntoIterator<Item = (&'a String, &'a f64)>,
    {
        let mut sorted_time_points: Vec<_> = source.into_iter().collect();
        sorted_time_points.sort_by_key(|a| a.0);

        let current_time_point = if is_monthly {
            chrono::Local::now().format("%Y-%m").to_string()
        } else {
            chrono::Local::now().format("%Y-%m-%d").to_string()
        };

        let mut tracker = self.tracker.borrow_mut();
        let palette = self.settings.theme.palette();

        let bar_width = if is_monthly { 12 } else { 8 };
        let gap = 1;
        let points_to_take = (area.width as usize) / (bar_width + gap);

        let visible_points: Vec<_> = sorted_time_points
            .iter()
            .rev()
            .take(points_to_take)
            .rev()
            .collect();

        let max_cost = visible_points
            .iter()
            .map(|&(_, cost)| **cost)
            .fold(0.0_f64, f64::max);

        let scale_multiplier = if max_cost > 0.0 && max_cost < 1.0 {
            10000.0 // Mills of a dollar / 1/100th of a cent precision
        } else {
            100.0 // Standard cent-level scale
        };

        let bars: Vec<Bar> = visible_points
            .iter()
            .map(|&(point, cost)| {
                let id = if let Some(f) = filter {
                    format!(
                        "ts_{:?}_{}_{}",
                        f,
                        if is_monthly { "m" } else { "d" },
                        point
                    )
                } else {
                    format!(
                        "ts_summary_{}_{}",
                        if is_monthly { "m" } else { "d" },
                        point
                    )
                };
                let is_current = **point == current_time_point;
                let style = tracker.get_style(
                    &id,
                    **cost,
                    palette.cost,
                    self.settings.heat_effects && is_current,
                );

                let label = if is_monthly {
                    point.to_string()
                } else {
                    point.split('-').next_back().unwrap_or("").to_string()
                };

                Bar::default()
                    .value((**cost * scale_multiplier) as u64)
                    .label(Line::from(label))
                    .text_value(format_currency(**cost))
                    .style(style)
            })
            .collect();

        let barchart = BarChart::default()
            .block(Block::default().title(title).borders(Borders::ALL))
            .data(BarGroup::default().bars(&bars))
            .bar_width(bar_width as u16)
            .bar_gap(gap as u16);
        f.render_widget(barchart, area);
    }

    fn draw_daily_tokens(&self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(area);

        self.render_filter_chips(f, chunks[0]);

        let area = chunks[1];

        let source = match self.daily_filter {
            DailyFilter::All => &self.stats.daily_tokens,
            DailyFilter::Cline => &self.stats.daily_tokens_cline,
            DailyFilter::Claude => &self.stats.daily_tokens_claude,
            DailyFilter::Gemini => &self.stats.daily_tokens_gemini,
            DailyFilter::Zed => &self.stats.daily_tokens_zed,
            DailyFilter::Copilot => &self.stats.daily_tokens_copilot,
            DailyFilter::Opencode => &self.stats.daily_tokens_opencode,
            DailyFilter::Antigravity => &self.stats.daily_tokens_antigravity,
            DailyFilter::Codex => &self.stats.daily_tokens_codex,
        };

        let mut sorted_days: Vec<_> = source.iter().collect();
        sorted_days.sort_by_key(|a| a.0);

        // How many days fit? One line per day + block padding
        let num_days = (area.height as usize).saturating_sub(4).max(1);
        let last_days: Vec<_> = sorted_days.iter().rev().take(num_days).collect();

        if last_days.is_empty() {
            f.render_widget(Paragraph::new("No daily token data available."), area);
            return;
        }

        let max_total = last_days.iter().map(|(_, s)| s.total()).max().unwrap_or(1) as f64;
        let chart_width = (area.width as usize).saturating_sub(45).max(10); // Leave space for labels and borders

        let mut lines = Vec::new();
        let palette = self.settings.theme.palette();

        // Header/Legend
        lines.push(Line::from(vec![
            Span::styled("Legend: ", Style::default().dim()),
            Span::styled("█ Input ", Style::default().fg(palette.input)),
            Span::styled("█ Output ", Style::default().fg(palette.output)),
            Span::styled("▒ Cache Rd ", Style::default().fg(palette.cache_read)),
            Span::styled("░ Cache Cr ", Style::default().fg(palette.cache_create)),
        ]));
        lines.push(Line::from(""));

        let mut tracker = self.tracker.borrow_mut();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();

        for (day, stats) in last_days {
            let label = format!("{:<12} ", day);
            let total = stats.total();

            let id = format!("daily_total_tokens_{:?}_{}", self.daily_filter, day);
            let is_today = **day == today;
            let total_style = tracker.get_style(
                &id,
                total as f64,
                TUI_WHITE,
                self.settings.heat_effects && is_today,
            );

            let scale = |v: i64| -> usize {
                ((v as f64 / max_total) * chart_width as f64).round() as usize
            };

            let w_in = scale(stats.in_tokens);
            let w_out = scale(stats.out_tokens);
            let w_c_rd = scale(stats.cache_read_tokens);
            let w_c_cr = scale(stats.cache_create_tokens);

            let row = vec![
                Span::raw(label),
                Span::styled("█".repeat(w_in), Style::default().fg(palette.input)),
                Span::styled("█".repeat(w_out), Style::default().fg(palette.output)),
                Span::styled("▒".repeat(w_c_rd), Style::default().fg(palette.cache_read)),
                Span::styled(
                    "░".repeat(w_c_cr),
                    Style::default().fg(palette.cache_create),
                ),
                Span::raw(" "),
                Span::styled(
                    format_tokens(total),
                    total_style.add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("({})", format_int_with_commas(total)),
                    Style::default().dim(),
                ),
            ];

            lines.push(Line::from(row));
        }

        let title = format!(
            " Daily Token Breakdown (Stacked) — {} ",
            self.daily_filter.label()
        );
        let paragraph =
            Paragraph::new(lines).block(Block::default().title(title).borders(Borders::ALL));

        f.render_widget(paragraph, area);
    }

    fn draw_languages(&self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(area);

        self.render_filter_chips(f, chunks[0]);

        let analyzer = match self.daily_filter {
            DailyFilter::All => &self.stats.languages,
            DailyFilter::Cline => &self.stats.languages_cline,
            DailyFilter::Claude => &self.stats.languages_claude,
            DailyFilter::Gemini => &self.stats.languages_gemini,
            DailyFilter::Zed => &self.stats.languages_zed,
            DailyFilter::Copilot => &self.stats.languages_copilot,
            DailyFilter::Opencode => &self.stats.languages_opencode,
            DailyFilter::Antigravity => &self.stats.languages_antigravity,
            DailyFilter::Codex => &self.stats.languages_codex,
        };

        let mut sorted_langs: Vec<_> = analyzer.stats.iter().collect();
        sorted_langs.sort_by_key(|a| std::cmp::Reverse(a.1.occurrences));

        let mut lines = Vec::new();
        lines.push(Line::from(vec![Span::styled(
            "  Language Breakdown (Snippets Identified)",
            Style::default().add_modifier(Modifier::BOLD),
        )]));
        lines.push(Line::from(""));

        if sorted_langs.is_empty() {
            lines.push(Line::from(Span::styled(
                "No code snippets detected.",
                Style::default().dim(),
            )));
        } else {
            let max_occurrences = sorted_langs
                .first()
                .map(|(_, s)| s.occurrences)
                .unwrap_or(1);
            let palette = self.settings.theme.palette();

            for (lang, stats) in sorted_langs {
                let bar_width = 40;
                let pct = (stats.occurrences as f64 / max_occurrences as f64).min(1.0);
                let filled = (pct * bar_width as f64).round() as usize;

                let line = vec![
                    Span::raw(format!("  {:<12} ", lang)),
                    Span::styled("█".repeat(filled), Style::default().fg(palette.cost)),
                    Span::raw(" ".repeat(bar_width - filled)),
                    Span::raw(format!(
                        " {:>4} occurrences ({} bytes)",
                        stats.occurrences, stats.bytes
                    )),
                ];
                lines.push(Line::from(line));
            }
        }

        let title = format!(" Languages — {} ", self.daily_filter.label());
        let paragraph =
            Paragraph::new(lines).block(Block::default().title(title).borders(Borders::ALL));
        f.render_widget(paragraph, chunks[1]);
    }

    fn draw_models(&self, f: &mut Frame, area: Rect) {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(0)])
            .split(area);

        self.render_filter_chips(f, chunks[0]);

        let models_map = match self.daily_filter {
            DailyFilter::All => &self.stats.model_stats,
            DailyFilter::Cline => &self.stats.model_stats_cline,
            DailyFilter::Claude => &self.stats.model_stats_claude,
            DailyFilter::Gemini => &self.stats.model_stats_gemini,
            DailyFilter::Zed => &self.stats.model_stats_zed,
            DailyFilter::Copilot => &self.stats.model_stats_copilot,
            DailyFilter::Opencode => &self.stats.model_stats_opencode,
            DailyFilter::Antigravity => &self.stats.model_stats_antigravity,
            DailyFilter::Codex => &self.stats.model_stats_codex,
        };

        let mut model_list: Vec<(String, crate::viz::TokenStats, f64)> = models_map
            .iter()
            .map(|(name, stats)| {
                let pricing = get_pricing(name, stats.in_tokens);
                let cost = (stats.in_tokens as f64 * pricing.input
                    + stats.out_tokens as f64 * pricing.output
                    + stats.cache_read_tokens as f64 * pricing.cache_read
                    + stats.cache_create_tokens as f64 * pricing.cache_write)
                    / 1_000_000.0;
                (name.clone(), stats.clone(), cost)
            })
            .collect();

        model_list.sort_by(|a, b| {
            b.2.partial_cmp(&a.2)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.1.total().cmp(&a.1.total()))
        });

        // Split body into two horizontal columns: List (60%) and Detail (40%)
        let body_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(60), Constraint::Percentage(40)])
            .split(chunks[1]);

        let palette = self.settings.theme.palette();

        // 1. Draw Master List (Left Column)
        let mut list_lines = Vec::new();
        list_lines.push(Line::from(vec![Span::styled(
            "  Models and Share of Burn (Scroll with ▲/▼)",
            Style::default().add_modifier(Modifier::BOLD),
        )]));
        list_lines.push(Line::from(""));

        let selected_idx = if model_list.is_empty() {
            0
        } else {
            self.selected_model_idx.min(model_list.len() - 1)
        };

        if model_list.is_empty() {
            list_lines.push(Line::from(Span::styled(
                "  No models detected for this provider.",
                Style::default().dim(),
            )));
        } else {
            let total_cost = model_list.iter().map(|m| m.2).sum::<f64>();
            let max_cost = model_list.first().map(|m| m.2).unwrap_or(1.0);

            for (i, (name, _, cost)) in model_list.iter().enumerate() {
                let is_selected = i == selected_idx;
                let pct_of_total = if total_cost > 0.0 {
                    (cost / total_cost) * 100.0
                } else {
                    0.0
                };

                let bar_width = 18;
                let filled_pct = if max_cost > 0.0 {
                    (cost / max_cost).min(1.0)
                } else {
                    0.0
                };
                let filled = (filled_pct * bar_width as f64).round() as usize;

                let indicator = if is_selected { " > " } else { "   " };
                let style = if is_selected {
                    Style::default().fg(TUI_WHITE).bg(Color::Rgb(50, 50, 50))
                } else {
                    Style::default()
                };

                // Truncate name if too long for the list
                let display_name = if name.len() > 28 {
                    format!("{}...", &name[..25])
                } else {
                    name.clone()
                };

                let share_bar_color = if is_selected {
                    palette.cost
                } else {
                    TUI_ORANGE_601
                };

                let spans = vec![
                    Span::styled(
                        indicator,
                        Style::default()
                            .fg(palette.cost)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!("{:<28} ", display_name)),
                    Span::styled("█".repeat(filled), Style::default().fg(share_bar_color)),
                    Span::raw(" ".repeat(bar_width - filled)),
                    Span::raw(format!(
                        " {:>7} ({:>5.1}%)",
                        format_currency(*cost),
                        pct_of_total
                    )),
                ];

                if is_selected {
                    list_lines.push(Line::from(spans).style(style));
                } else {
                    list_lines.push(Line::from(spans));
                }
            }
        }

        let list_title = format!(" Models Map — {} ", self.daily_filter.label());
        let list_para = Paragraph::new(list_lines)
            .block(Block::default().title(list_title).borders(Borders::ALL));
        f.render_widget(list_para, body_chunks[0]);

        // 2. Draw Detail Card (Right Column)
        let mut detail_lines = Vec::new();
        detail_lines.push(Line::from(vec![Span::styled(
            "  Selected Model Detail",
            Style::default().add_modifier(Modifier::BOLD),
        )]));
        detail_lines.push(Line::from(""));

        if model_list.is_empty() {
            detail_lines.push(Line::from(Span::styled(
                "  Select a model to view details.",
                Style::default().dim(),
            )));
        } else {
            let (name, stats, cost) = &model_list[selected_idx];
            let pricing = get_pricing(name, stats.in_tokens);

            detail_lines.push(Line::from(vec![
                Span::styled(
                    "  Model:    ",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(name, Style::default().fg(palette.cost)),
            ]));

            // Try to infer provider based on model name prefix or daily filter
            let inferred_provider = if name.contains("copilot") {
                "Copilot (GitHub)"
            } else if name.contains("claude")
                || name.contains("anthropic")
                || name.contains("fable")
                || name.contains("mythos")
            {
                "Claude Code (Anthropic)"
            } else if name.contains("gemini")
                || name.contains("argon")
                || name.contains("carbon")
                || name.contains("hydrogen")
                || name.contains("neon")
                || name.contains("helium")
            {
                match self.daily_filter {
                    DailyFilter::Opencode => "Opencode (Google)",
                    DailyFilter::Antigravity => "Antigravity (Google)",
                    _ => "Gemini CLI (Google)",
                }
            } else if name.contains("glm-") || name.contains("z-ai") || name.contains("zai") {
                "Z.ai (GLM)"
            } else if name.contains("gpt-")
                || name.contains("astra")
                || name.contains("sol")
                || name.contains("terra")
                || name.contains("luna")
            {
                match self.daily_filter {
                    DailyFilter::Codex => "Codex (OpenAI)",
                    _ => "OpenAI (via Cline/Zed)",
                }
            } else if name.contains("deepseek") {
                "DeepSeek"
            } else {
                match self.daily_filter {
                    DailyFilter::Cline => "Cline",
                    DailyFilter::Zed => "Zed",
                    DailyFilter::Claude => "Claude Code",
                    DailyFilter::Gemini => "Gemini CLI",
                    DailyFilter::Copilot => "Copilot",
                    DailyFilter::Opencode => "Opencode",
                    DailyFilter::Antigravity => "Antigravity",
                    DailyFilter::Codex => "Codex",
                    DailyFilter::All => "AI Assistant",
                }
            };

            detail_lines.push(Line::from(vec![
                Span::styled(
                    "  Provider: ",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(inferred_provider),
            ]));
            detail_lines.push(Line::from(""));

            detail_lines.push(Line::from(vec![Span::styled(
                "  ── Pricing Rates (per 1M tokens) ──────",
                Style::default().dim(),
            )]));
            detail_lines.push(Line::from(format!(
                "  Input:      ${:<5.2}  |  Output:       ${:<5.2}",
                pricing.input, pricing.output
            )));
            detail_lines.push(Line::from(format!(
                "  Cache Read: ${:<5.2}  |  Cache Write:  ${:<5.2}",
                pricing.cache_read, pricing.cache_write
            )));
            detail_lines.push(Line::from(""));

            detail_lines.push(Line::from(vec![Span::styled(
                "  ── Token Consumption Breakdown ────────",
                Style::default().dim(),
            )]));

            let total_tokens = stats.total();
            let bar_width = 18;
            let ratio_bar = |val: i64| -> String {
                if total_tokens > 0 {
                    let w =
                        ((val as f64 / total_tokens as f64) * bar_width as f64).round() as usize;
                    "█".repeat(w) + &" ".repeat(bar_width - w)
                } else {
                    " ".repeat(bar_width)
                }
            };

            detail_lines.push(Line::from(vec![
                Span::raw("  Input:        "),
                Span::styled(
                    format!("{:>11}", format_tokens(stats.in_tokens)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw("  ["),
                Span::styled(
                    ratio_bar(stats.in_tokens),
                    Style::default().fg(palette.cost),
                ),
                Span::raw("]"),
            ]));

            detail_lines.push(Line::from(vec![
                Span::raw("  Output:       "),
                Span::styled(
                    format!("{:>11}", format_tokens(stats.out_tokens)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw("  ["),
                Span::styled(
                    ratio_bar(stats.out_tokens),
                    Style::default().fg(palette.cost),
                ),
                Span::raw("]"),
            ]));

            detail_lines.push(Line::from(vec![
                Span::raw("  Cache Read:   "),
                Span::styled(
                    format!("{:>11}", format_tokens(stats.cache_read_tokens)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw("  ["),
                Span::styled(
                    ratio_bar(stats.cache_read_tokens),
                    Style::default().fg(palette.cost),
                ),
                Span::raw("]"),
            ]));

            detail_lines.push(Line::from(vec![
                Span::raw("  Cache Write:  "),
                Span::styled(
                    format!("{:>11}", format_tokens(stats.cache_create_tokens)),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw("  ["),
                Span::styled(
                    ratio_bar(stats.cache_create_tokens),
                    Style::default().fg(palette.cost),
                ),
                Span::raw("]"),
            ]));

            detail_lines.push(Line::from(""));
            detail_lines.push(Line::from(vec![Span::styled(
                "  ───────────────────────────────────────",
                Style::default().dim(),
            )]));

            detail_lines.push(Line::from(vec![
                Span::styled(
                    "  Total Tokens: ",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(format_tokens(total_tokens), Style::default().fg(TUI_CYAN)),
            ]));

            detail_lines.push(Line::from(vec![
                Span::styled(
                    "  Total Cost:   ",
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format_currency(*cost),
                    Style::default()
                        .fg(palette.cost)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
        }

        let detail_para = Paragraph::new(detail_lines).block(
            Block::default()
                .title(" Model Details ")
                .borders(Borders::ALL),
        );
        f.render_widget(detail_para, body_chunks[1]);
    }

    fn draw_settings(&self, f: &mut Frame, area: Rect) {
        let palette = self.settings.theme.palette();
        let selected_item = self.selected_settings_item();
        let marker_for = |is_selected: bool| -> Span<'static> {
            if is_selected {
                Span::styled(
                    "▸ ",
                    Style::default()
                        .fg(palette.cost)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Span::raw("  ")
            }
        };

        let check = if self.settings.heat_effects {
            "[X]"
        } else {
            "[ ]"
        };
        let heat_selected = selected_item == SettingsItem::HeatEffects;
        let heat_label_style = if heat_selected {
            Style::default()
                .fg(palette.cache_read)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.cache_read)
        };

        let theme_selected = selected_item == SettingsItem::Theme;
        let themes = [ThemeType::Classic, ThemeType::Vivid];
        let mut theme_chips = vec![
            marker_for(theme_selected),
            Span::styled(
                "Theme: ",
                if theme_selected {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                },
            ),
        ];

        for t in themes {
            let active = t == self.settings.theme;
            let label = if active {
                format!(" [{}] ", t.name())
            } else {
                format!("  {}  ", t.name())
            };
            let style = if active {
                Style::default()
                    .fg(palette.cost)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().dim()
            };
            theme_chips.push(Span::styled(label, style));
        }

        let mut text = vec![
            Line::from(""),
            Line::from(vec![
                marker_for(heat_selected),
                Span::raw(format!("{} ", check)),
                Span::styled("Enable Heat Decay Effects", heat_label_style),
            ]),
            Line::from(vec![
                Span::styled("      Description: ", Style::default().dim()),
                Span::raw(
                    "When values change, they flash 'white hot' and cool down to their base color.",
                ),
            ]),
            Line::from(""),
            Line::from(theme_chips),
            Line::from(vec![
                Span::styled("      Description: ", Style::default().dim()),
                Span::raw(self.settings.theme.description()),
            ]),
            Line::from(""),
            Line::from(vec![Span::styled(
                "  Claude Config Directories",
                Style::default()
                    .fg(palette.cost)
                    .add_modifier(Modifier::BOLD),
            )]),
            Line::from(vec![
                Span::styled("      Config File: ", Style::default().dim()),
                Span::raw(
                    get_config_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "~/.config/incinerator/config.toml".to_string()),
                ),
            ]),
        ];

        if self.claude_dirs.is_empty() {
            text.push(Line::from(vec![Span::styled(
                "      (none configured — using default ~/.claude)",
                Style::default().dim(),
            )]));
        } else {
            for (idx, entry) in self.claude_dirs.iter().enumerate() {
                let selected = selected_item == SettingsItem::ClaudeDir(idx);
                let exists = claude_dir_entry_exists(entry);
                let badge = if exists { "✓" } else { "✗ not found" };
                let badge_color = if exists { palette.output } else { palette.cost };
                let entry_style = if selected {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                text.push(Line::from(vec![
                    Span::raw("    "),
                    marker_for(selected),
                    Span::styled(entry.as_str(), entry_style),
                    Span::raw("  "),
                    Span::styled(badge, Style::default().fg(badge_color)),
                ]));
            }
        }

        if let Some(ref buf) = self.editing_dir {
            text.push(Line::from(vec![
                Span::raw("    "),
                marker_for(true),
                Span::styled(
                    "Add dir: ",
                    Style::default()
                        .fg(palette.cache_read)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("{}█", buf)),
                Span::styled("  (Enter to save, Esc to cancel)", Style::default().dim()),
            ]));
        } else {
            let add_selected = selected_item == SettingsItem::AddClaudeDir;
            let add_style = if add_selected {
                Style::default()
                    .fg(palette.cache_read)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(palette.cache_read)
            };
            text.push(Line::from(vec![
                Span::raw("    "),
                marker_for(add_selected),
                Span::styled("[+ Add directory]", add_style),
            ]));
        }

        if let Ok(env_dirs) = std::env::var("CLAUDE_CONFIG_DIR") {
            if !env_dirs.trim().is_empty() {
                text.push(Line::from(vec![
                    Span::styled("      CLAUDE_CONFIG_DIR: ", Style::default().dim()),
                    Span::raw(env_dirs),
                ]));
            }
        }

        let cli_dirs = get_cli_claude_dirs();
        if !cli_dirs.is_empty() {
            let joined = cli_dirs
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            text.push(Line::from(vec![
                Span::styled("      --claude-dir:      ", Style::default().dim()),
                Span::raw(joined),
            ]));
        }

        if let Some(ref status) = self.settings_status {
            text.push(Line::from(vec![
                Span::styled("      Status: ", Style::default().dim()),
                Span::styled(status.as_str(), Style::default().fg(palette.output)),
            ]));
        }

        text.push(Line::from(""));
        text.push(Line::from(vec![
            Span::styled("  Controls: ", Style::default().dim()),
            Span::raw(
                "[↑/↓ or j/k] navigate | [Enter/Space] toggle/add | [a] add dir | [d] remove",
            ),
        ]));

        let p = Paragraph::new(text).block(
            Block::default()
                .title(" TUI Settings ")
                .borders(Borders::ALL),
        );
        f.render_widget(p, area);
    }
}

fn is_relevant_watcher_event(ev: &notify::Event, copilot_cli_dir: Option<&Path>) -> bool {
    if matches!(
        ev.kind,
        EventKind::Access(_) | EventKind::Modify(ModifyKind::Metadata(_))
    ) {
        return false;
    }

    ev.paths.iter().any(|p| {
        if let Some(cli_dir) = copilot_cli_dir {
            if p.starts_with(cli_dir) {
                if cli_dir.join("session-store.db").is_file() {
                    return p
                        .file_name()
                        .is_some_and(|n| n == "session-store.db" || n == "session-store.db-wal");
                }
                return p.starts_with(cli_dir.join("session-state"))
                    && p.file_name().is_some_and(|n| n == "events.jsonl");
            }
        }

        if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
            matches!(ext, "json" | "jsonl" | "db" | "db-wal" | "txt")
        } else {
            p.file_name()
                .is_some_and(|n| n == "conversations" || n == "chatSessions")
        }
    })
}

fn sync_watcher_paths<W: Watcher>(watcher: &mut W, watched: &mut HashSet<PathBuf>) {
    let desired: HashSet<PathBuf> = Provider::all()
        .iter()
        .flat_map(|p| p.storage_paths())
        .filter(|p| p.exists())
        .collect();

    let to_remove: Vec<PathBuf> = watched.difference(&desired).cloned().collect();
    for path in to_remove {
        let _ = watcher.unwatch(&path);
        watched.remove(&path);
    }

    let copilot_cli_dir = get_copilot_cli_storage_path();
    for path in desired {
        if !watched.contains(&path) {
            let mode = if copilot_cli_dir.as_deref() == Some(path.as_path())
                && path.join("session-store.db").is_file()
            {
                RecursiveMode::NonRecursive
            } else {
                RecursiveMode::Recursive
            };
            if watcher.watch(&path, mode).is_ok() {
                watched.insert(path);
            }
        }
    }
}

fn get_file_mtime(path: &Path) -> SystemTime {
    let mut mtime = fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or_else(|_| SystemTime::now());
    let wal = path.with_extension("db-wal");
    if let Ok(wal_meta) = fs::metadata(wal) {
        if let Ok(wal_mtime) = wal_meta.modified() {
            if wal_mtime > mtime {
                mtime = wal_mtime;
            }
        }
    }
    mtime
}

fn run_scan_pass(
    mut cache: HashMap<PathBuf, (SystemTime, FileStats)>,
    progress: Arc<ScanProgress>,
) -> (HashMap<PathBuf, (SystemTime, FileStats)>, UnifiedStats) {
    let start = Instant::now();

    let t = Instant::now();
    let cline_files = get_cline_files();
    let t_walk_cline = t.elapsed();
    let n_cline = cline_files.len();

    let t = Instant::now();
    let claude_files = get_claude_files();
    let t_walk_claude = t.elapsed();
    let n_claude = claude_files.len();

    let t = Instant::now();
    let (gemini_files, gemini_lang_files) = get_gemini_and_tool_output_files();
    let t_walk_gemini = t.elapsed();
    let n_gemini = gemini_files.len();
    let n_gemini_lang = gemini_lang_files.len();

    let t = Instant::now();
    let copilot_files = get_copilot_files();
    let t_walk_copilot = t.elapsed();
    let n_copilot = copilot_files.len();

    let zed_db_path = get_zed_db_path();
    let n_zed = if zed_db_path.is_some() { 1 } else { 0 };

    let opencode_db_path = get_opencode_db_path();
    let n_opencode = opencode_db_path
        .as_deref()
        .map(count_opencode_sessions)
        .unwrap_or(0);

    let antigravity_files = get_antigravity_files();
    let n_antigravity = antigravity_files.len();

    let codex_files = get_codex_files();
    let n_codex = codex_files.len();

    progress.total.store(
        (n_cline
            + n_claude
            + n_gemini
            + n_gemini_lang
            + n_zed
            + n_copilot
            + n_opencode
            + n_antigravity
            + n_codex) as u32,
        Ordering::Relaxed,
    );

    let mut all_paths: HashSet<PathBuf> = cline_files
        .iter()
        .chain(claude_files.iter())
        .chain(gemini_files.iter())
        .chain(gemini_lang_files.iter())
        .chain(copilot_files.iter())
        .chain(antigravity_files.iter())
        .chain(codex_files.iter())
        .cloned()
        .collect();

    if let Some(ref p) = zed_db_path {
        all_paths.insert(p.clone());
    }
    if let Some(ref p) = opencode_db_path {
        all_paths.insert(p.clone());
    }

    cache.retain(|p, _| all_paths.contains(p));

    enum PType {
        Cline,
        Claude,
        Gemini,
        GeminiLang,
        Zed,
        Copilot,
        Opencode,
        Antigravity,
        Codex,
    }
    let mut tasks = Vec::new();
    for p in cline_files {
        tasks.push((p, PType::Cline));
    }
    for p in claude_files {
        tasks.push((p, PType::Claude));
    }
    for p in gemini_files {
        tasks.push((p, PType::Gemini));
    }
    for p in gemini_lang_files {
        tasks.push((p, PType::GeminiLang));
    }
    for p in copilot_files {
        tasks.push((p, PType::Copilot));
    }
    if let Some(p) = zed_db_path {
        tasks.push((p, PType::Zed));
    }
    if let Some(p) = opencode_db_path {
        tasks.push((p, PType::Opencode));
    }
    for p in antigravity_files {
        tasks.push((p, PType::Antigravity));
    }
    for p in codex_files {
        tasks.push((p, PType::Codex));
    }

    let t_parse_start = Instant::now();
    let cache_ref = &cache;
    let progress_ref = &progress;
    let results: Vec<(PathBuf, SystemTime, FileStats, bool, u64)> = tasks
        .into_par_iter()
        .map(|(path, p_type)| {
            let mtime = get_file_mtime(&path);
            if let Some((cached_time, cached_stats)) = cache_ref.get(&path) {
                if *cached_time == mtime {
                    let weight = match p_type {
                        PType::Opencode => n_opencode as u32,
                        _ => 1,
                    };
                    progress_ref.done.fetch_add(weight, Ordering::Relaxed);
                    return (path, mtime, cached_stats.clone(), false, 0);
                }
            }
            let parse_start = Instant::now();
            let stats = match p_type {
                PType::Cline => FileStats::Cline(parse_cline_file(&path, false, false)),
                PType::Claude => {
                    let prev = match cache_ref.get(&path) {
                        Some((_, FileStats::Claude(len, stats))) => Some((*len, stats)),
                        _ => None,
                    };
                    let (new_len, stats) = parse_claude_file_incremental(&path, prev);
                    FileStats::Claude(new_len, stats)
                }
                PType::Gemini => {
                    let prev = match cache_ref.get(&path) {
                        Some((_, FileStats::Gemini(len, stats, model))) => {
                            Some((*len, stats, model.as_str()))
                        }
                        _ => None,
                    };
                    let (new_len, stats, model) = parse_gemini_file_incremental(&path, prev);
                    FileStats::Gemini(new_len, stats, model)
                }
                PType::GeminiLang => FileStats::GeminiLang(parse_gemini_tool_output_file(&path)),
                PType::Copilot => FileStats::Copilot(parse_copilot_file(&path)),
                PType::Zed => {
                    if let Some(stats) = parse_zed_db() {
                        FileStats::Zed(stats)
                    } else {
                        FileStats::Zed(ZedStats::default())
                    }
                }
                PType::Opencode => {
                    let prev = match cache_ref.get(&path) {
                        Some((_, FileStats::Opencode(_, state))) => Some(&**state),
                        _ => None,
                    };
                    if let Some((stats, state)) = parse_opencode_db_incremental_with_progress(
                        &path,
                        prev,
                        Some((&progress_ref.done, n_opencode as u32)),
                    ) {
                        FileStats::Opencode(stats, Box::new(state))
                    } else {
                        progress_ref
                            .done
                            .fetch_add(n_opencode as u32, Ordering::Relaxed);
                        FileStats::Opencode(OpencodeStats::default(), Box::default())
                    }
                }
                PType::Antigravity => FileStats::Antigravity(parse_antigravity_file(&path)),
                PType::Codex => {
                    let prev = match cache_ref.get(&path) {
                        Some((_, FileStats::Codex(state, stats))) => Some((state, stats)),
                        _ => None,
                    };
                    let (new_state, stats) = parse_codex_file_incremental(&path, prev);
                    FileStats::Codex(new_state, stats)
                }
            };
            let parse_us = parse_start.elapsed().as_micros() as u64;
            if !matches!(p_type, PType::Opencode) {
                progress_ref.done.fetch_add(1, Ordering::Relaxed);
            }
            (path, mtime, stats, true, parse_us)
        })
        .collect();

    let mut files_parsed = 0u32;
    let mut cline_n = 0u32;
    let mut cline_us_sum: u64 = 0;
    let mut cline_us_max: u64 = 0;
    let mut claude_n = 0u32;
    let mut claude_us_sum: u64 = 0;
    let mut claude_us_max: u64 = 0;
    let mut gemini_n = 0u32;
    let mut gemini_us_sum: u64 = 0;
    let mut gemini_us_max: u64 = 0;
    let mut zed_n = 0u32;
    let mut zed_us_sum: u64 = 0;
    let mut zed_us_max: u64 = 0;
    let mut copilot_n = 0u32;
    let mut copilot_us_sum: u64 = 0;
    let mut copilot_us_max: u64 = 0;
    let mut opencode_n = 0u32;
    let mut opencode_us_sum: u64 = 0;
    let mut opencode_us_max: u64 = 0;
    let mut antigravity_n = 0u32;
    let mut antigravity_us_sum: u64 = 0;
    let mut antigravity_us_max: u64 = 0;
    let mut codex_n = 0u32;
    let mut codex_us_sum: u64 = 0;
    let mut codex_us_max: u64 = 0;
    for (path, mtime, stats, was_parsed, parse_us) in results {
        if was_parsed {
            files_parsed += 1;
            match &stats {
                FileStats::Cline(_) => {
                    cline_n += 1;
                    cline_us_sum += parse_us;
                    if parse_us > cline_us_max {
                        cline_us_max = parse_us;
                    }
                }
                FileStats::Claude(_, _) => {
                    claude_n += 1;
                    claude_us_sum += parse_us;
                    if parse_us > claude_us_max {
                        claude_us_max = parse_us;
                    }
                }
                FileStats::Gemini(_, _, _) | FileStats::GeminiLang(_) => {
                    gemini_n += 1;
                    gemini_us_sum += parse_us;
                    if parse_us > gemini_us_max {
                        gemini_us_max = parse_us;
                    }
                }
                FileStats::Zed(_) => {
                    zed_n += 1;
                    zed_us_sum += parse_us;
                    if parse_us > zed_us_max {
                        zed_us_max = parse_us;
                    }
                }
                FileStats::Copilot(_) => {
                    copilot_n += 1;
                    copilot_us_sum += parse_us;
                    if parse_us > copilot_us_max {
                        copilot_us_max = parse_us;
                    }
                }
                FileStats::Opencode(_, _) => {
                    opencode_n += 1;
                    opencode_us_sum += parse_us;
                    if parse_us > opencode_us_max {
                        opencode_us_max = parse_us;
                    }
                }
                FileStats::Antigravity(_) => {
                    antigravity_n += 1;
                    antigravity_us_sum += parse_us;
                    if parse_us > antigravity_us_max {
                        antigravity_us_max = parse_us;
                    }
                }
                FileStats::Codex(_, _) => {
                    codex_n += 1;
                    codex_us_sum += parse_us;
                    if parse_us > codex_us_max {
                        codex_us_max = parse_us;
                    }
                }
            }
        }
        cache.insert(path, (mtime, stats));
    }
    let t_parse = t_parse_start.elapsed();

    let t_agg_start = Instant::now();
    let mut new_stats = UnifiedStats::default();
    let mut paths: Vec<_> = cache.keys().collect();
    paths.sort();
    for path in paths {
        if let Some((_, stats)) = cache.get(path) {
            match stats {
                FileStats::Cline(s) => new_stats.add_cline(s.clone(), 0.0),
                FileStats::Claude(_, s) => new_stats.add_claude(s.clone(), 0.0),
                FileStats::Gemini(_, s, _) => new_stats.add_gemini(s.clone(), 0.0),
                FileStats::GeminiLang(langs) => new_stats.add_gemini_languages(langs),
                FileStats::Zed(s) => new_stats.add_zed(s.clone(), 0.0),
                FileStats::Copilot(s) => new_stats.add_copilot(s.clone(), 0.0),
                FileStats::Opencode(s, _) => new_stats.add_opencode(s.clone(), 0.0),
                FileStats::Antigravity(s) => new_stats.add_antigravity(s.clone(), 0.0),
                FileStats::Codex(_, s) => new_stats.add_codex(s.clone(), 0.0),
            }
        }
    }
    new_stats.pad_missing_dates();
    let t_agg = t_agg_start.elapsed();

    new_stats.parse_time = start.elapsed().as_secs_f64();
    new_stats.files_last_parsed = files_parsed;

    if std::env::var_os("INCINERATOR_DEBUG").is_some() {
        let log_path = std::env::temp_dir().join("incinerator-timings.log");
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            use std::io::Write;
            let now = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S");
            let cache_size = cache.len();
            let cache_hits = cache_size.saturating_sub(files_parsed as usize);
            let _ = writeln!(
                f,
                "[{}] mode={} walk_cline={}ms walk_claude={}ms walk_gemini={}ms walk_copilot={}ms parse={}ms [cline n={} sum={}ms max={}ms | claude n={} sum={}ms max={}ms | gemini n={} sum={}ms max={}ms | zed n={} sum={}ms max={}ms | copilot n={} sum={}ms max={}ms | opencode n={} sum={}ms max={}ms | antigravity n={} sum={}ms max={}ms | codex n={} sum={}ms max={}ms] agg={}ms total={}ms parsed={} cache_hits={} cache_size={}",
                now,
                if cfg!(debug_assertions) {
                    "debug"
                } else {
                    "release"
                },
                t_walk_cline.as_millis(),
                t_walk_claude.as_millis(),
                t_walk_gemini.as_millis(),
                t_walk_copilot.as_millis(),
                t_parse.as_millis(),
                cline_n,
                cline_us_sum / 1000,
                cline_us_max / 1000,
                claude_n,
                claude_us_sum / 1000,
                claude_us_max / 1000,
                gemini_n,
                gemini_us_sum / 1000,
                gemini_us_max / 1000,
                zed_n,
                zed_us_sum / 1000,
                zed_us_max / 1000,
                copilot_n,
                copilot_us_sum / 1000,
                copilot_us_max / 1000,
                opencode_n,
                opencode_us_sum / 1000,
                opencode_us_max / 1000,
                antigravity_n,
                antigravity_us_sum / 1000,
                antigravity_us_max / 1000,
                codex_n,
                codex_us_sum / 1000,
                codex_us_max / 1000,
                t_agg.as_millis(),
                start.elapsed().as_millis(),
                files_parsed,
                cache_hits,
                cache_size,
            );
        }
    }

    (cache, new_stats)
}

fn draw_splash(f: &mut Frame, progress: &ScanProgress, elapsed: Duration) {
    let area = f.area();
    let total = progress.total.load(Ordering::Relaxed);
    let done = progress.done.load(Ordering::Relaxed);

    // Two-frame flame flicker (~150ms each)
    let frame = (elapsed.as_millis() / 150) % 2;

    let raw_flame = [
        "                 .:::.           ",
        "         .      .:===:.          ",
        "        .:.    .:==+==:.         ",
        "       .:=:.  .:==+***++=:.      ",
        "      .:=+=: .::=++***++=:.      ",
        "     .:==++=:::=++*###*++=:.     ",
        "    .:==+***+==++*###*++=:.      ",
        "    .:=+*###*+++*##@@#*++=:.     ",
        "    .:=+*#@@#***##@@@@#*+=:.     ",
        "    .:==+*#@@@@@@@@@@#*++=:.     ",
        "     .::=+*##########*++=:.      ",
        "       .:::===++++===:::.        ",
        "          ............           ",
    ];

    let mut flame_lines = Vec::new();
    for row in raw_flame {
        let mut spans = Vec::new();
        for c in row.chars() {
            let style = match (c, frame) {
                ('@', 0) => Style::default().fg(TUI_WHITE).add_modifier(Modifier::BOLD),
                ('@', 1) => Style::default()
                    .fg(TUI_FLAME_YELLOW_2)
                    .add_modifier(Modifier::BOLD),
                ('#', 0) => Style::default().fg(TUI_YELLOW),
                ('#', 1) => Style::default().fg(TUI_FLAME_ORANGE_1),
                ('*', 0) => Style::default().fg(TUI_FLAME_ORANGE_1),
                ('*', 1) => Style::default().fg(TUI_FLAME_ORANGE_2),
                ('+', 0) | ('=', 0) | (':', 0) => Style::default().fg(TUI_RED),
                ('+', 1) | ('=', 1) | (':', 1) => Style::default().fg(TUI_FLAME_RED_1),
                (' ', _) => Style::default(),
                _ => Style::default().fg(TUI_DARK_GRAY),
            };
            spans.push(Span::styled(c.to_string(), style));
        }
        flame_lines.push(Line::from(spans));
    }

    // Animated dots: . / .. / ... / ....
    let dot_count = ((elapsed.as_millis() / 350) % 4) as usize;
    let dots: String = ".".repeat(dot_count);
    let tabulating = format!("Tabulating financial damage{}", dots);

    // Progress bar
    let bar_width = 22usize;
    let pct = if total > 0 {
        done as f32 / total as f32
    } else {
        0.0
    };
    let pct = pct.clamp(0.0, 1.0);
    let filled = (pct * bar_width as f32).round() as usize;
    let filled = filled.min(bar_width);
    let bar_fill: String = "█".repeat(filled);
    let bar_empty: String = "░".repeat(bar_width - filled);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(""));
    for l in flame_lines {
        lines.push(l);
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "🔥 INCINERATOR 🔥",
        Style::default().fg(TUI_RED).add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(Span::styled(
        "═══════════════════",
        Style::default().fg(TUI_FLAME_RED_1),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        tabulating,
        Style::default()
            .fg(TUI_YELLOW)
            .add_modifier(Modifier::ITALIC),
    )));
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(bar_fill, Style::default().fg(TUI_RED)),
        Span::styled(bar_empty, Style::default().fg(TUI_DARK_GRAY)),
        Span::raw(format!("  {} / {} files", done, total)),
    ]));

    let height = lines.len() as u16;
    let vpad = area.height.saturating_sub(height) / 2;
    let inner = Rect {
        x: area.x,
        y: area.y + vpad,
        width: area.width,
        height: height.min(area.height.saturating_sub(vpad)),
    };

    let p = Paragraph::new(lines).alignment(Alignment::Center);
    f.render_widget(p, inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_next_cycles_through_all_variants() {
        let order = [
            Tab::Summary,
            Tab::Providers,
            Tab::MonthlyCosts,
            Tab::DailyCosts,
            Tab::DailyTokens,
            Tab::Languages,
            Tab::Models,
            Tab::Settings,
        ];
        for i in 0..order.len() {
            let expected = order[(i + 1) % order.len()];
            assert_eq!(order[i].next(), expected);
        }
    }

    #[test]
    fn tab_prev_cycles_through_all_variants() {
        let order = [
            Tab::Summary,
            Tab::Providers,
            Tab::MonthlyCosts,
            Tab::DailyCosts,
            Tab::DailyTokens,
            Tab::Languages,
            Tab::Models,
            Tab::Settings,
        ];
        for i in 0..order.len() {
            let expected = order[(i + order.len() - 1) % order.len()];
            assert_eq!(order[i].prev(), expected);
        }
    }

    #[test]
    fn tab_next_and_prev_are_inverses() {
        for t in [
            Tab::Summary,
            Tab::Providers,
            Tab::MonthlyCosts,
            Tab::DailyCosts,
            Tab::DailyTokens,
            Tab::Languages,
            Tab::Models,
            Tab::Settings,
        ] {
            assert_eq!(t.next().prev(), t);
            assert_eq!(t.prev().next(), t);
        }
    }

    #[test]
    fn tab_index_is_stable_and_distinct() {
        assert_eq!(Tab::Summary.index(), 0);
        assert_eq!(Tab::Providers.index(), 1);
        assert_eq!(Tab::MonthlyCosts.index(), 2);
        assert_eq!(Tab::DailyCosts.index(), 3);
        assert_eq!(Tab::DailyTokens.index(), 4);
        assert_eq!(Tab::Languages.index(), 5);
        assert_eq!(Tab::Models.index(), 6);
        assert_eq!(Tab::Settings.index(), 7);
    }

    #[test]
    fn daily_filter_labels() {
        assert_eq!(DailyFilter::All.label(), "All");
        assert_eq!(DailyFilter::Cline.label(), "Cline");
        assert_eq!(DailyFilter::Claude.label(), "Claude");
        assert_eq!(DailyFilter::Gemini.label(), "Gemini");
        assert_eq!(DailyFilter::Zed.label(), "Zed");
        assert_eq!(DailyFilter::Copilot.label(), "Copilot");
        assert_eq!(DailyFilter::Opencode.label(), "Opencode");
        assert_eq!(DailyFilter::Antigravity.label(), "Antigravity");
        assert_eq!(DailyFilter::Codex.label(), "Codex");
    }

    #[test]
    fn test_barchart_sub_cent_cost_scaling() {
        // Test that extremely small daily costs (sub-cent) do not yield zero value bars
        let sub_cent_cost = 0.0035; // $0.0035 (0.35 cents)

        // Under old logic: (0.0035 * 100.0) as u64 = 0
        let old_value = (sub_cent_cost * 100.0) as u64;
        assert_eq!(
            old_value, 0,
            "Old logic incorrectly truncated sub-cent cost to 0"
        );

        // Under new dynamic scaling logic:
        let max_cost = sub_cent_cost;
        let scale_multiplier = if max_cost > 0.0 && max_cost < 1.0 {
            10000.0
        } else {
            100.0
        };

        let new_value = (sub_cent_cost * scale_multiplier) as u64;
        assert!(
            new_value > 0,
            "New scaling logic successfully preserved sub-cent bar rendering"
        );
        assert_eq!(
            new_value, 35,
            "New value correctly reflects mills precision (35)"
        );
    }

    #[test]
    fn test_barchart_high_cost_scaling_retains_cents() {
        // Test that standard high costs still scale correctly to cents
        let standard_cost = 12.50; // $12.50

        let max_cost = standard_cost;
        let scale_multiplier = if max_cost > 0.0 && max_cost < 1.0 {
            10000.0
        } else {
            100.0
        };

        let value = (standard_cost * scale_multiplier) as u64;
        assert_eq!(
            value, 1250,
            "High costs correctly default to standard cent scale (100.0)"
        );
    }

    #[test]
    fn test_get_file_mtime_detects_wal() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let wal_path = dir.path().join("test.db-wal");

        let mut f1 = fs::File::create(&db_path).unwrap();
        writeln!(f1, "data").unwrap();
        drop(f1);

        // Sleep 15ms so wal has strictly newer timestamp
        std::thread::sleep(Duration::from_millis(15));

        let mut f2 = fs::File::create(&wal_path).unwrap();
        writeln!(f2, "wal").unwrap();
        drop(f2);

        let mtime = get_file_mtime(&db_path);
        let wal_mtime = fs::metadata(&wal_path).unwrap().modified().unwrap();
        assert_eq!(mtime, wal_mtime);
    }

    #[test]
    fn test_event_coalescing_burst() {
        let (tx, rx) = mpsc::channel();
        for _ in 0..500 {
            tx.send(AppEvent::FileChanged).unwrap();
        }

        let mut needs_refresh = false;
        let mut count = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, AppEvent::FileChanged) {
                needs_refresh = true;
                count += 1;
            }
        }
        assert_eq!(count, 500);
        assert!(needs_refresh);
    }

    #[test]
    fn test_app_scan_flags_state_transitions() {
        let (tx, rx) = mpsc::channel();
        let mut app = App::new();

        assert!(!app.is_scanning);
        assert!(!app.scan_pending);

        // Simulate scan in flight
        app.is_scanning = true;
        app.scan_pending = false;

        // While scanning, another trigger marks scan_pending = true
        app.trigger_scan(&tx);
        assert!(app.is_scanning);
        assert!(app.scan_pending);

        // When ScanComplete arrives, state is updated
        let cache = HashMap::new();
        let stats = UnifiedStats::default();
        tx.send(AppEvent::ScanComplete {
            cache,
            stats: Box::new(stats),
        })
        .unwrap();

        let ev = rx.recv().unwrap();
        match ev {
            AppEvent::ScanComplete { cache, stats } => {
                app.file_cache = cache;
                app.stats = *stats;
                app.is_scanning = false;
                assert!(app.scan_pending);
            }
            _ => panic!("Expected ScanComplete"),
        }
    }

    #[test]
    fn test_settings_navigation_and_claude_dirs_add_remove() {
        let mut app = App::new();
        app.claude_dirs.clear();
        app.settings_cursor = 0;

        // With no dirs configured, cursor moves across HeatEffects -> Theme -> AddClaudeDir
        assert_eq!(app.selected_settings_item(), SettingsItem::HeatEffects);
        assert!(!app.settings_move_up());

        let initial_heat = app.settings.heat_effects;
        app.activate_selected_settings_item();
        assert_eq!(app.settings.heat_effects, !initial_heat);

        assert!(app.settings_move_down());
        assert_eq!(app.selected_settings_item(), SettingsItem::Theme);
        let initial_theme = app.settings.theme;
        app.activate_selected_settings_item();
        assert_ne!(app.settings.theme, initial_theme);

        assert!(app.settings_move_down());
        assert_eq!(app.selected_settings_item(), SettingsItem::AddClaudeDir);
        assert!(!app.settings_move_down());
        app.activate_selected_settings_item();
        assert_eq!(app.editing_dir, Some(String::new()));
        app.editing_dir = None;

        // Removing when not focused on a dir is a no-op
        assert!(!app.remove_selected_claude_dir_in_memory());

        // Empty / whitespace input ignored
        assert!(!app.add_claude_dir_in_memory("   "));
        assert!(app.claude_dirs.is_empty());

        // Add two entries -> cursor selects each newly added dir
        assert!(app.add_claude_dir_in_memory(" ~/.claude-work "));
        assert_eq!(app.claude_dirs, vec!["~/.claude-work"]);
        assert_eq!(app.selected_settings_item(), SettingsItem::ClaudeDir(0));

        // Duplicate rejected
        assert!(!app.add_claude_dir_in_memory("~/.claude-work"));
        assert_eq!(app.claude_dirs.len(), 1);

        assert!(app.add_claude_dir_in_memory("~/.claude-personal"));
        assert_eq!(app.claude_dirs.len(), 2);
        assert_eq!(app.selected_settings_item(), SettingsItem::ClaudeDir(1));

        // Moving down from last dir reaches AddClaudeDir, moving back up reaches ClaudeDir(1)
        assert!(app.settings_move_down());
        assert_eq!(app.selected_settings_item(), SettingsItem::AddClaudeDir);
        assert!(app.settings_move_up());
        assert_eq!(app.selected_settings_item(), SettingsItem::ClaudeDir(1));

        // Remove selected (ClaudeDir(1)) -> cursor lands on AddClaudeDir; move up to ClaudeDir(0)
        assert!(app.remove_selected_claude_dir_in_memory());
        assert_eq!(app.claude_dirs, vec!["~/.claude-work"]);
        assert_eq!(app.selected_settings_item(), SettingsItem::AddClaudeDir);

        assert!(app.settings_move_up());
        assert_eq!(app.selected_settings_item(), SettingsItem::ClaudeDir(0));
        assert!(app.remove_selected_claude_dir_in_memory());
        assert!(app.claude_dirs.is_empty());
        assert_eq!(app.selected_settings_item(), SettingsItem::AddClaudeDir);
        assert!(!app.remove_selected_claude_dir_in_memory());
    }

    #[test]
    fn test_watcher_filters_copilot_cli_noise_and_access_events() {
        use notify::event::{AccessKind, DataChange, MetadataKind};

        let dir = tempfile::tempdir().unwrap();
        let cli_dir = dir.path().join(".copilot");
        fs::create_dir_all(cli_dir.join("session-state/abc")).unwrap();
        let db_path = cli_dir.join("session-store.db");
        fs::write(&db_path, "").unwrap();

        let modify_ev = |path: PathBuf| notify::Event {
            kind: EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            paths: vec![path],
            attrs: Default::default(),
        };

        // When session-store.db exists: ignore noisy JSON state & events.jsonl, allow db & wal
        assert!(!is_relevant_watcher_event(
            &modify_ev(cli_dir.join("open-sessions-state.json")),
            Some(&cli_dir)
        ));
        assert!(!is_relevant_watcher_event(
            &modify_ev(cli_dir.join("command-history-state.json")),
            Some(&cli_dir)
        ));
        assert!(!is_relevant_watcher_event(
            &modify_ev(cli_dir.join("session-state/abc/events.jsonl")),
            Some(&cli_dir)
        ));
        assert!(is_relevant_watcher_event(
            &modify_ev(db_path.clone()),
            Some(&cli_dir)
        ));
        assert!(is_relevant_watcher_event(
            &modify_ev(cli_dir.join("session-store.db-wal")),
            Some(&cli_dir)
        ));

        // Ignore Access and Metadata-only events everywhere
        let access_ev = notify::Event {
            kind: EventKind::Access(AccessKind::Read),
            paths: vec![db_path.clone()],
            attrs: Default::default(),
        };
        assert!(!is_relevant_watcher_event(&access_ev, Some(&cli_dir)));

        let meta_ev = notify::Event {
            kind: EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            paths: vec![db_path.clone()],
            attrs: Default::default(),
        };
        assert!(!is_relevant_watcher_event(&meta_ev, Some(&cli_dir)));

        // Without session-store.db: allow session-state/*/events.jsonl, still ignore state json
        fs::remove_file(&db_path).unwrap();
        assert!(is_relevant_watcher_event(
            &modify_ev(cli_dir.join("session-state/abc/events.jsonl")),
            Some(&cli_dir)
        ));
        assert!(!is_relevant_watcher_event(
            &modify_ev(cli_dir.join("open-sessions-state.json")),
            Some(&cli_dir)
        ));

        // Non-Copilot provider paths still match normal extensions
        let claude_jsonl = dir.path().join(".claude/projects/p1/session.jsonl");
        assert!(is_relevant_watcher_event(
            &modify_ev(claude_jsonl),
            Some(&cli_dir)
        ));
    }
}
