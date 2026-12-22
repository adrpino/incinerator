use chrono::{DateTime, Local};
use rusqlite::{Connection, OpenFlags, Row};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use crate::colors::*;
use crate::format::{format_float_with_commas, format_int_with_commas};
use crate::languages::LanguageAnalyzer;
use crate::pricing::get_pricing;
use crate::viz::{TokenStats, print_cost_bar, print_token_bar};

const MSG_TAIL_WINDOW: i64 = 64;
const PART_TAIL_WINDOW: i64 = 128;
const MAX_PENDING_MESSAGES: usize = 64;
const PENDING_MESSAGE_TTL_MS: i64 = 6 * 60 * 60 * 1000;

#[derive(Default, Clone)]
pub struct OpencodeStats {
    pub daily_costs: BTreeMap<String, f64>,
    pub monthly_costs: BTreeMap<String, f64>,
    pub total_cost: f64,
    pub daily_stats: BTreeMap<String, TokenStats>,
    pub monthly_stats: BTreeMap<String, TokenStats>,
    pub model_stats: HashMap<String, TokenStats>,
    pub sessions_found: usize,
    pub languages: LanguageAnalyzer,
}

#[derive(Default, Clone)]
pub struct OpencodeCacheState {
    pub checkpoint_msg_rowid: i64,
    pub checkpoint_part_rowid: i64,
    pub checkpoint_v2_msg_rowid: i64,
    pub checkpoint_v2_part_rowid: i64,
    pub checkpoint_sessions: HashSet<String>,
    pub checkpoint_stats: OpencodeStats,
    pub pending_msg_rowids: BTreeSet<i64>,
    pub pending_v2_msg_rowids: BTreeSet<i64>,
}

#[allow(dead_code)]
#[derive(Deserialize, Debug)]
pub struct OpencodeModelJson {
    pub id: String,
    #[serde(rename = "providerID")]
    pub provider_id: Option<String>,
}

#[derive(Deserialize, Default)]
struct OpencodeCacheTokens {
    #[serde(default)]
    read: Option<i64>,
    #[serde(default)]
    write: Option<i64>,
}

#[derive(Deserialize, Default)]
struct OpencodeTokens {
    #[serde(default)]
    input: Option<i64>,
    #[serde(default)]
    output: Option<i64>,
    #[serde(default)]
    reasoning: Option<i64>,
    #[serde(default)]
    cache: Option<OpencodeCacheTokens>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OpencodeModelField {
    Str(String),
    Obj {
        #[serde(default)]
        id: Option<String>,
        #[serde(rename = "modelID", default)]
        model_id: Option<String>,
    },
    Other(serde_json::Value),
}

impl OpencodeModelField {
    fn into_model_name(self) -> String {
        match self {
            OpencodeModelField::Str(s) => parse_model_id(&s),
            OpencodeModelField::Obj { id, model_id } => {
                id.or(model_id).unwrap_or_else(|| "unknown".to_string())
            }
            OpencodeModelField::Other(val) => {
                if let Some(s) = val.as_str() {
                    parse_model_id(s)
                } else if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
                    id.to_string()
                } else if let Some(id) = val.get("modelID").and_then(|v| v.as_str()) {
                    id.to_string()
                } else {
                    "unknown".to_string()
                }
            }
        }
    }
}

#[derive(Deserialize, Default)]
struct OpencodeMessageTime {
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    completed: Option<i64>,
}

#[derive(Deserialize)]
struct OpencodeMessageData {
    #[serde(default)]
    role: Option<String>,
    #[serde(rename = "modelID", default)]
    model_id: Option<OpencodeModelField>,
    #[serde(default)]
    model: Option<OpencodeModelField>,
    #[serde(default)]
    cost: Option<f64>,
    #[serde(default)]
    tokens: Option<OpencodeTokens>,
    #[serde(default)]
    time: Option<OpencodeMessageTime>,
    #[serde(default)]
    finish: Option<String>,
    #[serde(default)]
    error: Option<serde_json::Value>,
    #[serde(default)]
    status: Option<String>,
}

pub fn get_opencode_db_path() -> Option<PathBuf> {
    let base = dirs::home_dir()?;
    let path = base.join(".local/share/opencode/opencode.db");
    if path.exists() { Some(path) } else { None }
}

pub fn open_readonly_connection(db_path: &Path) -> Option<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(db_path, flags)
        .or_else(|_| Connection::open(db_path))
        .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    let _ = conn.execute_batch("PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 2147483648;");
    Some(conn)
}

pub fn parse_model_id(raw: &str) -> String {
    if !raw.starts_with('{') {
        return raw.to_string();
    }
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) {
        if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
            return id.to_string();
        }
        if let Some(id) = val.get("modelID").and_then(|v| v.as_str()) {
            return id.to_string();
        }
    }
    "unknown".to_string()
}

pub fn parse_opencode_db() -> Option<OpencodeStats> {
    let db_path = get_opencode_db_path()?;
    parse_opencode_db_at(db_path)
}

pub fn parse_opencode_db_at(db_path: PathBuf) -> Option<OpencodeStats> {
    let conn = open_readonly_connection(&db_path)?;
    parse_opencode_connection(&conn)
}

#[allow(dead_code)]
pub fn parse_opencode_db_incremental(
    db_path: &Path,
    prev: Option<&OpencodeCacheState>,
) -> Option<(OpencodeStats, OpencodeCacheState)> {
    let conn = open_readonly_connection(db_path)?;
    parse_opencode_connection_incremental(&conn, prev)
}

pub fn parse_opencode_connection(conn: &Connection) -> Option<OpencodeStats> {
    let (stats, _) = parse_opencode_connection_incremental(conn, None)?;
    Some(stats)
}

pub fn parse_opencode_connection_incremental(
    conn: &Connection,
    prev: Option<&OpencodeCacheState>,
) -> Option<(OpencodeStats, OpencodeCacheState)> {
    parse_opencode_connection_incremental_with_progress(conn, prev, None)
}

pub fn count_opencode_sessions(db_path: &Path) -> usize {
    let Some(conn) = open_readonly_connection(db_path) else {
        return 1;
    };
    count_opencode_sessions_conn(&conn)
}

pub fn count_opencode_sessions_conn(conn: &Connection) -> usize {
    let mut total = 0usize;

    if let Ok(count) = conn.query_row("SELECT COUNT(*) FROM session", [], |r| r.get::<_, i64>(0)) {
        if count > 0 {
            total += count as usize;
        }
    } else if let Ok(count) =
        conn.query_row("SELECT COUNT(DISTINCT session_id) FROM message", [], |r| {
            r.get::<_, i64>(0)
        })
    {
        if count > 0 {
            total += count as usize;
        }
    }

    if let Ok(count) = conn.query_row("SELECT COUNT(*) FROM session_v2", [], |r| {
        r.get::<_, i64>(0)
    }) {
        if count > 0 {
            total += count as usize;
        }
    } else if let Ok(count) = conn.query_row(
        "SELECT COUNT(DISTINCT session_id) FROM session_message",
        [],
        |r| r.get::<_, i64>(0),
    ) {
        if count > 0 {
            total += count as usize;
        }
    }

    total.max(1)
}

pub fn parse_opencode_db_incremental_with_progress(
    db_path: &Path,
    prev: Option<&OpencodeCacheState>,
    progress: Option<(&AtomicU32, u32)>,
) -> Option<(OpencodeStats, OpencodeCacheState)> {
    let conn = open_readonly_connection(db_path)?;
    parse_opencode_connection_incremental_with_progress(&conn, prev, progress)
}

pub fn parse_opencode_connection_incremental_with_progress(
    conn: &Connection,
    prev: Option<&OpencodeCacheState>,
    progress: Option<(&AtomicU32, u32)>,
) -> Option<(OpencodeStats, OpencodeCacheState)> {
    parse_opencode_connection_with_path(conn, prev, progress)
}

struct OpencodeProgressTracker<'a> {
    counter: Option<&'a AtomicU32>,
    total_units: u32,
    emitted_units: u32,
    msg_start: i64,
    msg_span: i64,
    part_start: i64,
    part_span: i64,
}

impl<'a> OpencodeProgressTracker<'a> {
    fn new(
        progress: Option<(&'a AtomicU32, u32)>,
        msg_start: i64,
        msg_end: i64,
        part_start: i64,
        part_end: i64,
    ) -> Self {
        let (counter, total_units) = match progress {
            Some((c, t)) => (Some(c), t),
            None => (None, 0),
        };
        Self {
            counter,
            total_units,
            emitted_units: 0,
            msg_start,
            msg_span: (msg_end - msg_start).max(0),
            part_start,
            part_span: (part_end - part_start).max(0),
        }
    }

    fn update_fraction(&mut self, frac: f64) {
        let Some(counter) = self.counter else {
            return;
        };
        if self.total_units == 0 {
            return;
        }
        let clamped = frac.clamp(0.0, 1.0);
        let max_in_flight = self.total_units.saturating_sub(1);
        let target = ((clamped * self.total_units as f64).floor() as u32).min(max_in_flight);
        if target > self.emitted_units {
            let delta = target - self.emitted_units;
            counter.fetch_add(delta, Ordering::Relaxed);
            self.emitted_units = target;
        }
    }

    fn on_message_rowid(&mut self, rowid: i64) {
        if self.msg_span <= 0 {
            return;
        }
        let msg_frac = ((rowid - self.msg_start) as f64 / self.msg_span as f64).clamp(0.0, 1.0);
        let overall = if self.part_span > 0 {
            msg_frac * 0.65
        } else {
            msg_frac
        };
        self.update_fraction(overall);
    }

    fn on_part_rowid(&mut self, rowid: i64) {
        if self.part_span <= 0 {
            return;
        }
        let part_frac = ((rowid - self.part_start) as f64 / self.part_span as f64).clamp(0.0, 1.0);
        let overall = if self.msg_span > 0 {
            0.65 + part_frac * 0.35
        } else {
            part_frac
        };
        self.update_fraction(overall);
    }

    fn on_fallback_session(&mut self) {
        let Some(counter) = self.counter else {
            return;
        };
        let max_in_flight = self.total_units.saturating_sub(1);
        if self.emitted_units < max_in_flight {
            counter.fetch_add(1, Ordering::Relaxed);
            self.emitted_units += 1;
        }
    }

    fn finish(&mut self) {
        if let Some(counter) = self.counter {
            if self.emitted_units < self.total_units {
                counter.fetch_add(self.total_units - self.emitted_units, Ordering::Relaxed);
                self.emitted_units = self.total_units;
            }
        }
    }
}

struct InFlightMessage {
    rowid: i64,
    is_compaction: bool,
    msg: OpencodeMessageData,
    session_id: Option<String>,
    time_created: i64,
}

struct PendingCheckpointCtx<'a> {
    pending_rowids: &'a mut BTreeSet<i64>,
    in_flight: &'a mut Vec<InFlightMessage>,
    latest_time_ms: i64,
}

fn is_message_in_flight(msg: &OpencodeMessageData, time_created: i64, latest_time_ms: i64) -> bool {
    let created_ms = msg.time.as_ref().and_then(|t| t.created).unwrap_or(0);
    if created_ms <= 0 {
        return false;
    }
    let is_completed = msg.time.as_ref().and_then(|t| t.completed).is_some()
        || msg.finish.is_some()
        || msg.error.is_some()
        || matches!(
            msg.status.as_deref(),
            Some("completed" | "failed" | "error" | "cancelled")
        );
    if is_completed {
        return false;
    }
    let ref_created = if time_created > 0 {
        time_created
    } else {
        created_ms
    };
    latest_time_ms.saturating_sub(ref_created) <= PENDING_MESSAGE_TTL_MS
}

fn compute_opencode_cost(
    recorded_cost: Option<f64>,
    model_name: &str,
    tokens_in: i64,
    tokens_out_total: i64,
    cache_read: i64,
    cache_write: i64,
) -> f64 {
    if let Some(c) = recorded_cost {
        if c > 0.0 {
            return c;
        }
    }
    let has_tokens = tokens_in > 0 || tokens_out_total > 0 || cache_read > 0 || cache_write > 0;
    if !has_tokens || model_name == "unknown" || model_name.to_ascii_lowercase().contains("ollama")
    {
        return 0.0;
    }
    let pricing = get_pricing(model_name, tokens_in);
    (tokens_in as f64 * pricing.input
        + tokens_out_total as f64 * pricing.output
        + cache_read as f64 * pricing.cache_read
        + cache_write as f64 * pricing.cache_write)
        / 1_000_000.0
}

fn record_assistant_message(
    msg: OpencodeMessageData,
    session_id: Option<String>,
    time_created: i64,
    stats: &mut OpencodeStats,
    unique_sessions: &mut HashSet<String>,
) {
    if let Some(sid) = session_id {
        unique_sessions.insert(sid);
    }

    let tokens = msg.tokens.unwrap_or_default();
    let tokens_in = tokens.input.unwrap_or(0);
    let tokens_out = tokens.output.unwrap_or(0);
    let tokens_reasoning = tokens.reasoning.unwrap_or(0);
    let out_total = tokens_out + tokens_reasoning;
    let cache = tokens.cache.unwrap_or_default();
    let cache_read = cache.read.unwrap_or(0);
    let cache_write = cache.write.unwrap_or(0);

    let model_name = msg
        .model_id
        .or(msg.model)
        .map(OpencodeModelField::into_model_name)
        .unwrap_or_else(|| "unknown".to_string());

    let cost = compute_opencode_cost(
        msg.cost,
        &model_name,
        tokens_in,
        out_total,
        cache_read,
        cache_write,
    );

    let dt = DateTime::from_timestamp(
        time_created / 1000,
        ((time_created % 1000) * 1_000_000) as u32,
    )
    .map(|dt| dt.with_timezone(&Local))
    .unwrap_or_else(Local::now);

    let date_key = dt.format("%Y-%m-%d").to_string();
    let month_key = dt.format("%Y-%m").to_string();

    *stats.daily_costs.entry(date_key.clone()).or_insert(0.0) += cost;
    *stats.monthly_costs.entry(month_key.clone()).or_insert(0.0) += cost;
    stats.total_cost += cost;

    let entry = TokenStats {
        in_tokens: tokens_in,
        out_tokens: out_total,
        cache_read_tokens: cache_read,
        cache_create_tokens: cache_write,
    };

    stats.daily_stats.entry(date_key).or_default().add(&entry);
    stats
        .monthly_stats
        .entry(month_key)
        .or_default()
        .add(&entry);
    stats.model_stats.entry(model_name).or_default().add(&entry);
}

fn resolve_pending_messages(
    conn: &Connection,
    cache_state: &mut OpencodeCacheState,
    in_flight: &mut Vec<InFlightMessage>,
    latest_time_ms: i64,
) {
    if cache_state.pending_msg_rowids.is_empty() {
        return;
    }

    let Ok(mut stmt) = conn.prepare(
        "SELECT session_id, data, time_created \
         FROM message \
         WHERE rowid = ?1 AND LENGTH(data) < 65536",
    ) else {
        return;
    };

    let rowids: Vec<i64> = cache_state.pending_msg_rowids.iter().copied().collect();
    for rowid in rowids {
        let row_res = stmt.query_row([rowid], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        });

        let Ok((session_id, data_str, time_created)) = row_res else {
            cache_state.pending_msg_rowids.remove(&rowid);
            continue;
        };

        let Ok(msg) = serde_json::from_str::<OpencodeMessageData>(&data_str) else {
            cache_state.pending_msg_rowids.remove(&rowid);
            continue;
        };

        if msg.role.as_deref() != Some("assistant") {
            cache_state.pending_msg_rowids.remove(&rowid);
            continue;
        }

        if is_message_in_flight(&msg, time_created, latest_time_ms) {
            in_flight.push(InFlightMessage {
                rowid,
                is_compaction: false,
                msg,
                session_id,
                time_created,
            });
        } else {
            cache_state.pending_msg_rowids.remove(&rowid);
            record_assistant_message(
                msg,
                session_id,
                time_created,
                &mut cache_state.checkpoint_stats,
                &mut cache_state.checkpoint_sessions,
            );
        }
    }
}

fn scan_message_range(
    conn: &Connection,
    start_rowid: i64,
    end_rowid: i64,
    stats: &mut OpencodeStats,
    unique_sessions: &mut HashSet<String>,
    tracker: &mut OpencodeProgressTracker<'_>,
    mut pending_ctx: Option<PendingCheckpointCtx<'_>>,
) -> bool {
    if end_rowid <= start_rowid {
        return true;
    }

    let Ok(mut stmt) = conn.prepare(
        "SELECT rowid, session_id, data, time_created \
         FROM message \
         WHERE rowid > ?1 AND rowid <= ?2 \
           AND LENGTH(data) < 65536 \
           AND (data GLOB '{\"role\":\"assistant\"*' OR json_extract(data, '$.role') = 'assistant')",
    ) else {
        return false;
    };

    let Ok(rows) = stmt.query_map([start_rowid, end_rowid], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    }) else {
        return false;
    };

    for row in rows.flatten() {
        let (rowid, session_id, data_str, time_created) = row;
        tracker.on_message_rowid(rowid);
        let Ok(msg) = serde_json::from_str::<OpencodeMessageData>(&data_str) else {
            continue;
        };
        if msg.role.as_deref() != Some("assistant") {
            continue;
        }

        if let Some(ref mut ctx) = pending_ctx {
            if is_message_in_flight(&msg, time_created, ctx.latest_time_ms) {
                ctx.pending_rowids.insert(rowid);
                ctx.in_flight.push(InFlightMessage {
                    rowid,
                    is_compaction: false,
                    msg,
                    session_id,
                    time_created,
                });
                continue;
            }
        }

        record_assistant_message(msg, session_id, time_created, stats, unique_sessions);
    }

    true
}

fn scan_part_range(
    conn: &Connection,
    start_rowid: i64,
    end_rowid: i64,
    languages: &mut LanguageAnalyzer,
    tracker: &mut OpencodeProgressTracker<'_>,
) {
    if end_rowid <= start_rowid {
        return;
    }

    let Ok(mut part_stmt) = conn.prepare(
        "SELECT \
         rowid, \
         COALESCE( \
           json_extract(data, '$.path'), \
           json_extract(data, '$.file_path'), \
           json_extract(data, '$.filePath'), \
           json_extract(data, '$.state.input.filePath'), \
           json_extract(data, '$.state.input.file_path'), \
           json_extract(data, '$.state.input.path') \
         ), \
         COALESCE( \
           json_extract(data, '$.bytes'), \
           json_extract(data, '$.size'), \
           LENGTH(json_extract(data, '$.content')), \
           LENGTH(json_extract(data, '$.patch')), \
           LENGTH(json_extract(data, '$.state.input.content')), \
           LENGTH(json_extract(data, '$.state.input.newString')), \
           LENGTH(json_extract(data, '$.state.input.new_string')), \
           0 \
         ) \
         FROM part \
         WHERE rowid > ?1 AND rowid <= ?2 \
           AND ( \
             data GLOB '{\"type\":\"patch\"*' \
             OR data GLOB '{\"type\":\"file\"*' \
             OR data GLOB '{\"type\":\"tool\",\"tool\":\"edit\"*' \
             OR data GLOB '{\"type\":\"tool\",\"tool\":\"write\"*' \
             OR (LENGTH(data) < 4096 AND json_extract(data, '$.type') IN ('patch', 'file', 'tool')) \
           )",
    ) else {
        return;
    };

    if let Ok(part_rows) = part_stmt.query_map([start_rowid, end_rowid], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, i64>(2)?,
        ))
    }) {
        for row in part_rows.flatten() {
            let (rowid, path_opt, bytes) = row;
            tracker.on_part_rowid(rowid);
            if let Some(p) = path_opt {
                languages.record_file_edit(&p, bytes.max(0) as usize);
            }
        }
    }
}

struct V2MessageRow {
    rowid: i64,
    session_id: Option<String>,
    msg_type: String,
    time_created: i64,
    msg: OpencodeMessageData,
}

const V2_MESSAGE_SELECT_SQL: &str = "\
    SELECT \
      rowid, \
      session_id, \
      type, \
      time_created, \
      COALESCE(json_extract(data, '$.modelID'), json_extract(data, '$.model')), \
      json_extract(data, '$.cost'), \
      json_extract(data, '$.tokens.input'), \
      json_extract(data, '$.tokens.output'), \
      json_extract(data, '$.tokens.reasoning'), \
      json_extract(data, '$.tokens.cache.read'), \
      json_extract(data, '$.tokens.cache.write'), \
      json_extract(data, '$.time.created'), \
      json_extract(data, '$.time.completed'), \
      json_extract(data, '$.finish'), \
      json_extract(data, '$.error') IS NOT NULL, \
      json_extract(data, '$.status') \
    FROM session_message";

fn read_v2_message_row(row: &Row<'_>) -> rusqlite::Result<V2MessageRow> {
    let rowid: i64 = row.get(0)?;
    let session_id: Option<String> = row.get(1)?;
    let msg_type: String = row.get(2)?;
    let time_created: i64 = row.get(3)?;
    let model_raw: Option<String> = row.get(4)?;
    let cost: Option<f64> = row.get(5)?;
    let tokens_in: Option<i64> = row.get(6)?;
    let tokens_out: Option<i64> = row.get(7)?;
    let tokens_reasoning: Option<i64> = row.get(8)?;
    let cache_read: Option<i64> = row.get(9)?;
    let cache_write: Option<i64> = row.get(10)?;
    let time_msg_created: Option<i64> = row.get(11)?;
    let time_msg_completed: Option<i64> = row.get(12)?;
    let finish: Option<String> = row.get(13)?;
    let has_error: bool = row.get(14)?;
    let status: Option<String> = row.get(15)?;

    let cache = if cache_read.is_some() || cache_write.is_some() {
        Some(OpencodeCacheTokens {
            read: cache_read,
            write: cache_write,
        })
    } else {
        None
    };

    let tokens = if tokens_in.is_some()
        || tokens_out.is_some()
        || tokens_reasoning.is_some()
        || cache.is_some()
    {
        Some(OpencodeTokens {
            input: tokens_in,
            output: tokens_out,
            reasoning: tokens_reasoning,
            cache,
        })
    } else {
        None
    };

    let time = if time_msg_created.is_some() || time_msg_completed.is_some() {
        Some(OpencodeMessageTime {
            created: time_msg_created,
            completed: time_msg_completed,
        })
    } else {
        None
    };

    let msg = OpencodeMessageData {
        role: None,
        model_id: model_raw.map(OpencodeModelField::Str),
        model: None,
        cost,
        tokens,
        time,
        finish,
        error: if has_error {
            Some(serde_json::Value::Bool(true))
        } else {
            None
        },
        status,
    };

    Ok(V2MessageRow {
        rowid,
        session_id,
        msg_type,
        time_created,
        msg,
    })
}

fn is_empty_compaction(msg: &OpencodeMessageData) -> bool {
    let has_cost = msg.cost.is_some_and(|c| c > 0.0);
    let has_tokens = msg.tokens.as_ref().is_some_and(|t| {
        t.input.unwrap_or(0) > 0
            || t.output.unwrap_or(0) > 0
            || t.reasoning.unwrap_or(0) > 0
            || t.cache
                .as_ref()
                .is_some_and(|c| c.read.unwrap_or(0) > 0 || c.write.unwrap_or(0) > 0)
    });
    !has_cost && !has_tokens
}

fn resolve_pending_v2_messages(
    conn: &Connection,
    cache_state: &mut OpencodeCacheState,
    in_flight: &mut Vec<InFlightMessage>,
    latest_time_ms: i64,
) {
    if cache_state.pending_v2_msg_rowids.is_empty() {
        return;
    }

    let sql = format!(
        "{} WHERE rowid = ?1 AND type IN ('assistant', 'compaction')",
        V2_MESSAGE_SELECT_SQL
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return;
    };

    let rowids: Vec<i64> = cache_state.pending_v2_msg_rowids.iter().copied().collect();
    for rowid in rowids {
        let Ok(parsed) = stmt.query_row([rowid], read_v2_message_row) else {
            cache_state.pending_v2_msg_rowids.remove(&rowid);
            continue;
        };

        let is_compaction = parsed.msg_type == "compaction";
        if is_message_in_flight(&parsed.msg, parsed.time_created, latest_time_ms) {
            in_flight.push(InFlightMessage {
                rowid: parsed.rowid,
                is_compaction,
                msg: parsed.msg,
                session_id: parsed.session_id,
                time_created: parsed.time_created,
            });
        } else {
            cache_state.pending_v2_msg_rowids.remove(&rowid);
            if is_compaction && is_empty_compaction(&parsed.msg) {
                continue;
            }
            record_assistant_message(
                parsed.msg,
                parsed.session_id,
                parsed.time_created,
                &mut cache_state.checkpoint_stats,
                &mut cache_state.checkpoint_sessions,
            );
        }
    }
}

fn scan_v2_message_range(
    conn: &Connection,
    (start_rowid, end_rowid): (i64, i64),
    stats: &mut OpencodeStats,
    unique_sessions: &mut HashSet<String>,
    tracker: &mut OpencodeProgressTracker<'_>,
    msg_progress_offset: i64,
    mut pending_ctx: Option<PendingCheckpointCtx<'_>>,
) -> bool {
    if end_rowid <= start_rowid {
        return true;
    }

    let sql = format!(
        "{} WHERE rowid > ?1 AND rowid <= ?2 AND type IN ('assistant', 'compaction')",
        V2_MESSAGE_SELECT_SQL
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return false;
    };

    let Ok(rows) = stmt.query_map([start_rowid, end_rowid], read_v2_message_row) else {
        return false;
    };

    for parsed in rows.flatten() {
        tracker.on_message_rowid(msg_progress_offset + parsed.rowid);
        let is_compaction = parsed.msg_type == "compaction";

        if let Some(ref mut ctx) = pending_ctx {
            if is_message_in_flight(&parsed.msg, parsed.time_created, ctx.latest_time_ms) {
                ctx.pending_rowids.insert(parsed.rowid);
                ctx.in_flight.push(InFlightMessage {
                    rowid: parsed.rowid,
                    is_compaction,
                    msg: parsed.msg,
                    session_id: parsed.session_id,
                    time_created: parsed.time_created,
                });
                continue;
            }
        }

        if is_compaction && is_empty_compaction(&parsed.msg) {
            continue;
        }

        record_assistant_message(
            parsed.msg,
            parsed.session_id,
            parsed.time_created,
            stats,
            unique_sessions,
        );
    }

    true
}

fn scan_v2_part_range(
    conn: &Connection,
    start_rowid: i64,
    end_rowid: i64,
    languages: &mut LanguageAnalyzer,
    tracker: &mut OpencodeProgressTracker<'_>,
    part_progress_offset: i64,
) {
    if end_rowid <= start_rowid {
        return;
    }

    let Ok(mut part_stmt) = conn.prepare(
        "SELECT \
         rowid, \
         COALESCE( \
           json_extract(data, '$.path'), \
           json_extract(data, '$.file_path'), \
           json_extract(data, '$.filePath'), \
           json_extract(data, '$.state.input.filePath'), \
           json_extract(data, '$.state.input.file_path'), \
           json_extract(data, '$.state.input.path') \
         ), \
         COALESCE( \
           json_extract(data, '$.bytes'), \
           json_extract(data, '$.size'), \
           LENGTH(json_extract(data, '$.content')), \
           LENGTH(json_extract(data, '$.patch')), \
           LENGTH(json_extract(data, '$.state.input.content')), \
           LENGTH(json_extract(data, '$.state.input.newString')), \
           LENGTH(json_extract(data, '$.state.input.new_string')), \
           0 \
         ) \
         FROM session_part \
         WHERE rowid > ?1 AND rowid <= ?2 \
           AND ( \
             (type = 'tool' AND ( \
               json_extract(data, '$.name') IN ('edit', 'write', 'patch', 'multiedit') \
               OR json_extract(data, '$.tool') IN ('edit', 'write', 'patch', 'multiedit') \
             )) \
             OR type IN ('patch', 'file') \
           )",
    ) else {
        return;
    };

    if let Ok(part_rows) = part_stmt.query_map([start_rowid, end_rowid], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, i64>(2)?,
        ))
    }) {
        for row in part_rows.flatten() {
            let (rowid, path_opt, bytes) = row;
            tracker.on_part_rowid(part_progress_offset + rowid);
            if let Some(p) = path_opt {
                languages.record_file_edit(&p, bytes.max(0) as usize);
            }
        }
    }
}

fn evict_excess_pending(
    pending_rowids: &mut BTreeSet<i64>,
    in_flight: &mut Vec<InFlightMessage>,
    checkpoint_stats: &mut OpencodeStats,
    checkpoint_sessions: &mut HashSet<String>,
) {
    while pending_rowids.len() > MAX_PENDING_MESSAGES {
        let Some(evicted_rowid) = pending_rowids.pop_first() else {
            break;
        };
        if let Some(pos) = in_flight
            .iter()
            .position(|item| item.rowid == evicted_rowid)
        {
            let evicted = in_flight.remove(pos);
            if evicted.is_compaction && is_empty_compaction(&evicted.msg) {
                continue;
            }
            record_assistant_message(
                evicted.msg,
                evicted.session_id,
                evicted.time_created,
                checkpoint_stats,
                checkpoint_sessions,
            );
        }
    }
}

fn scan_fallback_session_table(
    conn: &Connection,
    table_name: &str,
    stats: &mut OpencodeStats,
    tracker: &mut OpencodeProgressTracker<'_>,
) {
    let query = format!(
        "SELECT model, cost, tokens_input, tokens_output, tokens_reasoning, \
         tokens_cache_read, tokens_cache_write, time_created FROM {}",
        table_name
    );
    let Ok(mut stmt) = conn.prepare(&query) else {
        return;
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, f64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, i64>(7)?,
        ))
    }) else {
        return;
    };

    for row in rows.flatten() {
        tracker.on_fallback_session();
        let (
            model_json,
            raw_cost,
            tokens_in,
            tokens_out,
            tokens_reasoning,
            cache_read,
            cache_write,
            time_created,
        ) = row;

        stats.sessions_found += 1;

        let model_name = model_json
            .as_deref()
            .map(parse_model_id)
            .unwrap_or_else(|| "unknown".to_string());
        let out_total = tokens_out + tokens_reasoning;
        let cost = compute_opencode_cost(
            Some(raw_cost),
            &model_name,
            tokens_in,
            out_total,
            cache_read,
            cache_write,
        );

        let dt = DateTime::from_timestamp(
            time_created / 1000,
            ((time_created % 1000) * 1_000_000) as u32,
        )
        .map(|dt| dt.with_timezone(&Local))
        .unwrap_or_else(Local::now);

        let date_key = dt.format("%Y-%m-%d").to_string();
        let month_key = dt.format("%Y-%m").to_string();

        *stats.daily_costs.entry(date_key.clone()).or_insert(0.0) += cost;
        *stats.monthly_costs.entry(month_key.clone()).or_insert(0.0) += cost;
        stats.total_cost += cost;

        let entry = TokenStats {
            in_tokens: tokens_in,
            out_tokens: out_total,
            cache_read_tokens: cache_read,
            cache_create_tokens: cache_write,
        };

        stats.daily_stats.entry(date_key).or_default().add(&entry);
        stats
            .monthly_stats
            .entry(month_key)
            .or_default()
            .add(&entry);
        stats.model_stats.entry(model_name).or_default().add(&entry);
    }
}

fn parse_opencode_connection_with_path(
    conn: &Connection,
    prev: Option<&OpencodeCacheState>,
    progress: Option<(&AtomicU32, u32)>,
) -> Option<(OpencodeStats, OpencodeCacheState)> {
    let max_msg_rowid_res: Result<i64, _> =
        conn.query_row("SELECT COALESCE(MAX(rowid), 0) FROM message", [], |r| {
            r.get(0)
        });
    let max_part_rowid: i64 = conn
        .query_row("SELECT COALESCE(MAX(rowid), 0) FROM part", [], |r| r.get(0))
        .unwrap_or(0);

    let max_v2_msg_rowid_res: Result<i64, _> = conn.query_row(
        "SELECT COALESCE(MAX(rowid), 0) FROM session_message",
        [],
        |r| r.get(0),
    );
    let max_v2_part_rowid: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(rowid), 0) FROM session_part",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let has_v1 = max_msg_rowid_res.is_ok();
    let has_v2 = max_v2_msg_rowid_res.is_ok();

    if has_v1 || has_v2 {
        let max_msg_rowid = max_msg_rowid_res.unwrap_or(0);
        let max_v2_msg_rowid = max_v2_msg_rowid_res.unwrap_or(0);

        let v1_latest_ms: i64 = if has_v1 && max_msg_rowid > 0 {
            conn.query_row(
                "SELECT time_created FROM message WHERE rowid = ?1",
                [max_msg_rowid],
                |r| r.get(0),
            )
            .unwrap_or(0)
        } else {
            0
        };
        let v2_latest_ms: i64 = if has_v2 && max_v2_msg_rowid > 0 {
            conn.query_row(
                "SELECT time_created FROM session_message WHERE rowid = ?1",
                [max_v2_msg_rowid],
                |r| r.get(0),
            )
            .unwrap_or(0)
        } else {
            0
        };
        let latest_time_ms = v1_latest_ms.max(v2_latest_ms).max(0);
        let latest_time_ms = if latest_time_ms > 0 {
            latest_time_ms
        } else {
            Local::now().timestamp_millis()
        };

        let mut cache_state = match prev {
            Some(p)
                if max_msg_rowid >= p.checkpoint_msg_rowid
                    && max_part_rowid >= p.checkpoint_part_rowid
                    && max_v2_msg_rowid >= p.checkpoint_v2_msg_rowid
                    && max_v2_part_rowid >= p.checkpoint_v2_part_rowid =>
            {
                p.clone()
            }
            _ => OpencodeCacheState::default(),
        };

        let total_msg_start =
            cache_state.checkpoint_msg_rowid + cache_state.checkpoint_v2_msg_rowid;
        let total_msg_end = max_msg_rowid + max_v2_msg_rowid;
        let total_part_start =
            cache_state.checkpoint_part_rowid + cache_state.checkpoint_v2_part_rowid;
        let total_part_end = max_part_rowid + max_v2_part_rowid;

        let mut tracker = OpencodeProgressTracker::new(
            progress,
            total_msg_start,
            total_msg_end,
            total_part_start,
            total_part_end,
        );

        let mut in_flight: Vec<InFlightMessage> = Vec::new();
        if has_v1 {
            resolve_pending_messages(conn, &mut cache_state, &mut in_flight, latest_time_ms);
        }
        let mut in_flight_v2: Vec<InFlightMessage> = Vec::new();
        if has_v2 {
            resolve_pending_v2_messages(conn, &mut cache_state, &mut in_flight_v2, latest_time_ms);
        }

        if has_v1 {
            let target_msg_cp = max_msg_rowid.saturating_sub(MSG_TAIL_WINDOW);
            if target_msg_cp > cache_state.checkpoint_msg_rowid {
                let prev_cp = cache_state.checkpoint_msg_rowid;
                scan_message_range(
                    conn,
                    prev_cp,
                    target_msg_cp,
                    &mut cache_state.checkpoint_stats,
                    &mut cache_state.checkpoint_sessions,
                    &mut tracker,
                    Some(PendingCheckpointCtx {
                        pending_rowids: &mut cache_state.pending_msg_rowids,
                        in_flight: &mut in_flight,
                        latest_time_ms,
                    }),
                );
                cache_state.checkpoint_msg_rowid = target_msg_cp;
            }
            evict_excess_pending(
                &mut cache_state.pending_msg_rowids,
                &mut in_flight,
                &mut cache_state.checkpoint_stats,
                &mut cache_state.checkpoint_sessions,
            );

            let target_part_cp = max_part_rowid.saturating_sub(PART_TAIL_WINDOW);
            if target_part_cp > cache_state.checkpoint_part_rowid {
                let prev_cp = cache_state.checkpoint_part_rowid;
                scan_part_range(
                    conn,
                    prev_cp,
                    target_part_cp,
                    &mut cache_state.checkpoint_stats.languages,
                    &mut tracker,
                );
                cache_state.checkpoint_part_rowid = target_part_cp;
            }
        }

        if has_v2 {
            let target_v2_msg_cp = max_v2_msg_rowid.saturating_sub(MSG_TAIL_WINDOW);
            if target_v2_msg_cp > cache_state.checkpoint_v2_msg_rowid {
                let prev_cp = cache_state.checkpoint_v2_msg_rowid;
                scan_v2_message_range(
                    conn,
                    (prev_cp, target_v2_msg_cp),
                    &mut cache_state.checkpoint_stats,
                    &mut cache_state.checkpoint_sessions,
                    &mut tracker,
                    max_msg_rowid,
                    Some(PendingCheckpointCtx {
                        pending_rowids: &mut cache_state.pending_v2_msg_rowids,
                        in_flight: &mut in_flight_v2,
                        latest_time_ms,
                    }),
                );
                cache_state.checkpoint_v2_msg_rowid = target_v2_msg_cp;
            }
            evict_excess_pending(
                &mut cache_state.pending_v2_msg_rowids,
                &mut in_flight_v2,
                &mut cache_state.checkpoint_stats,
                &mut cache_state.checkpoint_sessions,
            );

            let target_v2_part_cp = max_v2_part_rowid.saturating_sub(PART_TAIL_WINDOW);
            if target_v2_part_cp > cache_state.checkpoint_v2_part_rowid {
                let prev_cp = cache_state.checkpoint_v2_part_rowid;
                scan_v2_part_range(
                    conn,
                    prev_cp,
                    target_v2_part_cp,
                    &mut cache_state.checkpoint_stats.languages,
                    &mut tracker,
                    max_part_rowid,
                );
                cache_state.checkpoint_v2_part_rowid = target_v2_part_cp;
            }
        }

        let mut live_stats = cache_state.checkpoint_stats.clone();
        let mut live_sessions = cache_state.checkpoint_sessions.clone();

        for item in in_flight.into_iter().chain(in_flight_v2) {
            if item.is_compaction && is_empty_compaction(&item.msg) {
                continue;
            }
            record_assistant_message(
                item.msg,
                item.session_id,
                item.time_created,
                &mut live_stats,
                &mut live_sessions,
            );
        }

        if has_v1 && max_msg_rowid > cache_state.checkpoint_msg_rowid {
            scan_message_range(
                conn,
                cache_state.checkpoint_msg_rowid,
                max_msg_rowid,
                &mut live_stats,
                &mut live_sessions,
                &mut tracker,
                None,
            );
        }
        if has_v2 && max_v2_msg_rowid > cache_state.checkpoint_v2_msg_rowid {
            scan_v2_message_range(
                conn,
                (cache_state.checkpoint_v2_msg_rowid, max_v2_msg_rowid),
                &mut live_stats,
                &mut live_sessions,
                &mut tracker,
                max_msg_rowid,
                None,
            );
        }
        live_stats.sessions_found = live_sessions.len();

        if has_v1 && max_part_rowid > cache_state.checkpoint_part_rowid {
            scan_part_range(
                conn,
                cache_state.checkpoint_part_rowid,
                max_part_rowid,
                &mut live_stats.languages,
                &mut tracker,
            );
        }
        if has_v2 && max_v2_part_rowid > cache_state.checkpoint_v2_part_rowid {
            scan_v2_part_range(
                conn,
                cache_state.checkpoint_v2_part_rowid,
                max_v2_part_rowid,
                &mut live_stats.languages,
                &mut tracker,
                max_part_rowid,
            );
        }

        tracker.finish();
        return Some((live_stats, cache_state));
    }

    // Fallback to `session` and `session_v2` tables if message tables are not present
    let mut stats = OpencodeStats::default();
    let mut tracker =
        OpencodeProgressTracker::new(progress, 0, 0, 0, max_part_rowid + max_v2_part_rowid);
    scan_fallback_session_table(conn, "session", &mut stats, &mut tracker);
    scan_fallback_session_table(conn, "session_v2", &mut stats, &mut tracker);

    if max_part_rowid > 0 {
        scan_part_range(conn, 0, max_part_rowid, &mut stats.languages, &mut tracker);
    }
    if max_v2_part_rowid > 0 {
        scan_v2_part_range(
            conn,
            0,
            max_v2_part_rowid,
            &mut stats.languages,
            &mut tracker,
            max_part_rowid,
        );
    }

    tracker.finish();
    Some((stats, OpencodeCacheState::default()))
}

pub fn run_opencode_report() -> Option<(OpencodeStats, f64)> {
    let start = Instant::now();
    let stats = parse_opencode_db()?;
    let elapsed = start.elapsed().as_secs_f64();
    Some((stats, elapsed))
}

pub fn print_opencode_report(stats: &OpencodeStats, elapsed: f64, daily_days: usize) {
    println!("\n{}", "=".repeat(95));
    println!(
        "{}📊 OPENCODE USAGE & COST REPORT{}",
        TERM_HEADER, TERM_RESET
    );
    println!("{}", "=".repeat(95));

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

    println!("\n{}--- Monthly Token Usage ---{}", TERM_BOLD, TERM_RESET);
    let max_monthly = stats
        .monthly_stats
        .values()
        .map(|s| s.total())
        .max()
        .unwrap_or(0);
    for (month, s) in &stats.monthly_stats {
        print_token_bar(&format!("{:^10}", month), s, max_monthly, 35, true);
    }

    println!("\n{}--- Usage by Model ---{}", TERM_BOLD, TERM_RESET);
    let max_model = stats
        .model_stats
        .values()
        .map(|s| s.total())
        .max()
        .unwrap_or(0);
    let mut sorted_models: Vec<_> = stats.model_stats.iter().collect();
    sorted_models.sort_by_key(|b| std::cmp::Reverse(b.1.total()));
    for (model, s) in sorted_models {
        print_token_bar(
            &format!("{:<30}", model.get(..30).unwrap_or(model)),
            s,
            max_model,
            35,
            true,
        );
    }

    println!("\n{}=== FINANCIAL COSTS ==={}", TERM_HEADER, TERM_RESET);

    println!(
        "\n{}--- Daily Costs (Last {} Days) ---{}",
        TERM_BOLD, daily_days, TERM_RESET
    );
    let max_daily_cost = stats.daily_costs.values().copied().fold(0.0, f64::max);
    for (day, cost) in stats.daily_costs.iter().rev().take(daily_days) {
        print_cost_bar(&format!("{:<12}", day), *cost, max_daily_cost, 35);
    }

    println!("\n{}", "=".repeat(50));
    println!("{}GRAND TOTALS (OPENCODE){}", TERM_HEADER, TERM_RESET);
    println!("{}", "-".repeat(50));
    println!("{}Tokens:{}", TERM_BOLD, TERM_RESET);
    let in_sum: i64 = stats.monthly_stats.values().map(|s| s.in_tokens).sum();
    let out_sum: i64 = stats.monthly_stats.values().map(|s| s.out_tokens).sum();
    let cache_sum: i64 = stats
        .monthly_stats
        .values()
        .map(|s| s.cache_read_tokens)
        .sum();
    let cache_create_sum: i64 = stats
        .monthly_stats
        .values()
        .map(|s| s.cache_create_tokens)
        .sum();
    println!("  Input:        {:>12}", format_int_with_commas(in_sum));
    println!("  Output:       {:>12}", format_int_with_commas(out_sum));
    println!("  Cache Read:   {:>12}", format_int_with_commas(cache_sum));
    if cache_create_sum > 0 {
        println!(
            "  Cache Create: {:>12}",
            format_int_with_commas(cache_create_sum)
        );
    }
    println!("{}Cost:{}", TERM_BOLD, TERM_RESET);
    println!(
        "  {} ${}{}",
        TERM_GREEN,
        format_float_with_commas(stats.total_cost),
        TERM_RESET
    );
    println!("{}", "-".repeat(50));
    println!("{}Performance:{}", TERM_BOLD, TERM_RESET);
    println!("  Sessions Parsed: {}", stats.sessions_found);
    println!("  Parse Time:      {:.4} seconds", elapsed);
    println!("{}", "=".repeat(50));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_opencode_model_json_parsing() {
        // Test that our Model deserialization handles default formats correctly
        let raw_json = r#"{"id":"gemini-3.5-flash","providerID":"google","variant":"default"}"#;
        let parsed: Result<OpencodeModelJson, _> = serde_json::from_str(raw_json);

        assert!(parsed.is_ok());
        let model = parsed.unwrap();
        assert_eq!(model.id, "gemini-3.5-flash");
    }

    #[test]
    fn test_opencode_timestamp_arithmetic() {
        use chrono::{DateTime, Utc};
        // Verify epoch millisecond to UTC standard conversion logic
        let time_created: i64 = 1781514498227; // June 15, 2026

        let dt = DateTime::from_timestamp(
            time_created / 1000,
            ((time_created % 1000) * 1_000_000) as u32,
        )
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap();

        let date_key = dt.format("%Y-%m-%d").to_string();
        let month_key = dt.format("%Y-%m").to_string();

        assert_eq!(date_key, "2026-06-15");
        assert_eq!(month_key, "2026-06");
    }

    #[test]
    fn test_model_id_parsing() {
        // - Standard JSON: {"id": "gemini-3.5-flash", "providerID": "google"}
        assert_eq!(
            parse_model_id(r#"{"id": "gemini-3.5-flash", "providerID": "google"}"#),
            "gemini-3.5-flash"
        );

        // - Alternate JSON: {"modelID": "claude-3-5-sonnet", "provider": "anthropic"}
        assert_eq!(
            parse_model_id(r#"{"modelID": "claude-3-5-sonnet", "provider": "anthropic"}"#),
            "claude-3-5-sonnet"
        );

        // - Plain string: "gpt-4o"
        assert_eq!(parse_model_id("gpt-4o"), "gpt-4o");

        // - Fallback / Malformed: "{invalid_json" -> "unknown"
        assert_eq!(parse_model_id("{invalid_json"), "unknown");
    }

    #[test]
    fn test_timezone_consistency() {
        let time_created: i64 = 1781514498227; // June 15, 2026 epoch ms

        let dt = DateTime::from_timestamp(
            time_created / 1000,
            ((time_created % 1000) * 1_000_000) as u32,
        )
        .map(|dt| dt.with_timezone(&Local))
        .unwrap();

        let date_key = dt.format("%Y-%m-%d").to_string();
        let month_key = dt.format("%Y-%m").to_string();

        let expected_dt = DateTime::from_timestamp(
            time_created / 1000,
            ((time_created % 1000) * 1_000_000) as u32,
        )
        .map(|dt| dt.with_timezone(&Local))
        .unwrap();

        assert_eq!(date_key, expected_dt.format("%Y-%m-%d").to_string());
        assert_eq!(month_key, expected_dt.format("%Y-%m").to_string());
    }

    #[test]
    fn test_in_memory_opencode_db_parsing() {
        let conn = Connection::open_in_memory().unwrap();

        // 1. Create schema
        conn.execute(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                model TEXT,
                cost REAL,
                tokens_input INTEGER,
                tokens_output INTEGER,
                tokens_reasoning INTEGER,
                tokens_cache_read INTEGER,
                tokens_cache_write INTEGER,
                time_created INTEGER
            )",
            [],
        )
        .unwrap();

        conn.execute(
            "CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                data TEXT,
                time_created INTEGER,
                FOREIGN KEY(session_id) REFERENCES session(id)
            )",
            [],
        )
        .unwrap();

        conn.execute(
            "CREATE TABLE part (
                id TEXT PRIMARY KEY,
                message_id TEXT,
                data TEXT,
                time_created INTEGER,
                FOREIGN KEY(message_id) REFERENCES message(id)
            )",
            [],
        )
        .unwrap();

        // 2. Insert test data
        let day1_ms: i64 = 1781514498227; // June 15, 2026
        let day2_ms: i64 = 1781600898227; // June 16, 2026

        // Insert session
        conn.execute(
            "INSERT INTO session (id, model, cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write, time_created) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            (
                "session-1",
                "gemini-3.5-flash",
                0.0,
                0,
                0,
                0,
                0,
                0,
                day1_ms,
            ),
        )
        .unwrap();

        // Message 1 (Day 1) with reasoning tokens: input=100, output=100, reasoning=250, cost=0.001
        let message_data1 = serde_json::json!({
            "role": "assistant",
            "modelID": {
                "id": "gemini-3.5-flash",
                "providerID": "google"
            },
            "cost": 0.001,
            "tokens": {
                "input": 100,
                "output": 100,
                "reasoning": 250,
                "cache": {
                    "read": 10,
                    "write": 20
                }
            }
        })
        .to_string();

        conn.execute(
            "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            ("msg-1", "session-1", message_data1, day1_ms),
        )
        .unwrap();

        // Message 2 (Day 2) with reasoning tokens: input=200, output=150, reasoning=100, cost=0.002
        let message_data2 = serde_json::json!({
            "role": "assistant",
            "modelID": "gemini-3.5-flash",
            "cost": 0.002,
            "tokens": {
                "input": 200,
                "output": 150,
                "reasoning": 100,
                "cache": {
                    "read": 30,
                    "write": 40
                }
            }
        })
        .to_string();

        conn.execute(
            "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            ("msg-2", "session-1", message_data2, day2_ms),
        )
        .unwrap();

        // Part 1 (Day 1): type='patch', path='src/main.rs', bytes=150
        let part_data1 = serde_json::json!({
            "type": "patch",
            "path": "src/main.rs",
            "bytes": 150
        })
        .to_string();

        // Part 2 (Day 2): type='file', file_path='app.py', size=300
        let part_data2 = serde_json::json!({
            "type": "file",
            "file_path": "app.py",
            "size": 300
        })
        .to_string();

        conn.execute(
            "INSERT INTO part (id, message_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            ("part-1", "msg-1", part_data1, day1_ms),
        )
        .unwrap();

        conn.execute(
            "INSERT INTO part (id, message_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            ("part-2", "msg-2", part_data2, day2_ms),
        )
        .unwrap();

        // Parse and verify
        let stats =
            parse_opencode_connection(&conn).expect("Should successfully parse in-memory db");

        // Verify sessions found (we inserted messages for 1 unique session)
        assert_eq!(stats.sessions_found, 1);

        // Verify grand totals
        assert_eq!(stats.total_cost, 0.003);

        // Verify model stats: out_tokens should sum output + reasoning for both messages
        // Msg 1: 100 output + 250 reasoning = 350 out_tokens
        // Msg 2: 150 output + 100 reasoning = 250 out_tokens
        // Total: 600 out_tokens, 300 in_tokens
        let model_stat = stats
            .model_stats
            .get("gemini-3.5-flash")
            .expect("Model should be found");
        assert_eq!(model_stat.in_tokens, 300);
        assert_eq!(model_stat.out_tokens, 600); // 100 + 250 + 150 + 100

        // Verify daily breakdown (checking keys exist, accounting for local timezone mapping)
        let dt1 = DateTime::from_timestamp(day1_ms / 1000, 0)
            .unwrap()
            .with_timezone(&Local);
        let dt2 = DateTime::from_timestamp(day2_ms / 1000, 0)
            .unwrap()
            .with_timezone(&Local);
        let date_key1 = dt1.format("%Y-%m-%d").to_string();
        let date_key2 = dt2.format("%Y-%m-%d").to_string();

        assert!(stats.daily_costs.contains_key(&date_key1));
        assert!(stats.daily_costs.contains_key(&date_key2));

        // Verify language stats: Rust should be 150 bytes, Python should be 300 bytes
        assert_eq!(
            stats.languages.stats.get("Rust").map(|s| s.bytes),
            Some(150)
        );
        assert_eq!(
            stats.languages.stats.get("Python").map(|s| s.bytes),
            Some(300)
        );

        // 3. Test incremental caching with an additional message and part
        let (stats_init, cache_state) = parse_opencode_connection_incremental(&conn, None).unwrap();
        assert_eq!(stats_init.sessions_found, 1);

        let day3_ms: i64 = 1781700898227; // June 17, 2026
        let message_data3 = serde_json::json!({
            "role": "assistant",
            "modelID": "gemini-3.5-flash",
            "cost": 0.005,
            "tokens": {
                "input": 500,
                "output": 200,
                "reasoning": 50,
                "cache": {
                    "read": 100,
                    "write": 50
                }
            }
        })
        .to_string();

        conn.execute(
            "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            ("msg-3", "session-1", message_data3, day3_ms),
        )
        .unwrap();

        let part_data3 = serde_json::json!({
            "type": "tool",
            "tool": "edit",
            "state": {
                "status": "completed",
                "input": {
                    "filePath": "src/lib.rs",
                    "newString": "pub fn hello() {}"
                }
            }
        })
        .to_string();

        conn.execute(
            "INSERT INTO part (id, message_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            ("part-3", "msg-3", part_data3, day3_ms),
        )
        .unwrap();

        let (stats_inc, _) =
            parse_opencode_connection_incremental(&conn, Some(&cache_state)).unwrap();

        // Must accurately reflect the newly added message and part
        assert_eq!(stats_inc.total_cost, 0.008);
        let model_stat_inc = stats_inc.model_stats.get("gemini-3.5-flash").unwrap();
        assert_eq!(model_stat_inc.in_tokens, 800); // 300 + 500
        assert_eq!(model_stat_inc.out_tokens, 850); // 600 + 250
        assert_eq!(
            stats_inc.languages.stats.get("Rust").map(|s| s.occurrences),
            Some(2)
        );

        // Incremental stats must match a fresh cold parse exactly
        let stats_cold = parse_opencode_connection(&conn).unwrap();
        assert_eq!(stats_inc.total_cost, stats_cold.total_cost);
        assert_eq!(
            stats_inc
                .model_stats
                .get("gemini-3.5-flash")
                .unwrap()
                .total(),
            stats_cold
                .model_stats
                .get("gemini-3.5-flash")
                .unwrap()
                .total()
        );
    }

    #[test]
    fn test_opencode_session_count_and_progress_tracking() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE session (id TEXT PRIMARY KEY, time_created INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();

        for i in 1..=5 {
            conn.execute(
                "INSERT INTO session (id, time_created) VALUES (?1, ?2)",
                (format!("s-{}", i), 1781514498227i64),
            )
            .unwrap();
            let msg = serde_json::json!({
                "role": "assistant",
                "modelID": "gemini-3.5-flash",
                "cost": 0.01,
                "tokens": { "input": 10, "output": 5 }
            })
            .to_string();
            conn.execute(
                "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
                (
                    format!("m-{}", i),
                    format!("s-{}", i),
                    msg,
                    1781514498227i64,
                ),
            )
            .unwrap();
        }

        let session_count = count_opencode_sessions_conn(&conn);
        assert_eq!(session_count, 5);

        let progress = AtomicU32::new(0);
        let (stats, _) = parse_opencode_connection_incremental_with_progress(
            &conn,
            None,
            Some((&progress, session_count as u32)),
        )
        .unwrap();

        assert_eq!(stats.sessions_found, 5);
        assert_eq!(progress.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn test_opencode_parallel_subagents_inflight_parent_checkpoint_recovery() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE session (id TEXT PRIMARY KEY, parent_id TEXT, agent TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();

        let base_ms: i64 = 1794399964978;

        // Parent session + 3 parallel explore subagent child sessions
        conn.execute(
            "INSERT INTO session (id, parent_id, agent, time_created) VALUES (?1, NULL, 'build', ?2)",
            ("ses-parent", base_ms),
        )
        .unwrap();
        for idx in 1..=3 {
            conn.execute(
                "INSERT INTO session (id, parent_id, agent, time_created) VALUES (?1, 'ses-parent', 'explore', ?2)",
                (format!("ses-sub-{}", idx), base_ms + idx * 1000),
            )
            .unwrap();
        }

        // Parent assistant turn starts in-flight (cost=0, tokens=0, time.created set, no completed/finish)
        let inflight_parent_msg = serde_json::json!({
            "role": "assistant",
            "agent": "build",
            "modelID": "gemini-4-carbon",
            "providerID": "google",
            "cost": 0,
            "tokens": {
                "input": 0,
                "output": 0,
                "reasoning": 0,
                "cache": { "read": 0, "write": 0 }
            },
            "time": { "created": base_ms }
        })
        .to_string();
        conn.execute(
            "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            (
                "msg-parent-inflight",
                "ses-parent",
                inflight_parent_msg,
                base_ms,
            ),
        )
        .unwrap();

        // Insert 90 completed subagent messages (> MSG_TAIL_WINDOW = 64) across the 3 subagents
        let subagent_turn_cost = 0.05;
        for i in 1..=90 {
            let sub_sid = format!("ses-sub-{}", (i % 3) + 1);
            let ts = base_ms + (i as i64) * 1000;
            let sub_msg = serde_json::json!({
                "role": "assistant",
                "agent": "explore",
                "modelID": "gemini-4-carbon",
                "providerID": "google",
                "cost": subagent_turn_cost,
                "tokens": {
                    "input": 10_000,
                    "output": 500,
                    "reasoning": 2_500,
                    "cache": { "read": 0, "write": 0 }
                },
                "time": { "created": ts, "completed": ts + 500 },
                "finish": "tool-calls"
            })
            .to_string();
            conn.execute(
                "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
                (format!("msg-sub-{}", i), sub_sid, sub_msg, ts),
            )
            .unwrap();
        }

        // 1st incremental scan while parent turn is still waiting on subagents:
        // checkpoint_msg_rowid advances past rowid 1, but rowid 1 must remain tracked in pending_msg_rowids.
        let (stats_during, state_during) =
            parse_opencode_connection_incremental(&conn, None).unwrap();
        assert!(state_during.checkpoint_msg_rowid > 1);
        assert!(state_during.pending_msg_rowids.contains(&1));
        assert_eq!(stats_during.sessions_found, 4);
        assert!((stats_during.total_cost - 4.50).abs() < 1e-9);

        // Now all subagents finish and OpenCode updates the parent row in-place (no new INSERT needed!)
        let completed_parent_msg = serde_json::json!({
            "role": "assistant",
            "agent": "build",
            "modelID": "gemini-4-carbon",
            "providerID": "google",
            "cost": 0.25,
            "tokens": {
                "input": 50_000,
                "output": 4_000,
                "reasoning": 11_000,
                "cache": { "read": 0, "write": 0 }
            },
            "time": { "created": base_ms, "completed": base_ms + 120_000 },
            "finish": "tool-calls"
        })
        .to_string();
        conn.execute(
            "UPDATE message SET data = ?1 WHERE id = 'msg-parent-inflight'",
            [completed_parent_msg],
        )
        .unwrap();

        // 2nd incremental scan must pick up the updated parent row and clear it from pending_msg_rowids
        let (stats_after, state_after) =
            parse_opencode_connection_incremental(&conn, Some(&state_during)).unwrap();
        assert!(state_after.pending_msg_rowids.is_empty());
        assert!((stats_after.total_cost - 4.75).abs() < 1e-9);

        // Must match a fresh cold scan identically
        let stats_cold = parse_opencode_connection(&conn).unwrap();
        assert!((stats_after.total_cost - stats_cold.total_cost).abs() < 1e-9);
        assert_eq!(
            stats_after
                .model_stats
                .get("gemini-4-carbon")
                .unwrap()
                .in_tokens,
            stats_cold
                .model_stats
                .get("gemini-4-carbon")
                .unwrap()
                .in_tokens
        );
        assert_eq!(
            stats_after
                .model_stats
                .get("gemini-4-carbon")
                .unwrap()
                .out_tokens,
            stats_cold
                .model_stats
                .get("gemini-4-carbon")
                .unwrap()
                .out_tokens
        );

        // 3rd incremental scan must not double-count the finalized parent row
        let (stats_steady, _) =
            parse_opencode_connection_incremental(&conn, Some(&state_after)).unwrap();
        assert!((stats_steady.total_cost - 4.75).abs() < 1e-9);
    }

    #[test]
    fn test_opencode_zero_cost_fallback_uses_model_pricing() {
        use chrono::Datelike;

        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();

        let ts: i64 = 1794399964978;
        // Completed message where OpenCode recorded cost=0 despite non-zero tokens
        let msg = serde_json::json!({
            "role": "assistant",
            "modelID": "gemini-4-carbon",
            "cost": 0.0,
            "tokens": {
                "input": 100_000,
                "output": 5_000,
                "reasoning": 5_000,
                "cache": { "read": 200_000, "write": 0 }
            },
            "time": { "created": ts, "completed": ts + 1000 },
            "finish": "stop"
        })
        .to_string();

        conn.execute(
            "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            ("m-1", "s-1", msg, ts),
        )
        .unwrap();

        let stats = parse_opencode_connection(&conn).unwrap();
        let now = Local::now();
        let expected_cost = if now.year() < 2026 || (now.year() == 2026 && now.month() <= 11) {
            // 0.1M * $2.00 + 0.01M * $10.00 + 0.2M * $0.10 = 0.20 + 0.10 + 0.02 = $0.32
            0.32
        } else {
            // 0.1M * $4.00 + 0.01M * $20.00 + 0.2M * $0.20 = 0.40 + 0.20 + 0.04 = $0.64
            0.64
        };
        assert!((stats.total_cost - expected_cost).abs() < 1e-9);
    }

    #[test]
    fn test_opencode_zero_cost_fallback_gemini_4_hydrogen() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();

        let ts: i64 = 1794572764978;
        let msg = serde_json::json!({
            "role": "assistant",
            "modelID": "gemini-4-hydrogen",
            "providerID": "google",
            "cost": 0.0,
            "tokens": {
                "input": 100_000,
                "output": 5_000,
                "reasoning": 5_000,
                "cache": { "read": 200_000, "write": 0 }
            },
            "time": { "created": ts, "completed": ts + 1000 },
            "finish": "stop"
        })
        .to_string();

        conn.execute(
            "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            ("m-1", "s-1", msg, ts),
        )
        .unwrap();

        let stats = parse_opencode_connection(&conn).unwrap();
        // 0.1M * $1.50 + 0.01M * $7.50 + 0.2M * $0.075 = 0.15 + 0.075 + 0.015 = $0.24
        assert!((stats.total_cost - 0.24).abs() < 1e-9);
    }

    #[test]
    fn test_opencode_zero_cost_fallback_gemini_4_neon() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, data TEXT, time_created INTEGER)",
            [],
        )
        .unwrap();

        let ts: i64 = 1794572764978;
        let msg = serde_json::json!({
            "role": "assistant",
            "modelID": "gemini-4-neon",
            "providerID": "google",
            "cost": 0.0,
            "tokens": {
                "input": 100_000,
                "output": 5_000,
                "reasoning": 5_000,
                "cache": { "read": 200_000, "write": 0 }
            },
            "time": { "created": ts, "completed": ts + 1000 },
            "finish": "stop"
        })
        .to_string();

        conn.execute(
            "INSERT INTO message (id, session_id, data, time_created) VALUES (?1, ?2, ?3, ?4)",
            ("m-1", "s-1", msg, ts),
        )
        .unwrap();

        let stats = parse_opencode_connection(&conn).unwrap();
        // 0.1M * $3.00 + 0.01M * $15.00 + 0.2M * $0.15 = 0.30 + 0.15 + 0.03 = $0.48
        assert!((stats.total_cost - 0.48).abs() < 1e-9);
    }

    fn create_v1_schema(conn: &Connection) {
        conn.execute(
            "CREATE TABLE session (
                id TEXT PRIMARY KEY,
                model TEXT,
                cost REAL,
                tokens_input INTEGER,
                tokens_output INTEGER,
                tokens_reasoning INTEGER,
                tokens_cache_read INTEGER,
                tokens_cache_write INTEGER,
                time_created INTEGER
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE message (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                data TEXT,
                time_created INTEGER
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE part (
                id TEXT PRIMARY KEY,
                message_id TEXT,
                data TEXT,
                time_created INTEGER
            )",
            [],
        )
        .unwrap();
    }

    fn create_v2_schema(conn: &Connection) {
        conn.execute(
            "CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                parent_id TEXT,
                model TEXT,
                cost REAL DEFAULT 0 NOT NULL,
                tokens_input INTEGER DEFAULT 0 NOT NULL,
                tokens_output INTEGER DEFAULT 0 NOT NULL,
                tokens_reasoning INTEGER DEFAULT 0 NOT NULL,
                tokens_cache_read INTEGER DEFAULT 0 NOT NULL,
                tokens_cache_write INTEGER DEFAULT 0 NOT NULL,
                time_created INTEGER NOT NULL
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE session_message (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                type TEXT NOT NULL,
                seq INTEGER NOT NULL,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE session_part (
                message_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                type TEXT NOT NULL,
                call_id TEXT,
                time_created INTEGER NOT NULL,
                time_updated INTEGER NOT NULL,
                data TEXT NOT NULL,
                PRIMARY KEY (message_id, ordinal)
            )",
            [],
        )
        .unwrap();
    }

    #[test]
    fn test_opencode_v2_only_db_parsing_and_incremental() {
        let conn = Connection::open_in_memory().unwrap();
        create_v2_schema(&conn);

        let day1_ms: i64 = 1796000000000;
        let day2_ms: i64 = 1796086400000;

        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, time_created) VALUES (?1, NULL, ?2)",
            ("ses-v2-alpha", day1_ms),
        )
        .unwrap();

        // Non-assistant rows must be ignored
        let user_msg = serde_json::json!({
            "time": { "created": day1_ms },
            "text": "refactor widget parser",
            "files": [],
            "agents": []
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, 'user', 1, ?3, ?3, ?4)",
            ("msg-u1", "ses-v2-alpha", day1_ms, user_msg),
        )
        .unwrap();

        let idle_msg = serde_json::json!({
            "time": { "created": day1_ms + 500 },
            "outcome": "succeeded"
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, 'idle', 2, ?3, ?3, ?4)",
            ("msg-i1", "ses-v2-alpha", day1_ms + 500, idle_msg),
        )
        .unwrap();

        // Assistant message using v2 schema: no `role` in JSON, `model` object instead of `modelID`
        let assistant_1 = serde_json::json!({
            "time": {
                "created": day1_ms + 1000,
                "firstToken": day1_ms + 1200,
                "streamed": day1_ms + 1800,
                "completed": day1_ms + 2000
            },
            "agent": "build",
            "model": {
                "id": "gemini-helium",
                "providerID": "google",
                "variant": "default"
            },
            "content": [],
            "finish": "tool-calls",
            "rawFinish": "requires_action",
            "cost": 0.015,
            "tokens": {
                "input": 2000,
                "output": 100,
                "reasoning": 50,
                "cache": { "read": 40000, "write": 0 }
            }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, 'assistant', 3, ?3, ?3, ?4)",
            ("msg-a1", "ses-v2-alpha", day1_ms + 1000, assistant_1),
        )
        .unwrap();

        // v2 tool part using `name: "edit"` (must be counted by language analyzer)
        let edit_part = serde_json::json!({
            "type": "tool",
            "id": "call_001",
            "name": "edit",
            "executed": false,
            "state": {
                "status": "completed",
                "input": {
                    "path": "src/widget.rs",
                    "newString": "pub fn render() -> bool { true }"
                },
                "content": [{ "type": "text", "text": "ok" }]
            },
            "time": { "created": day1_ms + 1500, "completed": day1_ms + 1600 }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
             VALUES (?1, ?2, 0, 'tool', 'call_001', ?3, ?3, ?4)",
            ("msg-a1", "ses-v2-alpha", day1_ms + 1500, edit_part),
        )
        .unwrap();

        // Read-only tool part using `name: "read"` (must NOT be counted as an edit)
        let read_part = serde_json::json!({
            "type": "tool",
            "id": "call_002",
            "name": "read",
            "executed": false,
            "state": {
                "status": "completed",
                "input": { "path": "notes/readme.md" },
                "content": [{ "type": "text", "text": "example" }]
            }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
             VALUES (?1, ?2, 1, 'tool', 'call_002', ?3, ?3, ?4)",
            ("msg-a1", "ses-v2-alpha", day1_ms + 1600, read_part),
        )
        .unwrap();

        let (stats, cache) = parse_opencode_connection_incremental(&conn, None).unwrap();
        assert_eq!(stats.sessions_found, 1);
        assert!((stats.total_cost - 0.015).abs() < 1e-9);
        let model_stat = stats.model_stats.get("gemini-helium").unwrap();
        assert_eq!(model_stat.in_tokens, 2000);
        assert_eq!(model_stat.out_tokens, 150);
        assert_eq!(model_stat.cache_read_tokens, 40000);
        assert_eq!(
            stats.languages.stats.get("Rust").map(|s| s.bytes),
            Some("pub fn render() -> bool { true }".len())
        );
        assert!(!stats.languages.stats.contains_key("Markdown"));

        // Incremental update: add a second day assistant message and a `write` tool part
        let assistant_2 = serde_json::json!({
            "time": { "created": day2_ms, "completed": day2_ms + 1000 },
            "agent": "build",
            "model": { "id": "gemini-helium", "providerID": "google" },
            "finish": "stop",
            "cost": 0.025,
            "tokens": {
                "input": 3000,
                "output": 400,
                "reasoning": 100,
                "cache": { "read": 10000, "write": 0 }
            }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, 'assistant', 4, ?3, ?3, ?4)",
            ("msg-a2", "ses-v2-alpha", day2_ms, assistant_2),
        )
        .unwrap();

        let write_part = serde_json::json!({
            "type": "tool",
            "id": "call_003",
            "name": "write",
            "state": {
                "status": "completed",
                "input": {
                    "path": "scripts/helper.py",
                    "content": "print('ok')\n"
                }
            }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
             VALUES (?1, ?2, 0, 'tool', 'call_003', ?3, ?3, ?4)",
            ("msg-a2", "ses-v2-alpha", day2_ms + 100, write_part),
        )
        .unwrap();

        let (stats_inc, _) = parse_opencode_connection_incremental(&conn, Some(&cache)).unwrap();
        let stats_cold = parse_opencode_connection(&conn).unwrap();
        assert!((stats_inc.total_cost - 0.04).abs() < 1e-9);
        assert!((stats_inc.total_cost - stats_cold.total_cost).abs() < 1e-9);
        assert_eq!(
            stats_inc.model_stats.get("gemini-helium").unwrap().total(),
            stats_cold.model_stats.get("gemini-helium").unwrap().total()
        );
        assert_eq!(
            stats_inc.languages.stats.get("Python").map(|s| s.bytes),
            Some("print('ok')\n".len())
        );
    }

    #[test]
    fn test_opencode_hybrid_v1_and_v2_db_coexistence() {
        let conn = Connection::open_in_memory().unwrap();
        create_v1_schema(&conn);
        create_v2_schema(&conn);

        let ts_v1: i64 = 1795000000000;
        let ts_v2: i64 = 1796000000000;

        conn.execute(
            "INSERT INTO session (id, model, cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write, time_created) \
             VALUES ('ses-v1-one', 'gemini-4-neon', 0, 0, 0, 0, 0, 0, ?1)",
            [ts_v1],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, time_created) VALUES ('ses-v2-one', NULL, ?1)",
            [ts_v2],
        )
        .unwrap();

        let v1_msg = serde_json::json!({
            "role": "assistant",
            "modelID": "gemini-4-neon",
            "providerID": "google",
            "cost": 0.10,
            "tokens": { "input": 1000, "output": 200, "reasoning": 50, "cache": { "read": 500, "write": 0 } },
            "time": { "created": ts_v1, "completed": ts_v1 + 500 },
            "finish": "stop"
        })
        .to_string();
        conn.execute(
            "INSERT INTO message (id, session_id, data, time_created) VALUES ('m-v1-1', 'ses-v1-one', ?1, ?2)",
            (v1_msg, ts_v1),
        )
        .unwrap();

        let v1_part = serde_json::json!({
            "type": "patch",
            "path": "src/legacy.rs",
            "bytes": 120
        })
        .to_string();
        conn.execute(
            "INSERT INTO part (id, message_id, data, time_created) VALUES ('p-v1-1', 'm-v1-1', ?1, ?2)",
            (v1_part, ts_v1),
        )
        .unwrap();

        let v2_msg = serde_json::json!({
            "model": { "id": "gemini-helium", "providerID": "google" },
            "cost": 0.05,
            "tokens": { "input": 2000, "output": 300, "reasoning": 100, "cache": { "read": 1000, "write": 0 } },
            "time": { "created": ts_v2, "completed": ts_v2 + 500 },
            "finish": "stop"
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('m-v2-1', 'ses-v2-one', 'assistant', 1, ?1, ?1, ?2)",
            (ts_v2, v2_msg),
        )
        .unwrap();

        let v2_part = serde_json::json!({
            "type": "tool",
            "id": "call_v2_1",
            "name": "edit",
            "state": {
                "status": "completed",
                "input": { "path": "src/modern.rs", "newString": "fn run() {}" }
            }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_part (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
             VALUES ('m-v2-1', 'ses-v2-one', 0, 'tool', 'call_v2_1', ?1, ?1, ?2)",
            (ts_v2, v2_part),
        )
        .unwrap();

        let session_count = count_opencode_sessions_conn(&conn);
        assert_eq!(session_count, 2);

        let progress = AtomicU32::new(0);
        let (stats, state) = parse_opencode_connection_incremental_with_progress(
            &conn,
            None,
            Some((&progress, session_count as u32)),
        )
        .unwrap();

        assert_eq!(stats.sessions_found, 2);
        assert_eq!(progress.load(Ordering::Relaxed), 2);
        assert!((stats.total_cost - 0.15).abs() < 1e-9);
        assert!(stats.model_stats.contains_key("gemini-4-neon"));
        assert!(stats.model_stats.contains_key("gemini-helium"));
        assert_eq!(
            stats.languages.stats.get("Rust").map(|s| s.bytes),
            Some(120 + "fn run() {}".len())
        );

        // Re-running incremental with no new data must not double-count
        let (stats_repeat, _) = parse_opencode_connection_incremental(&conn, Some(&state)).unwrap();
        assert!((stats_repeat.total_cost - 0.15).abs() < 1e-9);
        assert_eq!(stats_repeat.sessions_found, 2);
    }

    #[test]
    fn test_opencode_v2_inflight_parent_checkpoint_recovery() {
        let conn = Connection::open_in_memory().unwrap();
        create_v2_schema(&conn);

        let base_ms: i64 = 1796500000000;
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, time_created) VALUES ('ses-p', NULL, ?1)",
            [base_ms],
        )
        .unwrap();
        for idx in 1..=2 {
            conn.execute(
                "INSERT INTO session_v2 (id, parent_id, time_created) VALUES (?1, 'ses-p', ?2)",
                (format!("ses-child-{}", idx), base_ms + idx * 1000),
            )
            .unwrap();
        }

        let inflight = serde_json::json!({
            "model": { "id": "gemini-helium", "providerID": "google" },
            "cost": 0,
            "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
            "time": { "created": base_ms }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('m-parent', 'ses-p', 'assistant', 1, ?1, ?1, ?2)",
            (base_ms, inflight),
        )
        .unwrap();

        for i in 1..=80 {
            let sid = format!("ses-child-{}", (i % 2) + 1);
            let ts = base_ms + (i as i64) * 1000;
            let child = serde_json::json!({
                "model": { "id": "gemini-helium", "providerID": "google" },
                "cost": 0.02,
                "tokens": { "input": 500, "output": 100, "reasoning": 50, "cache": { "read": 0, "write": 0 } },
                "time": { "created": ts, "completed": ts + 200 },
                "finish": "tool-calls"
            })
            .to_string();
            conn.execute(
                "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
                 VALUES (?1, ?2, 'assistant', ?3, ?4, ?4, ?5)",
                (format!("m-child-{}", i), sid, i, ts, child),
            )
            .unwrap();
        }

        let (during, state_during) = parse_opencode_connection_incremental(&conn, None).unwrap();
        assert!(state_during.checkpoint_v2_msg_rowid > 1);
        assert!(state_during.pending_v2_msg_rowids.contains(&1));
        assert_eq!(during.sessions_found, 3);
        assert!((during.total_cost - 1.60).abs() < 1e-9);

        let completed = serde_json::json!({
            "model": { "id": "gemini-helium", "providerID": "google" },
            "cost": 0.40,
            "tokens": { "input": 10000, "output": 1000, "reasoning": 500, "cache": { "read": 0, "write": 0 } },
            "time": { "created": base_ms, "completed": base_ms + 90000 },
            "finish": "stop"
        })
        .to_string();
        conn.execute(
            "UPDATE session_message SET data = ?1 WHERE id = 'm-parent'",
            [completed],
        )
        .unwrap();

        let (after, state_after) =
            parse_opencode_connection_incremental(&conn, Some(&state_during)).unwrap();
        assert!(state_after.pending_v2_msg_rowids.is_empty());
        assert!((after.total_cost - 2.00).abs() < 1e-9);

        let cold = parse_opencode_connection(&conn).unwrap();
        assert!((after.total_cost - cold.total_cost).abs() < 1e-9);
    }

    #[test]
    fn test_opencode_v2_zero_cost_fallback_gemini_helium() {
        let conn = Connection::open_in_memory().unwrap();
        create_v2_schema(&conn);

        let ts: i64 = 1796500000000;
        let msg = serde_json::json!({
            "model": { "id": "gemini-helium", "providerID": "google" },
            "cost": 0.0,
            "tokens": {
                "input": 100_000,
                "output": 5_000,
                "reasoning": 5_000,
                "cache": { "read": 200_000, "write": 0 }
            },
            "time": { "created": ts, "completed": ts + 1000 },
            "finish": "stop"
        })
        .to_string();

        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('m-1', 's-1', 'assistant', 1, ?1, ?1, ?2)",
            (ts, msg),
        )
        .unwrap();

        let stats = parse_opencode_connection(&conn).unwrap();
        // 0.1M * $1.50 + 0.01M * $7.50 + 0.2M * $0.075 = 0.15 + 0.075 + 0.015 = $0.24
        assert!((stats.total_cost - 0.24).abs() < 1e-9);
    }

    #[test]
    fn test_opencode_v2_session_table_fallback() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY,
                model TEXT,
                cost REAL,
                tokens_input INTEGER,
                tokens_output INTEGER,
                tokens_reasoning INTEGER,
                tokens_cache_read INTEGER,
                tokens_cache_write INTEGER,
                time_created INTEGER
            )",
            [],
        )
        .unwrap();

        let ts: i64 = 1796500000000;
        conn.execute(
            "INSERT INTO session_v2 (id, model, cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write, time_created) \
             VALUES ('ses-fb-1', ?1, 0.25, 1000, 200, 50, 300, 0, ?2)",
            (r#"{"id":"gemini-helium","providerID":"google"}"#, ts),
        )
        .unwrap();

        let stats = parse_opencode_connection(&conn).unwrap();
        assert_eq!(stats.sessions_found, 1);
        assert!((stats.total_cost - 0.25).abs() < 1e-9);
        assert_eq!(
            stats.model_stats.get("gemini-helium").unwrap().out_tokens,
            250
        );
    }

    #[test]
    fn test_opencode_v2_large_subagent_messages_not_dropped() {
        let conn = Connection::open_in_memory().unwrap();
        create_v2_schema(&conn);

        let base_ms: i64 = 1794400000000;
        let padding_reasoning = "Analyzing module structure and control flow. ".repeat(2200);
        let padding_text = "Verified behavior across handlers and helpers. ".repeat(800);

        // Parent session + child explore subagent session (mirrors real v2 parent_id structure)
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, time_created) VALUES (?1, NULL, ?2)",
            ("ses-parent-anon", base_ms),
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, time_created) VALUES (?1, 'ses-parent-anon', ?2)",
            ("ses-child-anon", base_ms + 1000),
        )
        .unwrap();

        // Older v2 parent assistant message with large inline content (> 65536 bytes)
        let parent_large = serde_json::json!({
            "agent": "build",
            "model": { "id": "gemini-4-carbon", "providerID": "google", "variant": "default" },
            "content": [
                { "type": "reasoning", "text": padding_reasoning },
                { "type": "text", "text": padding_text }
            ],
            "snapshot": { "start": "0000000000000000000000000000000000000001", "end": "0000000000000000000000000000000000000001", "files": [] },
            "finish": "tool-calls",
            "cost": 0.42,
            "tokens": { "input": 12000, "output": 800, "reasoning": 2200, "cache": { "read": 50000, "write": 0 } },
            "time": { "created": base_ms, "completed": base_ms + 5000 }
        })
        .to_string();
        assert!(parent_large.len() > 65536);
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('msg-parent-large', 'ses-parent-anon', 'assistant', 1, ?1, ?2, ?3)",
            (base_ms, base_ms + 5000, parent_large),
        )
        .unwrap();

        // Older v2 child subagent assistant message with large inline content (> 65536 bytes)
        let child_large = serde_json::json!({
            "agent": "explore",
            "model": { "id": "gemini-4-carbon", "providerID": "google", "variant": "default" },
            "content": [
                { "type": "reasoning", "text": padding_reasoning },
                { "type": "text", "text": padding_text }
            ],
            "snapshot": { "start": "0000000000000000000000000000000000000001", "end": "0000000000000000000000000000000000000001", "files": [] },
            "finish": "tool-calls",
            "cost": 1.15,
            "tokens": { "input": 80000, "output": 1200, "reasoning": 3800, "cache": { "read": 240000, "write": 0 } },
            "time": { "created": base_ms + 2000, "completed": base_ms + 9000 }
        })
        .to_string();
        assert!(child_large.len() > 65536);
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('msg-child-large', 'ses-child-anon', 'assistant', 1, ?1, ?2, ?3)",
            (base_ms + 2000, base_ms + 9000, child_large),
        )
        .unwrap();

        // Newer v2 child subagent message with empty content array (~500 bytes, parts live in session_part)
        let child_small = serde_json::json!({
            "time": {
                "created": base_ms + 10000,
                "firstToken": base_ms + 12000,
                "streamed": base_ms + 14000,
                "completed": base_ms + 14100
            },
            "agent": "explore",
            "model": { "id": "gemini-helium", "providerID": "google", "variant": "default" },
            "content": [],
            "snapshot": { "start": "0000000000000000000000000000000000000002", "end": "0000000000000000000000000000000000000002", "files": [] },
            "finish": "tool-calls",
            "rawFinish": "requires_action",
            "native": {},
            "cost": 0.03,
            "tokens": { "input": 4000, "output": 200, "reasoning": 300, "cache": { "read": 15000, "write": 0 } }
        })
        .to_string();
        assert!(child_small.len() < 1024);
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('msg-child-small', 'ses-child-anon', 'assistant', 2, ?1, ?2, ?3)",
            (base_ms + 10000, base_ms + 14100, child_small),
        )
        .unwrap();

        // Synthetic subagent result message in parent session (must not add tokens/cost)
        let synthetic_result = serde_json::json!({
            "metadata": {
                "source": "subagent",
                "childID": "ses-child-anon",
                "agent": "Explore",
                "state": "completed"
            },
            "time": { "created": base_ms + 15000 },
            "text": "<background-result kind=\"subagent\" sessionID=\"ses-child-anon\" state=\"completed\" description=\"Audit sample module\">\nSummary of findings.\n</background-result>",
            "description": "Audit sample module"
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('msg-synth', 'ses-parent-anon', 'synthetic', 2, ?1, ?1, ?2)",
            (base_ms + 15000, synthetic_result),
        )
        .unwrap();

        // Large in-flight assistant message followed by enough messages to push it past MSG_TAIL_WINDOW
        let inflight_large = serde_json::json!({
            "agent": "explore",
            "model": { "id": "gemini-helium", "providerID": "google", "variant": "default" },
            "content": [{ "type": "reasoning", "text": padding_reasoning }],
            "time": { "created": base_ms + 16000, "firstToken": base_ms + 17000 }
        })
        .to_string();
        assert!(inflight_large.len() > 65536);
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('msg-inflight-large', 'ses-child-anon', 'assistant', 3, ?1, ?1, ?2)",
            (base_ms + 16000, inflight_large),
        )
        .unwrap();

        for i in 1..=70 {
            let ts = base_ms + 20000 + (i as i64) * 100;
            let filler = serde_json::json!({
                "agent": "build",
                "model": { "id": "gemini-helium", "providerID": "google", "variant": "default" },
                "content": [],
                "finish": "tool-calls",
                "cost": 0.01,
                "tokens": { "input": 100, "output": 10, "reasoning": 5, "cache": { "read": 50, "write": 0 } },
                "time": { "created": ts, "completed": ts + 50 }
            })
            .to_string();
            conn.execute(
                "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
                 VALUES (?1, 'ses-parent-anon', 'assistant', ?2, ?3, ?3, ?4)",
                (format!("msg-filler-{}", i), 10 + i, ts, filler),
            )
            .unwrap();
        }

        // First incremental pass: large completed rows are counted; large in-flight row is tracked
        let (stats_during, state_during) =
            parse_opencode_connection_incremental(&conn, None).unwrap();
        assert_eq!(stats_during.sessions_found, 2);
        // 0.42 + 1.15 + 0.03 + 70 * 0.01 = 2.30
        assert!((stats_during.total_cost - 2.30).abs() < 1e-9);
        assert_eq!(state_during.pending_v2_msg_rowids.len(), 1);

        let carbon = stats_during.model_stats.get("gemini-4-carbon").unwrap();
        assert_eq!(carbon.in_tokens, 92000);
        assert_eq!(carbon.out_tokens, 8000); // (800+2200) + (1200+3800)
        assert_eq!(carbon.cache_read_tokens, 290000);

        // Finalize the large in-flight message in-place (> 65536 bytes)
        let resolved_large = serde_json::json!({
            "agent": "explore",
            "model": { "id": "gemini-helium", "providerID": "google", "variant": "default" },
            "content": [
                { "type": "reasoning", "text": padding_reasoning },
                { "type": "text", "text": padding_text }
            ],
            "finish": "stop",
            "cost": 0.25,
            "tokens": { "input": 5000, "output": 400, "reasoning": 600, "cache": { "read": 20000, "write": 0 } },
            "time": { "created": base_ms + 16000, "completed": base_ms + 28000 }
        })
        .to_string();
        assert!(resolved_large.len() > 65536);
        conn.execute(
            "UPDATE session_message SET data = ?1, time_updated = ?2 WHERE id = 'msg-inflight-large'",
            (resolved_large, base_ms + 28000),
        )
        .unwrap();

        // Incremental pass must recover the finalized large row and clear pending state
        let (stats_after, state_after) =
            parse_opencode_connection_incremental(&conn, Some(&state_during)).unwrap();
        assert!(state_after.pending_v2_msg_rowids.is_empty());
        assert!((stats_after.total_cost - 2.55).abs() < 1e-9);

        let helium = stats_after.model_stats.get("gemini-helium").unwrap();
        assert_eq!(helium.in_tokens, 4000 + 7000 + 5000);
        assert_eq!(helium.out_tokens, 500 + 1050 + 1000);
        assert_eq!(helium.cache_read_tokens, 15000 + 3500 + 20000);

        // Must match a fresh cold scan identically
        let stats_cold = parse_opencode_connection(&conn).unwrap();
        assert!((stats_after.total_cost - stats_cold.total_cost).abs() < 1e-9);
        assert_eq!(
            stats_after
                .model_stats
                .get("gemini-4-carbon")
                .unwrap()
                .total(),
            stats_cold
                .model_stats
                .get("gemini-4-carbon")
                .unwrap()
                .total()
        );
        assert_eq!(
            stats_after
                .model_stats
                .get("gemini-helium")
                .unwrap()
                .total(),
            stats_cold.model_stats.get("gemini-helium").unwrap().total()
        );
    }

    #[test]
    fn test_opencode_v2_compaction_messages_counted_and_empty_skipped() {
        let conn = Connection::open_in_memory().unwrap();
        create_v2_schema(&conn);

        let base_ms: i64 = 1797850000000;
        conn.execute(
            "INSERT INTO session_v2 (id, parent_id, time_created) VALUES ('ses-compact', NULL, ?1)",
            [base_ms],
        )
        .unwrap();

        // Regular assistant turn
        let assistant = serde_json::json!({
            "time": { "created": base_ms, "completed": base_ms + 1000 },
            "agent": "build",
            "model": { "id": "gemini-helium", "providerID": "google", "variant": "default" },
            "content": [],
            "finish": "stop",
            "cost": 0.10,
            "tokens": { "input": 1000, "output": 100, "reasoning": 50, "cache": { "read": 5000, "write": 0 } }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('m-asst', 'ses-compact', 'assistant', 1, ?1, ?1, ?2)",
            (base_ms, assistant),
        )
        .unwrap();

        // Older compaction format: status=completed, no cost/tokens/model (must be skipped, no "unknown" entry)
        let old_compaction = serde_json::json!({
            "status": "completed",
            "reason": "auto",
            "summary": "Anonymized summary of prior session context.",
            "time": { "created": base_ms + 2000 }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('m-compact-old', 'ses-compact', 'compaction', 2, ?1, ?1, ?2)",
            (base_ms + 2000, old_compaction),
        )
        .unwrap();

        // Newer compaction format: status=completed (no time.completed/finish), with model/cost/tokens
        let new_compaction = serde_json::json!({
            "status": "completed",
            "reason": "auto",
            "summary": "Anonymized summary with usage metadata.",
            "model": { "id": "gemini-4-neon", "providerID": "google", "variant": "default" },
            "cost": 1.25,
            "tokens": { "input": 400000, "output": 2000, "reasoning": 1000, "cache": { "read": 0, "write": 0 } },
            "time": { "created": base_ms + 3000 }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('m-compact-new', 'ses-compact', 'compaction', 3, ?1, ?1, ?2)",
            (base_ms + 3000, new_compaction),
        )
        .unwrap();

        // In-flight compaction message (status=running, no tokens/cost yet)
        let running_compaction = serde_json::json!({
            "status": "running",
            "reason": "auto",
            "time": { "created": base_ms + 4000 }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES ('m-compact-run', 'ses-compact', 'compaction', 4, ?1, ?1, ?2)",
            (base_ms + 4000, running_compaction),
        )
        .unwrap();

        // Push all compaction messages past MSG_TAIL_WINDOW
        for i in 1..=70 {
            let ts = base_ms + 10000 + (i as i64) * 100;
            let filler = serde_json::json!({
                "time": { "created": ts, "completed": ts + 50 },
                "agent": "build",
                "model": { "id": "gemini-helium", "providerID": "google", "variant": "default" },
                "content": [],
                "finish": "stop",
                "cost": 0.01,
                "tokens": { "input": 100, "output": 10, "reasoning": 0, "cache": { "read": 0, "write": 0 } }
            })
            .to_string();
            conn.execute(
                "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
                 VALUES (?1, 'ses-compact', 'assistant', ?2, ?3, ?3, ?4)",
                (format!("m-cfill-{}", i), 10 + i, ts, filler),
            )
            .unwrap();
        }

        let (stats_during, state_during) =
            parse_opencode_connection_incremental(&conn, None).unwrap();
        // Only the running compaction should remain pending (completed compaction must NOT stay pending)
        assert_eq!(state_during.pending_v2_msg_rowids.len(), 1);
        assert!(!stats_during.model_stats.contains_key("unknown"));
        // 0.10 + 1.25 + 70 * 0.01 = 2.05
        assert!((stats_during.total_cost - 2.05).abs() < 1e-9);
        let neon = stats_during.model_stats.get("gemini-4-neon").unwrap();
        assert_eq!(neon.in_tokens, 400000);
        assert_eq!(neon.out_tokens, 3000);

        // Complete the running compaction in-place
        let finished_compaction = serde_json::json!({
            "status": "completed",
            "reason": "auto",
            "summary": "Completed compaction summary.",
            "model": { "id": "gemini-4-neon", "providerID": "google", "variant": "default" },
            "cost": 0.75,
            "tokens": { "input": 250000, "output": 1500, "reasoning": 500, "cache": { "read": 0, "write": 0 } },
            "time": { "created": base_ms + 4000 }
        })
        .to_string();
        conn.execute(
            "UPDATE session_message SET data = ?1 WHERE id = 'm-compact-run'",
            [finished_compaction],
        )
        .unwrap();

        let (stats_after, state_after) =
            parse_opencode_connection_incremental(&conn, Some(&state_during)).unwrap();
        assert!(state_after.pending_v2_msg_rowids.is_empty());
        assert!(!stats_after.model_stats.contains_key("unknown"));
        assert!((stats_after.total_cost - 2.80).abs() < 1e-9);
        let neon_after = stats_after.model_stats.get("gemini-4-neon").unwrap();
        assert_eq!(neon_after.in_tokens, 650000);
        assert_eq!(neon_after.out_tokens, 5000);

        // Cold scan matches and repeated incremental does not double-count
        let stats_cold = parse_opencode_connection(&conn).unwrap();
        assert!((stats_after.total_cost - stats_cold.total_cost).abs() < 1e-9);
        let (stats_repeat, _) =
            parse_opencode_connection_incremental(&conn, Some(&state_after)).unwrap();
        assert!((stats_repeat.total_cost - 2.80).abs() < 1e-9);
    }
}
