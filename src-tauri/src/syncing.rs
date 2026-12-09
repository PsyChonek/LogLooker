//! Syncing services' logs into the local cache. The UI's Sync and Download
//! commands and the agent's `sync_logs` tool all run through `sync_one`, which
//! reports progress through a callback instead of emitting events itself.

use crate::auth::{self, TokenState};
use crate::cache::{self, CacheStatus, SyncProgress, SyncSummary};
use crate::config::{ConfigState, ServiceConfig};
use crate::locations;
use crate::logger::LogState;
use crate::plugin::{CompiledLocation, Pack, PluginState};
use crate::source::LogSource;
use chrono::NaiveDate;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Set by `cancel_sync`, read by a running sync per download chunk, between
/// files, and between services in the batch - a large file stops mid-stream and
/// its partial is kept as a resumable prefix. `sync_services` and
/// `download_services` rearm it at the start of each run. Shared by both since
/// the UI runs them one at a time.
pub struct SyncCancel(pub Arc<AtomicBool>);

impl SyncCancel {
    pub fn new() -> Self {
        SyncCancel(Arc::new(AtomicBool::new(false)))
    }
}

impl Default for SyncCancel {
    fn default() -> Self {
        Self::new()
    }
}

/// The services a sync is writing right now. The UI and the agent can both
/// start one, and two runs downloading into the same cache folder at once
/// would overwrite each other's files and manifest.
pub struct SyncLocks(Mutex<HashSet<String>>);

impl SyncLocks {
    pub fn new() -> Self {
        SyncLocks(Mutex::new(HashSet::new()))
    }

    fn claim(&self, service_id: &str) -> Result<SyncClaim<'_>, String> {
        let mut busy = self.0.lock().map_err(|e| e.to_string())?;
        if !busy.insert(service_id.to_string()) {
            return Err(format!(
                "{service_id}: a sync of this service is already running - wait for it to finish"
            ));
        }
        Ok(SyncClaim {
            locks: self,
            service_id: service_id.to_string(),
        })
    }
}

impl Default for SyncLocks {
    fn default() -> Self {
        Self::new()
    }
}

struct SyncClaim<'a> {
    locks: &'a SyncLocks,
    service_id: String,
}

impl Drop for SyncClaim<'_> {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.locks.0.lock() {
            busy.remove(&self.service_id);
        }
    }
}

/// What a running sync reports. Download progress is already throttled to one
/// report per half megabyte, plus every change of a file's state.
pub enum SyncEvent<'a> {
    Progress(&'a SyncProgress),
    /// The service's cache after a file finished, so cached size and coverage
    /// can update while the sync is still running
    CacheStatus(&'a CacheStatus),
}

pub type SyncReporter<'a> = &'a (dyn Fn(SyncEvent<'_>) + Sync);

/// The app state a sync reads and updates.
pub struct SyncContext<'a> {
    pub config: &'a ConfigState,
    pub plugins: &'a PluginState,
    pub tokens: &'a TokenState,
    pub locks: &'a SyncLocks,
}

/// Builds the transport for one service, acquiring an Azure token only if the
/// pack's source actually needs one.
pub(crate) async fn source_for(
    pack: &Pack,
    service: &ServiceConfig,
    token_state: &TokenState,
) -> Result<LogSource, String> {
    let endpoint = service.endpoint.clone().ok_or_else(|| {
        format!(
            "{}: no endpoint set - set it in the Services table",
            service.id
        )
    })?;
    let token = match LogSource::needs_token(&pack.manifest.source) {
        true => Some(auth::get_token(token_state).await?),
        false => None,
    };
    LogSource::new(&pack.manifest.source, &endpoint, token)
}

/// Syncs one service's logs into the local cache: resolves the pack that owns
/// it, builds its transport, ensures a log location (detecting and persisting one
/// if absent), and downloads the missing/changed files for the range.
pub async fn sync_one(
    ctx: &SyncContext<'_>,
    service: &ServiceConfig,
    date_from: NaiveDate,
    date_to: NaiveDate,
    cancel: &AtomicBool,
    report: SyncReporter<'_>,
) -> Result<SyncSummary, String> {
    let _claim = ctx.locks.claim(&service.id)?;
    let first = sync_one_attempt(ctx, service, date_from, date_to, cancel, report).await;
    if !should_refresh_token(&first) || cancel.load(Ordering::Relaxed) {
        return first;
    }

    // A token may be revoked before its advertised expiry. Clear it and repeat
    // the whole service once so the user does not have to run Sync or Download
    // a second time. Sync is resumable, so files completed by the first attempt
    // are safely skipped by the retry.
    auth::invalidate_token(ctx.tokens);
    sync_one_attempt(ctx, service, date_from, date_to, cancel, report).await
}

fn should_refresh_token(result: &Result<SyncSummary, String>) -> bool {
    match result {
        Err(error) => auth::is_access_denied(error),
        Ok(summary) => summary
            .warnings
            .iter()
            .any(|warning| auth::is_access_denied(warning)),
    }
}

async fn sync_one_attempt(
    ctx: &SyncContext<'_>,
    service: &ServiceConfig,
    date_from: NaiveDate,
    date_to: NaiveDate,
    cancel: &AtomicBool,
    report: SyncReporter<'_>,
) -> Result<SyncSummary, String> {
    let id = &service.id;
    let registry = ctx.plugins.snapshot();
    let pack = registry.pack(&service.pack_id).cloned().ok_or_else(|| {
        format!(
            "{id}: its plugin \"{}\" is not loaded - enable or reinstall it in Plugins",
            service.pack_id
        )
    })?;
    let source = source_for(&pack, service, ctx.tokens).await?;

    // Locations the pack adds to whichever one the service chose. A service that
    // chose one of them itself does not read it twice.
    let additional: Vec<&CompiledLocation> = pack
        .locations
        .iter()
        .filter(|l| l.additional && service.location.as_deref() != Some(l.id.as_str()))
        .collect();
    let none_matched = || {
        format!(
            "{id}: none of {}'s log locations matched - set one in the services table",
            pack.manifest.name
        )
    };

    let chosen = match &service.location {
        Some(location_id) => {
            let location = pack.location(location_id).ok_or_else(|| {
                format!(
                    "{id}: {} has no log location \"{location_id}\" - pick another in the services table",
                    pack.manifest.name
                )
            })?;
            Some(location)
        }
        None => match locations::detect(&source, &pack).await? {
            Some(detected) => {
                let mut guard = ctx.config.0.lock().map_err(|e| e.to_string())?;
                if let Some(entry) = guard.services.iter_mut().find(|s| &s.id == id) {
                    entry.location = Some(detected.clone());
                }
                crate::config::save_config(&guard)?;
                pack.location(&detected)
            }
            // A service that logs only to an additional location has nothing to
            // detect; it is still a service as long as one of those holds files
            None if additional.is_empty() => return Err(none_matched()),
            None => None,
        },
    };

    let mut summary = SyncSummary::empty(id);
    let mut chosen_error = None;
    if let Some(location) = chosen {
        match sync_location(
            &source, service, location, date_from, date_to, cancel, report,
        )
        .await
        {
            Ok(done) => summary.absorb(done),
            Err(error) => chosen_error = Some((location, error)),
        }
    }

    let mut additional_files = 0;
    for location in additional {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if !locations::holds_files(&source, location).await? {
            continue;
        }
        let done = sync_location(
            &source, service, location, date_from, date_to, cancel, report,
        )
        .await?;
        additional_files += done.files_total;
        summary.absorb(done);
    }

    match chosen_error {
        None if chosen.is_none() && additional_files == 0 => Err(none_matched()),
        None => Ok(summary),
        // The chosen location may be the old layout, gone from a host that moved
        // on: the additional locations carry the sync, and the failure is a warning
        Some((location, error)) if additional_files > 0 => {
            summary
                .warnings
                .push(format!("{}: {error}", location.label));
            Ok(summary)
        }
        Some((_, error)) => Err(error),
    }
}

/// Syncs one location of a service, reporting progress as it goes.
async fn sync_location(
    source: &LogSource,
    service: &ServiceConfig,
    location: &CompiledLocation,
    date_from: NaiveDate,
    date_to: NaiveDate,
    cancel: &AtomicBool,
    report: SyncReporter<'_>,
) -> Result<SyncSummary, String> {
    let mut last_emitted: u64 = 0;
    cache::sync_service(source, service, location, date_from, date_to, cancel, |p| {
        let boundary = p.bytes_downloaded / 524_288;
        if p.state != "downloading" || boundary > last_emitted {
            last_emitted = boundary;
            report(SyncEvent::Progress(&p));
        }
        // The manifest is saved before "done"/"skipped" is reported, so the
        // status is already up to date for this file
        if p.state != "downloading" {
            if let Ok(status) = cache::cache_status(service) {
                report(SyncEvent::CacheStatus(&status));
            }
        }
    })
    .await
}

/// Syncs the given services for a date range, one after another. Each service
/// is synced independently: one that fails (missing endpoint, undetectable
/// location, download error) is reported in its summary rather than aborting
/// the batch. Rearms `cancel` first; a cancel stops before the next service.
pub async fn sync_services(
    ctx: &SyncContext<'_>,
    log: &LogState,
    service_ids: &[String],
    date_from: NaiveDate,
    date_to: NaiveDate,
    cancel: &AtomicBool,
    report: SyncReporter<'_>,
) -> Result<Vec<SyncSummary>, String> {
    let services = {
        let guard = ctx.config.0.lock().map_err(|e| e.to_string())?;
        guard.services.clone()
    };

    cancel.store(false, Ordering::Relaxed);
    let mut summaries = Vec::new();

    for id in service_ids {
        // The user cancelled: stop before starting the next service. Whatever
        // already synced stays cached and is reported in the summaries so far.
        if cancel.load(Ordering::Relaxed) {
            log.info("sync", "cancelled by user");
            break;
        }
        let result: Result<SyncSummary, String> = match services.iter().find(|s| &s.id == id) {
            Some(service) => sync_one(ctx, service, date_from, date_to, cancel, report).await,
            None => Err(format!("Unknown service: {id}")),
        };

        match result {
            Ok(summary) => {
                let failed = if summary.files_failed > 0 {
                    format!(", {} failed", summary.files_failed)
                } else {
                    String::new()
                };
                log.info(
                    "sync",
                    &format!(
                        "{id}: {} downloaded, {} skipped{failed} of {}, {:.1} MB",
                        summary.files_downloaded,
                        summary.files_skipped,
                        summary.files_total,
                        summary.bytes_downloaded as f64 / 1_048_576.0
                    ),
                );
                for warning in &summary.warnings {
                    log.warn("sync", &format!("{id}: {warning}"));
                }
                summaries.push(summary);
            }
            Err(e) => {
                log.error("sync", &format!("{id}: sync failed - {e}"));
                summaries.push(SyncSummary {
                    service_id: id.clone(),
                    files_total: 0,
                    files_downloaded: 0,
                    files_skipped: 0,
                    files_failed: 0,
                    bytes_downloaded: 0,
                    warnings: vec![format!("sync failed: {e}")],
                });
            }
        }
    }

    Ok(summaries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(warnings: &[&str]) -> SyncSummary {
        SyncSummary {
            service_id: "test/public-api".into(),
            files_total: 1,
            files_downloaded: 0,
            files_skipped: 0,
            files_failed: warnings.len(),
            bytes_downloaded: 0,
            warnings: warnings.iter().map(|warning| warning.to_string()).collect(),
        }
    }

    #[test]
    fn refreshes_token_when_the_directory_listing_is_denied() {
        let result =
            Err("Access denied (401 Unauthorized) for https://app.scm/api/vfs/applogs/".into());

        assert!(should_refresh_token(&result));
    }

    #[test]
    fn refreshes_token_when_a_file_download_is_denied() {
        let result = Ok(summary(&[
            "log-2026-08-31.log: download failed - Access denied (401 Unauthorized) for https://app.scm/api/vfs/applogs/log-2026-08-31.log",
        ]));

        assert!(should_refresh_token(&result));
    }

    #[test]
    fn does_not_refresh_token_for_unrelated_failures() {
        let result = Ok(summary(&[
            "log-2026-08-31.log: download failed - connection reset",
        ]));

        assert!(!should_refresh_token(&result));
    }

    #[test]
    fn a_service_can_only_be_claimed_once_at_a_time() {
        let locks = SyncLocks::new();
        let claim = locks.claim("test/a").unwrap();
        assert!(locks.claim("test/a").is_err());
        assert!(
            locks.claim("test/b").is_ok(),
            "other services are not blocked"
        );
        drop(claim);
        assert!(locks.claim("test/a").is_ok(), "released when the sync ends");
    }
}
