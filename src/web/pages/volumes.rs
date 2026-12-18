use super::{RestoreGate, VolumeLock as Lock};
use crate::hashing::store::MediaFailure;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::{
    hashing::{identity::VolumeId, store::VolumeSummary},
    web::AppState,
};
use askama::Template;
use axum::{
    extract::{Form, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Extension, Json, Router,
};

type Error = (StatusCode, String);

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/volumes", get(page))
        .route("/volumes/clear", post(clear))
        .route("/volumes/diagnose", post(diagnose))
        .route("/volumes/refresh", post(refresh))
        .route("/volumes/backup", post(backup))
}

#[derive(Template)]
#[template(path = "volumes.html")]
struct Volumes {
    title: &'static str,
    page: &'static str,
    rows: Vec<Row>,
    online: usize,
    cache_path: String,
    cache_file: String,
}

struct Row {
    id: String,
    name: String,
    path: String,
    online: bool,
    seen: String,
    cache: VolumeSummary,
    failure_count: usize,
    failures: BTreeMap<String, Vec<MediaFailure>>,
    share_path: Option<String>,
}

fn inventory(state: &AppState) -> Result<Volumes, String> {
    let hashing = &state.hashing;
    let mounts = hashing.identity().mounted_roots();
    for (id, path) in &mounts {
        hashing
            .store()
            .record_volume(id, path)
            .map_err(|e| e.to_string())?;
    }
    let mut rows = Vec::new();
    let mut issues = hashing
        .store()
        .media_failures(None)
        .map_err(|e| e.to_string())?;
    for (id, cache) in hashing
        .store()
        .volume_summaries()
        .map_err(|e| e.to_string())?
    {
        let key = id.as_str();
        let path = cache
            .mount
            .as_deref()
            .or_else(|| key.strip_prefix("mount:"))
            .unwrap_or("");
        let name = if path == "/" {
            "Startup volume"
        } else {
            Path::new(path)
                .file_name()
                .and_then(|s| s.to_str())
                .or_else(|| {
                    key.contains("://")
                        .then(|| key.rsplit('/').next())
                        .flatten()
                })
                .unwrap_or("Unknown volume")
        };
        let seen = cache
            .seen
            .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
            .map(|dt| {
                dt.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M %Z")
                    .to_string()
            })
            .unwrap_or_else(|| "Unknown".into());
        let share_path = mounts
            .get(&id)
            .filter(|_| key.starts_with("share:"))
            .map(|root| crate::hashing::share::share_db_path(root))
            .filter(|path| path.is_file())
            .map(|path| path.display().to_string());
        let entries = issues.remove(&id).unwrap_or_default();
        let failure_count = entries.len();
        let mut failures: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for mut issue in entries {
            issue.path = Path::new(path).join(&issue.path).display().to_string();
            failures
                .entry(issue.extension.clone())
                .or_default()
                .push(issue);
        }
        rows.push(Row {
            failure_count,
            failures,
            share_path,
            id: key.to_owned(),
            name: name.to_owned(),
            path: path.to_owned(),
            online: mounts.contains_key(&id),
            seen,
            cache,
        });
    }
    rows.sort_by_key(|r| (!r.online, r.name.to_lowercase()));
    let database = state.hashing.store().path();
    let cache_path = database
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "In memory only".into());
    let cache_file = database
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "In memory only".into());
    Ok(Volumes {
        cache_path,
        cache_file,
        title: "DeDupe2",
        page: "volumes",
        online: mounts.len(),
        rows,
    })
}

async fn page(State(state): State<AppState>) -> Result<Volumes, Error> {
    tokio::task::spawn_blocking(move || inventory(&state))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))
}

#[derive(serde::Deserialize)]
struct Clear {
    signature: String,
    confirm: bool,
}

fn exclusive(lock: Lock) -> Result<tokio::sync::OwnedMutexGuard<()>, Error> {
    lock.try_lock_owned().map_err(|_| {
        (
            StatusCode::CONFLICT,
            "Another volume operation is running.".into(),
        )
    })
}

async fn clear(
    State(state): State<AppState>,
    Extension(lock): Extension<Lock>,
    Form(form): Form<Clear>,
) -> Result<Json<usize>, Error> {
    if !form.confirm || form.signature.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Confirm a volume first.".into()));
    }
    let guard = exclusive(lock)?;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        state
            .hashing
            .store()
            .clear_volume(&VolumeId::new(form.signature))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map(Json)
    .map_err(|e| (StatusCode::CONFLICT, e.to_string()))
}

use crate::hashing::volumes::Mode;

#[derive(serde::Deserialize)]
struct Scan {
    #[serde(flatten)]
    options: crate::image_reader::ScanOptions,
    signature: String,
    folder: PathBuf,
    mode: Mode,
}

async fn refresh(
    State(state): State<AppState>,
    Extension(lock): Extension<Lock>,
    Form(form): Form<Scan>,
) -> Result<axum::response::Response, Error> {
    let guard = exclusive(lock)?;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<String, std::convert::Infallible>>(16);
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let send = |data: serde_json::Value| {
            let _ = tx.blocking_send(Ok(format!("{data}\n")));
        };
        let result = state.hashing.for_scan(form.options).refresh_volume(
            &VolumeId::new(form.signature),
            &form.folder,
            form.mode,
            |phase, done, total, checked, path| {
                send(serde_json::json!({"phase":phase, "checked":checked, "done": done, "total": total, "path": path.display().to_string()}));
            },
        );
        match result {
            Ok(summary) => send(serde_json::json!({"result":summary})),
            Err(e) => send(serde_json::json!({"error":e})),
        }
    });
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
        axum::body::Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)),
    )
        .into_response())
}

#[derive(serde::Deserialize)]
struct Backup {
    folder: PathBuf,
}

#[derive(serde::Deserialize)]
pub(super) struct Restore {
    path: PathBuf,
    confirm: bool,
}

async fn backup(
    State(state): State<AppState>,
    Extension(lock): Extension<Lock>,
    Form(form): Form<Backup>,
) -> Result<Json<PathBuf>, Error> {
    let guard = exclusive(lock)?;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        state.hashing.store().archive(&form.folder)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map(Json)
    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
}

pub(super) async fn restore(
    State(state): State<AppState>,
    Extension(lock): Extension<Lock>,
    Extension(gate): Extension<RestoreGate>,
    Form(form): Form<Restore>,
) -> Result<Json<PathBuf>, Error> {
    if !form.confirm {
        return Err((
            StatusCode::BAD_REQUEST,
            "Confirm the database restore first.".into(),
        ));
    }
    let guard = exclusive(lock)?;
    let write = gate.try_write_owned().map_err(|_| {
        (
            StatusCode::CONFLICT,
            "Wait for current operations to finish before restoring.".into(),
        )
    })?;
    tokio::task::spawn_blocking(move || {
        let _guards = (guard, write);
        state.hashing.store().restore_archive(&form.path)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map(Json)
    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
}

#[derive(serde::Deserialize)]
struct Diagnose {
    signature: String,
    extension: String,
    #[serde(flatten)]
    options: crate::image_reader::ScanOptions,
}

// The client supplies a volume and format only. Resolve each live cache
// entry against the current mount before opening it for header inspection.
async fn diagnose(
    State(state): State<AppState>,
    Form(form): Form<Diagnose>,
) -> Result<Json<BTreeMap<i64, String>>, Error> {
    tokio::task::spawn_blocking(move || {
        let id = VolumeId::new(form.signature);
        let hashing = &state.hashing;
        let root = hashing.identity().mounted_roots().remove(&id).ok_or((
            StatusCode::CONFLICT,
            "Volume offline. Check mounts.".to_string(),
        ))?;
        let entries = hashing
            .store()
            .media_failures(Some(&id))
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
            .remove(&id)
            .unwrap_or_default();
        let mut reasons = BTreeMap::new();
        for issue in entries
            .into_iter()
            .filter(|f| f.extension == form.extension)
        {
            let reason = if form.options.excludes_tree(Path::new(&issue.path)) {
                "Skipped by scan exclusions".into()
            } else {
                match hashing.failure_path(&id, &root, &issue) {
                    Ok(path) => crate::hashing::diagnostics::explain(&path, &issue),
                    Err(e) => e,
                }
            };
            reasons.insert(issue.id, reason);
        }
        Ok(Json(reasons))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}
