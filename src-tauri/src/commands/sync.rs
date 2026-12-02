use crate::auth::TokenState;
use crate::cache::{self, CacheStatus, SyncSummary};
use crate::config::ConfigState;
use crate::logger::LogState;
use crate::plugin::PluginState;
use crate::syncing::{self, SyncCancel, SyncContext, SyncEvent, SyncLocks};
use chrono::NaiveDate;
use std::sync::atomic::Ordering;
use tauri::Emitter;

#[tauri::command]
pub fn cancel_sync(cancel: tauri::State<'_, SyncCancel>) {
    cancel.0.store(true, Ordering::Relaxed);
}

/// Forwards a sync's progress to the UI: "sync-progress" (cache::SyncProgress
/// payload) for the progress column and "cache-status" (cache::CacheStatus
/// payload) after each finished file, so the cached size and coverage columns
/// update while the sync is still running.
pub(crate) fn emit_sync_event(app: &tauri::AppHandle, event: SyncEvent<'_>) {
    match event {
        SyncEvent::Progress(progress) => app.emit("sync-progress", progress).ok(),
        SyncEvent::CacheStatus(status) => app.emit("cache-status", status).ok(),
    };
}

/// Syncs the selected services' logs for a date range into the local cache.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn sync_services(
    app: tauri::AppHandle,
    config_state: tauri::State<'_, ConfigState>,
    plugin_state: tauri::State<'_, PluginState>,
    token_state: tauri::State<'_, TokenState>,
    log_state: tauri::State<'_, LogState>,
    locks: tauri::State<'_, SyncLocks>,
    cancel: tauri::State<'_, SyncCancel>,
    service_ids: Vec<String>,
    date_from: NaiveDate,
    date_to: NaiveDate,
) -> Result<Vec<SyncSummary>, String> {
    let ctx = SyncContext {
        config: &config_state,
        plugins: &plugin_state,
        tokens: &token_state,
        locks: &locks,
    };
    let report = |event: SyncEvent<'_>| emit_sync_event(&app, event);
    syncing::sync_services(
        &ctx,
        &log_state,
        &service_ids,
        date_from,
        date_to,
        &cancel.0,
        &report,
    )
    .await
}

#[tauri::command]
pub fn cache_status_all(
    config_state: tauri::State<'_, ConfigState>,
) -> Result<Vec<CacheStatus>, String> {
    let guard = config_state.0.lock().map_err(|e| e.to_string())?;
    guard.services.iter().map(cache::cache_status).collect()
}
