use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::{
    filemover::backups,
    web::{common::parse_paths, AppState},
};
use askama::Template;
use axum::{
    extract::{Form, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Extension, Json, Router,
};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/backups",
            get(|| async {
                Backups {
                    title: "DeDupe2",
                    page: "backups",
                }
            }),
        )
        .route("/backups/preview", post(preview))
        .route("/backups/run", post(run))
        .route("/backups/status", get(status))
        .route("/backups/folder/review", post(review_folder))
        .route("/backups/folder/remove", post(remove_folder))
        .layer(Extension(Job::default()))
}

#[derive(Template)]
#[template(path = "backups.html")]
struct Backups {
    title: &'static str,
    page: &'static str,
}

#[derive(serde::Deserialize)]
struct Folders {
    #[serde(flatten)]
    options: crate::image_reader::ScanOptions,
    authority: String,
    sources: String,
    token: Option<String>,
    background: Option<bool>,
    stream: Option<bool>,
    verify_hash: Option<bool>,
    layout: Option<String>,
}

impl Folders {
    fn layout(&self) -> Result<backups::Layout, String> {
        serde_json::from_str(self.layout.as_deref().unwrap_or("{}"))
            .map_err(|_| "Invalid folder selection.".to_owned())
    }

    fn paths(&self) -> (&Path, Vec<PathBuf>) {
        (Path::new(self.authority.trim()), parse_paths(&self.sources))
    }
}

type Response<T> = Result<Json<T>, (StatusCode, String)>;

async fn preview(
    State(state): State<AppState>,
    Form(form): Form<Folders>,
) -> Result<axum::response::Response, (StatusCode, String)> {
    let layout = form.layout().map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    if !form.stream.unwrap_or(false) {
        return tokio::task::spawn_blocking(move || {
            let (authority, sources) = form.paths();
            let plan =
                backups::plan_moves(authority, &sources, &layout, form.options, &mut |_| {})?;
            plan.record_volumes(&state.hashing, authority);
            Ok::<_, String>(plan)
        })
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(|plan| Json(plan).into_response())
        .map_err(|e| (StatusCode::BAD_REQUEST, e));
    }

    // Stream newline-delimited progress records followed by the original
    // plan. Each response owns its channel, so tabs never share scan state.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::convert::Infallible>>(16);
    tokio::task::spawn_blocking(move || {
        let send = |mut data: Vec<u8>| {
            data.push(b'\n');
            let _ = tx.blocking_send(Ok(data));
        };
        let (authority, sources) = form.paths();
        let result = backups::plan_moves(
            authority,
            &sources,
            &layout,
            form.options,
            &mut |progress| {
                send(serde_json::to_vec(&progress).unwrap());
            },
        )
        .and_then(|plan| {
            plan.record_volumes(&state.hashing, authority);
            serde_json::to_vec(&plan).map_err(|e| e.to_string())
        });
        send(result.unwrap_or_else(|error| {
            serde_json::to_vec(&serde_json::json!({"error":error})).unwrap()
        }));
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    Ok((
        [(axum::http::header::CONTENT_TYPE, "application/x-ndjson")],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

// Only one backup batch may change the trees at a time. Keep the latest
// result available even if the browser disconnects during a long transfer.
type Job = Arc<Mutex<Batch>>;

#[derive(Default, serde::Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum Batch {
    #[default]
    Idle,
    Running {
        progress: backups::Progress,
        #[serde(skip)]
        started: Instant,
    },
    Finished {
        outcome: backups::Outcome,
    },
    Error {
        message: String,
    },
}

async fn status(Extension(job): Extension<Job>) -> Json<serde_json::Value> {
    let batch = job.lock().unwrap();
    let mut data = serde_json::json!(&*batch);
    if let Batch::Running { started: start, .. } = &*batch {
        data["elapsed"] = start.elapsed().as_secs().into();
    }
    Json(data)
}

use super::VolumeLock as WriteLock;

fn exclusive(lock: WriteLock) -> Result<tokio::sync::OwnedMutexGuard<()>, (StatusCode, String)> {
    lock.try_lock_owned().map_err(|_| {
        (
            StatusCode::CONFLICT,
            "Another backup or volume operation is in progress.".into(),
        )
    })
}

#[derive(serde::Deserialize)]
struct FolderRequest {
    #[serde(flatten)]
    options: crate::image_reader::ScanOptions,
    authority: PathBuf,
    sources: String,
    folder: PathBuf,
    token: String,
    layout: String,
    confirmation: Option<String>,
    permanent: Option<bool>,
}

impl FolderRequest {
    fn review(&self, state: &AppState) -> Result<backups::Removal, String> {
        let sources = parse_paths(&self.sources);
        let mut protected = vec![std::env::current_dir().map_err(|e| e.to_string())?];
        if let Some(home) = std::env::var_os("HOME") {
            protected.push(home.into());
        }
        if let Some(path) = state.cache_path.lock().unwrap().clone() {
            protected.push(path);
        }
        if let Some(path) = &state.settings_path {
            protected.push(path.clone());
        }
        for path in &mut protected {
            *path = crate::web::common::resolved_path(path);
        }
        backups::review_filtered(
            &self.authority,
            &sources,
            &self.folder,
            &protected,
            self.options,
        )
    }
}

async fn review_folder(
    State(state): State<AppState>,
    Form(form): Form<FolderRequest>,
) -> Response<backups::Removal> {
    tokio::task::spawn_blocking(move || {
        let layout = serde_json::from_str(&form.layout).map_err(|_| "Invalid folder layout.")?;
        let plan = backups::plan_moves(
            &form.authority,
            &parse_paths(&form.sources),
            &layout,
            form.options,
            &mut |_| {},
        )?;
        if !plan.contains_folder(&form.folder, &form.token) {
            return Err("The comparison changed. Preview again before deleting.".into());
        }
        form.review(&state)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map(Json)
    .map_err(|e| (StatusCode::CONFLICT, e))
}

async fn remove_folder(
    State(state): State<AppState>,
    Extension(lock): Extension<WriteLock>,
    Form(form): Form<FolderRequest>,
) -> Response<()> {
    let guard = exclusive(lock)?;
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let confirmation = form
            .confirmation
            .as_deref()
            .ok_or("Review the folder before deleting.")?;
        form.review(&state)?.apply(
            confirmation,
            form.permanent.unwrap_or(false),
            &state.hashing,
        )
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map(Json)
    .map_err(|e| (StatusCode::CONFLICT, e))
}

async fn run(
    Extension(lock): Extension<WriteLock>,
    State(state): State<AppState>,
    Extension(job): Extension<Job>,
    Form(form): Form<Folders>,
) -> Result<axum::response::Response, (StatusCode, String)> {
    let layout = form.layout().map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let token = form
        .token
        .clone()
        .ok_or((StatusCode::BAD_REQUEST, "Preview the moves first.".into()))?;
    let guard = exclusive(lock)?;
    let background = form.background.unwrap_or(false);
    let started = Instant::now();
    {
        let mut batch = job.lock().unwrap();
        if matches!(*batch, Batch::Running { .. }) {
            return Err((
                StatusCode::CONFLICT,
                "A backup move is already running.".into(),
            ));
        }
        *batch = Batch::Running {
            progress: backups::Progress::Rechecking { checked: 0 },
            started,
        };
    }
    let task = tokio::spawn(async move {
        let updates = job.clone();
        let result = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let (authority, sources) = form.paths();
            backups::run(
                authority,
                &sources,
                &layout,
                &token,
                &state.hashing.for_scan(form.options),
                form.verify_hash.unwrap_or(true),
                |progress| {
                    *updates.lock().unwrap() = Batch::Running { progress, started };
                },
            )
        })
        .await
        .unwrap_or_else(|e| Err(format!("Backup worker stopped: {e}")));
        *job.lock().unwrap() = match &result {
            Ok(outcome) => Batch::Finished {
                outcome: outcome.clone(),
            },
            Err(message) => Batch::Error {
                message: message.clone(),
            },
        };
        result
    });
    if background {
        return Ok(StatusCode::ACCEPTED.into_response());
    }
    task.await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        .map(|outcome| Json(outcome).into_response())
        .map_err(|e| (StatusCode::CONFLICT, e))
}
