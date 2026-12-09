//! The agent tools over hand-built local fixtures: no network, no GUI. The
//! first tests call the tool functions directly with a fixed clock; the last
//! one drives the registered tools through the bridge exactly as an MCP call
//! would (argument parsing, confirmation, byte cap), syncing from a local
//! folder first.

use chrono::{DateTime, Duration, NaiveDateTime, TimeZone, Utc};
use log_looker_lib::agent::{self, AgentContext, AgentState, HitContextArgs, HitsArgs, SearchArgs};
use log_looker_lib::auth::TokenState;
use log_looker_lib::cache::{CachedFile, Manifest};
use log_looker_lib::config::{AppConfig, ConfigState, ServiceConfig, ServiceSource};
use log_looker_lib::logger::LogState;
use log_looker_lib::memcache::MemCache;
use log_looker_lib::plugin::{self, PackOrigin, PluginState, Registry};
use log_looker_lib::search::{SearchRequest, SearchSpec};
use log_looker_lib::session::{self, SearchCancel, SearchState};
use log_looker_lib::syncing::{SyncCancel, SyncLocks};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tauri::Manager;
use tauri_plugin_agent_bridge::AgentBridgeExt;

/// One cache root for the whole test binary: the cache location is a process
/// environment variable, and the tests run in parallel. Each test uses its own
/// service names instead.
fn temp_root() -> &'static PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let root =
            std::env::temp_dir().join(format!("loglooker-agent-tools-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).unwrap();
        std::env::set_var("LOGLOOKER_CACHE_DIR", root.join("cache"));
        root
    })
}

const FIXTURE_PACK: &str = r#"{
    "id": "fixture", "name": "Fixture", "source": { "type": "local-folder" },
    "environments": [ { "id": "test", "label": "TEST" } ],
    "timestamps": ["dotted-dmy"],
    "fields": [
      { "key": "level", "label": "Level", "regex": "\\d (?<v>INFO|WARN|ERROR) " }
    ]
}"#;

fn registry() -> Registry {
    let fixture = plugin::parse_and_compile(FIXTURE_PACK, PackOrigin::Bundled, false).unwrap();
    let folder = plugin::parse_and_compile(
        include_str!("../plugins/local-folder.json"),
        PackOrigin::Bundled,
        false,
    )
    .unwrap();
    Registry {
        packs: vec![Arc::new(fixture), Arc::new(folder)],
        errors: Vec::new(),
    }
}

fn service(environment: &str, name: &str, pack: &str) -> ServiceConfig {
    ServiceConfig {
        id: format!("{environment}/{name}"),
        name: name.into(),
        environment: environment.into(),
        pack_id: pack.into(),
        endpoint: None,
        endpoint_manual: false,
        location: None,
        source: ServiceSource::Manual,
    }
}

const DAY: &str = "2026-07-14";

fn fixture_text() -> String {
    [
        "14.07.2026 09:00:00.000 INFO - started",
        "14.07.2026 09:20:00.000 ERROR - Timeout talking to the database",
        "    at Db.Query()",
        "14.07.2026 09:28:00.000 INFO - Handling Request",
        "14.07.2026 09:30:00.000 ERROR - NullReferenceException in Handler",
        "    at Handler.Handle()",
        "14.07.2026 09:31:00.000 WARN - slow response",
        "",
    ]
    .join("\n")
}

/// The zstd file and manifest a synced service leaves behind. No line times
/// are recorded, so the service's log clock is unknown and read as UTC.
fn build_cache(service: &ServiceConfig) {
    temp_root();
    let dir = log_looker_lib::cache::service_dir(&service.environment, &service.name).unwrap();
    let text = fixture_text();
    let local_name = format!("log-{DAY}.log.zst");
    std::fs::write(
        dir.join(&local_name),
        zstd::stream::encode_all(text.as_bytes(), 3).unwrap(),
    )
    .unwrap();
    let manifest = Manifest {
        entries: HashMap::from([(
            format!("log-{DAY}.log"),
            CachedFile {
                remote_size: text.len() as u64,
                remote_mtime: "2026-07-14T23:59:00Z".into(),
                local_name,
                date: Some(DAY.parse().unwrap()),
                instance: None,
                first_ts: None,
                last_ts: None,
                utc: false,
            },
        )]),
        ..Default::default()
    };
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
}

fn at(text: &str) -> DateTime<Utc> {
    Utc.from_utc_datetime(&NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap())
}

struct Fixture {
    config: ConfigState,
    plugins: PluginState,
    cache: Arc<MemCache>,
    agent: AgentState,
    service: ServiceConfig,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let service = service("test", name, "fixture");
        build_cache(&service);
        let config = AppConfig {
            services: vec![service.clone()],
            ..Default::default()
        };
        Fixture {
            config: ConfigState(Mutex::new(config)),
            plugins: PluginState::new(registry()),
            cache: Arc::new(MemCache::new(false, 64)),
            agent: AgentState::new(),
            service,
        }
    }

    fn ctx(&self) -> AgentContext<'_> {
        AgentContext {
            config: &self.config,
            plugins: &self.plugins,
            cache: &self.cache,
            agent: &self.agent,
        }
    }

    fn args(&self, query: &str, since_minutes: u32) -> SearchArgs {
        SearchArgs {
            query: query.into(),
            service_ids: Some(vec![self.service.id.clone()]),
            since_minutes: Some(since_minutes),
            ..Default::default()
        }
    }
}

#[tokio::test]
async fn an_agent_search_leaves_the_ui_search_untouched() {
    let fixture = Fixture::new("Isolated");

    // What the user has on screen: every INFO entry of the day
    let ui = SearchState::new();
    let ui_cancel = SearchCancel::new();
    let request = SearchRequest {
        service_ids: vec![fixture.service.id.clone()],
        date_from: DAY.parse().unwrap(),
        date_to: DAY.parse().unwrap(),
        time_from: None,
        time_to: None,
        query: "INFO".into(),
        is_regex: false,
        case_sensitive: false,
        context_lines: 2,
    };
    let ui_meta = session::run_search(
        &ui,
        request,
        vec![fixture.service.clone()],
        SearchSpec::from_registry(&fixture.plugins.snapshot()),
        Arc::clone(&fixture.cache),
        Arc::clone(&ui_cancel.0),
        usize::MAX,
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(ui_meta.total_hits, 2);
    let ui_page = session::hits_page(&ui, &fixture.cache, 0, 10).unwrap();

    let summary = agent::search_logs(
        &fixture.ctx(),
        &fixture.args("ERROR", 60),
        at("2026-07-14 09:35:00"),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(summary.total_hits, 2);

    // The UI slot still holds its own result, hits, meta and context width
    let after = session::hits_page(&ui, &fixture.cache, 0, 10).unwrap();
    assert_eq!(after.len(), 2);
    assert_eq!(
        after.iter().map(|hit| hit.line.clone()).collect::<Vec<_>>(),
        ui_page
            .iter()
            .map(|hit| hit.line.clone())
            .collect::<Vec<_>>()
    );
    let stored = ui.0.lock().unwrap();
    assert_eq!(stored.meta.total_hits, 2);
    assert_eq!(stored.context_lines, 2);
    assert!(!ui_cancel.0.load(std::sync::atomic::Ordering::Relaxed));
}

#[tokio::test]
async fn since_minutes_keeps_only_the_recent_entries() {
    let fixture = Fixture::new("Window");
    let now = at("2026-07-14 09:35:00");

    let last_ten = agent::search_logs(&fixture.ctx(), &fixture.args("ERROR", 10), now, |_| {})
        .await
        .unwrap();
    assert_eq!(
        last_ten.total_hits, 1,
        "only the 09:30 error is inside 09:25-"
    );
    assert_eq!(
        last_ten.window.from_utc.as_deref(),
        Some("2026-07-14T09:25:00.000")
    );
    assert!(last_ten.sample[0].text.contains("NullReferenceException"));
    assert!(
        last_ten.sample[0].text.contains("at Handler.Handle()"),
        "the whole entry is returned"
    );

    let last_hour = agent::search_logs(&fixture.ctx(), &fixture.args("ERROR", 60), now, |_| {})
        .await
        .unwrap();
    assert_eq!(last_hour.total_hits, 2);
    assert_eq!(
        last_hour.newest_hit.as_deref(),
        Some("2026-07-14T09:30:00.000")
    );
    assert_eq!(
        last_hour.oldest_hit.as_deref(),
        Some("2026-07-14T09:20:00.000")
    );
    assert_eq!(last_hour.hits_by_service[&fixture.service.id], json!(2));
    assert_eq!(last_hour.hits_by_level["ERROR"], json!(2));

    // An explicit UTC window works the same way
    let explicit = SearchArgs {
        time_from: Some("2026-07-14T09:25:00Z".into()),
        time_to: Some("2026-07-14T09:29:00Z".into()),
        since_minutes: None,
        ..fixture.args("", 0)
    };
    let summary = agent::search_logs(&fixture.ctx(), &explicit, now, |_| {})
        .await
        .unwrap();
    assert_eq!(summary.total_hits, 1, "only the 09:28 entry");
    assert!(summary.sample[0].text.contains("Handling Request"));
}

#[tokio::test]
async fn hits_page_with_a_cursor_and_read_back_with_context() {
    let fixture = Fixture::new("Paging");
    let summary = agent::search_logs(
        &fixture.ctx(),
        &fixture.args("", 60),
        at("2026-07-14 09:35:00"),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(summary.total_hits, 5);

    let first = agent::search_hits(
        &fixture.ctx(),
        &HitsArgs {
            page: tauri_plugin_agent_bridge::PageArgs {
                cursor: None,
                limit: Some(2),
            },
            fields: Some(Vec::new()),
            max_chars: None,
        },
    )
    .unwrap();
    assert_eq!(first.total, 5);
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.next_cursor.as_deref(), Some("2"));
    assert!(
        first.items[0].fields.is_empty(),
        "fields: [] projects them away"
    );
    assert!(
        first.items[0].text.contains("slow response"),
        "newest first"
    );

    let second = agent::search_hits(
        &fixture.ctx(),
        &HitsArgs {
            page: tauri_plugin_agent_bridge::PageArgs {
                cursor: first.next_cursor.clone(),
                limit: Some(2),
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(second.items[0].index, 2);
    assert_eq!(second.items[0].fields["fixture.level"], json!("INFO"));

    let context = agent::hit_context(
        &fixture.ctx(),
        &HitContextArgs {
            index: 1,
            before: Some(1),
            after: Some(1),
            max_chars: None,
        },
    )
    .unwrap();
    assert!(context.text.contains("NullReferenceException"));
    assert_eq!(context.context_before.len(), 1);
    assert!(context.context_before[0].contains("Handling Request"));
    assert_eq!(context.context_after.len(), 1);
    assert!(context.context_after[0].contains("slow response"));

    assert!(agent::hit_context(
        &fixture.ctx(),
        &HitContextArgs {
            index: 99,
            before: None,
            after: None,
            max_chars: None,
        },
    )
    .is_err());
}

#[test]
fn services_are_resolved_by_id_or_environment() {
    let config = AppConfig {
        services: vec![
            service("test", "Api", "fixture"),
            service("production", "Api", "fixture"),
        ],
        ..Default::default()
    };
    let ids = |services: Vec<ServiceConfig>| services.into_iter().map(|s| s.id).collect::<Vec<_>>();
    assert_eq!(
        ids(agent::resolve_services(&config, None, Some("production")).unwrap()),
        ["production/Api"]
    );
    assert_eq!(
        ids(agent::resolve_services(&config, Some(&["test/Api".to_string()]), None).unwrap()),
        ["test/Api"]
    );
    let ambiguous = agent::resolve_services(&config, None, None).unwrap_err();
    assert!(ambiguous.contains("production, test"), "{ambiguous}");
    assert!(agent::resolve_services(&config, Some(&["test/Nope".to_string()]), None).is_err());
}

/// Lines in the local-folder pack's ISO format, `minutes_ago` before now, in
/// files dated by each line's UTC day as a rotating logger writes them.
fn write_folder_logs(dir: &std::path::Path, now: NaiveDateTime, lines: &[(i64, &str)]) {
    std::fs::create_dir_all(dir).unwrap();
    let mut files: HashMap<String, String> = HashMap::new();
    for (minutes_ago, message) in lines {
        let time = now - Duration::minutes(*minutes_ago);
        let file = format!("app-{}.log", time.format("%Y-%m-%d"));
        files.entry(file).or_default().push_str(&format!(
            "{} {message}\n",
            time.format("%Y-%m-%d %H:%M:%S%.3f")
        ));
    }
    for (name, text) in files {
        std::fs::write(dir.join(name), text).unwrap();
    }
}

#[test]
fn the_registered_tools_sync_and_search_like_an_agent_would() {
    let root = temp_root().clone();
    let folder = root.join("source-folder");
    let now = Utc::now().naive_utc();
    write_folder_logs(
        &folder,
        now,
        &[
            (30, "ERROR old failure"),
            (20, "INFO busy"),
            (2, "ERROR fresh failure"),
        ],
    );

    let mut svc = service("local", "Folder", "local-folder");
    svc.endpoint = Some(folder.display().to_string());
    svc.location = Some("dated-files".into());
    let config = AppConfig {
        services: vec![svc.clone()],
        ..Default::default()
    };

    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let confirmations = Arc::clone(&asked);
    let app = tauri::test::mock_builder()
        .manage(ConfigState(Mutex::new(config)))
        .manage(PluginState::new(registry()))
        .manage(TokenState::new())
        .manage(LogState::new())
        .manage(Arc::new(MemCache::new(true, 64)))
        .manage(SearchState::new())
        .manage(SyncCancel::new())
        .manage(SyncLocks::new())
        .manage(AgentState::new())
        .plugin(
            agent::builder()
                .settings_path(root.join("agent-bridge.json"))
                .confirm_with(move |request| {
                    confirmations.lock().unwrap().push(request.summary);
                    async { true }
                })
                .build(),
        )
        .build(tauri::test::mock_context(tauri::test::noop_assets()))
        .unwrap();
    agent::register_sync_tool(app.handle()).unwrap();
    let call = |name: &str, args: Value| {
        let result = tauri::async_runtime::block_on(app.agent_bridge().call_tool(name, args));
        assert!(!result.is_error, "{name}: {}", result.text);
        serde_json::from_str::<Value>(&result.text)
            .unwrap_or_else(|e| panic!("{name} returned no JSON ({e}): {}", result.text))
    };

    let tools = app.agent_bridge().status().tools;
    let access = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.name == name)
            .map(|tool| format!("{:?}", tool.access))
            .unwrap_or_else(|| panic!("{name} is not registered"))
    };
    assert_eq!(access("sync_logs"), "Write");
    for read in [
        "list_services",
        "get_query_help",
        "search_logs",
        "get_search_hits",
        "get_hit_context",
        "aggregate_hits",
    ] {
        assert_eq!(access(read), "Read", "{read}");
    }

    let synced = call(
        "sync_logs",
        json!({ "service_ids": [svc.id], "since_minutes": 60 }),
    );
    let result = &synced["services"][0];
    // The user was shown the resolved services and days, not the raw arguments
    let summary = asked.lock().unwrap().last().cloned().unwrap();
    assert!(
        summary.contains(&format!("1 service(s): {}.", svc.id)),
        "{summary}"
    );
    assert!(
        summary.contains(synced["date_to"].as_str().unwrap()),
        "{summary}"
    );

    // Neither argument form gets past the 31-day cap, and nothing is confirmed for it
    let refusals = asked.lock().unwrap().len();
    for args in [
        json!({ "service_ids": [svc.id], "since_minutes": 100_000 }),
        json!({ "service_ids": [svc.id], "since_minutes": 0 }),
        json!({ "service_ids": [svc.id], "date_from": "2026-01-01", "date_to": "2026-12-01" }),
    ] {
        let refused =
            tauri::async_runtime::block_on(app.agent_bridge().call_tool("sync_logs", args.clone()));
        assert!(refused.is_error, "{args}: {}", refused.text);
        assert!(refused.text.contains("31 days"), "{args}: {}", refused.text);
    }
    assert!(
        asked.lock().unwrap()[refusals..]
            .iter()
            .all(|summary| summary.starts_with("This request is invalid")),
        "the dialog says the request will be refused"
    );
    assert!(
        result["files_downloaded"].as_u64().unwrap() >= 1,
        "{synced}"
    );
    assert!(result["newest_cached"].is_string(), "{synced}");

    let listed = call("list_services", json!({}));
    let listed = &listed["services"][0];
    assert_eq!(listed["id"], json!(svc.id));
    assert!(
        listed["minutes_since_newest"].as_i64().unwrap() <= 5,
        "{listed}"
    );

    let found = call(
        "search_logs",
        json!({ "query": "ERROR", "service_ids": [svc.id], "since_minutes": 10 }),
    );
    assert_eq!(found["total_hits"], json!(1), "{found}");
    assert!(found["sample"][0]["text"]
        .as_str()
        .unwrap()
        .contains("fresh failure"));

    let counts = call("aggregate_hits", json!({ "group_by": "service" }));
    assert_eq!(counts["labels"], json!([svc.id]));

    let help =
        tauri::async_runtime::block_on(app.agent_bridge().call_tool("get_query_help", json!({})));
    assert!(help.text.contains("local-folder.level"), "{}", help.text);

    // The UI's own result was never written to
    let ui = app.state::<SearchState>();
    assert!(ui.0.lock().unwrap().hits.is_empty());

    let bad = tauri::async_runtime::block_on(
        app.agent_bridge()
            .call_tool("search_logs", json!({ "environment": "nowhere" })),
    );
    assert!(
        bad.is_error && bad.text.contains("list_services"),
        "{}",
        bad.text
    );
}
