//! Finding a service's log files, per the log locations its pack declares.
//!
//! Every service stores its logs somewhere slightly different, so a pack lists
//! the places it knows and the app probes them in order. What it finds is stored
//! in config and stays user-overridable - detection is a convenience, never the
//! only way to get a service working.

use crate::plugin::{CompiledLocation, Pack};
use crate::source::LogSource;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteLogFile {
    /// Path relative to the service root, e.g. "applogs/log-2026-07-14.log"
    pub vfs_path: String,
    pub name: String,
    pub size: u64,
    pub mtime: String,
    /// The day this file covers; None for undated growing files, whose lines have
    /// to be filtered on their own timestamps instead
    pub date: Option<NaiveDate>,
    /// Instance id where the name carries one; several in one range means the
    /// service was scaled out and the logs are per-instance
    pub instance: Option<String>,
}

/// Probes the pack's locations in declaration order and returns the id of the
/// first that holds a matching file. Ordering is the pack author's call: the
/// most specific location belongs first, the catch-all last. Additional locations
/// do not take part - they are synced next to whichever one this finds.
pub async fn detect(source: &LogSource, pack: &Pack) -> Result<Option<String>, String> {
    for location in pack.locations.iter().filter(|l| !l.additional) {
        if holds_files(source, location).await? {
            return Ok(Some(location.id.clone()));
        }
    }
    Ok(None)
}

/// Whether the location's directory exists and holds a file its `file` regex
/// matches. A directory that is missing (or forbidden) is simply not this
/// service's location - only a match decides, so listing errors are not fatal.
pub async fn holds_files(source: &LogSource, location: &CompiledLocation) -> Result<bool, String> {
    let entries = match source.list_dir(&location.dir).await {
        Ok(entries) => entries,
        // An expired or revoked token is not evidence that this particular
        // location is absent. Surface it so sync can refresh and retry.
        Err(error) if crate::auth::is_access_denied(&error) => return Err(error),
        Err(_) => return Ok(false),
    };
    Ok(entries
        .iter()
        .any(|e| !e.is_dir && location.file.is_match(&e.name)))
}

/// The files a date range needs from one location. Dated locations select by the
/// date in the name; undated ones return everything they match, because a single
/// growing file can hold any range and only its lines can say.
pub async fn list_files(
    source: &LogSource,
    location: &CompiledLocation,
    from: NaiveDate,
    to: NaiveDate,
) -> Result<Vec<RemoteLogFile>, String> {
    let entries = source.list_dir(&location.dir).await?;
    let mut files: Vec<RemoteLogFile> = entries
        .iter()
        .filter(|e| !e.is_dir)
        .filter_map(|entry| {
            let caps = location.file.captures(&entry.name)?;
            let date = match location.dated {
                true => {
                    let date = ymd(&caps)?;
                    if date < from || date > to {
                        return None;
                    }
                    Some(date)
                }
                false => None,
            };
            Some(RemoteLogFile {
                vfs_path: join_path(&location.dir, &entry.name),
                name: entry.name.clone(),
                size: entry.size,
                mtime: entry.mtime.clone(),
                date,
                instance: caps.name("instance").map(|m| m.as_str().to_string()),
            })
        })
        .collect();
    // Name order is date order for a dated location, and stable for the rest
    files.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(files)
}

fn join_path(dir: &str, name: &str) -> String {
    let dir = dir.trim().trim_matches('/');
    if dir.is_empty() || dir == "." {
        name.to_string()
    } else {
        format!("{dir}/{name}")
    }
}

fn ymd(caps: &regex::Captures) -> Option<NaiveDate> {
    let part = |name: &str| caps.name(name)?.as_str().parse::<u32>().ok();
    NaiveDate::from_ymd_opt(part("y")? as i32, part("m")?, part("d")?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{self, Pack, PackOrigin};
    use std::path::PathBuf;

    fn pack() -> Pack {
        plugin::parse_and_compile(
            r#"{
                "id": "azure", "name": "Azure", "source": { "type": "local-folder" },
                "logLocations": [
                  { "id": "core-applogs", "label": "App logs", "dir": "applogs",
                    "file": "^log-(?<y>\\d{4})-(?<m>\\d{2})-(?<d>\\d{2})(?:_\\d{1,2})?\\.log$" },
                  { "id": "docker", "label": "Container stdout", "dir": "LogFiles",
                    "file": "^(?<y>\\d{4})_(?<m>\\d{2})_(?<d>\\d{2})_(?<instance>[A-Za-z0-9]+)_default_docker\\.log$" },
                  { "id": "app-data", "label": "Log.txt", "dir": "App_Data",
                    "file": "(?i)^Log\\.txt$", "dated": false }
                ]
            }"#,
            PackOrigin::Bundled,
            false,
        )
        .unwrap()
    }

    fn fixture(name: &str, files: &[(&str, &str)]) -> (PathBuf, LogSource) {
        let dir = std::env::temp_dir().join(format!("loglooker-locations-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        for (path, body) in files {
            let full = dir.join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        let source = LogSource::new(
            &plugin::SourceDef::LocalFolder { root: None },
            dir.to_str().unwrap(),
            None,
        )
        .unwrap();
        (dir, source)
    }

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, d).unwrap()
    }

    #[tokio::test]
    async fn detects_the_first_location_that_holds_a_matching_file() {
        let (_dir, source) = fixture(
            "detect",
            &[
                ("applogs/internal-nlog.txt", "not a log"),
                ("LogFiles/2026_07_14_abc123_default_docker.log", "line"),
            ],
        );
        // applogs exists but holds nothing the location matches, so probing goes on
        assert_eq!(
            detect(&source, &pack()).await.unwrap().as_deref(),
            Some("docker")
        );
    }

    #[tokio::test]
    async fn detects_nothing_when_no_location_matches() {
        let (_dir, source) = fixture("nomatch", &[("other/readme.md", "hi")]);
        assert_eq!(detect(&source, &pack()).await.unwrap(), None);
    }

    #[tokio::test]
    async fn lists_dated_files_inside_the_range_only() {
        let (_dir, source) = fixture(
            "dated",
            &[
                ("applogs/log-2026-07-13.log", "a"),
                ("applogs/log-2026-07-14.log", "bb"),
                ("applogs/log-2026-07-14_18.log", "ccc"),
                ("applogs/log-2026-07-20.log", "dddd"),
                ("applogs/internal-nlog.txt", "x"),
            ],
        );
        let pack = pack();
        let location = pack.location("core-applogs").unwrap();

        let files = list_files(&source, location, day(13), day(14))
            .await
            .unwrap();
        let names: Vec<_> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "log-2026-07-13.log",
                "log-2026-07-14.log",
                "log-2026-07-14_18.log"
            ]
        );
        assert_eq!(files[0].date, Some(day(13)));
        assert_eq!(files[0].vfs_path, "applogs/log-2026-07-13.log");
        // The hourly archive belongs to its day, not to hour zero of the next
        assert_eq!(files[2].date, Some(day(14)));
    }

    #[tokio::test]
    async fn an_undated_location_ignores_the_range_and_carries_no_date() {
        let (_dir, source) = fixture("undated", &[("App_Data/log.TXT", "text")]);
        let pack = pack();
        let location = pack.location("app-data").unwrap();

        let files = list_files(&source, location, day(1), day(2)).await.unwrap();
        assert_eq!(files.len(), 1, "a case-different name still matches");
        assert_eq!(files[0].date, None);
        assert_eq!(files[0].vfs_path, "App_Data/log.TXT");
    }

    #[tokio::test]
    async fn captures_the_instance_id_of_a_scaled_out_service() {
        let (_dir, source) = fixture(
            "instance",
            &[
                ("LogFiles/2026_07_14_abc123_default_docker.log", "a"),
                ("LogFiles/2026_07_14_def456_default_docker.log", "b"),
            ],
        );
        let pack = pack();
        let files = list_files(&source, pack.location("docker").unwrap(), day(14), day(14))
            .await
            .unwrap();

        let mut instances: Vec<_> = files.iter().filter_map(|f| f.instance.clone()).collect();
        instances.sort();
        assert_eq!(instances, vec!["abc123", "def456"]);
    }

    /// The old applogs folder and the unified one, as a rollout has them.
    fn rollout_pack() -> Pack {
        plugin::parse_and_compile(
            r#"{
                "id": "azure", "name": "Azure", "source": { "type": "local-folder" },
                "logLocations": [
                  { "id": "unified", "label": "Unified", "dir": "LogFiles/applogs",
                    "file": "^log-(?<instance>[A-Za-z0-9]+)-(?<y>\\d{4})-(?<m>\\d{2})-(?<d>\\d{2})_\\d{2}(?:\\.\\d+)?\\.log$",
                    "clock": "utc", "additional": true },
                  { "id": "applogs", "label": "App logs", "dir": "applogs",
                    "file": "^log-(?<y>\\d{4})-(?<m>\\d{2})-(?<d>\\d{2})(?:_\\d{1,2})?\\.log$" }
                ]
            }"#,
            PackOrigin::Bundled,
            false,
        )
        .unwrap()
    }

    /// Detection picks the service's own location. The additional one is declared
    /// first here on purpose: it must not win just because it matches.
    #[tokio::test]
    async fn detection_leaves_an_additional_location_out_of_the_choice() {
        let (_dir, source) = fixture(
            "additional-detect",
            &[
                ("LogFiles/applogs/log-8a3e8279-2026-07-14_10.log", "new"),
                ("applogs/log-2026-07-14.log", "old"),
            ],
        );
        assert_eq!(
            detect(&source, &rollout_pack()).await.unwrap().as_deref(),
            Some("applogs")
        );

        let (_dir, only_new) = fixture(
            "additional-only",
            &[("LogFiles/applogs/log-8a3e8279-2026-07-14_10.log", "new")],
        );
        assert_eq!(
            detect(&only_new, &rollout_pack()).await.unwrap(),
            None,
            "a host that only has the new layout has nothing to choose"
        );
    }

    #[tokio::test]
    async fn lists_the_unified_files_with_their_instance_and_utc_day() {
        let (_dir, source) = fixture(
            "unified-list",
            &[
                ("LogFiles/applogs/log-8a3e8279-2026-07-13_23.log", "a"),
                ("LogFiles/applogs/log-8a3e8279-2026-07-14_00.log", "b"),
                ("LogFiles/applogs/log-8a3e8279-2026-07-14_00.1.log", "c"),
                ("LogFiles/applogs/log-local-2026-07-14_00.log", "d"),
                ("LogFiles/applogs/log-8a3e8279-2026-07-20_00.log", "e"),
                ("LogFiles/applogs/notes.txt", "x"),
            ],
        );
        let pack = rollout_pack();
        let files = list_files(&source, pack.location("unified").unwrap(), day(14), day(14))
            .await
            .unwrap();

        let listed: Vec<_> = files
            .iter()
            .map(|f| (f.name.as_str(), f.instance.as_deref()))
            .collect();
        assert_eq!(
            listed,
            vec![
                ("log-8a3e8279-2026-07-14_00.1.log", Some("8a3e8279")),
                ("log-8a3e8279-2026-07-14_00.log", Some("8a3e8279")),
                ("log-local-2026-07-14_00.log", Some("local")),
            ]
        );
        assert!(files.iter().all(|f| f.date == Some(day(14))));
        assert_eq!(
            files[0].vfs_path,
            "LogFiles/applogs/log-8a3e8279-2026-07-14_00.1.log"
        );
    }

    #[tokio::test]
    async fn a_missing_directory_holds_no_files_rather_than_failing() {
        let (_dir, source) = fixture("holds", &[("applogs/log-2026-07-14.log", "old")]);
        let pack = rollout_pack();
        assert!(!holds_files(&source, pack.location("unified").unwrap())
            .await
            .unwrap());
        assert!(holds_files(&source, pack.location("applogs").unwrap())
            .await
            .unwrap());
    }

    #[test]
    fn a_root_location_does_not_prefix_the_file_name() {
        assert_eq!(join_path(".", "a.log"), "a.log");
        assert_eq!(join_path("", "a.log"), "a.log");
        assert_eq!(join_path("/applogs/", "a.log"), "applogs/a.log");
    }
}
