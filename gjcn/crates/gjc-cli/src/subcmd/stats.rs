//! `gjc stats [--json|--summary|--port]`. 원본 `commands/stats.ts`·`cli/stats-cli.ts`와 `packages/stats/src/{aggregator,db}.ts`의 조회부.
//!
//! 세션 JSONL을 `stats.db`로 동기화한 뒤(`stats_db`) 대시보드 수치(`getDashboardStats`)를 JSON이나 요약 글로 쓴다.
//!
//! 원본과 다른 점(의도적): 웹 대시보드 서버(`startServer`, 기본 동작)는 옮기지 않았다. 원본 서버는 React 클라이언트를 `bun run build.ts`로
//! 빌드해 서빙하는데 그 산출물(`embedded-client.generated.txt`는 체크인본에서 비어 있다)이 이 구현에 없다. 플래그 없이 부르면
//! 동기화를 마친 뒤 안내를 stderr에 쓰고 1로 끝난다. `--json`·`--summary`는 원본과 같다.

use super::stats_db::{StatsDb, sync_all_sessions};
use super::{CliParseError, CommandDef, FlagDef, Io, chalk, parse};
use gjc_ui::js::{format_duration, format_number, js_to_fixed};
use serde_json::{Map, Value, json};
use std::io::{IsTerminal, Write};

pub fn def() -> CommandDef {
    let mut d = CommandDef::new("stats", "View usage statistics");
    d.delegate_help = true;
    d.flags = vec![
        FlagDef::integer("port", "Port for the dashboard server").char('p').default("3847"),
        FlagDef::boolean("json", "Output stats as JSON").char('j').default("false"),
        FlagDef::boolean("summary", "Print summary to console").char('s').default("false"),
    ];
    d
}

const HOUR_MS: i64 = 60 * 60 * 1000;

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn n(v: f64) -> Value {
    if v == v.trunc() && v.abs() < 9.0e15 { json!(v as i64) } else { json!(v) }
}

fn f(row: &Value, key: &str) -> Option<f64> {
    row.get(key).and_then(Value::as_f64)
}

fn f0(row: &Value, key: &str) -> f64 {
    f(row, key).unwrap_or(0.0)
}

fn opt(v: Option<f64>) -> Value {
    v.map_or(Value::Null, n)
}

fn s(row: &Value, key: &str) -> Value {
    row.get(key).cloned().unwrap_or(Value::Null)
}

/// 원본 `buildAggregatedStats`가 만드는 `AggregatedStats` 필드들(키 순서까지 같다).
fn aggregated(row: &Value) -> Vec<(&'static str, Value)> {
    let total = f0(row, "total_requests");
    let failed = f0(row, "failed_requests");
    let input = f0(row, "total_input_tokens");
    let cache_read = f0(row, "total_cache_read_tokens");
    vec![
        ("totalRequests", n(total)),
        ("successfulRequests", n(total - failed)),
        ("failedRequests", n(failed)),
        ("errorRate", n(if total > 0.0 { failed / total } else { 0.0 })),
        ("totalInputTokens", n(input)),
        ("totalOutputTokens", n(f0(row, "total_output_tokens"))),
        ("totalCacheReadTokens", n(cache_read)),
        ("totalCacheWriteTokens", n(f0(row, "total_cache_write_tokens"))),
        ("cacheRate", n(if input + cache_read > 0.0 { cache_read / (input + cache_read) } else { 0.0 })),
        ("totalCost", n(f0(row, "total_cost"))),
        ("totalPremiumRequests", n(f0(row, "total_premium_requests"))),
        ("avgDuration", opt(f(row, "avg_duration"))),
        ("avgTtft", opt(f(row, "avg_ttft"))),
        ("avgTokensPerSecond", opt(f(row, "avg_tokens_per_second"))),
        ("firstTimestamp", n(f0(row, "first_timestamp"))),
        ("lastTimestamp", n(f0(row, "last_timestamp"))),
    ]
}

fn object(fields: Vec<(&'static str, Value)>) -> Value {
    Value::Object(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect::<Map<_, _>>())
}

const AGG_SELECT: &str = "COUNT(*) as total_requests,
	SUM(CASE WHEN stop_reason = 'error' THEN 1 ELSE 0 END) as failed_requests,
	SUM(input_tokens) as total_input_tokens,
	SUM(output_tokens) as total_output_tokens,
	SUM(cache_read_tokens) as total_cache_read_tokens,
	SUM(cache_write_tokens) as total_cache_write_tokens,
	SUM(premium_requests) as total_premium_requests,
	SUM(cost_total) as total_cost,
	AVG(duration) as avg_duration,
	AVG(ttft) as avg_ttft,
	AVG(CASE WHEN duration > 0 THEN output_tokens * 1000.0 / duration ELSE NULL END) as avg_tokens_per_second,
	MIN(timestamp) as first_timestamp,
	MAX(timestamp) as last_timestamp";

fn where_cutoff(cutoff: Option<i64>) -> String {
    cutoff.filter(|c| *c > 0).map_or_else(String::new, |c| format!("WHERE timestamp >= {c}"))
}

fn grouped(db: &StatsDb, cutoff: Option<i64>, keys: &[(&'static str, &str)], group: &str, order: &str) -> Result<Vec<Value>, String> {
    let select: Vec<String> = keys.iter().map(|(_, col)| (*col).to_string()).collect();
    let rows = db.query(&format!("SELECT {}, {AGG_SELECT} FROM messages {} GROUP BY {group} ORDER BY {order}", select.join(", "), where_cutoff(cutoff)))?;
    Ok(rows
        .iter()
        .map(|row| {
            let mut fields: Vec<(&'static str, Value)> = keys.iter().map(|(k, col)| (*k, s(row, col))).collect();
            fields.extend(aggregated(row));
            object(fields)
        })
        .collect())
}

fn overall(db: &StatsDb, cutoff: Option<i64>) -> Result<Value, String> {
    let rows = db.query(&format!("SELECT {AGG_SELECT} FROM messages {}", where_cutoff(cutoff)))?;
    // 원본 `buildAggregatedStats([])`와 같은 빈 값: 행이 없으면 모든 합이 0이다(COUNT(*) 행은 늘 하나다).
    Ok(object(aggregated(rows.first().unwrap_or(&Value::Null))))
}

/// 원본 `MIN_CACHEABLE_INPUT_TOKENS`.
const MIN_CACHEABLE_INPUT_TOKENS: i64 = 2048;

fn failure_report(db: &StatsDb, cutoff: Option<i64>) -> Result<Value, String> {
    let rows = db.query(&format!(
        "WITH ordered AS (
	SELECT stop_reason, duration, input_tokens, cache_read_tokens,
		LAG(stop_reason) OVER (PARTITION BY session_file ORDER BY timestamp, id) AS previous_stop_reason
	FROM messages {}
),
classified AS (
	SELECT *, stop_reason IN ('error', 'aborted') AS failed,
		stop_reason NOT IN ('error', 'aborted') AND previous_stop_reason IN ('error', 'aborted') AS post_failure
	FROM ordered
)
SELECT COUNT(*) AS total_requests,
	SUM(stop_reason = 'error') AS errored_requests,
	SUM(stop_reason = 'aborted') AS aborted_requests,
	SUM(CASE WHEN failed THEN COALESCE(duration, 0) ELSE 0 END) AS failed_duration_ms,
	SUM(post_failure) AS post_failure_requests,
	SUM(post_failure AND cache_read_tokens = 0 AND input_tokens >= {MIN_CACHEABLE_INPUT_TOKENS}) AS full_miss_requests,
	SUM(CASE WHEN post_failure AND cache_read_tokens = 0 AND input_tokens >= {MIN_CACHEABLE_INPUT_TOKENS} THEN input_tokens ELSE 0 END) AS full_miss_tokens
FROM classified",
        where_cutoff(cutoff)
    ))?;
    let row = rows.first().unwrap_or(&Value::Null);
    let (total, errored, aborted) = (f0(row, "total_requests"), f0(row, "errored_requests"), f0(row, "aborted_requests"));
    Ok(object(vec![
        ("totalRequests", n(total)),
        ("erroredRequests", n(errored)),
        ("abortedRequests", n(aborted)),
        ("failureShare", n(if total > 0.0 { (errored + aborted) / total } else { 0.0 })),
        ("failedDurationMs", n(f0(row, "failed_duration_ms"))),
        ("postFailureRequests", n(f0(row, "post_failure_requests"))),
        ("postFailureFullMissRequests", n(f0(row, "full_miss_requests"))),
        ("postFailureFullMissTokens", n(f0(row, "full_miss_tokens"))),
    ]))
}

fn time_series(db: &StatsDb, cutoff: Option<i64>, bucket_ms: i64) -> Result<Value, String> {
    let rows = db.query(&format!(
        "SELECT (timestamp / {bucket_ms}) * {bucket_ms} as bucket, COUNT(*) as requests, SUM(CASE WHEN stop_reason = 'error' THEN 1 ELSE 0 END) as errors,
	SUM(total_tokens) as tokens, SUM(cost_total) as cost
FROM messages {} GROUP BY bucket ORDER BY bucket ASC",
        series_where(cutoff)
    ))?;
    Ok(Value::Array(rows.iter().map(|r| object(vec![("timestamp", s(r, "bucket")), ("requests", s(r, "requests")), ("errors", s(r, "errors")), ("tokens", s(r, "tokens")), ("cost", s(r, "cost"))])).collect()))
}

/// `getTimeSeries`·`getModelTimeSeries`·`getModelPerformanceSeries`·`getCostTimeSeries`의 공통 조각: `cutoff`가 `null`(`all`)이면 WHERE가 없고, 아니면 받은 값을 쓴다.
fn series_where(cutoff: Option<i64>) -> String {
    cutoff.map_or_else(String::new, |c| format!("WHERE timestamp >= {c}"))
}

fn model_series(db: &StatsDb, cutoff: Option<i64>, bucket_ms: i64) -> Result<Value, String> {
    let rows = db.query(&format!(
        "SELECT (timestamp / {bucket_ms}) * {bucket_ms} as bucket, model, provider, COUNT(*) as requests FROM messages {} GROUP BY bucket, model, provider ORDER BY bucket ASC",
        series_where(cutoff)
    ))?;
    Ok(Value::Array(rows.iter().map(|r| object(vec![("timestamp", s(r, "bucket")), ("model", s(r, "model")), ("provider", s(r, "provider")), ("requests", s(r, "requests"))])).collect()))
}

fn performance_series(db: &StatsDb, cutoff: Option<i64>, bucket_ms: i64) -> Result<Value, String> {
    let rows = db.query(&format!(
        "SELECT (timestamp / {bucket_ms}) * {bucket_ms} as bucket, model, provider, COUNT(*) as requests, AVG(ttft) as avg_ttft,
	AVG(CASE WHEN duration > 0 THEN output_tokens * 1000.0 / duration ELSE NULL END) as avg_tokens_per_second
FROM messages {} GROUP BY bucket, model, provider ORDER BY bucket ASC",
        series_where(cutoff)
    ))?;
    Ok(Value::Array(
        rows.iter()
            .map(|r| {
                object(vec![("timestamp", s(r, "bucket")), ("model", s(r, "model")), ("provider", s(r, "provider")), ("requests", s(r, "requests")), ("avgTtft", s(r, "avg_ttft")), ("avgTokensPerSecond", s(r, "avg_tokens_per_second"))])
            })
            .collect(),
    ))
}

fn cost_series(db: &StatsDb, cutoff: Option<i64>) -> Result<Value, String> {
    let rows = db.query(&format!(
        "SELECT (timestamp / 86400000) * 86400000 as bucket, model, provider, SUM(cost_total) as cost, SUM(cost_input) as cost_input, SUM(cost_output) as cost_output,
	SUM(cost_cache_read) as cost_cache_read, SUM(cost_cache_write) as cost_cache_write, COUNT(*) as requests
FROM messages {} GROUP BY bucket, model, provider ORDER BY bucket ASC",
        series_where(cutoff)
    ))?;
    Ok(Value::Array(
        rows.iter()
            .map(|r| {
                object(vec![
                    ("timestamp", s(r, "bucket")),
                    ("model", s(r, "model")),
                    ("provider", s(r, "provider")),
                    ("cost", s(r, "cost")),
                    ("costInput", s(r, "cost_input")),
                    ("costOutput", s(r, "cost_output")),
                    ("costCacheRead", s(r, "cost_cache_read")),
                    ("costCacheWrite", s(r, "cost_cache_write")),
                    ("requests", s(r, "requests")),
                ])
            })
            .collect(),
    ))
}

/// 원본 `PREFIX_MISS_MIN_PROMPT_TOKENS`·`PREFIX_MISS_MAX_CACHED_SHARE`.
const PREFIX_MISS_MIN_PROMPT_TOKENS: i64 = 4096;
const PREFIX_MISS_MAX_CACHED_SHARE: &str = "0.1";

fn cache_miss_attribution(db: &StatsDb, cutoff: Option<i64>) -> Result<Value, String> {
    let cut = cutoff.filter(|c| *c > 0).map_or_else(String::new, |c| format!("AND timestamp >= {c}"));
    let rows = db.query(&format!(
        "SELECT prefix_change, prefix_diverged_role, COUNT(*) as requests,
	SUM(CASE WHEN input_tokens + cache_read_tokens + cache_write_tokens >= {PREFIX_MISS_MIN_PROMPT_TOKENS}
		AND cache_read_tokens < {PREFIX_MISS_MAX_CACHED_SHARE} * (input_tokens + cache_read_tokens + cache_write_tokens) THEN 1 ELSE 0 END) as misses
FROM messages
WHERE prefix_change IS NOT NULL AND prefix_change <> 'initial'
	AND (provider, model) IN (SELECT provider, model FROM messages GROUP BY provider, model HAVING SUM(cache_read_tokens) > 0)
{cut}
GROUP BY prefix_change, prefix_diverged_role"
    ))?;
    let (mut tracked, mut misses_total, mut client, mut provider_side, mut model_switch) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let mut by_cause: Vec<(String, Option<String>, f64)> = Vec::new();
    for row in &rows {
        let (requests, misses) = (f0(row, "requests"), f0(row, "misses"));
        let change = row.get("prefix_change").and_then(Value::as_str).unwrap_or("").to_string();
        tracked += requests;
        misses_total += misses;
        match change.as_str() {
            "append" => provider_side += misses,
            "model" => model_switch += misses,
            "tools" | "system" | "messages" | "options" => {
                client += misses;
                if misses > 0.0 {
                    by_cause.push((change, row.get("prefix_diverged_role").and_then(Value::as_str).map(str::to_string), misses));
                }
            }
            _ => {}
        }
    }
    by_cause.sort_by(|a, b| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.0.cmp(&b.0)));
    Ok(object(vec![
        ("trackedRequests", n(tracked)),
        ("prefixMisses", n(misses_total)),
        ("clientCausedMisses", n(client)),
        ("providerSideMisses", n(provider_side)),
        ("modelSwitchMisses", n(model_switch)),
        ("clientCausedShare", n(if misses_total > 0.0 { client / misses_total } else { 0.0 })),
        ("byCause", Value::Array(by_cause.into_iter().map(|(c, r, m)| object(vec![("change", json!(c)), ("divergedRole", r.map_or(Value::Null, Value::from)), ("misses", n(m))])).collect())),
    ]))
}

/// 원본 `getDashboardStats()`(범위 인자 없음 = `24h`). 키 순서는 `DashboardStats`.
fn dashboard_stats(db: &StatsDb) -> Result<Value, String> {
    db.init()?;
    let cutoff = Some(now_ms() - 24 * HOUR_MS);
    let model_keys: &[(&'static str, &str)] = &[("model", "model"), ("provider", "provider")];
    let mut out = Map::new();
    out.insert("overall".into(), overall(db, cutoff)?);
    out.insert("failures".into(), failure_report(db, cutoff)?);
    out.insert("byModel".into(), Value::Array(grouped(db, cutoff, model_keys, "model, provider", "total_requests DESC")?));
    out.insert("byFolder".into(), Value::Array(grouped(db, cutoff, &[("folder", "folder")], "folder", "total_requests DESC")?));
    out.insert("byAgent".into(), Value::Array(grouped(db, cutoff, &[("agent", "agent")], "agent", "total_requests DESC, agent ASC")?));
    out.insert("timeSeries".into(), time_series(db, cutoff, HOUR_MS)?);
    out.insert("modelSeries".into(), model_series(db, cutoff, HOUR_MS)?);
    out.insert("modelPerformanceSeries".into(), performance_series(db, cutoff, HOUR_MS)?);
    out.insert("costSeries".into(), cost_series(db, cutoff)?);
    out.insert("cacheMissAttribution".into(), cache_miss_attribution(db, cutoff)?);
    // All-time, not the 24h range: a gate reads these over a release, and `firstAt`/`lastAt` give the span.
    // The key is omitted completely when nothing was recorded so the dashboard JSON is unchanged until then.
    if let Some(ownership) = db.session_ownership_stats(0)
        && let Ok(value) = serde_json::to_value(&ownership)
    {
        out.insert("sessionOwnership".into(), value);
    }
    Ok(Value::Object(out))
}

/// 원본 `formatPercent`.
fn format_percent(ratio: f64) -> String {
    format!("{}%", js_to_fixed(ratio * 100.0, 1))
}

/// 원본 `formatCost`.
fn format_cost(v: f64) -> String {
    if v < 0.01 {
        format!("${}", js_to_fixed(v, 4))
    } else if v < 1.0 {
        format!("${}", js_to_fixed(v, 3))
    } else {
        format!("${}", js_to_fixed(v, 2))
    }
}

/// 원본 `normalizePremiumRequests`.
fn normalize_premium_requests(v: f64) -> f64 {
    gjc_ui::js::js_round((v + f64::EPSILON) * 100.0) / 100.0
}

fn sanitize(text: &str) -> String {
    gjc_tui::autocomplete::sanitize_display_line(text)
}

fn num_of(v: &Value, key: &str) -> f64 {
    v.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn text_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// 원본 `printStatsSummary`.
fn print_summary(io: &mut Io, stats: &Value) {
    let overall = &stats["overall"];
    let failures = &stats["failures"];
    io.println(&chalk::bold("\n=== AI Usage Statistics ===\n"));
    io.println(&chalk::bold("Overall:"));
    io.println(&format!("  Requests: {} ({} errors)", format_number(num_of(overall, "totalRequests")), format_number(num_of(overall, "failedRequests"))));
    io.println(&format!("  Error Rate: {}", format_percent(num_of(overall, "errorRate"))));
    io.println(&format!("  Total Tokens: {}", format_number(num_of(overall, "totalInputTokens") + num_of(overall, "totalOutputTokens"))));
    io.println(&format!("  Input Tokens: {}", format_number(num_of(overall, "totalInputTokens"))));
    io.println(&format!("  Output Tokens: {}", format_number(num_of(overall, "totalOutputTokens"))));
    io.println(&format!("  Cache Rate: {}", format_percent(num_of(overall, "cacheRate"))));
    io.println(&format!("  Total Cost: {}", format_cost(num_of(overall, "totalCost"))));
    io.println(&format!("  Premium Requests: {}", format_number(normalize_premium_requests(num_of(overall, "totalPremiumRequests")))));
    let duration = |key: &str| overall.get(key).and_then(Value::as_f64).map_or_else(|| "-".to_string(), format_duration);
    io.println(&format!("  Avg Duration: {}", duration("avgDuration")));
    io.println(&format!("  Avg TTFT: {}", duration("avgTtft")));
    if let Some(tps) = overall.get("avgTokensPerSecond").and_then(Value::as_f64) {
        io.println(&format!("  Avg Tokens/s: {}", js_to_fixed(tps, 1)));
    }

    io.println(&chalk::bold("\nProvider Failures:"));
    io.println(&format!(
        "  Error+Abort Share: {} ({} errors, {} aborts)",
        format_percent(num_of(failures, "failureShare")),
        format_number(num_of(failures, "erroredRequests")),
        format_number(num_of(failures, "abortedRequests"))
    ));
    io.println(&format!("  Failed Duration: {}", format_duration(num_of(failures, "failedDurationMs"))));
    io.println(&format!(
        "  Post-Failure Full-Miss Tokens: {} ({}/{} requests)",
        format_number(num_of(failures, "postFailureFullMissTokens")),
        format_number(num_of(failures, "postFailureFullMissRequests")),
        format_number(num_of(failures, "postFailureRequests"))
    ));

    let by_model = list(stats, "byModel");
    if !by_model.is_empty() {
        io.println(&chalk::bold("\nBy Model:"));
        for m in by_model.iter().take(10) {
            io.println(&format!(
                "  {}: {} reqs, {}, {} cache",
                sanitize(text_of(m, "model")),
                format_number(num_of(m, "totalRequests")),
                format_cost(num_of(m, "totalCost")),
                format_percent(num_of(m, "cacheRate"))
            ));
        }
    }
    let by_agent = list(stats, "byAgent");
    if !by_agent.is_empty() {
        io.println(&chalk::bold("\nBy Agent Role:"));
        for a in by_agent {
            io.println(&format!(
                "  {}: {} reqs, {} input / {} output, {} cache, {}",
                sanitize(text_of(a, "agent")),
                format_number(num_of(a, "totalRequests")),
                format_number(num_of(a, "totalInputTokens")),
                format_number(num_of(a, "totalOutputTokens")),
                format_percent(num_of(a, "cacheRate")),
                format_cost(num_of(a, "totalCost"))
            ));
        }
    }
    let by_folder = list(stats, "byFolder");
    if !by_folder.is_empty() {
        io.println(&chalk::bold("\nBy Folder:"));
        for fo in by_folder.iter().take(10) {
            io.println(&format!("  {}: {} reqs, {}", sanitize(text_of(fo, "folder")), format_number(num_of(fo, "totalRequests")), format_cost(num_of(fo, "totalCost"))));
        }
    }
    let misses = &stats["cacheMissAttribution"];
    if num_of(misses, "trackedRequests") > 0.0 {
        io.println(&chalk::bold("\nCache Prefix Misses:"));
        io.println(&format!("  Misses: {} of {} tracked follow-up requests", format_number(num_of(misses, "prefixMisses")), format_number(num_of(misses, "trackedRequests"))));
        io.println(&format!("  Client-caused: {} ({})", format_number(num_of(misses, "clientCausedMisses")), format_percent(num_of(misses, "clientCausedShare"))));
        io.println(&format!("  Provider-side (prefix intact): {}", format_number(num_of(misses, "providerSideMisses"))));
        io.println(&format!("  Model switch: {}", format_number(num_of(misses, "modelSwitchMisses"))));
        for cause in list(misses, "byCause") {
            let change = text_of(cause, "change");
            let label = match cause.get("divergedRole").and_then(Value::as_str).filter(|r| !r.is_empty()) {
                Some(role) => format!("{change} ({role})"),
                None => change.to_string(),
            };
            io.println(&format!("    {}: {}", sanitize(&label), format_number(num_of(cause, "misses"))));
        }
    }
    if let Some(so_val) = stats.get("sessionOwnership")
        && let Ok(so) = serde_json::from_value::<gjc_session::ownership_stats::SessionOwnershipStats>(so_val.clone())
    {
        let lines = gjc_session::ownership_stats::format_session_ownership_summary(&so);
        io.println(&chalk::bold("\nSession Ownership (local counters, all time):"));
        for line in lines.iter().skip(1) {
            io.println(line);
        }
    }
    io.println("");
}

/// 원본 `shortenSessionFile`.
fn shorten_session_file(p: &str) -> &str {
    const MARKER: &str = "/sessions/";
    p.find(MARKER).map_or(p, |i| &p[i + MARKER.len()..])
}

/// 원본 `createSyncProgressReporter`: TTY의 stderr에서만 한 줄 진행 막대를 그린다. 아니면 조용하다.
struct Progress {
    tty: bool,
    last_width: usize,
    last_render: Option<std::time::Instant>,
}

impl Progress {
    fn on_progress(&mut self, current: usize, total: usize, file: &str) {
        if !self.tty {
            return;
        }
        let now = std::time::Instant::now();
        // 약 30fps로 거르되 마지막 파일은 늘 그린다.
        if current < total && self.last_render.is_some_and(|t| now.duration_since(t).as_millis() < 33) {
            return;
        }
        self.last_render = Some(now);
        let label = chalk::dim(shorten_session_file(file));
        let pct = format!("{:>3}", js_to_fixed(current as f64 / total as f64 * 100.0, 0));
        let counter = chalk::cyan(&format!("[{current}/{total}]"));
        let line = format!("{counter} {pct}%  {label}");
        let columns = terminal_columns().unwrap_or(120);
        let trimmed = truncate_to_columns(&line, columns.saturating_sub(1));
        let mut err = std::io::stderr();
        let _ = write!(err, "\r{trimmed:<width$}", width = self.last_width);
        let _ = err.flush();
        self.last_width = trimmed.encode_utf16().count();
    }

    fn finish(&mut self) {
        if !self.tty || self.last_width == 0 {
            return;
        }
        let mut err = std::io::stderr();
        let _ = write!(err, "\r{}\r", " ".repeat(self.last_width));
        let _ = err.flush();
        self.last_width = 0;
    }
}

fn terminal_columns() -> Option<usize> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &mut ws) };
    (rc == 0 && ws.ws_col > 0).then_some(ws.ws_col as usize)
}

/// 원본 `truncateToColumns`: 폭이 넘치면 앞쪽 UTF-16 단위로 자르고 `…`를 붙인다(ANSI를 헤아리지 않는 어림 자르기까지 같다).
fn truncate_to_columns(line: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if (gjc_tui::utils::visible_width(line)) <= max {
        return line.to_string();
    }
    let units: Vec<u16> = line.encode_utf16().take(max.saturating_sub(1)).collect();
    format!("{}\u{2026}", String::from_utf16_lossy(&units))
}

/// 원본 `isStatsHelpFastPath`·`showStatsFastHelp`(`cli-main.ts`): `--help`·`-h`가 어디에 있든 파싱 전에 이 고정 도움말을 쓴다.
fn fast_help(io: &mut Io) {
    let bin = std::env::args().next().and_then(|a| std::path::Path::new(&a).file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_else(|| "gjc".into());
    io.print(&format!(
        "Usage: {bin} stats [options]\n\nView usage statistics\n\nOptions:\n  -p, --port <number>   Port for the dashboard server (default: 3847)\n  -j, --json            Output stats as JSON\n  -s, --summary         Print summary to console\n  -h, --help            Show this help\n"
    ));
}

pub fn run(def: &CommandDef, argv: &[String], io: &mut Io) -> Result<(), CliParseError> {
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        fast_help(io);
        return Ok(());
    }
    let parsed = parse(def, argv)?;
    let json_mode = parsed.flag_bool("json").unwrap_or(false);
    let summary = parsed.flag_bool("summary").unwrap_or(false);
    let paths = match gjc_session::Paths::from_env() {
        Ok(p) => p,
        Err(e) => {
            io.eprintln(&chalk::red(&e));
            io.code = 1;
            return Ok(());
        }
    };
    // 원본 `getStatsDbPath()` = `rootSubdir("stats.db", "data")`: XDG 데이터 재배치가 있으면 그 아래, 아니면 설정 뿌리 아래.
    let db_root = if paths.data_dir() != paths.agent_dir() { paths.data_dir().to_path_buf() } else { paths.config_root().to_path_buf() };
    let db = StatsDb::new(db_root.join("stats.db"));

    // 진행 막대는 stderr로 바로 쓴다(나머지 출력은 끝에 한꺼번에 나간다).
    let mut err = std::io::stderr();
    let _ = err.write_all(b"Syncing session files...\n");
    let _ = err.flush();
    let mut progress = Progress { tty: std::io::stderr().is_terminal(), last_width: 0, last_render: None };
    let synced = sync_all_sessions(&db, &paths.sessions_root(), |e| progress.on_progress(e.current, e.total, e.session_file));
    progress.finish();
    let result = synced.and_then(|(processed, files)| db.message_count().map(|total| (processed, files, total)));
    let (processed, files, total) = match result {
        Ok(v) => v,
        Err(e) => {
            io.eprintln(&e);
            io.code = 1;
            return Ok(());
        }
    };
    let line = format!("Synced {processed} new entries from {files} files ({total} total)\n");
    // `--json`의 stdout은 JSON 문서 하나여야 파서로 흘릴 수 있다.
    if json_mode {
        io.eprint(&format!("{line}\n"));
    } else {
        io.println(&line);
    }
    let stats = match dashboard_stats(&db) {
        Ok(v) if json_mode || summary => v,
        Ok(_) => {
            io.eprintln("The stats dashboard server is not available in this build; use `stats --summary` or `stats --json`.");
            io.code = 1;
            return Ok(());
        }
        Err(e) => {
            io.eprintln(&e);
            io.code = 1;
            return Ok(());
        }
    };
    if json_mode {
        io.println(&super::config::js_json(&stats, Some(2)));
    } else {
        print_summary(io, &stats);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subcmd::stats_db::sync_all_sessions;

    #[test]
    fn 수_서식() {
        assert_eq!(format_cost(0.0031), "$0.0031");
        assert_eq!(format_cost(0.5), "$0.500");
        assert_eq!(format_cost(12.345), "$12.35");
        assert_eq!(format_percent(0.1675), "16.8%");
        assert_eq!(normalize_premium_requests(2.0049999), 2.0);
    }

    #[test]
    fn 긴_줄은_앞부분과_말줄임표로_자른다() {
        assert_eq!(truncate_to_columns("abcdef", 4), "abc\u{2026}");
        assert_eq!(truncate_to_columns("abc", 4), "abc");
        assert_eq!(truncate_to_columns("abc", 0), "");
        assert_eq!(shorten_session_file("/x/sessions/a/b.jsonl"), "a/b.jsonl");
    }

    /// 세션 파일을 동기화해 요약 수치와 재동기화(증분)를 확인한다. 시스템 `sqlite3`가 필요하다.
    #[test]
    fn 동기화는_행을_모으고_다시_돌려도_늘지_않는다() {
        if std::process::Command::new("sqlite3").arg("--version").output().is_err() {
            return;
        }
        let root = std::env::temp_dir().join(format!("gjcn-stats-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sessions = root.join("sessions");
        std::fs::create_dir_all(sessions.join("--w--p--")).unwrap();
        let now = now_ms();
        let line = |id: &str, stop: &str| format!("{{\"type\":\"message\",\"id\":\"{id}\",\"message\":{{\"role\":\"assistant\",\"model\":\"m\",\"provider\":\"p\",\"api\":\"x\",\"timestamp\":{now},\"stopReason\":\"{stop}\",\"usage\":{{\"input\":10,\"output\":5,\"cacheRead\":0,\"cacheWrite\":0,\"totalTokens\":15}}}}}}\n");
        std::fs::write(sessions.join("--w--p--/a.jsonl"), format!("{}{}", line("a1", "stop"), line("a2", "error"))).unwrap();
        let db = StatsDb::new(root.join("stats.db"));
        assert_eq!(sync_all_sessions(&db, &sessions, |_| {}).unwrap(), (2, 1));
        assert_eq!(sync_all_sessions(&db, &sessions, |_| {}).unwrap(), (0, 0));
        assert_eq!(db.message_count().unwrap(), 2);
        let stats = dashboard_stats(&db).unwrap();
        assert_eq!(stats["overall"]["totalRequests"], json!(2));
        assert_eq!(stats["overall"]["failedRequests"], json!(1));
        assert_eq!(stats["byFolder"][0]["folder"], json!("/w/p/"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dashboard_stats_and_summary_include_session_ownership_only_when_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let db = StatsDb::new(dir.path().join("stats.db"));
        db.init().unwrap();

        let empty = dashboard_stats(&db).unwrap();
        assert!(empty.get("sessionOwnership").is_none());

        let mut io_empty = Io::default();
        print_summary(&mut io_empty, &empty);
        assert!(!io_empty.out.contains("Session Ownership (local counters, all time):"));

        // Record counters from >30 days ago to verify all-time (not 24h range) aggregation.
        let old_ts = 1_704_067_200_000_i64; // 2024-01-01T00:00:00Z
        let new_ts = 1_704_412_800_000_i64; // 2024-01-05T00:00:00Z
        let mut c1 = std::collections::BTreeMap::new();
        c1.insert("claim_acquired".to_string(), 3);
        c1.insert("claim_held".to_string(), 1);
        gjc_session::ownership_stats::record_session_ownership_counts(db.path(), &c1, old_ts, "0.21.0").unwrap();
        let mut c2 = std::collections::BTreeMap::new();
        c2.insert("claim_acquired".to_string(), 2);
        gjc_session::ownership_stats::record_session_ownership_counts(db.path(), &c2, new_ts, "0.21.1").unwrap();

        let with_so = dashboard_stats(&db).unwrap();
        let so = with_so.get("sessionOwnership").expect("sessionOwnership present");
        assert_eq!(so["reports"], json!(2));
        assert_eq!(so["firstAt"], json!(old_ts));
        assert_eq!(so["lastAt"], json!(new_ts));
        assert_eq!(so["counters"]["claim_acquired"], json!(5));
        assert_eq!(so["counters"]["claim_held"], json!(1));
        assert_eq!(so["byVersion"]["0.21.0"]["reports"], json!(1));
        assert_eq!(so["byVersion"]["0.21.1"]["reports"], json!(1));

        let mut io_full = Io::default();
        print_summary(&mut io_full, &with_so);
        assert!(io_full.out.contains("Session Ownership (local counters, all time):"));
        assert!(io_full.out.contains("  Recorded: 2024-01-01 to 2024-01-05, 2 process reports"));
        assert!(io_full.out.contains("  claim_acquired: 5"));
        assert!(io_full.out.contains("  claim_held: 1"));
        assert!(io_full.out.contains("  By version:"));
        assert!(io_full.out.contains("    0.21.0 (1 reports): claim_acquired=3, claim_held=1"));
        assert!(io_full.out.contains("    0.21.1 (1 reports): claim_acquired=2"));
    }
}
