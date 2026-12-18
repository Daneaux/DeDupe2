//! Consolidate tab: fold duplicate `MM-DD` event folders of one tree.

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

use crate::filemover::{
    consolidate_named, default_event_purgatory, preview_consolidate_events, ConsolidationOutcome,
    ConsolidationPlan,
};
use crate::web::common::{sse_stream, to_string, Msg};
use crate::web::AppState;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/", get(consolidate_form))
        .route("/consolidate", get(consolidate_form))
        .route("/consolidate/preview", post(consolidate_preview))
        .route("/consolidate/run", post(consolidate_run))
}

#[derive(Template)]
#[template(path = "consolidate.html")]
struct ConsolidateFormTemplate {
    title: &'static str,
    page: &'static str,
}

#[derive(Template)]
#[template(path = "consolidate_preview.html")]
struct ConsolidatePreviewTemplate {
    options: crate::image_reader::ScanOptions,
    dir: String,
    purgatory: String,
    foldings: usize,
    purged_total: usize,
    entries: Vec<ConsolidateEntryView>,
}

#[derive(Template)]
#[template(path = "consolidate_done.html")]
struct ConsolidateDoneTemplate {
    folded: usize,
    moved: usize,
    destinations: Vec<String>,
    purged: usize,
    purgatory: String,
}

struct ConsolidateEntryView {
    date: String,
    suffix: String,
    sources: Vec<String>,
    kept_count: usize,
    pub purged: Vec<String>,
}

#[derive(serde::Deserialize)]
struct ConsolidateForm {
    #[serde(flatten)]
    options: crate::image_reader::ScanOptions,
    dir: String,
    purgatory: Option<String>,
    choices: Option<String>,
}

async fn consolidate_form() -> ConsolidateFormTemplate {
    ConsolidateFormTemplate {
        title: "DeDupe2",
        page: "consolidate",
    }
}

async fn consolidate_preview(
    State(state): State<AppState>,
    Form(form): Form<ConsolidateForm>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)> {
    let dir_str = form.dir.trim().to_string();
    if dir_str.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "provide a year folder".into()));
    }
    let dir = PathBuf::from(&dir_str);
    let purgatory = form
        .purgatory
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let (tx, rx) = mpsc::unbounded_channel::<Msg>();
    let progress_tx = tx.clone();
    let done_tx = tx.clone();

    tokio::task::spawn_blocking(move || {
        let hashing = state.hashing.for_scan(form.options);
        let progress = move |done: usize, total: usize| {
            let _ = progress_tx.send(Msg::Progress(done, total));
        };
        match preview_consolidate_events(&dir, purgatory.as_deref(), &hashing, &progress) {
            Ok(plan) => {
                let html = render_consolidate_preview(&plan, &dir_str, form.options);
                let _ = done_tx.send(Msg::Done(html));
            }
            Err(e) => {
                let _ = done_tx.send(Msg::Error(e.to_string()));
            }
        }
    });

    Ok(Sse::new(sse_stream(rx)).keep_alive(KeepAlive::default()))
}

async fn consolidate_run(
    State(state): State<AppState>,
    Form(form): Form<ConsolidateForm>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)> {
    let dir_str = form.dir.trim().to_string();
    if dir_str.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "provide a year folder".into()));
    }
    let dir = PathBuf::from(&dir_str);
    let purgatory = form
        .purgatory
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let choices = form
        .choices
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "Invalid folder choices. Preview again.".to_string(),
            )
        })?;
    let purgatory_resolved = match &purgatory {
        Some(p) => p.clone(),
        None => default_event_purgatory(&dir),
    };

    let (tx, rx) = mpsc::unbounded_channel::<Msg>();
    let progress_tx = tx.clone();
    let done_tx = tx.clone();
    let purgatory_render = purgatory_resolved.clone();

    tokio::task::spawn_blocking(move || {
        let hashing = state.hashing.for_scan(form.options);
        let progress = move |done: usize, total: usize| {
            let _ = progress_tx.send(Msg::Progress(done, total));
        };
        match consolidate_named(&dir, purgatory.as_deref(), &hashing, &progress, choices) {
            Ok(outcome) => {
                let html = render_consolidate_done(&outcome, &purgatory_render);
                let _ = done_tx.send(Msg::Done(html));
            }
            Err(e) => {
                let _ = done_tx.send(Msg::Error(e.to_string()));
            }
        }
    });

    Ok(Sse::new(sse_stream(rx)).keep_alive(KeepAlive::default()))
}

fn render_consolidate_preview(
    plan: &ConsolidationPlan,
    dir: &str,
    options: crate::image_reader::ScanOptions,
) -> String {
    let mut entries = Vec::new();
    let mut purged_total = 0usize;
    for e in &plan.entries {
        let purged: Vec<String> = e.purged.iter().map(|m| to_string(&m.source)).collect();
        purged_total += purged.len();
        entries.push(ConsolidateEntryView {
            date: e.keeper[..5].to_owned(),
            suffix: e.keeper[5..].trim().to_owned(),
            sources: std::iter::once(e.keeper.clone())
                .chain(e.folded.iter().cloned())
                .collect(),
            kept_count: e.kept_count,
            purged,
        });
    }

    let tpl = ConsolidatePreviewTemplate {
        options,
        dir: dir.to_string(),
        purgatory: to_string(&plan.purgatory),
        foldings: entries.len(),
        purged_total,
        entries,
    };
    tpl.render()
        .unwrap_or_else(|e| format!("render error: {e}"))
}

fn render_consolidate_done(outcome: &ConsolidationOutcome, purgatory: &Path) -> String {
    let tpl = ConsolidateDoneTemplate {
        folded: outcome.folded_groups,
        moved: outcome.moved_files,
        destinations: outcome.destinations.iter().map(|p| to_string(p)).collect(),
        purged: outcome.purged_files,
        purgatory: to_string(purgatory),
    };
    tpl.render()
        .unwrap_or_else(|e| format!("render error: {e}"))
}
