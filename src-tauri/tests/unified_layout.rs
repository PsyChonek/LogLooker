//! The unified log layout rolling out next to the old ones, end to end: the sync
//! of both locations of one service, and a search over a window that mixes old
//! files (service local time, no zone) with new ones (UTC, trailing `Z`).
//!
//! No network and no GUI: hand-built local folders and a hand-built cache, the
//! same code paths the app uses.

use chrono::NaiveDateTime;
use log_looker_lib::auth::TokenState;
use log_looker_lib::cache::{self, CachedFile, Manifest};
use log_looker_lib::config::{AppConfig, ConfigState, ServiceConfig, ServiceSource};
use log_looker_lib::memcache::{MemCache, DEFAULT_MAX_MB};
use log_looker_lib::plugin::{self, PackOrigin, PluginState, Registry};
use log_looker_lib::search::{self, SearchRequest, SearchResult, SearchSpec};
use log_looker_lib::syncing::{self, SyncContext, SyncEvent, SyncLocks};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

/// One cache root for the whole test binary: the cache location is a process
/// environment variable and the tests run in parallel. Each test uses its own
/// service names instead.
fn temp_root() -> &'static PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| {
        let root =
            std::env::temp_dir().join(format!("loglooker-unified-layout-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).unwrap();
        std::env::set_var("LOGLOOKER_CACHE_DIR", root.join("cache"));
        root
    })
}

fn ts(text: &str) -> NaiveDateTime {
    text.parse().unwrap()
}

// --- A search over a mixed window ---------------------------------------------

/// One file of a hand-built cache.
struct CachedLog {
    /// Path on the host, which is also where the manifest keys it
    vfs_path: &'static str,
    date: &'static str,
    utc: bool,
    instance: Option<&'static str>,
    /// What the host's listing said, which the service's clock is measured from
    mtime: &'static str,
    text: &'static str,
}

fn first_and_last(text: &str) -> (Option<NaiveDateTime>, Option<NaiveDateTime>) {
    let stamps: Vec<_> = text.lines().filter_map(search::parse_timestamp).collect();
    (stamps.first().copied(), stamps.last().copied())
}

/// Writes the zstd files and the manifest a synced service would leave behind,
/// and returns the service they belong to.
fn cached_service(name: &str, files: &[CachedLog]) -> ServiceConfig {
    temp_root();
    let service = ServiceConfig {
        id: format!("test/{name}"),
        name: name.into(),
        environment: "test".into(),
        pack_id: "azure-kudu".into(),
        endpoint: None,
        endpoint_manual: false,
        location: None,
        source: ServiceSource::Manual,
    };
    let dir = cache::service_dir(&service.environment, &service.name).unwrap();
    let mut entries = HashMap::new();
    for file in files {
        let file_name = file.vfs_path.rsplit('/').next().unwrap();
        let local_name = format!("{file_name}.zst");
        std::fs::write(
            dir.join(&local_name),
            zstd::stream::encode_all(file.text.as_bytes(), 3).unwrap(),
        )
        .unwrap();
        let (first_ts, last_ts) = first_and_last(file.text);
        entries.insert(
            file.vfs_path.to_string(),
            CachedFile {
                remote_size: file.text.len() as u64,
                remote_mtime: file.mtime.into(),
                local_name,
                date: Some(file.date.parse().unwrap()),
                instance: file.instance.map(str::to_string),
                first_ts,
                last_ts,
                utc: file.utc,
            },
        );
    }
    let manifest = Manifest {
        entries,
        ..Default::default()
    };
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    service
}

/// An old-layout file: local time of a service two hours ahead of UTC. Its last
/// line is 11:59 and the host last wrote it at 09:59 UTC, which is how the
/// clock is measured.
const OLD_FILE: CachedLog = CachedLog {
    vfs_path: "applogs/log-2026-12-09.log",
    date: "2026-12-09",
    utc: false,
    instance: None,
    mtime: "2026-12-09T09:59:00Z",
    text: "09.12.2026 11:00:00.000 INFO - Old layout, first\n\
           09.12.2026 11:30:00.000 INFO - Old layout, middle\n\
           09.12.2026 11:59:00.000 ERROR - Old layout, last\n",
};

/// New-layout files: UTC, with continuation lines under the error.
const NEW_FILE: CachedLog = CachedLog {
    vfs_path: "LogFiles/applogs/log-8a3e8279-2026-12-09_09.log",
    date: "2026-12-09",
    utc: true,
    instance: Some("8a3e8279"),
    mtime: "2026-12-09T09:45:05Z",
    text: "2026-12-09T09:00:10.123Z INFO Service.Logic.Common.Sql 8a3e82798e634cf23dbb1e7feb422abb exec IA_Post_ALL_CA @ID_Login='3306928e-aaaa-bbbb-cccc-ddddeeeeffff'\n\
           2026-12-09T09:30:30.000Z ERROR Service.Api.Handler - Unhandled exception\n\
           System.NullReferenceException: Object reference not set\n\
           \x20  at Service.Api.Handler.Handle()\n\
           2026-12-09T09:45:00.000Z INFO Microsoft.AspNetCore.Hosting.Diagnostics 8a3e82798e634cf23dbb1e7feb422abb Request finished HTTP/2 GET https://x.test/ - 200 - text/plain 12.5ms\n",
};

const LOCAL_FILE: CachedLog = CachedLog {
    vfs_path: "LogFiles/applogs/log-local-2026-12-09_09.log",
    date: "2026-12-09",
    utc: true,
    instance: Some("local"),
    mtime: "2026-12-09T09:50:05Z",
    text: "2026-12-09T09:50:00.000Z WARN Service.Api.Handler - Slow start\n",
};

fn spec() -> SearchSpec {
    let pack = plugin::parse_and_compile(
        include_str!("../plugins/azure-kudu.json"),
        PackOrigin::Bundled,
        false,
    )
    .expect("the bundled azure pack must compile");
    SearchSpec::from_registry(&Registry {
        packs: vec![Arc::new(pack)],
        errors: Vec::new(),
    })
}

fn request(service: &ServiceConfig, day_from: &str, day_to: &str) -> SearchRequest {
    SearchRequest {
        service_ids: vec![service.id.clone()],
        date_from: day_from.parse().unwrap(),
        date_to: day_to.parse().unwrap(),
        time_from: None,
        time_to: None,
        query: String::new(),
        is_regex: false,
        case_sensitive: false,
        context_lines: 0,
    }
}

/// Runs the search from disk and from RAM - they scan differently - and insists
/// the two agree before handing one back.
fn run(service: &ServiceConfig, request: &SearchRequest) -> SearchResult {
    let spec = spec();
    let cancel = AtomicBool::new(false);
    let [from_disk, from_ram] = [false, true].map(|in_memory| {
        let mem = MemCache::new(in_memory, DEFAULT_MAX_MB);
        search::run(
            request,
            std::slice::from_ref(service),
            &spec,
            &mem,
            &cancel,
            usize::MAX,
            |_| {},
        )
        .expect("search failed")
    });
    let stamps = |result: &SearchResult| -> Vec<_> {
        result
            .hits
            .iter()
            .map(|h| (h.line_number, h.timestamp))
            .collect()
    };
    assert_eq!(stamps(&from_disk), stamps(&from_ram), "disk and RAM agree");
    from_ram
}

/// One hit as the test reads it: when, and what the pack's fields hold.
#[derive(Debug, PartialEq)]
struct Row {
    when: String,
    level: Option<String>,
    category: Option<String>,
    trace_id: Option<String>,
    instance: Option<String>,
}

fn rows(result: &SearchResult) -> Vec<Row> {
    let column = |key: &str| {
        result
            .field_meta
            .iter()
            .position(|meta| meta.key == format!("azure-kudu.{key}"))
            .unwrap_or_else(|| panic!("no column {key}"))
    };
    let (level, category, trace_id, instance) = (
        column("level"),
        column("category"),
        column("traceId"),
        column("instance"),
    );
    // Hits come newest first; the tests read them in time order
    let mut hits: Vec<_> = result.hits.iter().collect();
    hits.reverse();
    hits.iter()
        .map(|hit| Row {
            when: hit.timestamp.unwrap().format("%H:%M:%S%.3f").to_string(),
            level: result.columns.display(level, hit.row),
            category: result.columns.display(category, hit.row),
            trace_id: result.columns.display(trace_id, hit.row),
            instance: result.columns.display(instance, hit.row),
        })
        .collect()
}

fn row(
    when: &str,
    level: &str,
    category: Option<&str>,
    trace_id: Option<&str>,
    instance: Option<&str>,
) -> Row {
    Row {
        when: when.into(),
        level: Some(level.into()),
        category: category.map(str::to_string),
        trace_id: trace_id.map(str::to_string),
        instance: instance.map(str::to_string),
    }
}

const TRACE: &str = "8a3e82798e634cf23dbb1e7feb422abb";

/// Old lines are service local time (UTC+2), new lines are UTC. On one timeline
/// they have to interleave by the instant they happened, and the multi-line error
/// has to stay one entry carrying its own level and category.
#[test]
fn old_and_new_files_of_one_service_share_one_timeline() {
    let service = cached_service("mixed", &[OLD_FILE, NEW_FILE, LOCAL_FILE]);
    assert_eq!(
        cache::service_offset_minutes(&service),
        Some(120),
        "the UTC files must not pull the measured clock toward UTC"
    );

    let result = run(&service, &request(&service, "2026-12-09", "2026-12-09"));

    assert_eq!(
        rows(&result),
        vec![
            row("11:00:00.000", "INFO", None, None, None),
            row(
                "11:00:10.123",
                "INFO",
                Some("Service.Logic.Common.Sql"),
                Some(TRACE),
                Some("8a3e8279")
            ),
            row("11:30:00.000", "INFO", None, None, None),
            row(
                "11:30:30.000",
                "ERROR",
                Some("Service.Api.Handler"),
                None,
                Some("8a3e8279")
            ),
            row(
                "11:45:00.000",
                "INFO",
                Some("Microsoft.AspNetCore.Hosting.Diagnostics"),
                Some(TRACE),
                Some("8a3e8279")
            ),
            row(
                "11:50:00.000",
                "WARN",
                Some("Service.Api.Handler"),
                None,
                Some("local")
            ),
            row("11:59:00.000", "ERROR", None, None, None),
        ],
        "09:00:10Z is 11:00:10 on the service clock, and so on"
    );
}

/// A UTC window picks the same instants out of both layouts.
#[test]
fn a_utc_window_picks_the_same_instants_out_of_both_layouts() {
    let service = cached_service("window", &[OLD_FILE, NEW_FILE, LOCAL_FILE]);
    let mut request = request(&service, "2026-12-09", "2026-12-09");
    request.time_from = Some(ts("2026-12-09T09:20:00"));
    request.time_to = Some(ts("2026-12-09T09:40:00"));

    let result = run(&service, &request);

    let when: Vec<_> = rows(&result).into_iter().map(|r| r.when).collect();
    assert_eq!(
        when,
        vec!["11:30:00.000", "11:30:30.000"],
        "09:30:00Z (old, local 11:30) and 09:30:30Z (new) are both inside, nothing else"
    );
}

/// A service two hours ahead of UTC has its first two hours of the 10th in the
/// UTC files of the 9th.
#[test]
fn a_service_day_reaches_back_into_the_previous_utc_days_files() {
    let late = CachedLog {
        vfs_path: "LogFiles/applogs/log-8a3e8279-2026-12-09_23.log",
        date: "2026-12-09",
        utc: true,
        instance: Some("8a3e8279"),
        mtime: "2026-12-09T23:45:05Z",
        text: "2026-12-09T23:30:00.000Z INFO Service.Late - 8a3e82798e634cf23dbb1e7feb422abb Past midnight\n",
    };
    let service = cached_service("late", &[OLD_FILE, late]);

    let tenth = run(&service, &request(&service, "2026-12-10", "2026-12-10"));
    assert_eq!(
        rows(&tenth).into_iter().map(|r| r.when).collect::<Vec<_>>(),
        vec!["01:30:00.000"],
        "23:30Z on the 9th is 01:30 on the 10th, so the 10th reads the file named for the 9th"
    );
    assert_eq!(
        tenth.hits[0].timestamp.unwrap().date().to_string(),
        "2026-12-10"
    );
}

// --- Syncing both locations ------------------------------------------------------

const LOCAL_PACK: &str = r#"{
    "id": "rollout", "name": "Rollout", "source": { "type": "local-folder" },
    "logLocations": [
      { "id": "core-applogs", "label": "App logs", "dir": "applogs",
        "file": "^log-(?<y>\\d{4})-(?<m>\\d{2})-(?<d>\\d{2})(?:_\\d{1,2})?\\.log$" },
      { "id": "unified-applogs", "label": "Unified", "dir": "LogFiles/applogs",
        "file": "^log-(?<instance>[A-Za-z0-9]+)-(?<y>\\d{4})-(?<m>\\d{2})-(?<d>\\d{2})_\\d{2}(?:\\.\\d+)?\\.log$",
        "clock": "utc", "additional": true }
    ]
}"#;

/// A host folder holding whichever of the two layouts the test asks for.
fn host(name: &str, old: bool, new: bool) -> PathBuf {
    let dir = temp_root().join("hosts").join(name);
    if old {
        std::fs::create_dir_all(dir.join("applogs")).unwrap();
        std::fs::write(
            dir.join("applogs/log-2026-12-09.log"),
            "09.12.2026 11:00:00.000 INFO - old\n",
        )
        .unwrap();
    }
    if new {
        std::fs::create_dir_all(dir.join("LogFiles/applogs")).unwrap();
        std::fs::write(
            dir.join("LogFiles/applogs/log-abcd1234-2026-12-09_09.log"),
            "2026-12-09T09:00:10.123Z INFO Svc - new\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("LogFiles/applogs/log-abcd1234-2026-12-09_09.1.log"),
            "2026-12-09T09:10:00.000Z INFO Svc - new, rolled\n",
        )
        .unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The service as config holds it. A stored location keeps the sync from
/// detecting one - and from writing the app's real config file.
fn hosted_service(name: &str, dir: &std::path::Path, location: Option<&str>) -> ServiceConfig {
    ServiceConfig {
        id: format!("test/{name}"),
        name: name.into(),
        environment: "test".into(),
        pack_id: "rollout".into(),
        endpoint: Some(dir.display().to_string()),
        endpoint_manual: true,
        location: location.map(str::to_string),
        source: ServiceSource::Manual,
    }
}

async fn sync(service: &ServiceConfig) -> Result<cache::SyncSummary, String> {
    temp_root();
    let pack = plugin::parse_and_compile(LOCAL_PACK, PackOrigin::Bundled, false).unwrap();
    let config = ConfigState(Mutex::new(AppConfig::default()));
    let plugins = PluginState::new(Registry {
        packs: vec![Arc::new(pack)],
        errors: Vec::new(),
    });
    let tokens = TokenState::new();
    let locks = SyncLocks::new();
    let ctx = SyncContext {
        config: &config,
        plugins: &plugins,
        tokens: &tokens,
        locks: &locks,
    };
    let day = "2026-12-09".parse().unwrap();
    let report = |_: SyncEvent<'_>| {};
    syncing::sync_one(&ctx, service, day, day, &AtomicBool::new(false), &report).await
}

fn manifest_of(service: &ServiceConfig) -> Manifest {
    cache::load_manifest(&cache::service_dir_path(&service.environment, &service.name).unwrap())
}

#[tokio::test]
async fn a_sync_reads_the_old_location_and_the_new_one_together() {
    let service = hosted_service("both", &host("both", true, true), Some("core-applogs"));

    let summary = sync(&service).await.unwrap();

    assert_eq!(summary.files_total, 3, "one old file, two new ones");
    assert_eq!(summary.files_downloaded, 3);
    let manifest = manifest_of(&service);
    let flags: HashMap<_, _> = manifest
        .entries
        .values()
        .map(|e| {
            (
                e.local_name.trim_end_matches(".zst").to_string(),
                (e.utc, e.instance.clone()),
            )
        })
        .collect();
    assert_eq!(flags["log-2026-12-09.log"], (false, None));
    assert_eq!(
        flags["log-abcd1234-2026-12-09_09.log"],
        (true, Some("abcd1234".into()))
    );
    assert_eq!(
        flags["log-abcd1234-2026-12-09_09.1.log"],
        (true, Some("abcd1234".into())),
        "the numbered continuation of a full file is the same instance"
    );
}

/// The host has moved on and its old folder is gone: the new location carries
/// the sync, and the old one's failure is a warning rather than the end of it.
#[tokio::test]
async fn a_stored_location_the_host_no_longer_has_does_not_stop_the_new_one() {
    let service = hosted_service("moved", &host("moved", false, true), Some("core-applogs"));

    let summary = sync(&service).await.unwrap();

    assert_eq!(summary.files_downloaded, 2);
    assert_eq!(summary.warnings.len(), 1, "{:?}", summary.warnings);
    assert!(
        summary.warnings[0].starts_with("App logs: "),
        "{:?}",
        summary.warnings
    );
}

/// A service created after the rollout has only the new folder: nothing to
/// detect, and still something to sync.
#[tokio::test]
async fn a_service_with_only_the_new_layout_syncs_without_a_chosen_location() {
    let service = hosted_service("fresh", &host("fresh", false, true), None);

    let summary = sync(&service).await.unwrap();

    assert_eq!(summary.files_downloaded, 2);
    assert!(summary.warnings.is_empty(), "{:?}", summary.warnings);
}

#[tokio::test]
async fn a_host_with_neither_layout_is_still_an_error() {
    let nothing = hosted_service("nothing", &host("nothing", false, false), None);
    let error = sync(&nothing).await.unwrap_err();
    assert!(
        error.contains("none of Rollout's log locations matched"),
        "{error}"
    );

    let stored = hosted_service("gone", &host("gone", false, false), Some("core-applogs"));
    let error = sync(&stored).await.unwrap_err();
    assert!(error.contains("Cannot read"), "{error}");
}
