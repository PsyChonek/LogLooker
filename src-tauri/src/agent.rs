//! Tools an AI agent (Claude Code or any MCP client) can call while the app is
//! running, served by the agent bridge plugin on 127.0.0.1. They run the same
//! search, chart and sync code as the UI, but the agent keeps its own stored
//! search and cancel flags, so nothing it does replaces what the user sees.
//!
//! Every tool answers with a summary first and lets the agent page or drill
//! down from there, so a search over millions of lines costs a few hundred
//! tokens rather than the lines themselves.

use crate::auth::TokenState;
use crate::cache::{self, SyncProgress, SyncSummary};
use crate::chart::{Bucket, ChartData, ChartMode, ChartRequest, GroupBy, Metric, ValueSource};
use crate::config::{self, AppConfig, ConfigState, ServiceConfig};
use crate::logger::LogState;
use crate::memcache::MemCache;
use crate::plugin::{FieldType, PluginState, Registry};
use crate::search::{ContextWindow, SearchHit, SearchProgress, SearchRequest, SearchSpec};
use crate::session::{self, SearchCancel, SearchState, ServiceLabels};
use crate::syncing::{self, SyncCancel, SyncContext, SyncEvent, SyncLocks};
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager, Runtime};
use tauri_plugin_agent_bridge::{json, text, Builder, NoArgs, Page, PageArgs, Tool, ToolError};

/// The port Claude Code is pointed at. Client configurations are static, so it
/// stays fixed; the user can still change it in the AI access settings.
pub const DEFAULT_PORT: u16 = 47821;

/// Longest window a search or sync may cover. A sync downloads every day in
/// its range, so an agent asking for months would pull far more than anyone
/// meant to approve.
pub const MAX_WINDOW_DAYS: i64 = 31;
const MAX_SINCE_MINUTES: u32 = MAX_WINDOW_DAYS as u32 * 24 * 60;
/// Date span a sync may resolve to: the 31-day window plus a day on each side
/// for log clocks ahead of or behind UTC.
const MAX_SYNC_DATE_SPAN_DAYS: i64 = MAX_WINDOW_DAYS + 2;
/// Services one sync call may download, each a separate remote listing.
pub const MAX_SYNC_SERVICES: usize = 20;
/// Services one search may cover.
pub const MAX_SEARCH_SERVICES: usize = 100;
/// Longest query accepted; a pathological regex is the only way a long one helps.
const MAX_QUERY_CHARS: usize = 2000;
/// Upper bounds for the per-hit text sizes an agent can ask for.
const MAX_HIT_CHARS: usize = 4000;
const MAX_ENTRY_CHARS: usize = 20_000;
const MAX_CONTEXT_LINES: usize = 200;

/// The agent's own stored search and cancel flags, next to (never instead of)
/// the UI's `SearchState`, `SearchCancel` and `SyncCancel`.
#[derive(Default)]
pub struct AgentState {
    pub search: SearchState,
    pub search_cancel: SearchCancel,
    pub sync_cancel: SyncCancel,
}

impl AgentState {
    pub fn new() -> Self {
        Self::default()
    }
}

/// The app state the read tools work on.
pub struct AgentContext<'a> {
    pub config: &'a ConfigState,
    pub plugins: &'a PluginState,
    pub cache: &'a Arc<MemCache>,
    pub agent: &'a AgentState,
}

const INSTRUCTIONS: &str = "LogLooker searches log files it has cached from the user's services. \
Typical flow: list_services to see what exists and how fresh its cache is; sync_logs to download \
new log data (the user confirms it); search_logs with since_minutes or a UTC time range, which \
returns counts and a few sample hits; then get_search_hits (paged), get_hit_context and \
aggregate_hits to drill into that result. get_query_help explains the query syntax and lists the \
fields and preset queries. Your searches are kept apart from the user's own search in the app. \
Prefer narrow time windows and specific queries: responses over 40 KB are cut.";

/// The plugin with every LogLooker tool registered. `lib.rs` builds it as is;
/// tests add a settings path and a confirmer before building.
pub fn builder<R: Runtime>() -> Builder<R> {
    Builder::new("loglooker")
        .default_port(DEFAULT_PORT)
        .instructions(INSTRUCTIONS)
        .tool(list_services_tool())
        .tool(query_help_tool())
        .tool(search_logs_tool())
        .tool(search_hits_tool())
        .tool(hit_context_tool())
        .tool(aggregate_tool())
}

fn context<R: Runtime>(app: &tauri::AppHandle<R>) -> AgentContext<'_> {
    AgentContext {
        config: app.state::<ConfigState>().inner(),
        plugins: app.state::<PluginState>().inner(),
        cache: app.state::<Arc<MemCache>>().inner(),
        agent: app.state::<AgentState>().inner(),
    }
}

// --- Shared argument handling -------------------------------------------------

/// Parses a time the way an agent is likely to write it: `2026-12-01T10:15:00`,
/// with a space instead of the `T`, without seconds, with fractional seconds, a
/// trailing `Z`, or a bare date (midnight). Always read as UTC.
pub fn parse_utc(value: &str) -> Result<NaiveDateTime, String> {
    let trimmed = value.trim();
    if let Ok(with_zone) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(with_zone.naive_utc());
    }
    let plain = trimmed.trim_end_matches(['Z', 'z']).replace(' ', "T");
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(time) = NaiveDateTime::parse_from_str(&plain, format) {
            return Ok(time);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(&plain, "%Y-%m-%d") {
        return Ok(date.and_hms_opt(0, 0, 0).expect("midnight is valid"));
    }
    Err(format!(
        "Cannot read the time \"{value}\". Use UTC like 2026-12-01T10:15:00."
    ))
}

/// A relative window must reach back at least a minute and at most 31 days.
pub fn check_since_minutes(minutes: u32) -> Result<u32, String> {
    if minutes == 0 || minutes > MAX_SINCE_MINUTES {
        return Err(format!(
            "since_minutes must be between 1 and {MAX_SINCE_MINUTES} ({MAX_WINDOW_DAYS} days), got {minutes}."
        ));
    }
    Ok(minutes)
}

fn parse_date(value: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(value.trim(), "%Y-%m-%d")
        .map_err(|_| format!("Cannot read the date \"{value}\". Use YYYY-MM-DD."))
}

/// The services a call is about: the ids it named, every service of the
/// environment it named, or every service when only one environment has any.
pub fn resolve_services(
    config: &AppConfig,
    service_ids: Option<&[String]>,
    environment: Option<&str>,
) -> Result<Vec<ServiceConfig>, String> {
    if let Some(ids) = service_ids.filter(|ids| !ids.is_empty()) {
        let unknown: Vec<&str> = ids
            .iter()
            .filter(|id| !config.services.iter().any(|s| &s.id == *id))
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "Unknown service id(s): {}. Call list_services for the valid ids.",
                unknown.join(", ")
            ));
        }
        return Ok(config
            .services
            .iter()
            .filter(|s| ids.contains(&s.id))
            .cloned()
            .collect());
    }
    if let Some(environment) = environment {
        let services: Vec<ServiceConfig> = config
            .services
            .iter()
            .filter(|s| s.environment.eq_ignore_ascii_case(environment))
            .cloned()
            .collect();
        if services.is_empty() {
            return Err(format!(
                "No services in environment \"{environment}\". Call list_services for the environments."
            ));
        }
        return Ok(services);
    }
    let mut environments: Vec<&str> = config
        .services
        .iter()
        .map(|s| s.environment.as_str())
        .collect();
    environments.sort_unstable();
    environments.dedup();
    match environments.len() {
        0 => Err("No services are configured. Ask the user to add one in the Services tab.".into()),
        1 => Ok(config.services.clone()),
        _ => Err(format!(
            "Services exist in several environments ({}). Pass environment or service_ids.",
            environments.join(", ")
        )),
    }
}

/// Cuts long text to `max` bytes on a character boundary, saying how much was left out.
fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... [{} more bytes]", &text[..end], text.len() - end)
}

fn format_time(time: NaiveDateTime) -> String {
    time.format("%Y-%m-%dT%H:%M:%S%.3f").to_string()
}

// --- list_services ------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListServicesArgs {
    /// Only services of this environment id.
    pub environment: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ServiceInfo {
    pub id: String,
    pub name: String,
    pub environment: String,
    pub plugin: String,
    /// False when no endpoint is set, which means it cannot be synced.
    pub can_sync: bool,
    pub cached_files: usize,
    pub cached_mb: f64,
    /// Oldest and newest cached log line, in the service's own log clock.
    pub oldest_cached: Option<String>,
    pub newest_cached: Option<String>,
    /// Minutes the log clock runs ahead of UTC; null when not known yet (then log time is treated as UTC).
    pub log_offset_minutes: Option<i32>,
    /// How old the newest cached line is. A large value means sync_logs is needed for recent questions.
    pub minutes_since_newest: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct EnvironmentInfo {
    pub id: String,
    pub label: String,
    pub services: usize,
}

#[derive(Debug, Serialize)]
pub struct ServiceList {
    pub now_utc: String,
    pub environments: Vec<EnvironmentInfo>,
    pub services: Vec<ServiceInfo>,
}

pub fn list_services(
    config: &AppConfig,
    registry: &Registry,
    environment: Option<&str>,
    now: DateTime<Utc>,
) -> Result<ServiceList, String> {
    let environments = config::environments(config, registry)
        .into_iter()
        .map(|env| EnvironmentInfo {
            services: config
                .services
                .iter()
                .filter(|s| s.environment == env.id)
                .count(),
            id: env.id,
            label: env.label,
        })
        .collect();
    let mut services = Vec::new();
    for service in &config.services {
        if environment.is_some_and(|env| !service.environment.eq_ignore_ascii_case(env)) {
            continue;
        }
        let status = cache::cache_status(service)?;
        let minutes_since_newest = status.newest.map(|newest| {
            let utc = newest - Duration::minutes(i64::from(status.log_offset_minutes.unwrap_or(0)));
            (now.naive_utc() - utc).num_minutes()
        });
        services.push(ServiceInfo {
            id: service.id.clone(),
            name: service.name.clone(),
            environment: service.environment.clone(),
            plugin: service.pack_id.clone(),
            can_sync: service.endpoint.is_some(),
            cached_files: status.files,
            cached_mb: (status.compressed_bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0,
            oldest_cached: status.oldest.map(format_time),
            newest_cached: status.newest.map(format_time),
            log_offset_minutes: status.log_offset_minutes,
            minutes_since_newest,
        });
    }
    Ok(ServiceList {
        now_utc: format_time(now.naive_utc()),
        environments,
        services,
    })
}

fn list_services_tool<R: Runtime>() -> Tool<R> {
    Tool::read(
        "list_services",
        "List the environments and services LogLooker can search, with how much is cached and how \
         fresh the cache is (minutes_since_newest). Call this first to get service ids.",
        |ctx, args: ListServicesArgs| async move {
            let config = ctx
                .app()
                .state::<ConfigState>()
                .0
                .lock()
                .map_err(|e| ToolError::new(e.to_string()))?
                .clone();
            let registry = ctx.app().state::<PluginState>().snapshot();
            let list = list_services(&config, &registry, args.environment.as_deref(), Utc::now())
                .map_err(ToolError::new)?;
            json(&list)
        },
    )
}

// --- get_query_help -----------------------------------------------------------

const QUERY_SYNTAX: &str = "Query syntax
- A hit is a log entry: a line with a timestamp plus its continuation lines (stack traces, SQL). A match on any line of the entry makes the entry a hit.
- An empty query matches every entry in the time window.
- Default (is_regex false): plain substring, case-insensitive unless case_sensitive is true.
- is_regex true: Rust regex syntax, for example \\b(ERROR|FATAL)\\b or Timeout|deadlock. Look-around works too.
- Exclusions: start the pattern with negative look-aheads to drop whole entries, for example ^(?!.*HealthCheck)(?!.*/metrics).*ERROR keeps ERROR entries that mention neither.
- Named groups such as (?<db>SqlException)|(?<http>HttpRequestException) label which alternative matched; aggregate_hits with group_by matchedGroup counts per group.
- Times: log lines carry no zone. since_minutes, time_from and time_to are UTC; each service's detected log clock offset (list_services) is applied before comparing. Hit timestamps are shown in the service's log clock.";

pub fn query_help(config: &AppConfig, registry: &Registry) -> String {
    let mut out = String::from(QUERY_SYNTAX);
    out.push_str("\n\nFields extracted from entries (key: label, type). They appear in hits and can be used in aggregate_hits as group_field or value_field:\n");
    for field in registry.fields() {
        let kind = match field.kind {
            FieldType::Number => "number",
            FieldType::Guid => "guid",
            FieldType::String => "text",
        };
        out.push_str(&format!("- {}: {}, {kind}\n", field.key, field.label));
    }
    let presets = config::preset_queries(registry);
    if !presets.is_empty() {
        out.push_str("\nPreset queries from the plugins:\n");
        for preset in presets {
            out.push_str(&format!(
                "- {}: {} (is_regex {})\n",
                preset.name, preset.query, preset.is_regex
            ));
        }
    }
    if !config.saved_queries.is_empty() {
        out.push_str("\nQueries the user saved:\n");
        for saved in &config.saved_queries {
            out.push_str(&format!(
                "- {}: {} (is_regex {})\n",
                saved.name, saved.query, saved.is_regex
            ));
        }
    }
    out
}

fn query_help_tool<R: Runtime>() -> Tool<R> {
    Tool::read(
        "get_query_help",
        "Explain the search query syntax and list the fields that can be grouped or measured, plus \
         preset and saved queries. Read it before writing a regex query.",
        |ctx, _args: NoArgs| async move {
            let config = ctx
                .app()
                .state::<ConfigState>()
                .0
                .lock()
                .map_err(|e| ToolError::new(e.to_string()))?
                .clone();
            let registry = ctx.app().state::<PluginState>().snapshot();
            text(query_help(&config, &registry))
        },
    )
}

// --- search_logs --------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Text or regex to look for. Empty matches every entry in the window. See get_query_help.
    #[serde(default)]
    pub query: String,
    /// Treat query as a regex. Default false (plain substring).
    #[serde(default)]
    pub is_regex: bool,
    /// Default false.
    #[serde(default)]
    pub case_sensitive: bool,
    /// Service ids from list_services. Default: every service of `environment`.
    pub service_ids: Option<Vec<String>>,
    /// Environment id. Needed when services exist in more than one environment and service_ids is not given.
    pub environment: Option<String>,
    /// Only entries from the last N minutes: 1 to 44640 (31 days). Default 60 when no time_from is given.
    pub since_minutes: Option<u32>,
    /// Window start in UTC, for example 2026-12-01T10:00:00. Ignored when since_minutes is set. The window may span at most 31 days.
    pub time_from: Option<String>,
    /// Window end in UTC. Optional, open-ended by default.
    pub time_to: Option<String>,
    /// How many of the newest hits to include. Default 5, at most 50.
    pub sample: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct HitView {
    /// Position in the stored result (newest first); pass it to get_hit_context.
    pub index: usize,
    pub service: String,
    /// In the service's log clock
    pub time: Option<String>,
    pub file: String,
    pub line: u64,
    pub text: String,
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub fields: Map<String, Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matched_groups: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_before: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub context_after: Vec<String>,
}

/// Which extracted fields a hit view carries: all, or only the listed keys.
fn hit_view(index: usize, hit: SearchHit, max_chars: usize, only: Option<&[String]>) -> HitView {
    let mut fields: Vec<(String, String)> = hit
        .fields
        .into_iter()
        .filter(|(key, _)| only.is_none_or(|keys| keys.contains(key)))
        .collect();
    fields.sort();
    HitView {
        index,
        service: hit.service_id,
        time: hit.timestamp.map(format_time),
        file: hit.file,
        line: hit.line_number,
        text: clip(&hit.line, max_chars),
        fields: fields
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect(),
        matched_groups: hit.matched_groups,
        context_before: Vec::new(),
        context_after: Vec::new(),
    }
}

#[derive(Debug, Serialize)]
pub struct SearchWindow {
    pub from_utc: Option<String>,
    pub to_utc: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SearchSummary {
    pub total_hits: usize,
    /// The configured hit cap cut the result short; narrow the query or window.
    pub truncated: bool,
    pub window: SearchWindow,
    pub services: Vec<String>,
    pub files_scanned: usize,
    pub lines_scanned: u64,
    pub duration_ms: u64,
    pub newest_hit: Option<String>,
    pub oldest_hit: Option<String>,
    pub hits_by_service: Map<String, Value>,
    /// Counts per value of the plugins' level field, when the logs have one
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub hits_by_level: Map<String, Value>,
    /// Field keys present in this result
    pub fields: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub group_names: Vec<String>,
    pub sample: Vec<HitView>,
    pub next: &'static str,
}

/// The `SearchRequest` an agent search runs: the UTC window it asked for, and
/// a date range wide enough for any log clock, which the window then prunes.
pub fn search_request(args: &SearchArgs, now: DateTime<Utc>) -> Result<SearchRequest, String> {
    if args.query.chars().count() > MAX_QUERY_CHARS {
        return Err(format!(
            "The query is longer than {MAX_QUERY_CHARS} characters. Use a shorter pattern."
        ));
    }
    let now = now.naive_utc();
    let (time_from, time_to) = match (args.since_minutes, args.time_from.as_deref()) {
        (Some(minutes), _) => {
            let minutes = check_since_minutes(minutes)?;
            (now - Duration::minutes(i64::from(minutes)), None)
        }
        (None, Some(from)) => (
            parse_utc(from)?,
            args.time_to.as_deref().map(parse_utc).transpose()?,
        ),
        (None, None) if args.time_to.is_some() => {
            return Err("time_to needs time_from (or use since_minutes).".into())
        }
        (None, None) => (now - Duration::minutes(60), None),
    };
    if time_to.is_some_and(|to| to < time_from) {
        return Err("time_to is before time_from.".into());
    }
    // An open end reaches to now, so that is the span a scan would cover
    if time_to.unwrap_or(now.max(time_from)) - time_from > Duration::days(MAX_WINDOW_DAYS) {
        return Err(format!(
            "The window is longer than {MAX_WINDOW_DAYS} days. Search a shorter time range."
        ));
    }
    // No real log clock is more than 14 hours from UTC; collect_files narrows
    // the dated files to the window on each service's own clock
    let slack = Duration::hours(14);
    Ok(SearchRequest {
        service_ids: Vec::new(),
        date_from: (time_from - slack).date(),
        date_to: (time_to.unwrap_or(now) + slack).date(),
        time_from: Some(time_from),
        time_to,
        query: args.query.clone(),
        is_regex: args.is_regex,
        case_sensitive: args.case_sensitive,
        context_lines: 0,
    })
}

fn count_request(group_by: GroupBy, group_field: Option<String>) -> ChartRequest {
    ChartRequest {
        mode: ChartMode::Category,
        bucket: Bucket::Auto,
        group_by,
        custom_regex: None,
        metric: Metric::Count,
        value_source: ValueSource::Field,
        group_field,
        value_field: None,
        top_n: 50,
    }
}

fn add_counts(into: &mut Map<String, Value>, data: &ChartData) {
    let Some(series) = data.series.first() else {
        return;
    };
    for (label, value) in data.labels.iter().zip(&series.values) {
        let count = value.unwrap_or(0.0) as u64;
        let total = into.get(label).and_then(Value::as_u64).unwrap_or(0) + count;
        into.insert(label.clone(), Value::from(total));
    }
}

/// Runs a search into the agent's own slot and summarizes it.
pub async fn search_logs(
    ctx: &AgentContext<'_>,
    args: &SearchArgs,
    now: DateTime<Utc>,
    on_progress: impl Fn(SearchProgress) + Send + Sync + 'static,
) -> Result<SearchSummary, String> {
    let config = ctx.config.0.lock().map_err(|e| e.to_string())?.clone();
    let services = resolve_services(
        &config,
        args.service_ids.as_deref(),
        args.environment.as_deref(),
    )?;
    if services.len() > MAX_SEARCH_SERVICES {
        return Err(format!(
            "That is {} services; search at most {MAX_SEARCH_SERVICES} at once. Pass service_ids.",
            services.len()
        ));
    }
    let mut request = search_request(args, now)?;
    request.service_ids = services.iter().map(|s| s.id.clone()).collect();
    let window = SearchWindow {
        from_utc: request.time_from.map(format_time),
        to_utc: request.time_to.map(format_time),
    };
    let spec = SearchSpec::from_registry(&ctx.plugins.snapshot());
    let meta = session::run_search(
        &ctx.agent.search,
        request,
        config.services.clone(),
        spec,
        Arc::clone(ctx.cache),
        Arc::clone(&ctx.agent.search_cancel.0),
        session::effective_max_hits(config.search.max_hits, None),
        on_progress,
    )
    .await?;

    let by_service = session::aggregate(
        &ctx.agent.search,
        &services,
        ctx.cache,
        &count_request(GroupBy::Service, None),
        ServiceLabels::Id,
    )?;
    let mut hits_by_service = Map::new();
    add_counts(&mut hits_by_service, &by_service);

    let mut hits_by_level = Map::new();
    for field in meta.fields.iter().filter(|f| f.key.ends_with(".level")) {
        let data = session::aggregate(
            &ctx.agent.search,
            &services,
            ctx.cache,
            &count_request(GroupBy::Field, Some(field.key.clone())),
            ServiceLabels::Id,
        )?;
        add_counts(&mut hits_by_level, &data);
    }

    let (newest_hit, oldest_hit) = {
        let stored = ctx.agent.search.0.lock().map_err(|e| e.to_string())?;
        // Newest first, undated hits last
        let mut dated = stored.hits.iter().filter_map(|hit| hit.timestamp);
        (
            dated.next().map(format_time),
            dated.next_back().map(format_time),
        )
    };
    let oldest_hit = oldest_hit.or_else(|| newest_hit.clone());

    let sample_size = args.sample.unwrap_or(5).min(50);
    let sample = session::hits_page(&ctx.agent.search, ctx.cache, 0, sample_size)?
        .into_iter()
        .enumerate()
        .map(|(index, hit)| hit_view(index, hit, 500, None))
        .collect();

    Ok(SearchSummary {
        total_hits: meta.total_hits,
        truncated: meta.truncated,
        window,
        services: services.iter().map(|s| s.id.clone()).collect(),
        files_scanned: meta.files_scanned,
        lines_scanned: meta.lines_scanned,
        duration_ms: meta.duration_ms,
        newest_hit,
        oldest_hit,
        hits_by_service,
        hits_by_level,
        fields: meta.fields.iter().map(|f| f.key.clone()).collect(),
        group_names: meta.group_names,
        sample,
        next:
            "Page through all hits with get_search_hits, read one entry with its surrounding lines \
               via get_hit_context(index), or count and measure with aggregate_hits.",
    })
}

/// What the activity indicator shows while the agent's search runs.
pub fn search_progress_message(progress: &SearchProgress) -> String {
    match progress.phase.as_str() {
        "sorting" => format!("Sorting {} hits", progress.hits),
        _ => format!(
            "Scanned {} of {} files, {} hits",
            progress.files_done, progress.files_total, progress.hits
        ),
    }
}

fn search_logs_tool<R: Runtime>() -> Tool<R> {
    Tool::read(
        "search_logs",
        "Search the cached logs and return a summary: total hits, the window, counts per service and \
         level, the fields present and the newest few hits. The full result is kept for \
         get_search_hits, get_hit_context and aggregate_hits until the next search_logs call. \
         Searches only what is cached: call sync_logs first when the cache is older than the window.",
        |ctx, args: SearchArgs| async move {
            let app = ctx.app().clone();
            let deps = context(&app);
            let reporter = ctx.progress_reporter();
            let summary = search_logs(&deps, &args, Utc::now(), move |progress| {
                reporter.report(
                    progress.files_done as f64,
                    Some(progress.files_total as f64),
                    Some(&search_progress_message(&progress)),
                )
            })
            .await
            .map_err(ToolError::new)?;
            app.state::<LogState>().info(
                "agent",
                &format!(
                    "search \"{}\": {} hits in {} files",
                    args.query, summary.total_hits, summary.files_scanned
                ),
            );
            json(&summary)
        },
    )
}

// --- get_search_hits ----------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct HitsArgs {
    #[serde(flatten)]
    pub page: PageArgs,
    /// Only these extracted field keys. Omit for all fields, pass [] for none.
    pub fields: Option<Vec<String>>,
    /// Cut each entry's text to this many bytes. Default 1000, at most 4000.
    pub max_chars: Option<usize>,
}

pub fn search_hits(ctx: &AgentContext<'_>, args: &HitsArgs) -> Result<Page<HitView>, ToolError> {
    let offset = args.page.offset()?;
    let limit = args.page.limit_or(20, 100);
    let total = ctx
        .agent
        .search
        .0
        .lock()
        .map_err(|e| ToolError::new(e.to_string()))?
        .hits
        .len();
    let max_chars = args.max_chars.unwrap_or(1000).clamp(50, MAX_HIT_CHARS);
    let items = session::hits_page(&ctx.agent.search, ctx.cache, offset, limit)
        .map_err(ToolError::new)?
        .into_iter()
        .enumerate()
        .map(|(at, hit)| hit_view(offset + at, hit, max_chars, args.fields.as_deref()))
        .collect();
    Ok(Page::from_window(items, offset, total))
}

fn search_hits_tool<R: Runtime>() -> Tool<R> {
    Tool::read(
        "get_search_hits",
        "Page through the hits of the last search_logs call, newest first. 20 per page by default, \
         up to 100. Pass next_cursor back as cursor for the next page.",
        |ctx, args: HitsArgs| async move {
            let app = ctx.app().clone();
            json(&search_hits(&context(&app), &args)?)
        },
    )
}

// --- get_hit_context ----------------------------------------------------------

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct HitContextArgs {
    /// The hit's index from search_logs or get_search_hits.
    pub index: usize,
    /// Physical lines before the entry. Default 10, at most 200.
    pub before: Option<usize>,
    /// Lines after the entry. Default 10, at most 200.
    pub after: Option<usize>,
    /// Cut the entry text to this many bytes. Default 8000, at most 20000.
    pub max_chars: Option<usize>,
}

pub fn hit_context(ctx: &AgentContext<'_>, args: &HitContextArgs) -> Result<HitView, String> {
    let context = ContextWindow {
        before: args.before.unwrap_or(10).min(MAX_CONTEXT_LINES),
        after: args.after.unwrap_or(10).min(MAX_CONTEXT_LINES),
    };
    let hit = session::hit_with_context(&ctx.agent.search, ctx.cache, args.index, context)?;
    let before: Vec<String> = hit.context_before.iter().map(|l| clip(l, 500)).collect();
    let after: Vec<String> = hit.context_after.iter().map(|l| clip(l, 500)).collect();
    let mut view = hit_view(
        args.index,
        hit,
        args.max_chars.unwrap_or(8000).clamp(50, MAX_ENTRY_CHARS),
        None,
    );
    view.context_before = before;
    view.context_after = after;
    Ok(view)
}

fn hit_context_tool<R: Runtime>() -> Tool<R> {
    Tool::read(
        "get_hit_context",
        "Read one hit of the last search in full (the whole entry, including stack traces) with the \
         log lines around it in the same file.",
        |ctx, args: HitContextArgs| async move {
            let app = ctx.app().clone();
            json(&hit_context(&context(&app), &args).map_err(ToolError::new)?)
        },
    )
}

// --- aggregate_hits -----------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct AggregateArgs {
    /// category (default): one value per group, ranked. timeline: values per time bucket, one series per group.
    pub mode: Option<ChartMode>,
    /// What to group by. Default service. field needs group_field, custom needs custom_regex with a (?<key>...) group.
    pub group_by: Option<GroupBy>,
    /// Field key for group_by field, for example azure-kudu.level. See get_query_help.
    pub group_field: Option<String>,
    /// Time bucket for timeline mode. Default auto (about 200 buckets at most).
    pub bucket: Option<Bucket>,
    /// Default count. Other metrics measure value_field, or the (?<value>...) group of custom_regex.
    pub metric: Option<Metric>,
    /// Numeric field key to measure, for example azure-kudu.durationMs.
    pub value_field: Option<String>,
    /// Regex run over each hit's text for custom grouping or values.
    pub custom_regex: Option<String>,
    /// Keep the top N groups. Default 10, at most 50.
    pub top_n: Option<usize>,
}

pub fn chart_request(args: &AggregateArgs) -> ChartRequest {
    let metric = args.metric.unwrap_or(Metric::Count);
    let value_source = if args.value_field.is_none() && args.custom_regex.is_some() {
        ValueSource::Custom
    } else {
        ValueSource::Field
    };
    ChartRequest {
        mode: args.mode.unwrap_or(ChartMode::Category),
        bucket: args.bucket.unwrap_or(Bucket::Auto),
        group_by: args.group_by.unwrap_or(GroupBy::Service),
        custom_regex: args.custom_regex.clone(),
        metric,
        value_source,
        group_field: args.group_field.clone(),
        value_field: args.value_field.clone(),
        top_n: args.top_n.unwrap_or(10).clamp(1, 50),
    }
}

fn aggregate_tool<R: Runtime>() -> Tool<R> {
    Tool::read(
        "aggregate_hits",
        "Count or measure every hit of the last search (not just a page): hits per service, per \
         field value or per time bucket; sum/avg/min/max/p50/p95/p99 of a numeric field. Timeline \
         labels are bucket starts in log time; series values line up with the labels.",
        |ctx, args: AggregateArgs| async move {
            let app = ctx.app().clone();
            let deps = context(&app);
            let services = deps
                .config
                .0
                .lock()
                .map_err(|e| ToolError::new(e.to_string()))?
                .services
                .clone();
            let data = session::aggregate(
                &deps.agent.search,
                &services,
                deps.cache,
                &chart_request(&args),
                ServiceLabels::Id,
            )
            .map_err(ToolError::new)?;
            json(&data)
        },
    )
}

// --- sync_logs ----------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct SyncArgs {
    /// Service ids from list_services, at most 20. Default: every service of `environment`.
    pub service_ids: Option<Vec<String>>,
    /// Environment id. Needed when services exist in more than one environment and service_ids is not given.
    pub environment: Option<String>,
    /// How far back the synced logs must reach, in minutes: 1 to 44640 (31 days). Default 60. Only the days this covers are fetched.
    pub since_minutes: Option<u32>,
    /// First day to sync (YYYY-MM-DD), instead of since_minutes. The range may span at most 31 days.
    pub date_from: Option<String>,
    /// Last day to sync (YYYY-MM-DD). Default: same as date_from.
    pub date_to: Option<String>,
}

/// The days a "last N minutes" sync has to fetch. Log files are dated on each
/// service's own clock; a service whose clock is not known yet is covered for
/// both UTC and this machine's zone, which is where its logs nearly always are.
pub fn sync_dates(
    now: DateTime<Utc>,
    since_minutes: u32,
    offsets: &[i32],
) -> (NaiveDate, NaiveDate) {
    let now = now.naive_utc();
    let from = now - Duration::minutes(i64::from(since_minutes));
    let shifted =
        |time: NaiveDateTime, offset: i32| (time + Duration::minutes(i64::from(offset))).date();
    let offsets: &[i32] = if offsets.is_empty() { &[0] } else { offsets };
    let first = offsets
        .iter()
        .map(|o| shifted(from, *o))
        .min()
        .expect("not empty");
    let last = offsets
        .iter()
        .map(|o| shifted(now, *o))
        .max()
        .expect("not empty");
    (first, last)
}

/// What a sync call will really download: the resolved services and days. The
/// confirmation shows it, and the handler runs exactly this computation again.
#[derive(Debug, Clone)]
pub struct SyncPlan {
    pub services: Vec<ServiceConfig>,
    pub date_from: NaiveDate,
    pub date_to: NaiveDate,
}

impl SyncPlan {
    pub fn describe(&self) -> String {
        let ids: Vec<&str> = self.services.iter().map(|s| s.id.as_str()).collect();
        let days = if self.date_from == self.date_to {
            format!("day {}", self.date_from)
        } else {
            format!("days {} to {}", self.date_from, self.date_to)
        };
        format!(
            "Download new log data for {} service(s): {}. Covering {days}.",
            ids.len(),
            ids.join(", ")
        )
    }
}

/// Resolves and bounds a sync request. The span limit is checked on the final
/// dates, whichever argument produced them, so no argument form can ask for
/// more than the explicit dates may.
pub fn sync_plan(
    config: &AppConfig,
    args: &SyncArgs,
    now: DateTime<Utc>,
) -> Result<SyncPlan, String> {
    let services = resolve_services(
        config,
        args.service_ids.as_deref(),
        args.environment.as_deref(),
    )?;
    if services.len() > MAX_SYNC_SERVICES {
        return Err(format!(
            "That is {} services; sync at most {MAX_SYNC_SERVICES} per call. Pass service_ids for the ones you need.",
            services.len()
        ));
    }
    let (date_from, date_to) = match args.date_from.as_deref() {
        Some(from) => {
            let from = parse_date(from)?;
            let to = args
                .date_to
                .as_deref()
                .map(parse_date)
                .transpose()?
                .unwrap_or(from);
            if to < from {
                return Err("date_to is before date_from.".into());
            }
            (from, to)
        }
        None if args.date_to.is_some() => {
            return Err("date_to needs date_from (or use since_minutes).".into())
        }
        None => {
            let minutes = check_since_minutes(args.since_minutes.unwrap_or(60))?;
            let local = chrono::Local::now().offset().local_minus_utc() / 60;
            let mut offsets = Vec::new();
            for service in &services {
                match cache::service_offset_minutes(service) {
                    Some(offset) => offsets.push(offset),
                    None => offsets.extend([0, local]),
                }
            }
            sync_dates(now, minutes, &offsets)
        }
    };
    if (date_to - date_from).num_days() > MAX_SYNC_DATE_SPAN_DAYS {
        return Err(format!(
            "{date_from} to {date_to} is too long: a sync covers at most {MAX_WINDOW_DAYS} days."
        ));
    }
    Ok(SyncPlan {
        services,
        date_from,
        date_to,
    })
}

#[derive(Debug, Serialize)]
pub struct ServiceSyncResult {
    pub service_id: String,
    pub files_total: usize,
    pub files_downloaded: usize,
    pub files_skipped: usize,
    pub files_failed: usize,
    pub mb_downloaded: f64,
    pub newest_cached: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct SyncResult {
    pub date_from: String,
    pub date_to: String,
    pub services: Vec<ServiceSyncResult>,
}

fn sync_result(summary: SyncSummary, services: &[ServiceConfig]) -> ServiceSyncResult {
    let newest_cached = services
        .iter()
        .find(|s| s.id == summary.service_id)
        .and_then(|s| cache::cache_status(s).ok())
        .and_then(|status| status.newest)
        .map(format_time);
    let mut warnings: Vec<String> = summary
        .warnings
        .iter()
        .take(5)
        .map(|w| clip(w, 300))
        .collect();
    if summary.warnings.len() > 5 {
        warnings.push(format!(
            "... and {} more warnings",
            summary.warnings.len() - 5
        ));
    }
    ServiceSyncResult {
        service_id: summary.service_id,
        files_total: summary.files_total,
        files_downloaded: summary.files_downloaded,
        files_skipped: summary.files_skipped,
        files_failed: summary.files_failed,
        mb_downloaded: (summary.bytes_downloaded as f64 / 1_048_576.0 * 10.0).round() / 10.0,
        newest_cached,
        warnings,
    }
}

/// Turns the per-service file events of a sync into one count that only grows:
/// files finished in earlier services plus the position in the current one.
#[derive(Debug, Default)]
pub struct SyncProgressTracker {
    service: Option<String>,
    files_before: usize,
    files_in_service: usize,
}

impl SyncProgressTracker {
    /// Returns (files done, files known so far, message).
    pub fn update(&mut self, event: &SyncProgress) -> (usize, usize, String) {
        if self.service.as_deref() != Some(event.service_id.as_str()) {
            self.files_before += self.files_in_service;
            self.service = Some(event.service_id.clone());
        }
        self.files_in_service = event.file_count;
        let finished = matches!(event.state.as_str(), "done" | "skipped" | "failed");
        let done_here = event.file_index.saturating_sub(1) + usize::from(finished);
        let message = format!(
            "{}: {} ({}/{})",
            event.service_id, event.file_name, event.file_index, event.file_count
        );
        (
            self.files_before + done_here,
            self.files_before + event.file_count,
            message,
        )
    }
}

/// Downloads new log data for the chosen services through the same sync the
/// UI's Sync button runs, with the agent's own cancel flag.
pub async fn sync_logs(
    sync: &SyncContext<'_>,
    log: &LogState,
    agent: &AgentState,
    args: &SyncArgs,
    now: DateTime<Utc>,
    report: syncing::SyncReporter<'_>,
) -> Result<SyncResult, String> {
    let config = sync.config.0.lock().map_err(|e| e.to_string())?.clone();
    let plan = sync_plan(&config, args, now)?;
    let ids: Vec<String> = plan.services.iter().map(|s| s.id.clone()).collect();
    let summaries = syncing::sync_services(
        sync,
        log,
        &ids,
        plan.date_from,
        plan.date_to,
        &agent.sync_cancel.0,
        report,
    )
    .await?;
    Ok(SyncResult {
        date_from: plan.date_from.to_string(),
        date_to: plan.date_to.to_string(),
        services: summaries
            .into_iter()
            .map(|s| sync_result(s, &plan.services))
            .collect(),
    })
}

/// The confirmation text: the plan the handler will run, resolved against the
/// app's current services, or the reason the call will be refused.
pub fn sync_confirm_summary(config: &AppConfig, args: &SyncArgs, now: DateTime<Utc>) -> String {
    match sync_plan(config, args, now) {
        Ok(plan) => plan.describe(),
        Err(error) => format!("This request is invalid and will be refused: {error}"),
    }
}

/// Registers `sync_logs`. Unlike the read tools it needs the app handle: its
/// confirmation resolves the services and days against the live config, so the
/// user approves the download that will actually run.
pub fn register_sync_tool<R: Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<(), tauri_plugin_agent_bridge::Error> {
    let handle = app.clone();
    let tool = Tool::write(
        "sync_logs",
        "Download new log data from the services' sources into LogLooker's cache, so search_logs sees \
         the latest lines. Only missing or grown files are fetched (growing files get just their new \
         tail). At most 20 services and 31 days per call. Asks the user first. Returns per-service \
         counts and the newest cached line.",
        |ctx, args: SyncArgs| async move {
            let app = ctx.app().clone();
            let config = app.state::<ConfigState>();
            let plugins = app.state::<PluginState>();
            let tokens = app.state::<TokenState>();
            let locks = app.state::<SyncLocks>();
            let sync = SyncContext {
                config: &config,
                plugins: &plugins,
                tokens: &tokens,
                locks: &locks,
            };
            // The services table keeps its cached size and coverage current; the
            // UI's own progress column is left to the user's syncs. The agent
            // activity indicator shows the files as they go.
            let emitter = app.clone();
            let reporter = ctx.progress_reporter();
            let tracker = Mutex::new(SyncProgressTracker::default());
            let report = move |event: SyncEvent<'_>| match event {
                SyncEvent::CacheStatus(status) => {
                    emitter.emit("cache-status", status).ok();
                }
                SyncEvent::Progress(progress) => {
                    let Ok(mut tracker) = tracker.lock() else {
                        return;
                    };
                    let (done, total, message) = tracker.update(progress);
                    reporter.report(done as f64, Some(total as f64), Some(&message));
                }
            };
            let result = sync_logs(
                &sync,
                &app.state::<LogState>(),
                &app.state::<AgentState>(),
                &args,
                Utc::now(),
                &report,
            )
            .await
            .map_err(ToolError::new)?;
            json(&result)
        },
    )
    .confirm_summary(
        move |args: SyncArgs| match handle.state::<ConfigState>().0.lock() {
            Ok(config) => sync_confirm_summary(&config, &args, Utc::now()),
            Err(error) => format!("This request will be refused: {error}"),
        },
    );
    tauri_plugin_agent_bridge::AgentBridgeExt::agent_bridge(app).register_tool(tool)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(text: &str) -> DateTime<Utc> {
        Utc.from_utc_datetime(&parse_utc(text).unwrap())
    }

    fn sync_event(service: &str, index: usize, count: usize, state: &str) -> SyncProgress {
        SyncProgress {
            service_id: service.into(),
            file_name: format!("f{index}.log"),
            file_index: index,
            file_count: count,
            bytes_downloaded: 0,
            total_bytes: 0,
            state: state.into(),
        }
    }

    #[test]
    fn sync_progress_keeps_growing_across_services() {
        let mut tracker = SyncProgressTracker::default();
        assert_eq!(
            tracker.update(&sync_event("api", 1, 2, "downloading")),
            (0, 2, "api: f1.log (1/2)".to_string())
        );
        assert_eq!(tracker.update(&sync_event("api", 1, 2, "done")).0, 1);
        assert_eq!(tracker.update(&sync_event("api", 2, 2, "skipped")).0, 2);
        let (done, total, message) = tracker.update(&sync_event("web", 1, 3, "downloading"));
        assert_eq!((done, total), (2, 5));
        assert_eq!(message, "web: f1.log (1/3)");
        assert_eq!(tracker.update(&sync_event("web", 3, 3, "failed")).0, 5);
    }

    #[test]
    fn search_progress_reads_as_a_sentence() {
        let mut progress = SearchProgress {
            phase: "scanning".into(),
            files_done: 3,
            files_total: 10,
            hits: 42,
            lines_scanned: 0,
            current_file: String::new(),
        };
        assert_eq!(
            search_progress_message(&progress),
            "Scanned 3 of 10 files, 42 hits"
        );
        progress.phase = "sorting".into();
        assert_eq!(search_progress_message(&progress), "Sorting 42 hits");
    }

    #[test]
    fn times_parse_in_the_forms_agents_write() {
        let expected = NaiveDate::from_ymd_opt(2026, 12, 1)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();
        for text in [
            "2026-12-01T10:15:00",
            "2026-12-01 10:15:00",
            "2026-12-01T10:15",
            "2026-12-01T10:15:00Z",
            "2026-12-01T10:15:00.000Z",
            "2026-12-01T11:15:00+01:00",
        ] {
            assert_eq!(parse_utc(text).unwrap(), expected, "{text}");
        }
        assert_eq!(
            parse_utc("2026-12-01").unwrap(),
            expected.date().and_hms_opt(0, 0, 0).unwrap()
        );
        assert!(parse_utc("yesterday").is_err());
    }

    #[test]
    fn since_minutes_becomes_an_open_ended_utc_window() {
        let args = SearchArgs {
            since_minutes: Some(10),
            ..Default::default()
        };
        let request = search_request(&args, utc("2026-12-01T00:05:00")).unwrap();
        assert_eq!(
            request.time_from,
            Some(parse_utc("2026-11-30T23:55:00").unwrap())
        );
        assert_eq!(request.time_to, None);
        assert!(request.date_from <= NaiveDate::from_ymd_opt(2026, 11, 30).unwrap());
        assert!(request.date_to >= NaiveDate::from_ymd_opt(2026, 12, 1).unwrap());
    }

    #[test]
    fn a_search_without_a_window_covers_the_last_hour() {
        let request = search_request(&SearchArgs::default(), utc("2026-12-01T10:00:00")).unwrap();
        assert_eq!(
            request.time_from,
            Some(parse_utc("2026-12-01T09:00:00").unwrap())
        );
    }

    #[test]
    fn an_explicit_window_is_validated() {
        let mut args = SearchArgs {
            time_from: Some("2026-12-01T10:00:00".into()),
            time_to: Some("2026-12-01T09:00:00".into()),
            ..Default::default()
        };
        assert!(search_request(&args, Utc::now()).is_err());
        args.time_from = None;
        assert!(
            search_request(&args, Utc::now()).is_err(),
            "time_to alone is ambiguous"
        );
    }

    #[test]
    fn sync_dates_cover_midnight_and_ahead_running_clocks() {
        let now = utc("2026-12-01T00:20:00");
        let day = |d: u32| NaiveDate::from_ymd_opt(2026, if d == 30 { 11 } else { 12 }, d).unwrap();
        assert_eq!(sync_dates(now, 10, &[0]), (day(1), day(1)));
        assert_eq!(sync_dates(now, 60, &[0]), (day(30), day(1)));
        // A clock 13 hours ahead is already well into its day
        assert_eq!(sync_dates(now, 60, &[780]), (day(1), day(1)));
        assert_eq!(sync_dates(now, 60, &[]), (day(30), day(1)));
    }

    #[test]
    fn clip_keeps_char_boundaries() {
        assert_eq!(clip("short", 10), "short");
        assert_eq!(clip("abcdef", 3), "abc... [3 more bytes]");
        assert!(clip("aaaa\u{e9}\u{e9}", 5).starts_with("aaaa..."));
    }

    fn config_with(count: usize) -> AppConfig {
        AppConfig {
            services: (0..count)
                .map(|i| ServiceConfig {
                    id: format!("agent-unit-test/Svc{i}"),
                    name: format!("Svc{i}"),
                    environment: "agent-unit-test".into(),
                    pack_id: "fixture".into(),
                    endpoint: None,
                    endpoint_manual: false,
                    location: None,
                    source: crate::config::ServiceSource::Manual,
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn the_confirmation_shows_the_resolved_services_and_days() {
        let config = config_with(2);
        let args = SyncArgs {
            date_from: Some("2026-11-30".into()),
            date_to: Some("2026-12-01".into()),
            ..Default::default()
        };
        assert_eq!(
            sync_confirm_summary(&config, &args, utc("2026-12-01T10:00:00")),
            "Download new log data for 2 service(s): agent-unit-test/Svc0, agent-unit-test/Svc1. \
             Covering days 2026-11-30 to 2026-12-01."
        );
        let args = SyncArgs {
            service_ids: Some(vec!["agent-unit-test/Svc1".into()]),
            since_minutes: Some(10),
            ..Default::default()
        };
        let summary = sync_confirm_summary(&config, &args, utc("2026-12-01T10:00:00"));
        assert!(
            summary.contains("1 service(s): agent-unit-test/Svc1."),
            "{summary}"
        );
        assert!(summary.contains("2026-12-01"), "{summary}");
        let refused = sync_confirm_summary(
            &config,
            &SyncArgs {
                since_minutes: Some(0),
                ..Default::default()
            },
            Utc::now(),
        );
        assert!(refused.starts_with("This request is invalid"), "{refused}");
    }

    #[test]
    fn since_minutes_for_a_sync_is_bounded() {
        let config = config_with(1);
        let now = utc("2026-12-01T00:20:00");
        let since = |minutes| SyncArgs {
            since_minutes: Some(minutes),
            ..Default::default()
        };
        for bad in [0, MAX_SINCE_MINUTES + 1, u32::MAX] {
            let error = sync_plan(&config, &since(bad), now).unwrap_err();
            assert!(error.contains("between 1 and 44640"), "{bad}: {error}");
        }
        let widest = sync_plan(&config, &since(MAX_SINCE_MINUTES), now).unwrap();
        assert!((widest.date_to - widest.date_from).num_days() <= MAX_SYNC_DATE_SPAN_DAYS);
    }

    #[test]
    fn explicit_sync_dates_are_bounded() {
        let config = config_with(1);
        let dates = |from: &str, to: &str| SyncArgs {
            date_from: Some(from.into()),
            date_to: Some(to.into()),
            ..Default::default()
        };
        let now = Utc::now();
        assert!(sync_plan(&config, &dates("2026-11-01", "2026-12-01"), now).is_ok());
        let error = sync_plan(&config, &dates("2026-01-01", "2026-12-01"), now).unwrap_err();
        assert!(error.contains("at most 31 days"), "{error}");
        assert!(sync_plan(&config, &dates("2026-12-02", "2026-12-01"), now).is_err());
        let to_only = SyncArgs {
            date_to: Some("2026-12-01".into()),
            ..Default::default()
        };
        assert!(sync_plan(&config, &to_only, now).is_err());
    }

    #[test]
    fn a_sync_covers_at_most_twenty_services() {
        let error = sync_plan(&config_with(21), &SyncArgs::default(), Utc::now()).unwrap_err();
        assert!(error.contains("at most 20"), "{error}");
        assert!(sync_plan(&config_with(20), &SyncArgs::default(), Utc::now()).is_ok());
    }

    #[test]
    fn search_windows_and_queries_are_bounded() {
        let now = utc("2026-12-01T10:00:00");
        for bad in [0, MAX_SINCE_MINUTES + 1] {
            let args = SearchArgs {
                since_minutes: Some(bad),
                ..Default::default()
            };
            assert!(search_request(&args, now).is_err(), "{bad}");
        }
        let widest = SearchArgs {
            since_minutes: Some(MAX_SINCE_MINUTES),
            ..Default::default()
        };
        assert!(search_request(&widest, now).is_ok());

        let window = |from: &str, to: Option<&str>| SearchArgs {
            time_from: Some(from.into()),
            time_to: to.map(Into::into),
            ..Default::default()
        };
        assert!(search_request(&window("2026-01-01", Some("2026-12-01")), now).is_err());
        assert!(
            search_request(&window("2026-10-01", None), now).is_err(),
            "an open end reaches to now"
        );
        assert!(search_request(&window("2026-11-15", None), now).is_ok());

        let long = SearchArgs {
            query: "a".repeat(MAX_QUERY_CHARS + 1),
            ..Default::default()
        };
        assert!(search_request(&long, now).is_err());
    }
}
