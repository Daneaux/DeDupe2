//! Settings tab (database location, tidy, clear) and the per-tree status
//! endpoint behind the "cached" hints.

use std::path::{Path, PathBuf};

use askama::Template;
use axum::extract::{Form, Query, State};
use axum::response::Html;
use axum::routing::{get, post};
use axum::{Json, Router};

use crate::web::common::to_string;
use crate::web::state::default_cache_path;
use crate::web::{settings, AppState};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/settings", get(settings_form))
        .route("/settings/save", post(settings_save))
        .route("/settings/flush", post(settings_flush))
        .route("/settings/clear", post(settings_clear))
        .route("/cache-status", get(cache_status))
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsTemplate {
    title: &'static str,
    page: &'static str,
    cache_path: String,
    default_cache_path: String,
    settings_path: String,
    env_override: bool,
    cached_files: usize,
    contents: usize,
    events: usize,
    pending: usize,
    cache_disk_bytes: Option<u64>,
    message: Option<String>,
}

#[derive(serde::Deserialize)]
struct CachePathForm {
    cache_path: String,
}

#[derive(serde::Deserialize)]
struct CacheStatusQuery {
    path: String,
}

/// Field names are the ones the path-field hints (`compare.js`) read:
/// `deep` counts fully read files, `phash` decoded ones, `exif` dated ones.
#[derive(serde::Serialize, Default)]
struct CacheStatus {
    cached_files: usize,
    shallow: usize,
    deep: usize,
    phash: usize,
    exif: usize,
}

/// What the database already knows about the queried tree, stage by
/// stage — powers the "cached" hints next to the path fields.
async fn cache_status(
    State(state): State<AppState>,
    Query(query): Query<CacheStatusQuery>,
) -> Json<CacheStatus> {
    let path = Path::new(query.path.trim());
    let coverage = state
        .hashing
        .identity()
        .name(path)
        .ok()
        .filter(|_| path.is_dir())
        .and_then(|folder| {
            state
                .hashing
                .store()
                .coverage(&folder.volume, &folder.rel_path)
                .ok()
        });
    Json(match coverage {
        Some(c) => CacheStatus {
            cached_files: c.files,
            shallow: c.shallow,
            deep: c.full,
            phash: c.decoded,
            exif: c.dated,
        },
        None => CacheStatus::default(),
    })
}

fn render_settings(state: &AppState, message: Option<String>) -> String {
    let cache_path = state.cache_path();
    let counts = state.hashing.store().counts().unwrap_or_default();
    let cache_disk_bytes = cache_path.as_deref().map(|p| {
        // The database plus its write-ahead log.
        let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let mut wal = p.as_os_str().to_owned();
        wal.push("-wal");
        size(p) + size(Path::new(&wal))
    });
    let tpl = SettingsTemplate {
        title: "DeDupe2",
        page: "settings",
        cache_path: cache_path
            .as_deref()
            .map(to_string)
            .unwrap_or_else(|| "(in-memory only)".to_string()),
        default_cache_path: to_string(default_cache_path()),
        settings_path: state
            .settings_path
            .as_deref()
            .map(to_string)
            .unwrap_or_else(|| "(not written)".to_string()),
        env_override: std::env::var_os("DEDUPE2_CACHE").is_some(),
        cached_files: counts.locations,
        contents: counts.contents,
        events: counts.events,
        pending: counts.pending,
        cache_disk_bytes,
        message,
    };
    tpl.render()
        .unwrap_or_else(|e| format!("render error: {e}"))
}

async fn settings_form(State(state): State<AppState>) -> Html<String> {
    Html(render_settings(&state, None))
}

/// Move the database to a new file: everything known is copied there and
/// used from now on; the settings file remembers the choice.
async fn settings_save(
    State(state): State<AppState>,
    Form(form): Form<CachePathForm>,
) -> Html<String> {
    let raw = form.cache_path.trim().to_string();
    let new_path = if raw.is_empty() {
        default_cache_path()
    } else {
        PathBuf::from(&raw)
    };

    let message = if state.cache_path().as_deref() == Some(new_path.as_path()) {
        Some(format!("The database already is {}", new_path.display()))
    } else {
        match state.switch_cache_path(new_path.clone()) {
            Ok(()) => {
                let mut saved_settings = settings::Settings::load();
                saved_settings.cache_path = Some(new_path.clone());
                let settings_note = match &state.settings_path {
                    Some(path) => match saved_settings.save_to(path) {
                        Ok(()) => String::new(),
                        Err(e) => format!(" (warning: settings file not written: {e})"),
                    },
                    None => String::new(),
                };
                Some(format!(
                    "Database moved to {}{settings_note}",
                    new_path.display()
                ))
            }
            Err(e) => Some(format!("Could not move the database: {e}")),
        }
    };
    Html(render_settings(&state, message))
}

/// Results are written as they arrive; this only checkpoints the WAL.
async fn settings_flush(State(state): State<AppState>) -> Html<String> {
    let message = match state.cache_path() {
        Some(path) => match state.hashing.store().checkpoint() {
            Ok(()) => format!(
                "Everything was already saved; the write-ahead log is now folded into {}.",
                path.display()
            ),
            Err(e) => format!("Could not checkpoint the database: {e}"),
        },
        None => "The database is in memory only: nothing to write.".to_string(),
    };
    Html(render_settings(&state, Some(message)))
}

async fn settings_clear(State(state): State<AppState>) -> Html<String> {
    let message = match state.hashing.store().clear() {
        Ok(()) => "Database cleared.".to_string(),
        Err(e) => format!("Could not clear the database: {e}"),
    };
    Html(render_settings(&state, Some(message)))
}
