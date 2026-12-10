//! Stage blobs over HTTP: the presenter uploads a PDF or picture once, by
//! content hash; every viewer fetches it by that hash. See src/stage.rs.
//!
//!   POST /stage/blob          body = the file, header x-stage-code: <pairing code>
//!                             → {"hash": "<sha256 hex>", "bytes": N}
//!   GET  /stage/blob/:hash    → the file (immutable; cache forever)
//!
//! CORS is set here (Caddy's tables stanza is a bare reverse_proxy): the
//! Bridge Classroom origins and local Vite dev servers.

use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::json;
use tower_http::cors::{AllowOrigin, CorsLayer};

use crate::SharedState;

pub fn router() -> Router<SharedState> {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(|origin: &HeaderValue, _| {
            let o = origin.to_str().unwrap_or("");
            o.ends_with("bridge-classroom.com")
                || o.ends_with("bridge-classroom.org")
                || o.ends_with(".github.io")
                || o.starts_with("http://localhost:")
                || o.starts_with("http://127.0.0.1:")
        }))
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([
            header::CONTENT_TYPE,
            header::HeaderName::from_static("x-stage-code"),
        ]);
    Router::new()
        .route("/stage/blob", post(upload))
        .route("/stage/blob/:hash", get(download))
        .layer(axum::extract::DefaultBodyLimit::max(crate::stage::MAX_BLOB))
        .layer(cors)
}

async fn upload(State(state): State<SharedState>, headers: HeaderMap, body: Bytes) -> Response {
    let code = headers
        .get("x-stage-code")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if state.stage.session_for(code).await.is_none() {
        return (StatusCode::FORBIDDEN, Json(json!({ "error": "bad_code" }))).into_response();
    }
    if body.is_empty() || body.len() > crate::stage::MAX_BLOB {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "size" })),
        )
            .into_response();
    }
    match state.stage.put_blob(&body) {
        Ok(hash) => Json(json!({ "hash": hash, "bytes": body.len() })).into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn download(State(state): State<SharedState>, Path(hash): Path<String>) -> Response {
    let Some(path) = state.stage.blob_path(&hash) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let ct = if bytes.starts_with(b"%PDF") {
                "application/pdf"
            } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
                "image/png"
            } else if bytes.starts_with(&[0xFF, 0xD8]) {
                "image/jpeg"
            } else {
                "application/octet-stream"
            };
            (
                [
                    (header::CONTENT_TYPE, ct),
                    (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
                ],
                bytes,
            )
                .into_response()
        }
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}
