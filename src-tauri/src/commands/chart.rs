use crate::chart::{ChartData, ChartRequest};
use crate::config::{ConfigState, ServiceConfig};
use crate::memcache::MemCache;
use crate::session::{self, SearchState, ServiceLabels};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Aggregates the last search's full hit list. Charts therefore describe every
/// hit, not just the pages the table has lazy-loaded. Chart windows share this
/// state with the main window, so they chart the same search.
#[tauri::command]
pub async fn aggregate_search_hits(
    config_state: tauri::State<'_, ConfigState>,
    search_state: tauri::State<'_, SearchState>,
    cache: tauri::State<'_, Arc<MemCache>>,
    request: ChartRequest,
) -> Result<ChartData, String> {
    let services: Vec<ServiceConfig> = {
        let guard = config_state.0.lock().map_err(|e| e.to_string())?;
        guard.services.clone()
    };
    session::aggregate(
        &search_state,
        &services,
        &cache,
        &request,
        ServiceLabels::Name,
    )
}

/// Opens the chart of the current search in its own window. Like the raw
/// viewer, the parameters travel via an init script instead of the URL.
#[tauri::command]
pub async fn open_chart_window(
    app: tauri::AppHandle,
    query: String,
    request: ChartRequest,
) -> Result<(), String> {
    static NEXT_WINDOW: AtomicU64 = AtomicU64::new(1);

    let label = format!("chart-{}", NEXT_WINDOW.fetch_add(1, Ordering::Relaxed));
    let params = serde_json::json!({ "query": query, "request": request });
    let title = if query.is_empty() {
        "Chart - all lines - LogLooker".to_string()
    } else {
        format!("Chart - {query} - LogLooker")
    };
    tauri::WebviewWindowBuilder::new(&app, &label, tauri::WebviewUrl::App("index.html".into()))
        .title(title)
        .inner_size(1000.0, 640.0)
        // Keep drag-drop behavior consistent with the main window (HTML5 drag works)
        .disable_drag_drop_handler()
        .additional_browser_args(crate::commands::WEBVIEW_BROWSER_ARGS)
        .initialization_script(format!("window.__CHART_VIEW__ = {params};"))
        .build()
        .map_err(|e| format!("Cannot open window: {e}"))?;
    Ok(())
}
