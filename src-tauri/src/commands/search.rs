use crate::config::ConfigState;
use crate::logger::LogState;
use crate::memcache::MemCache;
use crate::plugin::PluginState;
use crate::search::{self, CompactHit, Matcher, SearchHit, SearchRequest, SearchSpec};
use crate::session::{self, visible_fields, SearchCancel, SearchMeta, SearchState, StoredSearch};
use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::Emitter;

#[tauri::command]
pub fn cancel_search(cancel: tauri::State<'_, SearchCancel>) {
    cancel.0.store(true, Ordering::Relaxed);
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn search_logs(
    app: tauri::AppHandle,
    config_state: tauri::State<'_, ConfigState>,
    plugin_state: tauri::State<'_, PluginState>,
    search_state: tauri::State<'_, SearchState>,
    log_state: tauri::State<'_, LogState>,
    cache: tauri::State<'_, Arc<MemCache>>,
    cancel: tauri::State<'_, SearchCancel>,
    request: SearchRequest,
    preview_limit: Option<usize>,
) -> Result<SearchMeta, String> {
    let (services, max_hits) = {
        let guard = config_state.0.lock().map_err(|e| e.to_string())?;
        (guard.services.clone(), guard.search.max_hits)
    };
    // A preview stops at the first few hits so the query can be refined cheaply;
    // the config cap still applies if it is somehow smaller
    let max_hits = session::effective_max_hits(max_hits, preview_limit);
    // Snapshotted before the scan so a plugin reload mid-search cannot change
    // the columns the result is being built against
    let spec = SearchSpec::from_registry(&plugin_state.snapshot());

    // Throttled: scans of many small files finish faster than the UI can paint.
    // Phase changes and the last file always get through.
    let progress_app = app.clone();
    let last_emit =
        std::sync::Mutex::new(std::time::Instant::now() - std::time::Duration::from_secs(1));
    let meta = session::run_search(
        &search_state,
        request,
        services,
        spec,
        Arc::clone(&cache),
        Arc::clone(&cancel.0),
        max_hits,
        move |progress| {
            let Ok(mut last) = last_emit.lock() else {
                return;
            };
            let pass = progress.phase != "scanning"
                || progress.files_done >= progress.files_total
                || last.elapsed().as_millis() >= 80;
            if pass {
                *last = std::time::Instant::now();
                progress_app.emit("search-progress", &progress).ok();
            }
        },
    )
    .await?;

    log_state.info(
        "search",
        &format!(
            "{} hits in {} files ({} lines) in {} ms{}",
            meta.total_hits,
            meta.files_scanned,
            meta.lines_scanned,
            meta.duration_ms,
            if preview_limit.is_some() {
                " (preview)"
            } else {
                ""
            }
        ),
    );

    // Chart windows read the same SearchState; without this they would keep
    // showing the previous search until reopened.
    let _ = app.emit("search-updated", &meta);
    Ok(meta)
}

/// One narrowing step: a second query run over the result already on screen
/// instead of over the cached files. Re-reads the current hits' entries and
/// optional surrounding lines, without collecting new hits.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NarrowRequest {
    pub query: String,
    pub is_regex: bool,
    pub case_sensitive: bool,
    /// Keep the hits that do *not* match instead of the ones that do
    #[serde(default)]
    pub invert: bool,
    #[serde(default)]
    pub lines_before: usize,
    #[serde(default)]
    pub lines_after: usize,
}

impl NarrowRequest {
    fn context(&self) -> Result<search::ContextWindow, String> {
        if self.lines_before > 1000 || self.lines_after > 1000 {
            return Err("Search around supports up to 1000 lines before and after".into());
        }
        Ok(search::ContextWindow {
            before: self.lines_before,
            after: self.lines_after,
        })
    }
}

#[cfg(test)]
mod narrow_tests {
    use super::NarrowRequest;

    #[test]
    fn narrow_window_defaults_to_entry_only_and_validates_limits() {
        let mut value = serde_json::json!({
            "query": "error", "isRegex": false, "caseSensitive": false,
        });
        let request: NarrowRequest = serde_json::from_value(value.clone()).unwrap();
        let context = request.context().unwrap();
        assert_eq!((context.before, context.after), (0, 0));
        for (before, after, valid) in [
            (5, 0, true),
            (0, 1000, true),
            (1001, 0, false),
            (0, 1001, false),
        ] {
            value["linesBefore"] = before.into();
            value["linesAfter"] = after.into();
            let request: NarrowRequest = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(request.context().is_ok(), valid);
        }
        for invalid in [serde_json::json!(-1), serde_json::json!(1.5)] {
            value["linesBefore"] = invalid;
            assert!(serde_json::from_value::<NarrowRequest>(value.clone()).is_err());
        }
    }
}

#[cfg(test)]
mod time_index_tests {
    use super::hit_index_at_time;
    use crate::search::CompactHit;
    use chrono::NaiveDateTime;

    fn at(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap()
    }

    fn hit(timestamp: Option<&str>) -> CompactHit {
        CompactHit {
            file: 0,
            line_number: 1,
            timestamp: timestamp.map(at),
            matched_groups: 0,
            row: 0,
        }
    }

    #[test]
    fn ascending_lands_on_first_hit_at_or_after_the_target() {
        let hits = [
            hit(Some("2026-01-01 10:00:00")),
            hit(Some("2026-01-01 10:00:30")),
            hit(Some("2026-01-01 10:01:00")),
            hit(None),
        ];
        assert_eq!(hit_index_at_time(&hits, at("2026-01-01 09:00:00"), true), 0);
        assert_eq!(hit_index_at_time(&hits, at("2026-01-01 10:00:30"), true), 1);
        assert_eq!(hit_index_at_time(&hits, at("2026-01-01 10:00:45"), true), 2);
        assert_eq!(hit_index_at_time(&hits, at("2026-01-01 11:00:00"), true), 3);
    }

    #[test]
    fn descending_lands_on_first_hit_at_or_before_the_target() {
        let hits = [
            hit(None),
            hit(Some("2026-01-01 10:01:00")),
            hit(Some("2026-01-01 10:00:30")),
            hit(Some("2026-01-01 10:00:00")),
        ];
        assert_eq!(
            hit_index_at_time(&hits, at("2026-01-01 11:00:00"), false),
            1
        );
        assert_eq!(
            hit_index_at_time(&hits, at("2026-01-01 10:00:45"), false),
            2
        );
        assert_eq!(
            hit_index_at_time(&hits, at("2026-01-01 10:00:30"), false),
            2
        );
        assert_eq!(
            hit_index_at_time(&hits, at("2026-01-01 09:00:00"), false),
            3
        );
    }

    #[test]
    fn empty_result_answers_zero() {
        assert_eq!(hit_index_at_time(&[], at("2026-01-01 10:00:00"), true), 0);
    }
}

/// Filters the stored result down to hits whose entry and surrounding window
/// match (or, inverted, do not match), and remembers what it dropped so the step can
/// be undone. The hits keep their current order, their columns and their group
/// masks - this only removes rows, so pages, sorting, charts and exports all
/// carry on against the narrowed result without knowing about it.
#[tauri::command]
pub async fn narrow_search(
    app: tauri::AppHandle,
    search_state: tauri::State<'_, SearchState>,
    cache: tauri::State<'_, Arc<MemCache>>,
    log_state: tauri::State<'_, LogState>,
    cancel: tauri::State<'_, SearchCancel>,
    request: NarrowRequest,
) -> Result<SearchMeta, String> {
    if request.query.is_empty() {
        return Err("Type something to narrow the results with".into());
    }
    let context = request.context()?;
    let matcher = Matcher::new(&request.query, request.is_regex, request.case_sensitive)?;
    let cancel = Arc::clone(&cancel.0);
    cancel.store(false, Ordering::Relaxed);

    let started = std::time::Instant::now();
    let mut guard = search_state.0.lock().map_err(|e| e.to_string())?;
    let before = guard.hits.len();

    // Every stored hit's entry is re-read (from RAM where the memory cache holds
    // the file, streamed from the zstd copy otherwise) and tested exactly as the
    // scan tested it. A hit whose line the file no longer has - the service was
    // re-synced shorter meanwhile - is never delivered, and an untestable hit
    // drops out rather than being kept on trust.
    let wanted: Vec<(u32, u64, usize)> = guard
        .hits
        .iter()
        .enumerate()
        .map(|(slot, hit)| (hit.file, hit.line_number, slot))
        .collect();
    let mut keep = vec![false; before];
    let mut done = 0usize;
    let mut kept = 0usize;
    let mut last_emit = std::time::Instant::now() - std::time::Duration::from_secs(1);
    search::fetch_hit_lines_cancellable(
        &guard.files,
        &wanted,
        context,
        &cache,
        &cancel,
        |slot, entry| {
            let matched = matcher.matches_fetched(&entry) != request.invert;
            keep[slot] = matched;
            done += 1;
            kept += usize::from(matched);
            // Throttled the same way the scan's progress is: re-reading is fast
            // enough that every hit would emit more events than the UI can paint
            if last_emit.elapsed().as_millis() >= 80 || done == before {
                last_emit = std::time::Instant::now();
                app.emit(
                    "search-progress",
                    &search::SearchProgress {
                        phase: "narrowing".into(),
                        files_done: done,
                        files_total: before,
                        hits: kept,
                        lines_scanned: 0,
                        current_file: String::new(),
                    },
                )
                .ok();
            }
        },
    )?;

    let previous = std::mem::take(&mut guard.hits);
    let mut narrowed = Vec::with_capacity(kept);
    narrowed.extend(
        previous
            .iter()
            .enumerate()
            .filter(|(slot, _)| keep[*slot])
            .map(|(_, hit)| *hit),
    );
    guard.hits = narrowed;
    // Expanded rows show enough surrounding text to inspect nearby matches.
    guard.context_lines = guard.context_lines.max(context.before).max(context.after);
    guard.narrowed_from.push(previous);
    guard.meta.total_hits = guard.hits.len();
    // Narrowing can empty a column outright, and the columns keep the values of
    // the dropped hits, so what is still filled in has to be recounted
    guard.meta.fields = visible_fields(&guard.hits, &guard.columns, &guard.field_meta);
    let meta = guard.meta.clone();
    drop(guard);

    log_state.info(
        "search",
        &format!(
            "narrowed {} to {} hits ({}{}) in {} ms",
            before,
            meta.total_hits,
            if request.invert { "excluding " } else { "" },
            request.query,
            started.elapsed().as_millis()
        ),
    );
    let _ = app.emit("search-updated", &meta);
    Ok(meta)
}

/// Takes back the last narrowing step, restoring the hits it dropped.
#[tauri::command]
pub async fn undo_narrow(
    app: tauri::AppHandle,
    search_state: tauri::State<'_, SearchState>,
) -> Result<SearchMeta, String> {
    let mut guard = search_state.0.lock().map_err(|e| e.to_string())?;
    let previous = guard
        .narrowed_from
        .pop()
        .ok_or("These results have not been narrowed")?;
    guard.hits = previous;
    guard.meta.total_hits = guard.hits.len();
    // The restored hits bring their columns back with them
    guard.meta.fields = visible_fields(&guard.hits, &guard.columns, &guard.field_meta);
    let meta = guard.meta.clone();
    drop(guard);

    let _ = app.emit("search-updated", &meta);
    Ok(meta)
}

/// Re-sorts the stored result in place; the UI drops its loaded pages and
/// re-fetches. Sorting backend-side keeps it correct across lazy loading -
/// only pages of the full ordering ever cross IPC.
#[tauri::command]
pub async fn sort_search_hits(
    search_state: tauri::State<'_, SearchState>,
    field: String,
    ascending: bool,
) -> Result<(), String> {
    let mut guard = search_state.0.lock().map_err(|e| e.to_string())?;
    let StoredSearch {
        files,
        hits,
        columns,
        field_meta,
        ..
    } = &mut *guard;
    match field.as_str() {
        "time" => hits.sort_by(|a, b| option_order(a.timestamp, b.timestamp)),
        "service" => hits.sort_by(|a, b| {
            files[a.file as usize]
                .service_id
                .cmp(&files[b.file as usize].service_id)
        }),
        "file" => hits.sort_by(|a, b| {
            files[a.file as usize]
                .name
                .cmp(&files[b.file as usize].name)
                .then(a.line_number.cmp(&b.line_number))
        }),
        // Anything else names one of the result's own columns, sorted as the kind
        // the pack declared - a number column ordered as numbers, not as text
        key => {
            let column = field_meta
                .iter()
                .position(|meta| meta.key == key)
                .ok_or_else(|| format!("Unknown sort field: {key}"))?;
            if field_meta[column].is_number() {
                hits.sort_by(|a, b| {
                    option_order_by(
                        columns.number(column, a.row),
                        columns.number(column, b.row),
                        |x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal),
                    )
                });
            } else {
                hits.sort_by(|a, b| {
                    option_order(columns.text(column, a.row), columns.text(column, b.row))
                });
            }
        }
    }
    if !ascending {
        hits.reverse();
    }
    Ok(())
}

/// Ascending, absent values last. A column a hit has no value for is not a small
/// value, so it sorts after everything that has one.
fn option_order<T: Ord>(a: Option<T>, b: Option<T>) -> std::cmp::Ordering {
    option_order_by(a, b, |x, y| x.cmp(y))
}

fn option_order_by<T>(
    a: Option<T>,
    b: Option<T>,
    compare: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => compare(&x, &y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// Where `target` falls in a result sorted by time: the first hit at or after it
/// when ascending, the first at or before it when descending. Undated hits sit
/// at the far end of either order (see `sort_search_hits`), so they are only
/// ever landed on when nothing dated is left in that direction.
pub fn hit_index_at_time(hits: &[CompactHit], target: NaiveDateTime, ascending: bool) -> usize {
    let index = if ascending {
        hits.partition_point(|hit| hit.timestamp.is_some_and(|ts| ts < target))
    } else {
        hits.partition_point(|hit| hit.timestamp.is_none_or(|ts| ts > target))
    };
    index.min(hits.len().saturating_sub(1))
}

/// Position of a log time in the stored result, for the time navigator. The UI
/// only asks while the result is sorted by time and says in which direction.
#[tauri::command]
pub fn find_search_hit_at_time(
    search_state: tauri::State<'_, SearchState>,
    timestamp: NaiveDateTime,
    ascending: bool,
) -> Result<usize, String> {
    let guard = search_state.0.lock().map_err(|e| e.to_string())?;
    Ok(hit_index_at_time(&guard.hits, timestamp, ascending))
}

/// One page of hits, hydrated with line text and context re-read from the
/// cached files. Only the files this page touches are streamed, and nothing
/// stays in memory afterwards.
#[tauri::command]
pub async fn get_search_hits(
    search_state: tauri::State<'_, SearchState>,
    cache: tauri::State<'_, Arc<MemCache>>,
    offset: usize,
    limit: usize,
) -> Result<Vec<SearchHit>, String> {
    session::hits_page(&search_state, &cache, offset, limit)
}

/// One line of export text per stored hit: the whole line, or, with `extract`,
/// only the part the query isolates (the first capture group). `path` writes the
/// full result to that file the frontend picked; without it the (capped) text
/// comes back for the clipboard. The cap only guards the clipboard - a file gets
/// everything.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportRequest {
    pub query: String,
    pub is_regex: bool,
    pub case_sensitive: bool,
    /// Output only the matched part (first capture group) instead of the line
    pub extract: bool,
    /// Path to write to; `None` returns the text for the clipboard instead
    pub path: Option<String>,
    /// Clipboard line cap; ignored when writing a file
    pub max_lines: Option<usize>,
    /// Named groups the user toggled off in the legend: left out of `extract`,
    /// and hits that only those groups matched are left out of the output
    /// entirely, matching what the results table shows
    #[serde(default)]
    pub exclude_groups: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportResult {
    /// The joined text, for the clipboard path; `None` when a file was written
    pub text: Option<String>,
    /// The file that was written, if any
    pub saved_path: Option<String>,
    /// Lines actually in the output
    pub exported: usize,
    /// Lines the query produced before the cap
    pub total: usize,
    /// Whether the cap dropped some
    pub truncated: bool,
}

/// Joins one line of text per fetched hit, in the stored (current sort) order.
/// Hits the caller left unfetched (an empty slot) are already out of the export.
/// `extract` skips hits whose line carries nothing to isolate; `max_lines` caps
/// the count but `total` still reports the full tally so the UI can say how
/// many were left out.
fn build_export(
    lines: &[Option<String>],
    matcher: &Matcher,
    extract: bool,
    exclude_groups: &[String],
    max_lines: Option<usize>,
) -> (String, usize, usize, bool) {
    let mut out = String::new();
    let mut exported = 0usize;
    let mut total = 0usize;
    for line in lines.iter().flatten() {
        let value = if extract {
            match matcher.extract_excluding(line, exclude_groups) {
                Some(v) => v,
                None => continue,
            }
        } else {
            line.clone()
        };
        total += 1;
        if max_lines.is_some_and(|cap| exported >= cap) {
            continue;
        }
        if exported > 0 {
            out.push('\n');
        }
        out.push_str(&value);
        exported += 1;
    }
    let truncated = max_lines.is_some_and(|cap| total > cap);
    (out, exported, total, truncated)
}

#[tauri::command]
pub async fn export_matches(
    search_state: tauri::State<'_, SearchState>,
    cache: tauri::State<'_, Arc<MemCache>>,
    request: ExportRequest,
) -> Result<ExportResult, String> {
    let guard = search_state.0.lock().map_err(|e| e.to_string())?;
    let matcher = Matcher::new(&request.query, request.is_regex, request.case_sensitive)?;

    // A hit whose every matched group is switched off is dropped whole, the same
    // way the results table hides it. Hits from a query without named groups
    // carry an empty mask and always stay.
    let excluded = search::group_mask(&guard.group_names, &request.exclude_groups);
    let kept = |mask: u32| mask == 0 || mask & !excluded != 0;

    // Re-read every kept hit's line, streaming one file at a time; memory holds
    // only the lines being exported, which the output would contain anyway.
    // Slots left unfetched stay `None` and fall out of the export.
    let mut lines: Vec<Option<String>> = vec![None; guard.hits.len()];
    let wanted: Vec<(u32, u64, usize)> = guard
        .hits
        .iter()
        .enumerate()
        .filter(|(_, hit)| kept(hit.matched_groups))
        .map(|(slot, hit)| (hit.file, hit.line_number, slot))
        .collect();
    search::fetch_hit_lines(&guard.files, &wanted, 0, &cache, |slot, fetched| {
        lines[slot] = Some(fetched.line);
    })?;

    // A file gets every match; only the clipboard is capped
    let cap = if request.path.is_some() {
        None
    } else {
        request.max_lines
    };
    let (text, exported, total, truncated) = build_export(
        &lines,
        &matcher,
        request.extract,
        &request.exclude_groups,
        cap,
    );

    if let Some(path) = request.path {
        std::fs::write(&path, text).map_err(|e| format!("Failed to write {path}: {e}"))?;
        Ok(ExportResult {
            text: None,
            saved_path: Some(path),
            exported,
            total,
            truncated: false,
        })
    } else {
        Ok(ExportResult {
            text: Some(text),
            saved_path: None,
            exported,
            total,
            truncated,
        })
    }
}
