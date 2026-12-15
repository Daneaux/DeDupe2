//! One module per tab of the web UI. Each owns its templates, form types,
//! handlers and renderers, and exposes its routes through `routes()`.

use axum::{
    extract::Request, http::StatusCode, middleware::Next, response::Response, Extension, Router,
};
use std::sync::Arc;
use tokio_stream::StreamExt;

type RestoreGate = Arc<tokio::sync::RwLock<()>>;
type VolumeLock = Arc<tokio::sync::Mutex<()>>;

// A streamed scan or transfer stays active after its handler returns.
// Hold the read guard through the last response chunk.
async fn during_work(
    Extension(gate): Extension<RestoreGate>,
    request: Request,
    next: Next,
) -> Result<Response, (StatusCode, &'static str)> {
    if request.method() != axum::http::Method::POST {
        return Ok(next.run(request).await);
    }
    let guard = gate
        .try_read_owned()
        .map_err(|_| (StatusCode::CONFLICT, "Database restore in progress."))?;
    Ok(next.run(request).await.map(|body| {
        axum::body::Body::from_stream(body.into_data_stream().map(move |chunk| {
            let _hold = &guard;
            chunk
        }))
    }))
}

use super::AppState;

mod backups;
mod compare;
mod consolidate;
mod files;
mod organize;
mod sets;
mod settings;
mod similar;
mod transfer;
mod verify;
mod volumes;

// Older compare pages and follow-up actions may submit hundreds of
// thousands of paths. Keep the larger limit local to these routes.
fn large_compare_form() -> axum::extract::DefaultBodyLimit {
    axum::extract::DefaultBodyLimit::max(512 * 1024 * 1024)
}

/// Every page's routes, merged.
pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .merge(backups::routes())
        .merge(compare::routes())
        .merge(consolidate::routes())
        .merge(files::routes())
        .merge(organize::routes())
        .merge(sets::routes())
        .merge(settings::routes())
        .merge(similar::routes())
        .merge(transfer::routes())
        .merge(verify::routes())
        .merge(volumes::routes())
        .layer(axum::middleware::from_fn(during_work))
        .route("/volumes/restore", axum::routing::post(volumes::restore))
        .layer(Extension(RestoreGate::default()))
        .layer(Extension(VolumeLock::default()))
}
