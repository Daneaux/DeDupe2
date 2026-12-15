//! Similar tab: perceptual-hash matching within one tree or between two,
//! and the per-row decisions / swaps that act on the matches.

use std::convert::Infallible;
use std::path::{Path, PathBuf};

use askama::Template;
use axum::extract::{Form, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::Router;
use tokio::sync::mpsc;
use tokio_stream::Stream;

use crate::filemover::similar_review::{Pair, Plan, Scan};
use crate::filemover::{apply_similar_decisions, swap_better_copies, SimilarDecision};
use crate::scanner::similar::{
    find_similar_between_staged, find_similar_staged, SimilarCompareOutcome, SimilarOutcome,
};
use crate::web::common::{
    require_dir, require_disjoint_trees, sse_stream, to_string, Msg, DEFAULT_FORMAT,
};
use crate::web::common::{resolved_path, trees_nested};
use crate::web::AppState;
use axum::{Extension, Json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/similar", get(similar_form))
        .route("/similar/run", post(similar_run))
        .route("/similar/decide", post(similar_decide))
        .route("/similar/swap", post(similar_swap))
        .route("/similar/review", post(review))
        .route("/similar/apply", post(apply))
        .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
        .layer(Extension(Scans::default()))
}

#[derive(Template)]
#[template(path = "similar.html")]
struct SimilarFormTemplate {
    title: &'static str,
    page: &'static str,
}

#[derive(serde::Deserialize)]
struct SimilarForm {
    #[serde(flatten)]
    options: crate::image_reader::ScanOptions,
    root: String,
    /// Optional second tree: when set, similar images are matched BETWEEN
    /// the two trees instead of within one.
    compare: Option<String>,
}

#[derive(Template)]
#[template(path = "similar_compare.html")]
struct SimilarCompareTemplate {
    a_root: String,
    b_root: String,
    cache_reused: usize,
    cache_computed: usize,
    scanned_a: usize,
    scanned_b: usize,
    lossy_a: usize,
    lossy_b: usize,
    match_count: usize,
    removable_count: usize,
    swap_count: usize,
    duplicate_count: usize,
    /// Full match rows for the client-side filter (JSON, rendered |safe).
    rows_json: String,
    /// Full exact-duplicate rows for the client-side filter.
    duplicates_json: String,
    scan_id: String,
}

#[derive(Template)]
#[template(path = "similar_result.html")]
struct SimilarResultTemplate {
    root: String,
    cache_reused: usize,
    cache_computed: usize,
    scanned: usize,
    lossy: usize,
    group_count: usize,
    candidate_count: usize,
    duplicate_count: usize,
    /// Full group rows for the client-side filter (JSON, rendered |safe).
    rows_json: String,
    /// Full exact-duplicate rows for the client-side filter.
    duplicates_json: String,
    scan_id: String,
}

#[derive(serde::Deserialize)]
struct DecideForm {
    /// One `a_path<TAB>b_path<TAB>action` line per selected row.
    decisions: String,
    a_root: String,
    b_root: String,
    purgatory: String,
    format: Option<String>,
}

#[derive(Template)]
#[template(path = "similar_decide_done.html")]
struct SimilarDecideTemplate {
    a_root: String,
    b_root: String,
    purgatory: String,
    planned: usize,
    kept_both: usize,
    purged_both: usize,
    bigger_taken: usize,
    failure_count: usize,
    failures: Vec<(String, String)>,
}

#[derive(serde::Deserialize)]
struct SwapForm {
    /// One `a_path<TAB>b_path` pair per line (A's worse copy, B's better copy).
    swaps: String,
    a_root: String,
    b_root: String,
    purgatory: String,
}

#[derive(Template)]
#[template(path = "similar_swap_done.html")]
struct SimilarSwapTemplate {
    a_root: String,
    b_root: String,
    purgatory: String,
    planned: usize,
    swapped: usize,
    purged: usize,
    failure_count: usize,
    failures: Vec<(String, String)>,
}

async fn similar_form() -> SimilarFormTemplate {
    SimilarFormTemplate {
        title: "DeDupe2",
        page: "similar",
    }
}

#[derive(Default, Clone)]
struct Scans(Arc<Mutex<VecDeque<(String, Arc<Scan>)>>>);
impl Scans {
    fn save(&self, scan: Scan) -> String {
        let id = crate::hashing::moves::new_run("similar");
        let mut scans = self.0.lock().unwrap();
        scans.push_front((id.clone(), Arc::new(scan)));
        scans.truncate(3);
        id
    }
}

#[derive(serde::Deserialize)]
struct Selection {
    scan_id: String,
    similar: Vec<usize>,
    exact: Vec<usize>,
    purgatory: PathBuf,
}

impl Selection {
    fn plan(self, scans: Scans, state: &AppState) -> Result<Plan, String> {
        let scan = scans
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|(id, _)| id == &self.scan_id)
            .map(|(_, s)| s.clone())
            .ok_or("Results expired. Run Find similar again.")?;
        if !self.purgatory.is_absolute()
            || self
                .purgatory
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err("Enter a full purgatory path without ..".into());
        }
        let purg = resolved_path(&self.purgatory);
        if trees_nested(&scan.home, &purg).is_some()
            || scan
                .source
                .as_ref()
                .is_some_and(|b| trees_nested(b, &purg).is_some())
        {
            return Err("Choose a purgatory folder outside the scanned trees.".into());
        }
        scan.plan(&state.hashing, &purg, &self.exact, &self.similar)
    }
}

async fn review(
    State(state): State<AppState>,
    Extension(scans): Extension<Scans>,
    Json(selection): Json<Selection>,
) -> Result<Json<Plan>, (StatusCode, String)> {
    tokio::task::spawn_blocking(move || selection.plan(scans, &state))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(Json)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))
}

#[derive(serde::Deserialize)]
struct Confirmation {
    selection: Selection,
    token: String,
}

async fn apply(
    State(state): State<AppState>,
    Extension(scans): Extension<Scans>,
    Extension(lock): Extension<super::VolumeLock>,
    Json(request): Json<Confirmation>,
) -> Result<axum::body::Body, (StatusCode, String)> {
    let guard = lock
        .try_lock_owned()
        .map_err(|_| (StatusCode::CONFLICT, "Another operation is running.".into()))?;
    let (tx, rx) = mpsc::unbounded_channel::<Result<String, Infallible>>();
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let mut done = 0;
        let mut last = std::time::Instant::now();
        let result = request.selection.plan(scans, &state).and_then(|plan| {
            if plan.token != request.token {
                return Err("The files or destinations changed. Review again.".into());
            }
            plan.apply(&state.hashing, |n| {
                done = n;
                if last.elapsed().as_millis() >= 150 {
                    let _ = tx.send(Ok(format!("{{\"done\":{n}}}\n")));
                    last = std::time::Instant::now();
                }
            })
        });
        let reply = serde_json::json!({"done":done,"finished":true,"error":result.err()});
        let _ = tx.send(Ok(format!("{reply}\n")));
    });
    Ok(axum::body::Body::from_stream(
        tokio_stream::wrappers::UnboundedReceiverStream::new(rx),
    ))
}

async fn similar_run(
    Extension(scans): Extension<Scans>,
    State(state): State<AppState>,
    Form(form): Form<SimilarForm>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)> {
    let root_str = form.root.trim().to_string();
    if root_str.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "provide a tree to scan".into()));
    }
    let root = resolved_path(Path::new(&root_str));

    let compare_root = form
        .compare
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    require_dir(Path::new(&root_str))?;
    if let Some(other) = compare_root.as_deref() {
        require_dir(Path::new(other))?;
        require_disjoint_trees(Path::new(&root_str), Path::new(other))?;
    }

    let (tx, rx) = mpsc::unbounded_channel::<Msg>();
    let progress_tx = tx.clone();
    let done_tx = tx.clone();

    tokio::task::spawn_blocking(move || {
        let hashing = state.hashing.for_scan(form.options);
        // Parallel workers can report out of order. Serialize updates and
        // always deliver stage boundaries, even for tiny or empty trees.
        let last = std::sync::Mutex::new(("", 0, std::time::Instant::now()));
        let progress = move |label: &'static str, done: usize, total: Option<usize>| {
            let mut prev = last.lock().unwrap();
            if prev.0 == label
                && (done < prev.1 || (total != Some(done) && prev.2.elapsed().as_millis() < 150))
            {
                return;
            }
            *prev = (label, done, std::time::Instant::now());
            let _ = progress_tx.send(Msg::Stage(label, done, total));
        };
        let before = hashing.stats();

        let html = match compare_root {
            Some(other) => {
                let other_root = resolved_path(Path::new(&other));
                let outcome =
                    match find_similar_between_staged(&root, &other_root, &hashing, &progress) {
                        Ok(outcome) => outcome,
                        Err(e) => {
                            let _ = done_tx.send(Msg::Error(e.to_string()));
                            return;
                        }
                    };
                let scan_id = scans.save(Scan {
                    home: root,
                    source: Some(other_root),
                    exact: outcome.exact_duplicates.clone(),
                    pairs: outcome
                        .matches
                        .iter()
                        .map(|m| Pair {
                            a: m.a.clone(),
                            b: m.b.clone(),
                            sizes: (m.a_bytes, m.b_bytes),
                            upgrade: m.b_is_better.then_some((m.b_bytes, m.b_pixels)),
                        })
                        .collect(),
                });
                let after = hashing.stats();
                render_similar_compare(
                    &outcome,
                    &root_str,
                    &other,
                    after.reused.saturating_sub(before.reused),
                    after.computed.saturating_sub(before.computed),
                    scan_id,
                )
            }
            None => {
                let outcome = match find_similar_staged(&root, &hashing, &progress) {
                    Ok(outcome) => outcome,
                    Err(e) => {
                        let _ = done_tx.send(Msg::Error(e.to_string()));
                        return;
                    }
                };
                let after = hashing.stats();
                let scan_id = scans.save(Scan {
                    home: root,
                    source: None,
                    exact: outcome.exact_duplicates.clone(),
                    pairs: outcome
                        .groups
                        .iter()
                        .flat_map(|g| {
                            g.candidates.iter().map(move |c| Pair {
                                a: g.keeper.clone(),
                                b: c.path.clone(),
                                sizes: (g.keeper_bytes, c.bytes),
                                upgrade: None,
                            })
                        })
                        .collect(),
                });
                render_similar(
                    scan_id,
                    &outcome,
                    &root_str,
                    after.reused.saturating_sub(before.reused),
                    after.computed.saturating_sub(before.computed),
                )
            }
        };
        let _ = done_tx.send(Msg::Done(html));
    });

    Ok(Sse::new(sse_stream(rx)).keep_alive(KeepAlive::default()))
}

fn render_similar_compare(
    outcome: &SimilarCompareOutcome,
    a_root: &str,
    b_root: &str,
    cache_reused: usize,
    cache_computed: usize,
    scan_id: String,
) -> String {
    let swap_count = outcome
        .matches
        .iter()
        .filter(|m| !m.removable && m.b_is_better)
        .count();
    let rows: Vec<serde_json::Value> = outcome
        .matches
        .iter()
        .map(|m| {
            serde_json::json!({
                "a": to_string(&m.a),
                "b": to_string(&m.b),
                "distance": m.distance,
                "verdict": if m.removable {
                    "Keep A · B → purgatory"
                } else {
                    "B → home · A → purgatory"
                },
                "removable": m.removable,
                "a_pixels": m.a_pixels,
                "b_pixels": m.b_pixels,
                "a_bytes": m.a_bytes,
                "b_bytes": m.b_bytes,
            })
        })
        .collect();
    let rows_json = serde_json::to_string(&rows)
        .unwrap_or_else(|_| "[]".into())
        .replace('<', "\\u003c");

    let tpl = SimilarCompareTemplate {
        a_root: a_root.to_string(),
        b_root: b_root.to_string(),
        cache_reused,
        cache_computed,
        scanned_a: outcome.scanned_a,
        scanned_b: outcome.scanned_b,
        lossy_a: outcome.lossy_a,
        lossy_b: outcome.lossy_b,
        match_count: outcome.matches.len(),
        removable_count: outcome.removable_b.len(),
        swap_count,
        duplicate_count: outcome.exact_duplicates.len(),
        rows_json,
        duplicates_json: serde_json::to_string(
            &outcome
                .exact_duplicates
                .iter()
                .map(|d| {
                    serde_json::json!({
                        "keeper": to_string(&d.keeper),
                        "path": to_string(&d.path),
                    })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".into())
        .replace('<', "\\u003c"),
        scan_id,
    };
    tpl.render()
        .unwrap_or_else(|e| format!("render error: {e}"))
}

fn render_similar(
    scan_id: String,
    outcome: &SimilarOutcome,
    root: &str,
    cache_reused: usize,
    cache_computed: usize,
) -> String {
    let rows: Vec<serde_json::Value> = outcome
        .groups
        .iter()
        .flat_map(|group| {
            group.candidates.iter().map(move |candidate| {
                serde_json::json!({
                    "keeper": to_string(&group.keeper),
                    "candidate": to_string(&candidate.path),
                    "distance": candidate.distance,
                    "keeper_pixels": group.keeper_pixels,
                    "candidate_pixels": candidate.pixels,
                    "keeper_bytes": group.keeper_bytes,
                    "candidate_bytes": candidate.bytes,
                })
            })
        })
        .collect();
    let rows_json = serde_json::to_string(&rows)
        .unwrap_or_else(|_| "[]".into())
        .replace('<', "\\u003c");

    let tpl = SimilarResultTemplate {
        root: root.to_string(),
        cache_reused,
        cache_computed,
        scanned: outcome.scanned,
        lossy: outcome.lossy,
        group_count: outcome.groups.len(),
        candidate_count: outcome.candidates,
        duplicate_count: outcome.exact_duplicates.len(),
        rows_json,
        duplicates_json: serde_json::to_string(
            &outcome
                .exact_duplicates
                .iter()
                .map(|d| {
                    serde_json::json!({
                        "keeper": to_string(&d.keeper),
                        "path": to_string(&d.path),
                    })
                })
                .collect::<Vec<_>>(),
        )
        .unwrap_or_else(|_| "[]".into())
        .replace('<', "\\u003c"),
        scan_id,
    };
    tpl.render()
        .unwrap_or_else(|e| format!("render error: {e}"))
}

/// Execute the per-row decisions from the similar table.
async fn similar_decide(
    State(state): State<AppState>,
    Form(form): Form<DecideForm>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)> {
    let mut decisions: Vec<(PathBuf, PathBuf, SimilarDecision)> = Vec::new();
    for line in form.decisions.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let a = parts.next().unwrap_or("").trim();
        let b = parts.next().unwrap_or("").trim();
        let action = parts.next().unwrap_or("").trim();
        let decision = match action {
            "keep_both" => SimilarDecision::KeepBoth,
            "purgatory_both" => SimilarDecision::PurgatoryBoth,
            "take_bigger" => SimilarDecision::TakeBigger,
            _ => continue,
        };
        if !a.is_empty() && !b.is_empty() {
            decisions.push((PathBuf::from(a), PathBuf::from(b), decision));
        }
    }
    if decisions.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "no decisions to apply".into()));
    }
    let a_root = PathBuf::from(form.a_root.trim());
    let b_root = PathBuf::from(form.b_root.trim());
    require_dir(&a_root)?;
    require_dir(&b_root)?;
    require_disjoint_trees(&a_root, &b_root)?;
    let purgatory = form.purgatory.trim().to_string();
    if purgatory.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "provide a purgatory folder".into()));
    }
    let format = form
        .format
        .map(|f| f.trim().to_string())
        .filter(|f| !f.is_empty())
        .unwrap_or_else(|| DEFAULT_FORMAT.to_string());

    let (tx, rx) = mpsc::unbounded_channel::<Msg>();
    let progress_tx = tx.clone();
    let done_tx = tx.clone();

    tokio::task::spawn_blocking(move || {
        let progress = move |done: usize, total: usize| {
            let _ = progress_tx.send(Msg::Progress(done, total));
        };
        progress(0, decisions.len());
        let outcome = apply_similar_decisions(
            &decisions,
            &a_root,
            &b_root,
            Path::new(&purgatory),
            &format,
            &state.hashing,
            &progress,
        );
        let tpl = SimilarDecideTemplate {
            a_root: to_string(&a_root),
            b_root: to_string(&b_root),
            purgatory,
            planned: outcome.planned,
            kept_both: outcome.kept_both,
            purged_both: outcome.purged_both,
            bigger_taken: outcome.bigger_taken,
            failure_count: outcome.failures.len(),
            failures: outcome
                .failures
                .iter()
                .map(|(path, reason)| (to_string(path), reason.clone()))
                .collect(),
        };
        let html = tpl
            .render()
            .unwrap_or_else(|e| format!("render error: {e}"));
        let _ = done_tx.send(Msg::Done(html));
    });

    Ok(Sse::new(sse_stream(rx)).keep_alive(KeepAlive::default()))
}

async fn similar_swap(
    State(state): State<AppState>,
    Form(form): Form<SwapForm>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)> {
    let mut swaps: Vec<(PathBuf, PathBuf)> = Vec::new();
    for line in form.swaps.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let a = parts.next().unwrap_or("").trim();
        let b = parts.next().unwrap_or("").trim();
        if !a.is_empty() && !b.is_empty() {
            swaps.push((PathBuf::from(a), PathBuf::from(b)));
        }
    }
    if swaps.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "no swap pairs to run".into()));
    }
    let a_root = PathBuf::from(form.a_root.trim());
    let b_root = PathBuf::from(form.b_root.trim());
    require_dir(&a_root)?;
    require_dir(&b_root)?;
    require_disjoint_trees(&a_root, &b_root)?;
    let purgatory = form.purgatory.trim().to_string();
    if purgatory.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "provide a purgatory folder".into()));
    }

    let (tx, rx) = mpsc::unbounded_channel::<Msg>();
    let progress_tx = tx.clone();
    let done_tx = tx.clone();

    tokio::task::spawn_blocking(move || {
        let progress = move |done: usize, total: usize| {
            let _ = progress_tx.send(Msg::Progress(done, total));
        };
        progress(0, swaps.len() * 2);
        let outcome = swap_better_copies(
            &swaps,
            &a_root,
            &b_root,
            Path::new(&purgatory),
            &state.hashing,
            &progress,
        );
        let tpl = SimilarSwapTemplate {
            a_root: to_string(&a_root),
            b_root: to_string(&b_root),
            purgatory,
            planned: outcome.planned,
            swapped: outcome.swapped,
            purged: outcome.purged,
            failure_count: outcome.failures.len(),
            failures: outcome
                .failures
                .iter()
                .map(|(path, reason)| (to_string(path), reason.clone()))
                .collect(),
        };
        let html = tpl
            .render()
            .unwrap_or_else(|e| format!("render error: {e}"));
        let _ = done_tx.send(Msg::Done(html));
    });

    Ok(Sse::new(sse_stream(rx)).keep_alive(KeepAlive::default()))
}
