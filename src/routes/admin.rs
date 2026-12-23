//! Service-to-service admin endpoints (session create/close).
//!
//! Called by the bridge-classroom API only — auth is the shared
//! `X-Service-Secret` header, which must equal `TICKET_SECRET` (the same
//! secret that signs join tickets; one shared secret keeps the Mac↔droplet
//! seam to a single credential).
//!
//! `POST /admin/sessions` body:
//! ```json
//! {
//!   "id": "…uuid…",
//!   "kind": "teacher_set" | "adhoc",
//!   "boards_pbn": "[Board \"1\"]…",     // raw PBN, parsed here
//!   "table_count": 2,
//!   "seat_policy": { "mode": "auto", "pattern": "one_per_seat", "seats": ["S"] },
//!   "owner_sub": "…user id…",
//!   "wait_to_seat": true
//! }
//! ```
//! `seat_policy` may also be one of the console's keys as a string
//! (`"one_per_north"`, `"pairs_ew"`, … — see `SeatPolicy::from_key`).
//! `wait_to_seat` (optional, default false) holds arrivals in the lobby until
//! the teacher seats them (`seat_students`), instead of auto-seating them by
//! the policy.
//! Creates the session with rooms `"<id>-t1"…"<id>-tN"`, each starting on
//! the first board. Idempotent: re-POSTing a live id returns the existing
//! session untouched (a retried create must not evict seated players).
//!
//! `DELETE /admin/sessions/:id` unregisters the session and tells every
//! connection at its tables (`session_closed` event) to hang up.

use std::time::Duration;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, post},
    Json, Router,
};
use bridge_types::Direction;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::sessions::{parse_boards, SeatPolicy, Session, SessionKind};
use crate::SharedState;

pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/admin/sessions", post(create_session))
        .route("/admin/sessions/:id", delete(delete_session))
        // Seat reservations (friendship Phase 4 invitations). The Mac API calls
        // these AFTER verifying the friendship; the table service only holds the
        // seat (it has no friend graph).
        .route(
            "/admin/sessions/:id/reservations",
            post(reserve_seat).delete(cancel_reservation),
        )
}

/// Default reservation lifetime (ADR-0006 §4: 2–3 min). Clamped range below.
const DEFAULT_RESERVATION_TTL_SECS: u64 = 150;
const MIN_RESERVATION_TTL_SECS: u64 = 30;
const MAX_RESERVATION_TTL_SECS: u64 = 600;

#[derive(Deserialize)]
struct ReservationRequest {
    /// Seat to hold: "N" | "E" | "S" | "W".
    seat: String,
    /// The invitee's future ticket `sub` (their account id) — the redemption key.
    sub: String,
    /// Display name shown in the pending seat.
    name: String,
    /// Optional TTL override (seconds); clamped to [30, 600].
    #[serde(default)]
    ttl_secs: Option<u64>,
}

#[derive(Deserialize)]
struct CancelReservationRequest {
    seat: String,
}

fn parse_seat(s: &str) -> Option<Direction> {
    s.chars().next().and_then(Direction::from_char)
}

/// Broadcast the seat change to everyone at the room and refresh the teacher
/// lobby — mirrors what the WS `assign_seat`/`boot` handlers do after a change.
async fn broadcast_seat_change(room: &crate::rooms::Room, session: &Session) {
    let ev = {
        let inner = room.state.lock().await;
        crate::routes::ws::seats_event(room, &inner)
    };
    room.broadcast(ev);
    session.notify_lobby();
}

async fn reserve_seat(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<ReservationRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return err(StatusCode::UNAUTHORIZED, "bad service secret");
    }
    let Some(seat) = parse_seat(&req.seat) else {
        return err(StatusCode::BAD_REQUEST, "bad seat");
    };
    if req.sub.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "sub is required");
    }
    let Some(session) = state.rooms.get_session(&id).await else {
        return err(StatusCode::NOT_FOUND, "no such session");
    };
    let ttl = Duration::from_secs(
        req.ttl_secs
            .unwrap_or(DEFAULT_RESERVATION_TTL_SECS)
            .clamp(MIN_RESERVATION_TTL_SECS, MAX_RESERVATION_TTL_SECS),
    );
    match session.reserve_seat(seat, &req.sub, &req.name, ttl).await {
        Ok(room) => {
            broadcast_seat_change(&room, &session).await;
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "table_id": room.id, "expires_in_secs": ttl.as_secs() })),
            )
                .into_response()
        }
        Err(e) => err(StatusCode::CONFLICT, e),
    }
}

async fn cancel_reservation(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(req): Json<CancelReservationRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return err(StatusCode::UNAUTHORIZED, "bad service secret");
    }
    let Some(seat) = parse_seat(&req.seat) else {
        return err(StatusCode::BAD_REQUEST, "bad seat");
    };
    let Some(session) = state.rooms.get_session(&id).await else {
        return err(StatusCode::NOT_FOUND, "no such session");
    };
    let (room, removed) = session.cancel_reservation(seat).await;
    if removed {
        broadcast_seat_change(&room, &session).await;
    }
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "removed": removed })),
    )
        .into_response()
}

fn authorized(headers: &HeaderMap, state: &SharedState) -> bool {
    headers
        .get("x-service-secret")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == state.ticket_secret)
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "ok": false, "error": msg.into() }))).into_response()
}

const MAX_TABLES: usize = 20;

#[derive(Deserialize)]
struct CreateSessionRequest {
    id: String,
    #[serde(default = "default_kind")]
    kind: String,
    boards_pbn: String,
    #[serde(default = "default_table_count")]
    table_count: usize,
    #[serde(default)]
    seat_policy: Value,
    owner_sub: String,
    /// Hold arrivals in the lobby until the teacher seats them.
    #[serde(default)]
    wait_to_seat: bool,
}

fn default_kind() -> String {
    "adhoc".to_string()
}

fn default_table_count() -> usize {
    1
}

async fn create_session(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(req): Json<CreateSessionRequest>,
) -> Response {
    if !authorized(&headers, &state) {
        return err(StatusCode::UNAUTHORIZED, "bad service secret");
    }
    if req.id.trim().is_empty() || req.owner_sub.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "id and owner_sub are required");
    }
    if req.id == "demo" {
        return err(StatusCode::BAD_REQUEST, "'demo' is reserved");
    }
    // 0 is allowed: a session can start with no tables (student-fill /
    // add_tables create them later — roadmap §Phase 3.2).
    if req.table_count > MAX_TABLES {
        return err(
            StatusCode::BAD_REQUEST,
            format!("table_count must be 0..={MAX_TABLES}"),
        );
    }
    let kind = match SessionKind::parse(&req.kind) {
        Ok(k) => k,
        Err(e) => return err(StatusCode::BAD_REQUEST, e),
    };
    // Default seat policy is kind-aware: an adhoc (friends-table) session
    // defaults to Manual so unassigned joiners WAIT until the host seats them
    // (drag/invite model); teacher_set keeps the first-free auto-fill default.
    // An explicit seat_policy always wins.
    let seat_policy = if req.seat_policy.is_null() {
        match kind {
            SessionKind::Adhoc => SeatPolicy::Manual,
            SessionKind::TeacherSet => SeatPolicy::FirstFree,
        }
    } else {
        match SeatPolicy::from_value(&req.seat_policy) {
            Ok(p) => p,
            Err(e) => return err(StatusCode::BAD_REQUEST, format!("seat_policy: {e}")),
        }
    };
    // An empty board set is allowed: the session starts idle (no deal
    // loaded) and the teacher sends a source later via `load_boards`
    // (roadmap §Phase 3.1). A non-empty PBN is parsed + validated here.
    let boards = if req.boards_pbn.trim().is_empty() {
        Vec::new()
    } else {
        match parse_boards(&req.boards_pbn) {
            Ok(b) => b,
            Err(e) => return err(StatusCode::BAD_REQUEST, e),
        }
    };
    let board_count = boards.len();

    let session = Session::new(
        req.id.clone(),
        kind,
        req.owner_sub.clone(),
        seat_policy,
        boards,
        req.table_count,
    );
    // Only a newly created session takes it (a re-POST leaves a live one be).
    session.set_wait_to_seat(req.wait_to_seat);
    let (session, created) = state.rooms.insert_session(session).await;

    if created {
        let _ = crate::observability::events::record_event(
            &state.db,
            "session_created",
            json!({
                "id": session.id,
                "kind": req.kind,
                "owner_sub": req.owner_sub,
                "tables": req.table_count,
                "boards": board_count,
            }),
        )
        .await;
        tracing::info!(
            event = "session_created",
            id = %session.id,
            kind = %req.kind,
            tables = req.table_count,
            boards = board_count,
            ""
        );
    }

    (
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(json!({
            "ok": true,
            "id": session.id,
            "created": created,
            "tables": session.rooms_snapshot().await.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
            "boards": session.deck_status().await.2,
            "wait_to_seat": session.wait_to_seat.load(std::sync::atomic::Ordering::SeqCst),
            "seat_policy": session.seat_policy().key(),
        })),
    )
        .into_response()
}

async fn delete_session(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !authorized(&headers, &state) {
        return err(StatusCode::UNAUTHORIZED, "bad service secret");
    }
    let Some(session) = state.rooms.remove_session(&id).await else {
        // Idempotent: closing an unknown/already-closed session succeeds.
        return (
            StatusCode::OK,
            Json(json!({ "ok": true, "removed": false })),
        )
            .into_response();
    };
    // The stage goes with the session (its pairing code stops working).
    state.stage.end_session(&id).await;
    // Tell everyone at the tables; connections hang up on this event.
    for room in session.rooms_snapshot().await {
        room.broadcast(
            json!({
                "t": "event",
                "table_id": room.id,
                "kind": "session_closed",
            })
            .to_string(),
        );
    }
    // Unblock teacher connections waiting on the notify channel too.
    session.notify_lobby();
    let _ = crate::observability::events::record_event(
        &state.db,
        "session_closed",
        json!({ "id": id }),
    )
    .await;
    tracing::info!(event = "session_closed", id = %id, "");
    (StatusCode::OK, Json(json!({ "ok": true, "removed": true }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_takes_wait_to_seat_and_a_policy_key_both_optional() {
        let req: CreateSessionRequest = serde_json::from_value(json!({
            "id": "x", "boards_pbn": "", "owner_sub": "o",
            "seat_policy": "one_per_north", "wait_to_seat": true,
        }))
        .unwrap();
        assert!(req.wait_to_seat);
        assert_eq!(
            SeatPolicy::from_value(&req.seat_policy).unwrap().key(),
            "one_per_north"
        );
        let old: CreateSessionRequest =
            serde_json::from_value(json!({ "id": "x", "boards_pbn": "", "owner_sub": "o" }))
                .unwrap();
        assert!(!old.wait_to_seat, "default stays as before");
        assert!(old.seat_policy.is_null());
    }
}
