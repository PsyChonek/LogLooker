//! A stored search result and the operations on it. The UI's Tauri commands and
//! the agent tools both run through these functions, each against its own
//! `SearchState` slot, so a search the agent runs never replaces the result the
//! user is looking at. Nothing here emits events: the callers decide who hears
//! about a search.

use crate::cache;
use crate::chart::{self, ChartData, ChartRequest, CustomCapture};
use crate::config::ServiceConfig;
use crate::fields::{FieldColumns, FieldMeta};
use crate::memcache::MemCache;
use crate::search::{
    self, CompactHit, ContextWindow, Matcher, ScanFile, SearchHit, SearchProgress, SearchRequest,
    SearchSpec,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// A search's full result in compact form: no line text is held - pages,
/// exports and custom charts re-read it from the cached files on demand.
pub struct StoredSearch {
    /// The files the hits point into, indexed by `CompactHit::file`
    pub files: Vec<ScanFile>,
    pub hits: Vec<CompactHit>,
    /// Extracted values, indexed by `CompactHit::row`
    pub columns: FieldColumns,
    /// The columns of this result, in column order
    pub field_meta: Vec<FieldMeta>,
    pub group_names: Vec<String>,
    /// Context width of the search request, applied when pages are hydrated
    pub context_lines: usize,
    /// What the UI (and the chart windows) were last told about this result.
    /// Narrowing rewrites its hit count and hands it back, so every reader ends
    /// up on the same numbers without the scan being re-described.
    pub meta: SearchMeta,
    /// Hit sets the narrowing steps replaced, oldest first. Undoing a step pops
    /// one back; the files and columns are never touched, so only the hit
    /// vector has to be kept.
    pub narrowed_from: Vec<Vec<CompactHit>>,
}

impl Default for StoredSearch {
    fn default() -> Self {
        StoredSearch {
            files: Vec::new(),
            hits: Vec::new(),
            columns: FieldColumns::new(&[]),
            field_meta: Vec::new(),
            group_names: Vec::new(),
            context_lines: 0,
            meta: SearchMeta::default(),
            narrowed_from: Vec::new(),
        }
    }
}

/// Holds one search so its reader can lazy-load pages instead of receiving
/// everything at once. The UI has one, the agent has its own.
pub struct SearchState(pub Mutex<StoredSearch>);

impl SearchState {
    pub fn new() -> Self {
        SearchState(Mutex::new(StoredSearch::default()))
    }
}

impl Default for SearchState {
    fn default() -> Self {
        Self::new()
    }
}

/// Set by a cancel request, read by the running scan between files and every
/// few thousand lines. `run_search` rearms it at the start of each search.
pub struct SearchCancel(pub Arc<AtomicBool>);

impl SearchCancel {
    pub fn new() -> Self {
        SearchCancel(Arc::new(AtomicBool::new(false)))
    }
}

impl Default for SearchCancel {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchMeta {
    pub total_hits: usize,
    pub files_scanned: usize,
    pub lines_scanned: u64,
    pub duration_ms: u64,
    /// Named capture groups of the query, in pattern order
    pub group_names: Vec<String>,
    /// The columns this result carries, in the order hits report them. Which
    /// fields exist depends on the packs in play, so the UI takes its result
    /// columns from here rather than assuming any.
    pub fields: Vec<FieldMeta>,
    /// The configured hit cap cut the result short
    pub truncated: bool,
}

/// The result's columns as the UI should show them: a field none of the hits
/// carried a value for would be a column of blanks, so it is left out and the
/// table never renders it. Which fields a search fills in depends on the packs
/// and the services it touched, so this is per result rather than per pack.
pub fn visible_fields(
    hits: &[CompactHit],
    columns: &FieldColumns,
    metas: &[FieldMeta],
) -> Vec<FieldMeta> {
    let populated = columns.populated(hits.iter().map(|hit| hit.row));
    metas
        .iter()
        .enumerate()
        .filter(|(column, _)| populated.get(*column) == Some(&true))
        .map(|(_, meta)| meta.clone())
        .collect()
}

/// The hit cap a search runs with: the configured one (0 means unlimited),
/// lowered to `preview_limit` for a preview that stops at the first few hits.
pub fn effective_max_hits(configured: usize, preview_limit: Option<usize>) -> usize {
    let max_hits = match configured {
        0 => usize::MAX,
        hits => hits,
    };
    match preview_limit {
        Some(limit) if limit > 0 => max_hits.min(limit),
        _ => max_hits,
    }
}

/// Runs a search and stores its result in `slot`, replacing whatever the slot
/// held. `on_progress` is called from the scan's worker threads.
#[allow(clippy::too_many_arguments)]
pub async fn run_search(
    slot: &SearchState,
    request: SearchRequest,
    services: Vec<ServiceConfig>,
    spec: SearchSpec,
    cache: Arc<MemCache>,
    cancel: Arc<AtomicBool>,
    max_hits: usize,
    on_progress: impl Fn(SearchProgress) + Send + Sync + 'static,
) -> Result<SearchMeta, String> {
    cancel.store(false, Ordering::Relaxed);
    let context_lines = request.context_lines;

    // An invalid regex must fail before the stored result is given up below -
    // a typo in the query would otherwise cost the result it is refining.
    Matcher::new(&request.query, request.is_regex, request.case_sensitive)?;

    // Free the previous result before scanning, not when storing the new one:
    // dropping millions of hit strings takes seconds (it froze the UI at
    // "Sorting..."), and keeping the old hits until then doubles peak memory.
    // The UI blocks paging/sorting while a search runs, so nothing reads it.
    let old = {
        let mut guard = slot.0.lock().map_err(|e| e.to_string())?;
        std::mem::take(&mut *guard)
    };
    tokio::task::spawn_blocking(move || drop(old));

    let result = tokio::task::spawn_blocking(move || {
        search::run(
            &request,
            &services,
            &spec,
            &cache,
            &cancel,
            max_hits,
            on_progress,
        )
    })
    .await
    .map_err(|e| format!("Search task failed: {e}"))??;

    let meta = SearchMeta {
        total_hits: result.hits.len(),
        files_scanned: result.files_scanned,
        lines_scanned: result.lines_scanned,
        duration_ms: result.duration_ms,
        group_names: result.group_names.clone(),
        fields: visible_fields(&result.hits, &result.columns, &result.field_meta),
        truncated: result.truncated,
    };

    let mut guard = slot.0.lock().map_err(|e| e.to_string())?;
    *guard = StoredSearch {
        files: result.files,
        hits: result.hits,
        columns: result.columns,
        field_meta: result.field_meta,
        group_names: result.group_names,
        context_lines,
        meta: meta.clone(),
        narrowed_from: Vec::new(),
    };
    Ok(meta)
}

/// Turns stored hits back into full ones: the index supplies everything but
/// the text, which is re-read from the cached files. Only the files these hits
/// touch are streamed, and nothing stays in memory afterwards.
pub fn hydrate(
    stored: &StoredSearch,
    hits: &[CompactHit],
    context: ContextWindow,
    cache: &MemCache,
) -> Result<Vec<SearchHit>, String> {
    let mut out: Vec<SearchHit> = hits
        .iter()
        .map(|hit| {
            let file = &stored.files[hit.file as usize];
            SearchHit {
                service_id: file.service_id.clone(),
                file: file.name.clone(),
                line_number: hit.line_number,
                timestamp: hit.timestamp,
                line: String::new(),
                context_before: Vec::new(),
                context_after: Vec::new(),
                fields: stored
                    .field_meta
                    .iter()
                    .enumerate()
                    .filter_map(|(column, meta)| {
                        let value = stored.columns.display(column, hit.row)?;
                        Some((meta.key.clone(), value))
                    })
                    .collect(),
                matched_groups: search::mask_to_groups(&stored.group_names, hit.matched_groups),
            }
        })
        .collect();

    let wanted: Vec<(u32, u64, usize)> = hits
        .iter()
        .enumerate()
        .map(|(slot, hit)| (hit.file, hit.line_number, slot))
        .collect();
    search::fetch_hit_lines_cancellable(
        &stored.files,
        &wanted,
        context,
        cache,
        &AtomicBool::new(false),
        |slot, fetched| {
            out[slot].line = fetched.line;
            out[slot].context_before = fetched.context_before;
            out[slot].context_after = fetched.context_after;
        },
    )?;
    Ok(out)
}

/// One page of the stored hits, with the context width the search asked for.
pub fn hits_page(
    slot: &SearchState,
    cache: &MemCache,
    offset: usize,
    limit: usize,
) -> Result<Vec<SearchHit>, String> {
    let guard = slot.0.lock().map_err(|e| e.to_string())?;
    let end = offset.saturating_add(limit).min(guard.hits.len());
    let start = offset.min(end);
    let context = ContextWindow {
        before: guard.context_lines,
        after: guard.context_lines,
    };
    hydrate(&guard, &guard.hits[start..end], context, cache)
}

/// One stored hit with a context window of its own choosing, independent of the
/// width the search was run with.
pub fn hit_with_context(
    slot: &SearchState,
    cache: &MemCache,
    index: usize,
    context: ContextWindow,
) -> Result<SearchHit, String> {
    let guard = slot.0.lock().map_err(|e| e.to_string())?;
    let total = guard.hits.len();
    if index >= total {
        return Err(format!(
            "No hit {index}: the stored result has {total} hits"
        ));
    }
    hydrate(&guard, &guard.hits[index..=index], context, cache)?
        .pop()
        .ok_or_else(|| format!("Hit {index} could not be read back"))
}

/// How a chart labels the service groups. The UI shows names; ids are
/// unambiguous across environments, which is what the agent needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceLabels {
    Name,
    Id,
}

/// Aggregates the stored result's full hit list, not just the pages a reader
/// has loaded.
pub fn aggregate(
    slot: &SearchState,
    services: &[ServiceConfig],
    cache: &MemCache,
    request: &ChartRequest,
    labels: ServiceLabels,
) -> Result<ChartData, String> {
    let service_names: HashMap<String, String> = services
        .iter()
        .map(|s| {
            let label = match labels {
                ServiceLabels::Name => s.name.clone(),
                ServiceLabels::Id => s.id.clone(),
            };
            (s.id.clone(), label)
        })
        .collect();
    let stored = slot.0.lock().map_err(|e| e.to_string())?;

    // A custom key/value comes from the hit lines, which the compact hits no
    // longer carry - re-read them, one file stream at a time, keeping only the
    // small (key, value) pair per hit
    let custom: Option<Vec<Option<CustomCapture>>> = if chart::needs_lines(request) {
        let regex = chart::compile_custom(request)?.ok_or("Custom grouping needs a regex")?;
        let mut captures: Vec<Option<CustomCapture>> = vec![None; stored.hits.len()];
        let wanted: Vec<(u32, u64, usize)> = stored
            .hits
            .iter()
            .enumerate()
            .map(|(slot, hit)| (hit.file, hit.line_number, slot))
            .collect();
        search::fetch_hit_lines(&stored.files, &wanted, 0, cache, |slot, fetched| {
            captures[slot] =
                Some(chart::custom_capture(&regex, &fetched.line).unwrap_or((None, None)));
        })?;
        Some(captures)
    } else {
        None
    };

    let mut data = chart::aggregate(
        &stored.hits,
        &stored.files,
        &stored.columns,
        &stored.field_meta,
        custom.as_deref(),
        request,
        &service_names,
        &stored.group_names,
    )?;
    data.log_offset_minutes = common_log_offset(&stored, services);
    Ok(data)
}

/// The one offset the charted buckets can be labelled with. Hits from services on
/// different log clocks share a bucket by their naive time, so no single offset
/// describes the axis and the chart must stay in log time.
fn common_log_offset(stored: &StoredSearch, services: &[ServiceConfig]) -> Option<i32> {
    let mut used = vec![false; stored.files.len()];
    for hit in &stored.hits {
        used[hit.file as usize] = true;
    }
    let charted: HashSet<&str> = stored
        .files
        .iter()
        .zip(&used)
        .filter(|(_, used)| **used)
        .map(|(file, _)| file.service_id.as_str())
        .collect();
    let mut offsets = charted.into_iter().map(|id| {
        services
            .iter()
            .find(|service| service.id == id)
            .and_then(cache::service_offset_minutes)
    });
    // A service whose offset is unknown makes the whole axis unlabellable, and so
    // reads as a disagreement - which `None == Some(_)` already says.
    let first = offsets.next()?;
    if offsets.all(|offset| offset == first) {
        first
    } else {
        None
    }
}
