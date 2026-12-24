//! The WebSocket endpoint — all game traffic flows through here.
//!
//! Protocol (JSON, one message per frame):
//!   client → server: {"t":"hello","ticket":"…"} must be the FIRST message
//!                    (the ticket travels in-band, not in the URL, so it
//!                    stays out of proxy logs; optional "bot":"random" or
//!                    "bot":"rules" switches the table to RandomLegal or
//!                    bridge-rulebot bots for testing — the welcome echoes
//!                    "bot_mode":"real"|"random"|"rules"; optional
//!                    "as_player":true lets the session owner join SEATED
//!                    (host-as-player) instead of the see-all controller,
//!                    keeping the host-control frames from their seat;
//!                    optional "watch_featured":true makes a console
//!                    connection (the class recorder) get the featured
//!                    stream like a student), then
//!                    {"t":"bid","call":"1H"} | {"t":"play","card":"SA"} |
//!                    {"t":"undo","to_seq":N} | {"t":"pong"} |
//!                    {"t":"claim","seat"?:"S","tricks":N,"plays_seen":K}
//!                        (the claimer's side takes N of the tricks still to
//!                        play; K = cards played when the client checked it,
//!                        refused as `claim_stale` if the table differs; see
//!                        claims.rs) |
//!                    {"t":"away","on":bool}  (the sender steps away: they keep
//!                        their seats, marked "away" in `seats`, and a bot plays
//!                        them until "on":false) |
//!                    {"t":"peek_shot","id":ID,"image":"data:image/jpeg;base64,…",
//!                        "w":N,"h":N,"dpr":N,"ua":"…"}  (the answer to a
//!                        `peek`: a picture of the page. Passed to the teacher
//!                        console only, never stored. Refused with
//!                        `stale_peek` unless ID was sent to this person in the
//!                        last 60s (3 answers per ID at most), `too_large` over
//!                        3 MB (the data URL's length), `bad_peek` when it
//!                        isn't an image data URL);
//!                    host only: {"t":"open_boards","count":N} |
//!                    seat/token-addressed seat control (friends-table model):
//!                    {"t":"assign_seat","table"?:ID,"seat":"S"|null,
//!                        "from"?:"N","token"?:TOKEN,"bot"?:bool}
//!                        (a person to another table adds "from_table";
//!                        someone in the lobby is named by "sub")
//!                        (move | vacate | place; vacate `bot:true`=Seat a bot,
//!                        else Remove→EMPTY/open) |
//!                    {"t":"boot","table"?:ID,"seat":"S"}  (vacate alias) |
//!                    {"t":"kick","token":TOKEN}  (remove a person entirely) |
//!                    {"t":"set_pass_sides","sides":["NS","EW"]}  (PassBot) |
//!                    {"t":"seat_hot","seat":"as-dealt"|"auto"|"N"|"E"|"S"|"W"|
//!                        "NS"|"EW"}  (where each board's hot seat goes; the
//!                        lobby frame reports it, with each table's `rotation`
//!                        and `hot_seat`; see hot_seat.rs) |
//!                    {"t":"force_advance","table":ID} |
//!                    {"t":"claim_ruling","table"?:ID,"seat":"S","tricks":N,
//!                        "plays_seen":K}  (teacher-directed claim, unchecked) |
//!                    {"t":"kibitz","table":ID} |
//!                    stage (docs/stage-protocol.md; console only):
//!                    {"t":"stage_pair"} | {"t":"stage_end"} |
//!                    {"t":"stage_video","video":{…}|null} |
//!                    {"t":"stage_focus","focus":"present"|"screen"|"tables"} |
//!                    {"t":"stage_focus","focus":"feature","table":ID,
//!                        "show"?:["N","S"]}  (feature a table: everyone not
//!                        playing there watches it; errors `bad_table`,
//!                        `bad_show`) |
//!                    {"t":"stage_feature_show","show":["N","E","S","W"]}
//!                        (the featured table's hands shown; `not_featuring`) |
//!                    {"t":"bid","table"?:ID,"call":"2H"} |
//!                    {"t":"play","table"?:ID,"card":"SQ"}  (for the seat on
//!                        turn: a bot off the lesson, an absent player) |
//!                    runtime deal source + lockstep board nav (§Phase 3.1):
//!                    {"t":"load_boards","boards_pbn":"…","label":"…",
//!                        "mode"?:"bid-and-play|bid-only|play-only","lead"?:bool} |
//!                    {"t":"set_board_mode","mode":"…","lead"?:bool}
//!                        (play-only bids the file's auction where the board
//!                        has one; lead plays the file's opening lead) |
//!                    {"t":"goto_board","index":N} (1-based) |
//!                    {"t":"next_board"} | {"t":"prev_board"} |
//!                    dynamic tables + lobby (§Phase 3.2):
//!                    {"t":"seat_students"} | {"t":"wait_to_seat","on":bool} |
//!                    {"t":"add_tables","count":N} |
//!                    {"t":"set_seat_policy","policy":"first_free|fill_tables|
//!                        one_per_north|one_per_east|one_per_south|one_per_west|
//!                        two_per_ns|two_per_ew|pairs_ns|pairs_ew|manual"}
//!                        (where students sit, for arrivals and the next
//!                        seat_students / reseat_all; it moves nobody by itself.
//!                        one_per_X: one student per table, in seat X.
//!                        two_per_ns|ew: up to two per table on that side,
//!                        spread out (S at every table before any N; W before
//!                        E). pairs_ns|ew: partners together (a table's S+N, or
//!                        W+E, before the next table). fill_tables: S, N, W, E
//!                        at one table before the next. first_free: S at every
//!                        table, then W, N, E. The lobby frame's seat_policy
//!                        echoes the key) |
//!                    {"t":"reseat_all"}  (every connected seated student, not
//!                        a host, is seated again under the current policy, in
//!                        table order then N, E, S, W; stepped-away students
//!                        stay away, dropped ones keep their seats; tables are
//!                        added as needed. A changed table whose hand was under
//!                        way gets the same board dealt fresh (board_advanced
//!                        + snapshot). Players are rebound as after assign_seat:
//!                        a new welcome + snapshot) |
//!                    {"t":"remove_table","table":ID}  (people seated or
//!                        watching there go to the lobby, waiting, watching the
//!                        first remaining table; everyone at it gets
//!                        {"t":"event","kind":"table_removed","table_id":ID}
//!                        then a new welcome + snapshot for their new table.
//!                        The last table can't be removed: error `rejected`) |
//!                    {"t":"peek","table":ID,"seat":"N"} |
//!                    {"t":"peek","token":TOKEN} | {"t":"peek","sub":SUB}
//!                        (a picture of a student's screen: whoever sits at
//!                        that seat, TOKEN from the roster, or SUB from the
//!                        lobby's kibitzers. Replies
//!                        {"t":"peek_sent","id":ID,"sub":SUB,"token":TOKEN|null};
//!                        every connection of that student, seated or in the
//!                        lobby, gets {"t":"peek","id":ID}; the answer comes
//!                        back as {"t":"peek_shot","sub","name","token","id",
//!                        "image","w","h","dpr","ua"} to the console
//!                        connections only. Errors: `not_here` (no live
//!                        student connection), `rate_limited` (that student
//!                        under 2s ago, or 30 peeks open in the last minute)) |
//!                    {"t":"set_bot_mode","mode":"rules|real|random|slow"} |
//!                    {"t":"pause_bots","on":bool}
//!                    display relay (src/display.rs; anyone, checked there):
//!                    {"t":"display","to":"all"|"teacher"|"table:ID"|"seat:ID:S",
//!                        "key":"…","op":"set"|"append"|"clear","value":…}
//!   server → client: {"t":"welcome"…} then {"t":"snapshot"…} on join,
//!                    after any undo/board change, and after the opening
//!                    lead; {"t":"event"…} per action (a bot's bid_made
//!                    carries "by_bot":true,"via":"rusty"|…, and Rusty's
//!                    "alert" and "explanation"; the snapshot's
//!                    "auction_notes" keeps them, index-aligned with
//!                    "auction", null where no bot explained); {"t":"lobby"…}
//!                    (teachers, on join and on any session change);
//!                    {"t":"error","code":"superseded",…} then close: the same
//!                    person joined again (a reload, another device; a guest
//!                    is matched by name) and that connection has their seat
//!                    now — the client must NOT reconnect on this code;
//!                    {"t":"peek","id":ID} (see peek_shot above);
//!                    {"t":"display"…} (as sent, stamped with "from" and
//!                    "at") and {"t":"display_state","items":[…]} on join;
//!                    {"t":"stage"…} / {"t":"stage_ev"…} (the stage);
//!                    {"t":"featured","table":ID,"frame":{…}} (while a table
//!                    is featured, to non-host connections not seated there:
//!                    that table's snapshot, then each of its events, as
//!                    FRAME) and {"t":"featured","table":null} when it stops;
//!                    {"t":"error"…}; {"t":"ping"}
//!
//! Routing: the verified ticket's `session_id` selects a live session
//! (created via POST /admin/sessions); the literal id "demo" falls through
//! to the standing dev room. Within a session, arrivals are seated by the
//! session's seat policy; the session owner (or any teacher-role ticket)
//! joins as the see-all teacher — lobby feed, kibitz-any-table, seat and
//! round control.
//!
//! A player's `welcome` can arrive again mid-connection: when the teacher
//! reseats them (assign_seat/boot/reseat_all/remove_table) their connection
//! re-resolves its table and seat and announces the new binding with a fresh
//! welcome + snapshot.
//!
//! Bots: no bot leads to trick 2+ until 2s after the previous trick finished
//! (people may lead at once), and a session table where no person holds a
//! seat (connected, or stepped away) has its bots rest until someone sits.

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::Response,
    routing::get,
    Router,
};
use bridge_types::{Call, Card, Direction, Rank, Suit};
use futures_util::{sink::SinkExt, stream::StreamExt};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::auth::{verify_ticket, Ticket};
use crate::rooms::{Room, RESYNC};
use crate::sessions::{Session, PEEK, RECHECK, SUPERSEDE};
use crate::table::Action;
use crate::SharedState;

pub fn router() -> Router<SharedState> {
    Router::new().route("/ws", get(upgrade))
}

async fn upgrade(ws: WebSocketUpgrade, State(state): State<SharedState>) -> Response {
    ws.on_upgrade(move |socket| handle(socket, state))
}

/// A claim frame's `tricks` and `plays_seen`.
fn claim_numbers(v: &Value) -> Option<(u8, usize)> {
    let tricks = u8::try_from(v["tricks"].as_u64()?).ok()?;
    let plays_seen = usize::try_from(v["plays_seen"].as_u64()?).ok()?;
    Some((tricks, plays_seen))
}

fn parse_card(s: &str) -> Option<Card> {
    let mut ch = s.chars();
    let suit = Suit::from_char(ch.next()?)?;
    let rank = Rank::from_char(ch.next()?)?;
    if ch.next().is_some() {
        return None;
    }
    Some(Card::new(suit, rank))
}

fn err_msg(code: &str, msg: &str) -> String {
    json!({ "t": "error", "code": code, "msg": msg }).to_string()
}

/// A random opaque per-connection token (unrelated to the ticket `sub`,
/// which the client never receives). Keyed into the session roster.
fn new_token() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// The snapshot frame: FULL (un-redacted) table state — every viewer gets
/// all four hands, the client redacts locally — plus the per-table seats map
/// and the session `roster`, so a (re)joining client learns the whole
/// arrangement without waiting for the next seat_update/roster_update event.
/// `roster` is computed by the caller (session-wide; must not be built while
/// holding a room lock). Pass `&json!([])` for the demo room.
fn snapshot_msg(room_id: &str, inner: &crate::rooms::RoomInner, roster: &Value) -> String {
    json!({
        "t": "snapshot",
        "table_id": room_id,
        "state": inner
            .table
            .snapshot(inner.board_mode == crate::rooms::BoardMode::BidOnly),
        "board_mode": inner.board_mode.as_str(),
        "file_lead": inner.file_lead,
        "seats": inner.seats_json(),
        "pass_sides": inner.pass_sides_json(),
        "roster": roster,
    })
    .to_string()
}

/// Broadcast the session-wide `roster_update` event to every table (all
/// seated players and kibitzing hosts receive it; unseated hosts get the
/// roster via their lobby frame). Computes the roster once.
async fn broadcast_roster(session: &Session) {
    let roster = session.roster_json().await;
    let frame = json!({
        "t": "event",
        "kind": "roster_update",
        "roster": roster,
    })
    .to_string();
    for room in session.rooms_snapshot().await {
        room.broadcast(frame.clone());
    }
}

pub(crate) fn seats_event(room: &Room, inner: &crate::rooms::RoomInner) -> String {
    json!({
        "t": "event",
        "table_id": room.id,
        "seq": inner.table.seq(),
        "kind": "seat_update",
        "seats": inner.seats_json(),
        "pass_sides": inner.pass_sides_json(),
    })
    .to_string()
}

/// The board_complete event for `inner`'s table, if the board just ended.
/// Built under the room lock; broadcast by the caller after dropping it.
/// Results are not persisted (v1) — this broadcast is the whole delivery.
fn board_complete_msg(room_id: &str, inner: &crate::rooms::RoomInner) -> Option<String> {
    inner.result_json().map(|result| {
        let mut ev = json!({
            "t": "event",
            "table_id": room_id,
            "seq": inner.table.seq(),
            "kind": "board_complete",
        });
        ev.as_object_mut()
            .unwrap()
            .extend(result.as_object().unwrap().clone());
        ev.to_string()
    })
}

async fn handle(mut socket: WebSocket, state: SharedState) {
    // First frame must be hello{ticket} — or hello{stage_code} from a stage
    // presenter (lesson-stage / the browser presenter page).
    let hello = match wait_for_hello(&mut socket, &state).await {
        Some(First::Hello(h)) => h,
        Some(First::Presenter(code)) => {
            handle_presenter(socket, state, code).await;
            return;
        }
        None => return, // error already sent / socket gone
    };

    // Session routing: the ticket names the session; "demo" is the standing
    // dev room (no admin setup required).
    if let Some(session) = state.rooms.get_session(&hello.ticket.session_id).await {
        let is_controller = hello.ticket.sub == session.owner_sub || hello.ticket.role == "teacher";
        // The owner/teacher normally joins as the see-all controller. `as_player`
        // lets them instead take a seat and play (host-as-player) while still
        // holding the host control frames (dispatched in handle_player).
        if is_controller && !hello.as_player {
            handle_teacher(socket, state, session, hello).await;
        } else {
            handle_player(socket, state, session, hello).await;
        }
        return;
    }
    if hello.ticket.session_id == "demo" {
        handle_demo(socket, state, hello).await;
        return;
    }
    let _ = socket
        .send(Message::Text(err_msg(
            "unknown_session",
            "no such session (it may have been closed)",
        )))
        .await;
}

// ---------------------------------------------------------------------------
// Session player connections
// ---------------------------------------------------------------------------

async fn handle_player(socket: WebSocket, state: SharedState, session: Arc<Session>, hello: Hello) {
    let ticket = hello.ticket;
    let token = new_token();
    let is_host = ticket.sub == session.owner_sub || ticket.role == "teacher";
    // Register this connection so it appears in the roster and the host can
    // address it by token (place/Sit). Done BEFORE placing: it drops any
    // older connection of the same person from the registry, so that one's
    // exit path (`is_registered`) can't mark the seat we're about to take
    // back as disconnected.
    session
        .register_conn(&token, &ticket.sub, &ticket.name, is_host)
        .await;
    let placement = session
        .place_seat(&ticket.sub, &ticket.name, hello.requested_seat)
        .await;
    // A rejoin takes the seat back: the person's other connections (an old
    // tab, another device) close, and so do those of the old guest sub whose
    // seat a new tab took back by name.
    session.supersede(&token, &ticket.sub).await;
    if let Some(old) = &placement.superseded {
        session.supersede(&token, old).await;
    }
    let mut room: Arc<Room> = placement.room;
    // A connection may hold MULTIPLE seats (host multi-seat). Arrival binds
    // at most one; RECHECK rebinding recomputes the full set.
    let mut seats: Vec<Direction> = placement.seat.into_iter().collect();

    if let Some(mode) = hello.bot_override {
        room.set_bot_mode(mode);
        tracing::info!(event = "bot_mode_set", mode = mode.as_str(), room = %room.id, sub = %ticket.sub, "");
    }

    // Deck status + roster fetched before the room lock (they lock the deck /
    // other rooms; no nested locks while we hold this room).
    let status = session.deck_status().await;
    let roster = session.roster_json().await;
    let (welcome, snapshot, seats_ev) = {
        let inner = room.state.lock().await;
        (
            welcome_msg(
                &session, &room, &ticket, is_host, &token, &seats, &roster, &status,
            ),
            snapshot_msg(&room.id, &inner, &roster),
            seats_event(&room, &inner),
        )
    };

    let _ = crate::observability::events::record_event(
        &state.db,
        "ws_joined",
        json!({
            "sub": ticket.sub,
            "seat": seats.first().map(|s| s.to_char().to_string()),
            "room": room.id,
            "session": session.id,
        }),
    )
    .await;
    room.broadcast(seats_ev);
    broadcast_roster(&session).await;
    session.notify_lobby();
    crate::bots::ensure_keepalive(room.clone());
    crate::bots::kick(room.clone());

    let mut room_events = room.events.subscribe();
    let mut session_events = session.notify.subscribe();
    let stage = state.stage.room(&session.id).await;
    let mut stage_events = stage.tx.subscribe();
    let stage_snap = {
        let s = stage.state.lock().await;
        crate::stage::worth_sending(&s).then(|| crate::stage::snapshot(&s))
    };
    let mut display_events = session.display.tx.subscribe();
    let mut display_limit = crate::display::RateLimit::default();
    let (mut tx, mut rx) = socket.split();
    if tx.send(Message::Text(welcome)).await.is_err()
        || tx.send(Message::Text(snapshot)).await.is_err()
    {
        return;
    }
    if let Some(s) = stage_snap {
        if tx.send(Message::Text(s)).await.is_err() {
            return;
        }
    }
    if !send_display_state(&mut tx, &session, is_host, Some(&room.id), &seats).await {
        return;
    }
    // A featured table's play, for everyone who isn't playing at it (hosts
    // kibitz instead). Re-checked whenever the stage or our seat changes.
    let mut featured = FeaturedFeed::default();
    macro_rules! sync_featured {
        () => {{
            let want = if is_host {
                None
            } else {
                featured_target(
                    &stage,
                    &session,
                    (!seats.is_empty()).then_some(room.id.as_str()),
                )
                .await
            };
            featured.sync(&mut tx, &session, want).await
        }};
    }
    if !sync_featured!() {
        return;
    }

    loop {
        tokio::select! {
            broadcasted = room_events.recv() => {
                match broadcasted {
                    Ok(msg) if msg == RESYNC => {
                        let roster = session.roster_json().await;
                        let inner = room.state.lock().await;
                        let snap = snapshot_msg(&room.id, &inner, &roster);
                        drop(inner);
                        if tx.send(Message::Text(snap)).await.is_err() {
                            break;
                        }
                    }
                    Ok(msg) => {
                        let closing = msg.contains("\"session_closed\"");
                        if tx.send(Message::Text(msg)).await.is_err() || closing {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let roster = session.roster_json().await;
                        let inner = room.state.lock().await;
                        let snap = snapshot_msg(&room.id, &inner, &roster);
                        drop(inner);
                        if tx.send(Message::Text(snap)).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            notice = session_events.recv() => {
                match notice {
                    Ok(m) if m == RECHECK => {
                        // The host reseated someone — possibly us. Re-resolve
                        // our table + full seat set (a connection may hold
                        // several seats now).
                        match resolve_seats(&session, &ticket, &mut room, &mut seats, &mut room_events).await {
                            Rebind::Unchanged => {}
                            Rebind::Changed => {
                                let status = session.deck_status().await;
                                let roster = session.roster_json().await;
                                let inner = room.state.lock().await;
                                let welcome = welcome_msg(&session, &room, &ticket, is_host, &token, &seats, &roster, &status);
                                let snap = snapshot_msg(&room.id, &inner, &roster);
                                drop(inner);
                                if tx.send(Message::Text(welcome)).await.is_err()
                                    || tx.send(Message::Text(snap)).await.is_err()
                                {
                                    break;
                                }
                                // a new table or seat: what's addressed to it now
                                if !send_display_state(&mut tx, &session, is_host, Some(&room.id), &seats).await {
                                    break;
                                }
                            }
                        }
                        // seated at the featured table now, or moved off it
                        if !sync_featured!() { break; }
                    }
                    // The host kicked this person off the table entirely.
                    Ok(m) if m.strip_prefix("KICK:").is_some_and(|s| s == ticket.sub) => break,
                    // This person joined again elsewhere (a reload, another
                    // device): that connection has the seat now. Say so (the
                    // client must not reconnect on it) and close.
                    Ok(m) if m.strip_prefix(SUPERSEDE).and_then(|r| r.split_once(':'))
                        .is_some_and(|(keep, sub)| sub == ticket.sub && keep != token) => {
                        let _ = tx.send(Message::Text(err_msg(
                            "superseded",
                            "you joined again in another window — this one is closed",
                        ))).await;
                        break;
                    }
                    // The teacher asks for a picture of this person's screen.
                    Ok(m) if m.starts_with(PEEK) => {
                        if let Some((id, sub)) = m[PEEK.len()..].split_once(':') {
                            if sub == ticket.sub {
                                let frame = json!({ "t": "peek", "id": id }).to_string();
                                if tx.send(Message::Text(frame)).await.is_err() { break; }
                            }
                        }
                    }
                    Ok(_) => {} // LOBBY etc.: teacher-only concerns
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
            staged = stage_events.recv() => {
                if !forward_stage(&mut tx, &stage, staged).await { break; }
                if !sync_featured!() { break; }
            }
            got = featured.recv() => {
                if !featured.forward(&mut tx, &session, got).await { break; }
            }
            shown = display_events.recv() => {
                if !forward_display(&mut tx, &session, shown, is_host, Some(&room.id), &seats).await { break; }
            }
            incoming = rx.next() => {
                let Some(Ok(msg)) = incoming else { break };
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    let _ = tx.send(Message::Text(err_msg("bad_json", "unparseable message"))).await;
                    continue;
                };
                if v["t"].as_str() == Some("peek_shot") {
                    if let Some(err) = relay_peek_shot(&session, &ticket, &token, &v) {
                        if tx.send(Message::Text(err)).await.is_err() { break; }
                    }
                    continue;
                }
                if v["t"].as_str() == Some("display") {
                    let from = crate::display::Sender { is_host, name: &ticket.name, role: &ticket.role, table: Some(&room.id), seats: &seats };
                    if let Some(err) = relay_display(&session, &from, &v, &mut display_limit).await {
                        if tx.send(Message::Text(err)).await.is_err() { break; }
                    }
                    continue;
                }
                // Leaving ON PURPOSE is not the same as vanishing. A closed tab keeps
                // the seat (zombie-seat policy: a reconnect rebinds it, a bot covers
                // after the grace) — right for a dropped connection, but it leaves the
                // host watching a seat that still bears your name, with no way to tell
                // you've gone (2026-07-30: "david never saw that i had disconnected").
                // An explicit leave VACATES: the seat empties, a bot takes it and the
                // roster drops you — at once, and visibly to everyone at the table.
                if v["t"].as_str() == Some("leave") {
                    let mut inner = room.state.lock().await;
                    for seat in &seats {
                        inner.vacate(*seat);
                    }
                    let ev = seats_event(&room, &inner);
                    drop(inner);
                    room.broadcast(ev);
                    session.seats_changed(&room).await;
                    session.notify_recheck();
                    break; // then close; the disconnect path below drops the connection
                }
                // A seated HOST (owner or teacher-role): bid/play/undo run
                // through their seat(s), but host control frames (deal source,
                // seating, bots) dispatch to the same handler the console uses.
                // A seated host isn't kibitzing, so pass no kibitz room.
                let reply = if is_host && is_host_control(&v) {
                    let reply = handle_teacher_msg(&session, None, &ticket, &v).await;
                    if v["t"].as_str() == Some("remove_table") {
                        drop_missing_feature(&stage, &session).await;
                    }
                    reply
                } else {
                    handle_client_msg(&room, Some(&session), &ticket, &seats, &v).await
                };
                if let Some(reply) = reply {
                    if tx.send(Message::Text(reply)).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    // Socket gone. A seated player keeps their seat (zombie-seat policy:
    // reconnect rebinds; bots take over after the grace period). A waiter is
    // simply forgotten. Either way the connection leaves the roster's active
    // set (seated → greyed via connected=false; waiter → removed).
    //
    // A connection no longer in the registry was superseded (the person
    // joined again) or kicked: the seat or lobby place is someone else's
    // business now, so leave it alone.
    if !session.is_registered(&token).await {
        broadcast_roster(&session).await;
        session.notify_lobby();
        tracing::info!(event = "ws_left", sub = %ticket.sub, room = %room.id, session = %session.id, stale = true, "");
        return;
    }
    if session.find_seated(&ticket.sub).await.is_some() {
        session.mark_conn_disconnected(&token).await;
        let mut inner = room.state.lock().await;
        inner.mark_disconnected(&ticket.sub);
        let ev = seats_event(&room, &inner);
        drop(inner);
        room.broadcast(ev);
    } else {
        session.remove_conn(&token).await;
        session.remove_kibitzer(&ticket.sub).await;
    }
    broadcast_roster(&session).await;
    session.notify_lobby();
    tracing::info!(event = "ws_left", sub = %ticket.sub, room = %room.id, session = %session.id, "");
}

/// `status` is the session's `deck_status()` trio (label, current 1-based
/// board, total) — passed in (not read here) so the caller can fetch it
/// before locking the room, keeping the no-nested-locks rule. `total == 0`
/// means no deal is loaded yet → the client shows a "waiting" overlay.
#[allow(clippy::too_many_arguments)]
fn welcome_msg(
    session: &Session,
    room: &Room,
    ticket: &Ticket,
    is_host: bool,
    token: &str,
    your_seats: &[Direction],
    roster: &Value,
    status: &(Option<String>, usize, usize),
) -> String {
    let bot_mode = room.bot_mode().as_str();
    let (label, current, total) = status;
    let seats: Vec<String> = your_seats.iter().map(|s| s.to_char().to_string()).collect();
    json!({
        "t": "welcome",
        "session_id": session.id,
        "table_id": room.id,
        "name": ticket.name,
        "role": ticket.role,
        // Every seat this connection occupies (may be several — multi-seat).
        "your_seats": seats,
        // Back-compat single seat = the first of your_seats (or null).
        "seat": seats.first(),
        // Host = session owner or any teacher-role ticket (drives seating).
        "is_host": is_host,
        // Opaque per-connection token (the client never sees `sub`). The host
        // addresses this connection by token in assign_seat.
        "token": token,
        // Shared roster (also on every snapshot + roster_update).
        "roster": roster,
        "bot_mode": bot_mode,
        // this table's own: its switch, else the class's master
        "bots_paused": room.bots_stopped(),
        // Deal-set status so the client renders the board or a "waiting for
        // the teacher to load a deal" overlay (roadmap §Phase 3.1).
        "loaded": total > &0,
        "set_label": label,
        "board": current,
        "board_total": total,
    })
    .to_string()
}

enum Rebind {
    Unchanged,
    Changed,
}

/// Re-resolve this connection's table + full seat set after a host reseat.
/// A connection may now hold MULTIPLE seats; a vacated connection becomes a
/// parked waiter of the table it watched. When the connection is seated in a
/// different room, rebind to it (single-table friends sessions never hit that
/// branch).
async fn resolve_seats(
    session: &Arc<Session>,
    ticket: &Ticket,
    room: &mut Arc<Room>,
    seats: &mut Vec<Direction>,
    room_events: &mut tokio::sync::broadcast::Receiver<String>,
) -> Rebind {
    let all = session.find_all_seated(&ticket.sub).await;
    if all.is_empty() {
        if room.is_closed() {
            // The teacher removed our table: watch the one the lobby put us
            // at (or the first).
            let watch = session
                .kibitzers
                .lock()
                .await
                .get(&ticket.sub)
                .and_then(|k| k.room_id.clone());
            let target = match watch {
                Some(id) => session.room_by_id(&id).await,
                None => None,
            };
            let target = match target {
                Some(r) => Some(r),
                None => session.rooms_snapshot().await.first().cloned(),
            };
            if let Some(target) = target {
                *room = target;
                *room_events = room.events.subscribe();
            }
            seats.clear();
            return Rebind::Changed;
        }
        if seats.is_empty() {
            return Rebind::Unchanged; // still the same waiter
        }
        // Vacated: assign_seat already parked us watching this table; just
        // drop our seat view (keep the current room).
        seats.clear();
        return Rebind::Changed;
    }
    // Bind to the room holding (the first of) our seats; collect every seat we
    // hold there.
    let target = all[0].0.clone();
    let mut new_seats: Vec<Direction> = all
        .iter()
        .filter(|(r, _)| r.id == target.id)
        .map(|(_, s)| *s)
        .collect();
    new_seats.sort_by_key(|d| d.to_char());
    let mut cur = seats.clone();
    cur.sort_by_key(|d| d.to_char());
    if target.id == room.id && cur == new_seats {
        return Rebind::Unchanged;
    }
    if target.id != room.id {
        *room = target.clone();
        *room_events = room.events.subscribe();
    }
    *seats = new_seats;
    session.remove_kibitzer(&ticket.sub).await;
    Rebind::Changed
}

// ---------------------------------------------------------------------------
// Session teacher connections
// ---------------------------------------------------------------------------

async fn handle_teacher(
    socket: WebSocket,
    state: SharedState,
    session: Arc<Session>,
    hello: Hello,
) {
    let ticket = hello.ticket;
    let token = new_token();
    if let Some(mode) = hello.bot_override {
        // Session-level so every table (and future ones) uses it.
        session.set_bot_mode(mode).await;
        tracing::info!(event = "bot_mode_set", mode = mode.as_str(), session = %session.id, sub = %ticket.sub, "");
    }

    // The host is a live connection in the roster too (unseated → empty
    // seats), so it can Sit itself by its own token.
    session
        .register_conn(&token, &ticket.sub, &ticket.name, true)
        .await;
    let roster = session.roster_json().await;
    let welcome = json!({
        "t": "welcome",
        "session_id": session.id,
        "name": ticket.name,
        "role": "teacher",
        "seat": null,
        "your_seats": [],
        "is_host": true,
        "token": token,
        "roster": roster,
        "see_all": true,
    })
    .to_string();
    let lobby = session.lobby_json().await;

    let _ = crate::observability::events::record_event(
        &state.db,
        "ws_joined",
        json!({ "sub": ticket.sub, "role": "teacher", "session": session.id }),
    )
    .await;
    for room in session.rooms_snapshot().await {
        crate::bots::ensure_keepalive(room.clone());
    }
    broadcast_roster(&session).await;

    let mut session_events = session.notify.subscribe();
    // Frames for the console only (peek_shot pictures).
    let mut console_events = session.console.subscribe();
    let stage = state.stage.room(&session.id).await;
    let mut stage_events = stage.tx.subscribe();
    // The table the teacher is currently kibitzing, if any ({"t":"kibitz"}).
    let mut kibitz: Option<Arc<Room>> = None;
    let mut kibitz_events: Option<tokio::sync::broadcast::Receiver<String>> = None;

    let stage_snap = {
        let s = stage.state.lock().await;
        crate::stage::worth_sending(&s).then(|| crate::stage::snapshot(&s))
    };
    let mut display_events = session.display.tx.subscribe();
    let mut display_limit = crate::display::RateLimit::default();
    let (mut tx, mut rx) = socket.split();
    if tx.send(Message::Text(welcome)).await.is_err()
        || tx.send(Message::Text(lobby)).await.is_err()
    {
        return;
    }
    if let Some(s) = stage_snap {
        if tx.send(Message::Text(s)).await.is_err() {
            return;
        }
    }
    // The console sees everything on the relay: what it set, and what students sent.
    if !send_display_state(&mut tx, &session, true, None, &[]).await {
        return;
    }
    // The console kibitzes the featured table itself; a connection that said
    // `"watch_featured":true` in its hello (the class recorder) is sent it
    // like a student in the lobby.
    let watch_featured = hello.watch_featured;
    let mut featured = FeaturedFeed::default();
    if watch_featured {
        let want = featured_target(&stage, &session, None).await;
        if !featured.sync(&mut tx, &session, want).await {
            return;
        }
    }

    loop {
        tokio::select! {
            notice = session_events.recv() => {
                match notice {
                    // Asks for a student's screen: nothing for the console.
                    Ok(m) if m.starts_with(crate::sessions::PEEK) => {}
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Any session change → fresh lobby frame. Also how a
                        // closed session wakes us to hang up.
                        if state.rooms.get_session(&session.id).await.is_none() {
                            let _ = tx.send(Message::Text(json!({
                                "t": "event", "kind": "session_closed",
                            }).to_string())).await;
                            break;
                        }
                        let lobby = session.lobby_json().await;
                        if tx.send(Message::Text(lobby)).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            staged = stage_events.recv() => {
                if !forward_stage(&mut tx, &stage, staged).await { break; }
                if watch_featured {
                    let want = featured_target(&stage, &session, None).await;
                    if !featured.sync(&mut tx, &session, want).await { break; }
                }
            }
            got = featured.recv() => {
                if !featured.forward(&mut tx, &session, got).await { break; }
            }
            shown = display_events.recv() => {
                if !forward_display(&mut tx, &session, shown, true, None, &[]).await { break; }
            }
            for_console = console_events.recv() => {
                match for_console {
                    Ok(frame) => {
                        if tx.send(Message::Text(frame.to_string())).await.is_err() { break; }
                    }
                    // A picture missed while behind is gone; the teacher asks again.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => {}
                }
            }
            broadcasted = recv_opt(&mut kibitz_events) => {
                let Some(room) = &kibitz else { continue };
                match broadcasted {
                    Ok(msg) if msg == RESYNC => {
                        let roster = session.roster_json().await;
                        let inner = room.state.lock().await;
                        let snap = snapshot_msg(&room.id, &inner, &roster);
                        drop(inner);
                        if tx.send(Message::Text(snap)).await.is_err() {
                            break;
                        }
                    }
                    Ok(msg) => {
                        if tx.send(Message::Text(msg)).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let roster = session.roster_json().await;
                        let inner = room.state.lock().await;
                        let snap = snapshot_msg(&room.id, &inner, &roster);
                        drop(inner);
                        if tx.send(Message::Text(snap)).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            incoming = rx.next() => {
                let Some(Ok(msg)) = incoming else { break };
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    let _ = tx.send(Message::Text(err_msg("bad_json", "unparseable message"))).await;
                    continue;
                };
                match v["t"].as_str() {
                    Some("display") => {
                        let from = crate::display::Sender { is_host: true, name: &ticket.name, role: "teacher", table: None, seats: &[] };
                        if let Some(err) = relay_display(&session, &from, &v, &mut display_limit).await {
                            if tx.send(Message::Text(err)).await.is_err() { break; }
                        }
                    }
                    // A pairing code for lesson-stage / the presenter page (replaces any earlier one).
                    Some("stage_pair") => {
                        let code = state.stage.pair(&session.id).await;
                        let st = stage.state.lock().await;
                        let reply = json!({ "t": "stage_code", "code": code, "expires_in": crate::stage::CODE_TTL.as_secs(), "presenter": st.presenter_connected }).to_string();
                        drop(st);
                        if tx.send(Message::Text(reply)).await.is_err() { break; }
                    }
                    // Take the stage down for everyone (the presenter can put it back up).
                    Some("stage_end") => {
                        let mut st = stage.state.lock().await;
                        if let Ok(frame) = crate::stage::apply(&mut st, &v) {
                            drop(st);
                            let _ = stage.tx.send(frame);
                        }
                    }
                    // The Present | Screen | Tables | Feature switch: where the whole class looks.
                    Some("stage_focus") => {
                        if let Some(err) = set_stage_focus(&stage, &session, &v).await {
                            if tx.send(Message::Text(err)).await.is_err() { break; }
                        }
                    }
                    // Which of the featured table's hands the class sees.
                    Some("stage_feature_show") => {
                        let mut st = stage.state.lock().await;
                        match crate::stage::set_feature_show(&mut st, &v) {
                            Ok(frame) => {
                                drop(st);
                                let _ = stage.tx.send(frame);
                            }
                            Err(code) => {
                                drop(st);
                                let msg = if code == "not_featuring" { "no table is featured" } else { "show must be a list of N, E, S, W" };
                                if tx.send(Message::Text(err_msg(code, msg))).await.is_err() { break; }
                            }
                        }
                    }
                    // The class video on or off (Zoom session name + participant token).
                    Some("stage_video") => {
                        let mut st = stage.state.lock().await;
                        match crate::stage::set_video(&mut st, &v) {
                            Ok(frames) => {
                                drop(st);
                                for f in frames {
                                    let _ = stage.tx.send(f);
                                }
                            }
                            Err(code) => {
                                drop(st);
                                let _ = tx.send(Message::Text(err_msg(code, "stage_video.video must be {session, token} or null"))).await;
                            }
                        }
                    }
                    Some("kibitz") => {
                        let Some(table_id) = v["table"].as_str() else {
                            let _ = tx.send(Message::Text(err_msg("bad_table", "kibitz.table missing"))).await;
                            continue;
                        };
                        let Some(target) = session.room_by_id(table_id).await else {
                            let _ = tx.send(Message::Text(err_msg("bad_table", "unknown table"))).await;
                            continue;
                        };
                        kibitz_events = Some(target.events.subscribe());
                        kibitz = Some(target.clone());
                        let roster = session.roster_json().await;
                        let inner = target.state.lock().await;
                        let snap = snapshot_msg(&target.id, &inner, &roster);
                        drop(inner);
                        if tx.send(Message::Text(snap)).await.is_err() {
                            break;
                        }
                    }
                    _ => {
                        let reply = handle_teacher_msg(&session, kibitz.as_ref(), &ticket, &v).await;
                        if v["t"].as_str() == Some("remove_table") {
                            drop_missing_feature(&stage, &session).await;
                        }
                        if let Some(reply) = reply {
                            if tx.send(Message::Text(reply)).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    // Host connection gone: drop it from the roster.
    session.remove_conn(&token).await;
    broadcast_roster(&session).await;
    session.notify_lobby();
    tracing::info!(event = "ws_left", sub = %ticket.sub, role = "teacher", session = %session.id, "");
}

// ---------------------------------------------------------------------------
// Screen pictures for the teacher ("peek")
// ---------------------------------------------------------------------------

/// Check a student's `peek_shot` and pass it to the console connections
/// (never stored). Returns an error frame for the student when refused:
/// `bad_peek` (no image / not an image data URL), `too_large` (over
/// `PEEK_MAX_IMAGE`), `stale_peek` (an id not issued to them in the last
/// minute, or answered too often).
fn relay_peek_shot(session: &Session, ticket: &Ticket, token: &str, v: &Value) -> Option<String> {
    let Some(id) = v["id"].as_str() else {
        return Some(err_msg("bad_peek", "peek_shot needs an id"));
    };
    let num = |k: &str| v[k].as_f64().map(Value::from).unwrap_or(Value::Null);
    let ua: String = v["ua"].as_str().unwrap_or("").chars().take(512).collect();
    // The student's page couldn't take the picture: tell the teacher why, not silence.
    let Some(image) = v["image"].as_str() else {
        let why: String = v["error"]
            .as_str()
            .unwrap_or("no picture")
            .chars()
            .take(300)
            .collect();
        tracing::info!(event = "peek_failed", session = %session.id, sub = %ticket.sub, error = %why, ua = %ua, "");
        if !session.accept_peek_shot(id, &ticket.sub) {
            return Some(err_msg("stale_peek", "no such peek, or it's too old"));
        }
        session.to_console(
            json!({ "t": "peek_shot", "sub": ticket.sub, "name": ticket.name, "token": token, "id": id,
                    "image": Value::Null, "error": why, "w": num("w"), "h": num("h"), "dpr": num("dpr"), "ua": ua })
            .to_string(),
        );
        return None;
    };
    if image.len() > crate::sessions::PEEK_MAX_IMAGE {
        return Some(err_msg("too_large", "the picture is over 3 MB"));
    }
    if !image.starts_with("data:image/") {
        return Some(err_msg("bad_peek", "image must be an image data URL"));
    }
    if !session.accept_peek_shot(id, &ticket.sub) {
        tracing::info!(event = "peek_stale", session = %session.id, sub = %ticket.sub, "");
        return Some(err_msg("stale_peek", "no such peek, or it's too old"));
    }
    tracing::info!(event = "peek_shot", session = %session.id, sub = %ticket.sub, bytes = image.len(), ua = %ua, "");
    session.to_console(
        json!({
            "t": "peek_shot",
            "sub": ticket.sub,
            "name": ticket.name,
            "token": token,
            "id": id,
            "image": image,
            "w": num("w"),
            "h": num("h"),
            "dpr": num("dpr"),
            "ua": ua,
        })
        .to_string(),
    );
    None
}

// ---------------------------------------------------------------------------
// The display relay (src/display.rs)
// ---------------------------------------------------------------------------

type WsTx = futures_util::stream::SplitSink<WebSocket, Message>;

/// Check, store and broadcast a client's `display` frame. Returns an error
/// frame for the sender when it's refused.
async fn relay_display(
    session: &Session,
    from: &crate::display::Sender<'_>,
    v: &Value,
    limit: &mut crate::display::RateLimit,
) -> Option<String> {
    if !limit.allow() {
        return Some(err_msg(
            "rate_limited",
            "too many display frames: slow down",
        ));
    }
    let ids: Vec<String> = session
        .rooms_snapshot()
        .await
        .iter()
        .map(|r| r.id.clone())
        .collect();
    let frame = match crate::display::parse(v, from, |id| ids.iter().any(|x| x == id)) {
        Ok(f) => f,
        Err(code) => return Some(err_msg(code, "display frame refused")),
    };
    let mut st = session.display.state.lock().await;
    match crate::display::apply(&mut st, frame) {
        Ok(out) => {
            drop(st);
            let _ = session.display.tx.send(out);
            None
        }
        Err(code) => Some(err_msg(code, "display frame refused")),
    }
}

/// Everything on the relay addressed to this connection (nothing sent when
/// there's nothing). Returns false when the socket is gone.
async fn send_display_state(
    tx: &mut WsTx,
    session: &Session,
    sees_all: bool,
    table: Option<&str>,
    seats: &[Direction],
) -> bool {
    let snap = {
        let st = session.display.state.lock().await;
        crate::display::snapshot_for(
            &st,
            &crate::display::Viewer {
                sees_all,
                table,
                seats,
            },
        )
    };
    match snap {
        Some(s) => tx.send(Message::Text(s)).await.is_ok(),
        None => true,
    }
}

/// Forward one relayed frame if it's addressed to this connection. Returns
/// false when the socket is gone.
async fn forward_display(
    tx: &mut WsTx,
    session: &Session,
    got: Result<String, tokio::sync::broadcast::error::RecvError>,
    sees_all: bool,
    table: Option<&str>,
    seats: &[Direction],
) -> bool {
    match got {
        Ok(frame) => {
            let to = serde_json::from_str::<Value>(&frame)
                .ok()
                .and_then(|v| v["to"].as_str().map(str::to_string))
                .unwrap_or_default();
            if crate::display::reaches(
                &to,
                &crate::display::Viewer {
                    sees_all,
                    table,
                    seats,
                },
            ) {
                return tx.send(Message::Text(frame)).await.is_ok();
            }
            true
        }
        // Fell behind (a burst of chat): resend everything addressed here.
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
            send_display_state(tx, session, sees_all, table, seats).await
        }
        Err(_) => true,
    }
}

// ---------------------------------------------------------------------------
// The stage (src/stage.rs): presenter connection, and forwarding to viewers
// ---------------------------------------------------------------------------

/// Forward one stage broadcast to a viewer. Returns false when the socket is gone.
async fn forward_stage(
    tx: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    stage: &Arc<crate::stage::StageRoom>,
    got: Result<String, tokio::sync::broadcast::error::RecvError>,
) -> bool {
    match got {
        Ok(frame) => tx.send(Message::Text(frame)).await.is_ok(),
        // Fell behind (a burst of strokes): resend the whole stage.
        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
            let snap = {
                let s = stage.state.lock().await;
                crate::stage::snapshot(&s)
            };
            tx.send(Message::Text(snap)).await.is_ok()
        }
        Err(_) => true,
    }
}

// ---------------------------------------------------------------------------
// A featured table (stage focus "feature"): its live play, to everyone else
// ---------------------------------------------------------------------------

/// The table a connection should watch as the featured one: the featured
/// table, unless nothing is featured or the connection plays there.
/// `seated_at` is the table the connection holds seats at (None for someone
/// waiting in the lobby, a kibitzer, or the console).
async fn featured_target(
    stage: &crate::stage::StageRoom,
    session: &Session,
    seated_at: Option<&str>,
) -> Option<Arc<Room>> {
    let table = {
        let s = stage.state.lock().await;
        crate::stage::featured_table(&s)
    }?;
    if seated_at == Some(table.as_str()) {
        return None;
    }
    session.room_by_id(&table).await
}

/// `{"t":"featured","table":ID,"frame":FRAME}`; FRAME is already JSON.
fn featured_frame(table: &str, frame: &str) -> String {
    format!(
        r#"{{"t":"featured","table":{},"frame":{frame}}}"#,
        json!(table)
    )
}

/// One connection's copy of the featured table's stream: a fresh snapshot
/// when it starts (or falls behind), then that table's events, each wrapped
/// in a `featured` frame. Room events carry nothing private to a seat (the
/// snapshot already holds every hand; the display relay and peeks travel on
/// other channels), so they are passed on as they are.
#[derive(Default)]
struct FeaturedFeed {
    room: Option<Arc<Room>>,
    events: Option<tokio::sync::broadcast::Receiver<String>>,
}

impl FeaturedFeed {
    /// Watch `want` (or nothing). Moving off a table sends
    /// `{"t":"featured","table":null}`; starting on one sends its wrapped
    /// snapshot. Returns false when the socket is gone.
    async fn sync<S>(&mut self, tx: &mut S, session: &Session, want: Option<Arc<Room>>) -> bool
    where
        S: futures_util::Sink<Message> + Unpin,
    {
        if self.room.as_ref().map(|r| &r.id) == want.as_ref().map(|r| &r.id) {
            return true;
        }
        if self.room.take().is_some() {
            self.events = None;
            let off = json!({ "t": "featured", "table": null }).to_string();
            if tx.send(Message::Text(off)).await.is_err() {
                return false;
            }
        }
        let Some(room) = want else { return true };
        self.events = Some(room.events.subscribe());
        self.room = Some(room);
        self.send_snapshot(tx, session).await
    }

    async fn send_snapshot<S>(&self, tx: &mut S, session: &Session) -> bool
    where
        S: futures_util::Sink<Message> + Unpin,
    {
        let Some(room) = &self.room else { return true };
        let roster = session.roster_json().await;
        let snap = {
            let inner = room.state.lock().await;
            snapshot_msg(&room.id, &inner, &roster)
        };
        tx.send(Message::Text(featured_frame(&room.id, &snap)))
            .await
            .is_ok()
    }

    /// The next event from the featured table (never, while there is none).
    async fn recv(&mut self) -> Result<String, tokio::sync::broadcast::error::RecvError> {
        recv_opt(&mut self.events).await
    }

    /// Pass one featured-table event on. RESYNC or falling behind sends a
    /// fresh snapshot. Returns false when the socket is gone.
    async fn forward<S>(
        &mut self,
        tx: &mut S,
        session: &Session,
        got: Result<String, tokio::sync::broadcast::error::RecvError>,
    ) -> bool
    where
        S: futures_util::Sink<Message> + Unpin,
    {
        use tokio::sync::broadcast::error::RecvError;
        let Some(room) = &self.room else { return true };
        match got {
            Ok(msg) if msg == RESYNC => self.send_snapshot(tx, session).await,
            Ok(msg) => tx
                .send(Message::Text(featured_frame(&room.id, &msg)))
                .await
                .is_ok(),
            Err(RecvError::Lagged(_)) => self.send_snapshot(tx, session).await,
            Err(RecvError::Closed) => {
                self.events = None;
                true
            }
        }
    }
}

/// The console's `stage_focus`. Featuring checks the table is in this
/// session (`bad_table` otherwise). Returns an error frame for the console.
async fn set_stage_focus(
    stage: &crate::stage::StageRoom,
    session: &Session,
    v: &Value,
) -> Option<String> {
    if v["focus"].as_str() == Some("feature") {
        let known = match v["table"].as_str() {
            Some(t) => session.room_by_id(t).await.is_some(),
            None => false,
        };
        if !known {
            return Some(err_msg(
                "bad_table",
                "stage_focus.table must be a table in this session",
            ));
        }
    }
    let result = {
        let mut st = stage.state.lock().await;
        crate::stage::set_focus(&mut st, v)
    };
    match result {
        Ok(frame) => {
            let _ = stage.tx.send(frame);
            None
        }
        Err(code) => Some(err_msg(
            code,
            match code {
                "bad_show" => "show must be a list of N, E, S, W",
                "bad_table" => "stage_focus.table must be a table in this session",
                _ => "stage_focus.focus must be present, screen, tables or feature",
            },
        )),
    }
}

/// If the featured table is no longer in the session (the teacher removed
/// it), the class goes back to their tables, with the usual focus event.
async fn drop_missing_feature(stage: &crate::stage::StageRoom, session: &Session) {
    let Some(table) = ({
        let s = stage.state.lock().await;
        crate::stage::featured_table(&s)
    }) else {
        return;
    };
    if session.room_by_id(&table).await.is_some() {
        return;
    }
    let ev = {
        let mut s = stage.state.lock().await;
        crate::stage::unfeature(&mut s, &table)
    };
    if let Some(ev) = ev {
        let _ = stage.tx.send(ev);
    }
}

/// lesson-stage (or the browser presenter page), joined with a pairing code.
/// Everything it sends is a stage_* frame; each is applied to the session's
/// stage and broadcast to every connection in the session.
async fn handle_presenter(mut socket: WebSocket, state: SharedState, code: String) {
    let Some(session_id) = state.stage.session_for(&code).await else {
        let _ = socket
            .send(Message::Text(err_msg(
                "bad_code",
                "that pairing code isn't current — get a new one from the console",
            )))
            .await;
        return;
    };
    if state.rooms.get_session(&session_id).await.is_none() {
        let _ = socket
            .send(Message::Text(err_msg(
                "unknown_session",
                "the class session has ended",
            )))
            .await;
        return;
    }
    let stage = state.stage.room(&session_id).await;
    let welcome = {
        let mut s = stage.state.lock().await;
        s.presenters += 1;
        s.presenter_connected = true;
        json!({ "t": "stage_welcome", "session_id": session_id, "stage": serde_json::from_str::<Value>(&crate::stage::snapshot(&s)).unwrap_or(Value::Null) }).to_string()
    };
    let _ = stage
        .tx
        .send(json!({ "t": "stage_ev", "kind": "presenter", "connected": true }).to_string());
    tracing::info!(event = "stage_presenter_joined", session = %session_id, "");
    let (mut tx, mut rx) = socket.split();
    if tx.send(Message::Text(welcome)).await.is_err() {
        return;
    }
    let mut ping = tokio::time::interval(std::time::Duration::from_secs(25));
    loop {
        tokio::select! {
            _ = ping.tick() => {
                if state.rooms.get_session(&session_id).await.is_none() {
                    let _ = tx.send(Message::Text(json!({ "t": "event", "kind": "session_closed" }).to_string())).await;
                    break;
                }
                if tx.send(Message::Text(json!({ "t": "ping" }).to_string())).await.is_err() { break; }
            }
            incoming = rx.next() => {
                let Some(Ok(msg)) = incoming else { break };
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    let _ = tx.send(Message::Text(err_msg("bad_json", "unparseable message"))).await;
                    continue;
                };
                if v["t"] == "pong" { continue; }
                let result = { let mut s = stage.state.lock().await; crate::stage::apply(&mut s, &v) };
                match result {
                    Ok(frame) => { let _ = stage.tx.send(frame); }
                    Err(code) => {
                        if tx.send(Message::Text(err_msg(code, "stage message rejected"))).await.is_err() { break; }
                    }
                }
            }
        }
    }
    let still = {
        let mut s = stage.state.lock().await;
        s.presenters = s.presenters.saturating_sub(1);
        s.presenter_connected = s.presenters > 0;
        s.presenter_connected
    };
    let _ = stage
        .tx
        .send(json!({ "t": "stage_ev", "kind": "presenter", "connected": still }).to_string());
    tracing::info!(event = "stage_presenter_left", session = %session_id, "");
}

/// Await a broadcast on an optional receiver; pends forever when there is
/// none (so the select! arm simply never fires).
async fn recv_opt(
    rx: &mut Option<tokio::sync::broadcast::Receiver<String>>,
) -> Result<String, tokio::sync::broadcast::error::RecvError> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

/// Teacher control messages. Returns an error frame for this client only;
/// state changes announce themselves via broadcasts / lobby refreshes.
/// The session-control frames a seated host (owner) may send in addition to the
/// player frames (bid/play/undo/pong) — the same ones the console uses. Anything
/// not listed here falls through to the normal player message handler.
fn is_host_control(v: &Value) -> bool {
    matches!(
        v["t"].as_str(),
        Some("load_boards")
            | Some("goto_board")
            | Some("next_board")
            | Some("prev_board")
            | Some("open_boards")
            | Some("force_advance")
            | Some("claim_ruling")
            | Some("seat_students")
            | Some("wait_to_seat")
            | Some("add_tables")
            | Some("set_seat_policy")
            | Some("set_bot_mode")
            | Some("set_board_mode")
            | Some("seat_hot")
            | Some("pause_bots")
            | Some("assign_seat")
            | Some("boot")
            | Some("kick")
            | Some("set_pass_sides")
            | Some("reseat_all")
            | Some("remove_table")
            | Some("peek")
    )
}

async fn handle_teacher_msg(
    session: &Arc<Session>,
    kibitz: Option<&Arc<Room>>,
    ticket: &Ticket,
    v: &Value,
) -> Option<String> {
    match v["t"].as_str() {
        Some("pong") => None,
        Some("open_boards") => {
            let Some(count) = v["count"].as_u64() else {
                return Some(err_msg("bad_count", "open_boards.count missing"));
            };
            let open = session.open_boards_to(count as usize).await;
            let total = session.deck_status().await.2;
            // Tell every table (players see "next board available"). Nothing
            // auto-advances: since ready-up was retired the host paces each
            // table with force_advance.
            let rooms = session.rooms_snapshot().await;
            for room in &rooms {
                room.broadcast(
                    json!({
                        "t": "event",
                        "table_id": room.id,
                        "kind": "boards_open",
                        "open": open,
                        "total": total,
                    })
                    .to_string(),
                );
            }
            session.notify_lobby();
            None
        }
        // ---- Runtime deal source + lockstep board navigation (Shark model,
        // roadmap §Phase 3.1). All force EVERY table together. ----
        Some("load_boards") => {
            let Some(pbn) = v["boards_pbn"].as_str() else {
                return Some(err_msg("bad_pbn", "load_boards.boards_pbn missing"));
            };
            let boards = match crate::sessions::parse_boards(pbn) {
                Ok(b) => b,
                Err(e) => return Some(err_msg("bad_pbn", &e)),
            };
            let label = v["label"].as_str().map(|s| s.to_string());
            // Optional board mode (the client's "play the hand after bidding"
            // choice, carried through the solo→served upgrade). Absent → keep
            // the session's current mode.
            let mode = v["mode"].as_str().and_then(crate::rooms::BoardMode::parse);
            // Optional: play the file's opening lead (absent → unchanged).
            if let Some(on) = v["lead"].as_bool() {
                session.set_file_lead(on).await;
            }
            match session.load_boards(boards, label, mode).await {
                Ok(_) => None,
                Err(e) => Some(err_msg("rejected", &e)),
            }
        }
        // Flip the board mode LIVE (bid-and-play ↔ bid-only) without touching the
        // deck or board number. Phase is derived from board_mode, so a mid-auction
        // change transitions into play at auction end, and an already-complete
        // bid-only board re-folds into Play. Resync so seated players see it.
        Some("set_board_mode") => {
            let Some(mode) = v["mode"].as_str().and_then(crate::rooms::BoardMode::parse) else {
                return Some(err_msg(
                    "bad_mode",
                    "set_board_mode.mode missing or invalid",
                ));
            };
            let t0 = std::time::Instant::now();
            session.set_board_mode(mode).await;
            // Optional: play the file's opening lead (absent → unchanged).
            if let Some(on) = v["lead"].as_bool() {
                session.set_file_lead(on).await;
            }
            for room in session.rooms_snapshot().await {
                room.broadcast_resync();
            }
            // a teacher waited 8 s for this to show (2026-12-23): say how long it took
            tracing::info!(event = "board_mode_set", session = %session.id, mode = mode.as_str(), ms = t0.elapsed().as_millis() as u64, "");
            None
        }
        // Where each board's hot seat (the lesson's hand) goes: see hot_seat.rs.
        Some("seat_hot") => {
            let Some(to) = v["seat"].as_str().and_then(crate::hot_seat::SeatHot::parse) else {
                return Some(err_msg("bad_seat", "seat_hot.seat missing or invalid"));
            };
            session.set_seat_hot(to).await;
            None
        }
        Some("goto_board") => {
            let Some(n) = v["index"].as_u64() else {
                return Some(err_msg("bad_index", "goto_board.index missing"));
            };
            if !session.loaded().await {
                return Some(err_msg("no_set", "no deal set loaded"));
            }
            session.goto_board(n as usize).await;
            None
        }
        Some("next_board") => {
            if !session.loaded().await {
                return Some(err_msg("no_set", "no deal set loaded"));
            }
            session.next_board().await;
            None
        }
        Some("prev_board") => {
            if !session.loaded().await {
                return Some(err_msg("no_set", "no deal set loaded"));
            }
            session.prev_board().await;
            None
        }
        Some("force_advance") => {
            // A seated host may send bare `{t:"force_advance"}` — default to
            // the session's first table when none is named.
            let room = match v["table"].as_str() {
                Some(id) => session.room_by_id(id).await,
                None => session.rooms_snapshot().await.first().cloned(),
            };
            let Some(room) = room else {
                return Some(err_msg("bad_table", "force_advance.table unknown"));
            };
            if session.advance(&room).await {
                None
            } else {
                Some(err_msg("rejected", "no more boards"))
            }
        }
        Some("claim_ruling") => {
            // The teacher's claim for a seat at one table: "claimable",
            // "makable" or "all" are worked out in the console's browser and
            // arrive here as a trick count. A director's ruling — unchecked.
            let room = match v["table"].as_str() {
                Some(id) => session.room_by_id(id).await,
                None => session.rooms_snapshot().await.first().cloned(),
            };
            let Some(room) = room else {
                return Some(err_msg("bad_table", "claim_ruling.table unknown"));
            };
            let Some(seat) = v["seat"]
                .as_str()
                .and_then(|s| s.chars().next())
                .and_then(Direction::from_char)
            else {
                return Some(err_msg("bad_claim", "claim_ruling.seat missing"));
            };
            let Some((tricks, plays_seen)) = claim_numbers(v) else {
                return Some(err_msg("bad_claim", "claim needs tricks and plays_seen"));
            };
            crate::claims::make_claim(
                &room,
                crate::claims::ClaimRequest {
                    seat,
                    tricks,
                    plays_seen,
                    ruling: true,
                },
            )
            .await
            .err()
            .map(|r| err_msg(r.code, &r.msg))
        }
        // ---- Dynamic tables + lobby (roadmap §Phase 3.2) ----
        Some("seat_students") => {
            for room in session.seat_students().await {
                let inner = room.state.lock().await;
                let ev = seats_event(&room, &inner);
                drop(inner);
                room.broadcast(ev);
                session.seats_changed(&room).await;
                crate::bots::kick(room.clone());
            }
            broadcast_roster(session).await;
            session.notify_recheck();
            session.notify_lobby();
            None
        }
        // Everyone seated again under the current seat policy (changing the
        // policy never reseats by itself).
        Some("reseat_all") => {
            let changed = session.reseat_all().await;
            for room in changed {
                let inner = room.state.lock().await;
                let ev = seats_event(&room, &inner);
                drop(inner);
                room.broadcast(ev);
                session.seats_changed(&room).await;
                crate::bots::kick(room.clone());
            }
            broadcast_roster(session).await;
            session.notify_recheck();
            session.notify_lobby();
            None
        }
        Some("remove_table") => {
            let Some(table) = v["table"].as_str() else {
                return Some(err_msg("bad_table", "remove_table.table missing"));
            };
            match session.remove_table(table).await {
                Ok(_) => {
                    broadcast_roster(session).await;
                    None
                }
                Err(e) => Some(err_msg("rejected", &e)),
            }
        }
        // A picture of a student's screen: the student's browser takes it and
        // sends `peek_shot`, which comes back to the console only.
        //   {t:"peek", table, seat} (whoever sits there), {t:"peek", token}
        //   (a roster token) or {t:"peek", sub} (the lobby's)
        Some("peek") => {
            let at = v["seat"]
                .as_str()
                .and_then(|s| s.chars().next())
                .and_then(Direction::from_char);
            let sub = match (
                v["table"].as_str(),
                at,
                v["token"].as_str(),
                v["sub"].as_str(),
            ) {
                (Some(table), Some(seat), _, _) => session.sub_at_seat(table, seat).await,
                (_, _, Some(tok), _) => session.sub_of_token(tok).await,
                (_, _, None, Some(sub)) => Some(sub.to_string()),
                _ => None,
            };
            let Some(sub) = sub else {
                return Some(err_msg("bad_peek", "peek needs a student's token or sub"));
            };
            let asked = session.request_peek(&sub).await;
            tracing::info!(event = "peek_asked", session = %session.id, sub = %sub, ok = asked.is_ok(), "");
            match asked {
                Ok(id) => Some(
                    json!({
                        "t": "peek_sent",
                        "id": id,
                        "sub": sub,
                        "token": v["token"],
                    })
                    .to_string(),
                ),
                Err("rate_limited") => Some(err_msg(
                    "rate_limited",
                    "asked for that screen a moment ago: wait a little",
                )),
                Err(code) => Some(err_msg(code, "that student isn't connected")),
            }
        }
        Some("wait_to_seat") => {
            session.set_wait_to_seat(v["on"].as_bool().unwrap_or(false));
            None
        }
        Some("add_tables") => {
            let count = v["count"].as_u64().unwrap_or(1).clamp(1, 20) as usize;
            session.add_tables(count).await;
            None
        }
        Some("set_seat_policy") => {
            let Some(policy) = v["policy"]
                .as_str()
                .and_then(crate::sessions::SeatPolicy::from_key)
            else {
                return Some(err_msg("bad_policy", "unknown seat policy"));
            };
            session.set_seat_policy(policy);
            None
        }
        Some("set_bot_mode") => {
            let Some(mode) = v["mode"].as_str().and_then(crate::rooms::BotMode::parse) else {
                return Some(err_msg("bad_mode", "unknown bot mode"));
            };
            session.set_bot_mode(mode).await;
            None
        }
        Some("pause_bots") => {
            let on = v["on"].as_bool().unwrap_or(true);
            session.set_bots_paused(on).await;
            // Tell every connection (seated players included) so the host's
            // toggle reflects the state and undo switches to step-back mode.
            let frame = json!({ "t": "event", "kind": "bots_paused", "on": on }).to_string();
            for room in session.rooms_snapshot().await {
                room.broadcast(frame.clone());
            }
            None
        }
        // One table's own bot switch, over the master: {t:"table_bots", table, on:true|false|null}
        // (null: follow the master again). Pressing the master resyncs every table.
        Some("table_bots") => {
            let Some(room) = (match v["table"].as_str() {
                Some(id) => session.room_by_id(id).await,
                None => None,
            }) else {
                return Some(err_msg("no_table", "name a table"));
            };
            let on = v["on"].as_bool();
            session.set_table_bots(&room, on).await;
            let frame = json!({ "t": "event", "kind": "bots_paused", "on": room.bots_stopped() })
                .to_string();
            room.broadcast(frame);
            None
        }
        // Seat/token-addressed host seat control (friends-table model):
        //   {t:"assign_seat", table?, seat:<dir|null>, from?:<dir>, token?:<str>}
        //   move : from + seat        vacate : from + seat:null
        //   place: token + seat       (Sit self = own token)
        //   to another table: from_table + from + table + seat
        //   from the lobby: sub + table + seat
        // `boot` is a thin alias for vacate: {t:"boot", table?, seat:<dir>}.
        Some("assign_seat") | Some("boot") => {
            let parse_dir = |val: &Value| {
                val.as_str()
                    .and_then(|s| s.chars().next())
                    .and_then(Direction::from_char)
            };
            let table = v["table"].as_str();
            let (target, from, token) = if v["t"] == "boot" {
                // boot{seat} vacates that seat.
                (None, parse_dir(&v["seat"]), None)
            } else {
                (
                    parse_dir(&v["seat"]),
                    parse_dir(&v["from"]),
                    v["token"].as_str(),
                )
            };
            // Vacate target: `bot:true` = Seat a bot; else Remove → EMPTY (open,
            // game pauses on that seat until filled).
            let seat_bot = v["bot"].as_bool().unwrap_or(false);
            // The console's drags: a person to another table (`from_table` +
            // `from`), or someone in the lobby (`sub`) to a seat.
            let moved = match (v["from_table"].as_str(), v["sub"].as_str(), table, target) {
                (Some(ft), _, Some(t), Some(seat)) => {
                    let Some(from) = from else {
                        return Some(err_msg("bad_seat", "assign_seat.from missing"));
                    };
                    session.move_seat((ft, from), (t, seat)).await
                }
                (None, Some(sub), Some(t), Some(seat)) => {
                    session.seat_from_lobby(t, seat, sub).await
                }
                _ => {
                    session
                        .assign_seat(table, target, from, token, seat_bot)
                        .await
                }
            };
            match moved {
                Ok(changed) => {
                    for room in changed {
                        let inner = room.state.lock().await;
                        let ev = seats_event(&room, &inner);
                        drop(inner);
                        room.broadcast(ev);
                        session.seats_changed(&room).await;
                        // A filled/bot seat may unblock the table; an empty seat
                        // pauses it (the driver no-ops on an empty seat).
                        crate::bots::kick(room.clone());
                    }
                    broadcast_roster(session).await;
                    session.notify_recheck();
                    session.notify_lobby();
                    None
                }
                Err(e) => Some(err_msg("rejected", &e)),
            }
        }
        // Uninvite/kick: remove a person from the table entirely (by token).
        Some("kick") => {
            let Some(token) = v["token"].as_str() else {
                return Some(err_msg("bad_kick", "kick needs a connection token"));
            };
            match session.kick(token).await {
                Ok(changed) => {
                    for room in changed {
                        let inner = room.state.lock().await;
                        let ev = seats_event(&room, &inner);
                        drop(inner);
                        room.broadcast(ev);
                        session.seats_changed(&room).await;
                        crate::bots::kick(room.clone());
                    }
                    broadcast_roster(session).await;
                    session.notify_recheck();
                    session.notify_lobby();
                    None
                }
                Err(e) => Some(err_msg("rejected", &e)),
            }
        }
        // PassBot: set which sides' bots always pass, e.g. {sides:["EW"]}.
        Some("set_pass_sides") => {
            let mut sides = std::collections::HashSet::new();
            if let Some(arr) = v["sides"].as_array() {
                for s in arr {
                    if let Some(side) = s.as_str().and_then(crate::sessions::Side::from_key) {
                        sides.insert(side);
                    }
                }
            }
            session.set_pass_sides(sides).await;
            // Re-broadcast seats (carry the new pass_sides) and re-kick so a
            // now-passing bot acts (or a no-longer-passing one bids via BBA).
            for room in session.rooms_snapshot().await {
                // Drop the cached BBA prediction: it may have been built while a
                // side was passing (its calls[0] could be that pass), and the
                // continuation prefix guard won't catch it once we switch off.
                *room.bba_cache.lock().await = None;
                let inner = room.state.lock().await;
                let ev = seats_event(&room, &inner);
                drop(inner);
                room.broadcast(ev);
                crate::bots::kick(room.clone());
            }
            session.notify_recheck();
            None
        }
        // The teacher makes the call or plays the card for the seat on turn at
        // a table (`table`, else the kibitzed one): a bot that strays from the
        // lesson (pause the bots, play the card, resume), or an absent player.
        //   {t:"bid", table?, call}   {t:"play", table?, card}
        Some("bid") | Some("play") => {
            let room = match v["table"].as_str() {
                Some(id) => session.room_by_id(id).await,
                None => kibitz.cloned(),
            };
            let Some(room) = room else {
                return Some(err_msg("no_table", "name a table to bid or play for"));
            };
            let (turn, bot_seat) = {
                let inner = room.state.lock().await;
                let f = inner.table.fold();
                let turn = f.next_to_act;
                let bot = turn.is_some_and(|t| crate::bots::is_bot_seat(&inner, &f, t));
                (turn, bot)
            };
            let Some(turn) = turn else {
                return Some(err_msg("rejected", "no one is on turn"));
            };
            // Overriding a bot (Shark): this table's bots stop until the
            // teacher starts them again here, or presses the master.
            if bot_seat && !room.bots_stopped() {
                session.set_table_bots(&room, Some(false)).await;
                room.broadcast(
                    json!({ "t": "event", "kind": "bots_paused", "on": true }).to_string(),
                );
            }
            handle_client_msg(&room, Some(session), ticket, &[turn], v).await
        }
        Some("undo") => {
            // Teacher undo applies to the kibitzed table.
            let Some(room) = kibitz else {
                return Some(err_msg("no_table", "kibitz a table before undoing"));
            };
            handle_client_msg(room, Some(session), ticket, &[], v).await
        }
        _ => Some(err_msg("unknown", "unknown message type")),
    }
}

// ---------------------------------------------------------------------------
// Demo room (dev): pre-session behavior, unchanged
// ---------------------------------------------------------------------------

async fn handle_demo(socket: WebSocket, state: SharedState, hello: Hello) {
    let ticket = hello.ticket;
    let room = state.rooms.demo_room().await;

    // Testing convenience: hello{"bot":"random"|"rules"} flips the whole
    // room to that backend (sticky; absent field leaves the mode untouched).
    if let Some(mode) = hello.bot_override {
        room.set_bot_mode(mode);
        tracing::info!(event = "bot_mode_set", mode = mode.as_str(), room = %room.id, sub = %ticket.sub, "");
    }
    let bot_mode = room.bot_mode().as_str();
    let token = new_token();
    // The demo room has no session/host; roster is empty (dev harness only).
    let demo_roster = json!([]);

    let (seat, welcome, snapshot, seats_ev) = {
        let mut inner = room.state.lock().await;
        let seat = inner.seat_or_rebind(&ticket.sub, &ticket.name);
        let your_seats: Vec<String> = seat.iter().map(|s| s.to_char().to_string()).collect();
        let welcome = json!({
            "t": "welcome",
            "table_id": room.id,
            "name": ticket.name,
            "role": ticket.role,
            "seat": your_seats.first(),
            "your_seats": your_seats,
            "is_host": ticket.role == "teacher",
            "token": token,
            "roster": demo_roster,
            "bot_mode": bot_mode,
        })
        .to_string();
        let snapshot = snapshot_msg(&room.id, &inner, &demo_roster);
        let seats_ev = seats_event(&room, &inner);
        (seat, welcome, snapshot, seats_ev)
    };
    // Demo tracks a single seat as a one-element slice for handle_client_msg.
    let seats: Vec<Direction> = seat.into_iter().collect();

    let _ = crate::observability::events::record_event(
        &state.db,
        "ws_joined",
        json!({ "sub": ticket.sub, "seat": seat.map(|s| s.to_char().to_string()), "room": room.id }),
    )
    .await;
    room.broadcast(seats_ev);
    // Watchdog so bot takeover of a later-disconnected seat fires without
    // another human action, plus an immediate kick for this join.
    crate::bots::ensure_keepalive(room.clone());
    crate::bots::kick(room.clone());

    let mut events = room.events.subscribe();
    let (mut tx, mut rx) = socket.split();
    if tx.send(Message::Text(welcome)).await.is_err() {
        return;
    }
    if tx.send(Message::Text(snapshot)).await.is_err() {
        return;
    }

    // Main loop: interleave room broadcasts with this client's messages.
    loop {
        tokio::select! {
            broadcasted = events.recv() => {
                match broadcasted {
                    // RESYNC is an internal marker (never sent to clients):
                    // each connection rebuilds its own snapshot frame here.
                    Ok(msg) if msg == RESYNC => {
                        let inner = room.state.lock().await;
                        let snap = snapshot_msg(&room.id, &inner, &demo_roster);
                        drop(inner);
                        if tx.send(Message::Text(snap)).await.is_err() {
                            break;
                        }
                    }
                    Ok(msg) => {
                        if tx.send(Message::Text(msg)).await.is_err() {
                            break;
                        }
                    }
                    // Lagged: resync with a fresh snapshot.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let inner = room.state.lock().await;
                        let snap = snapshot_msg(&room.id, &inner, &demo_roster);
                        drop(inner);
                        if tx.send(Message::Text(snap)).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            incoming = rx.next() => {
                let Some(Ok(msg)) = incoming else { break };
                let Message::Text(text) = msg else { continue };
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    let _ = tx.send(Message::Text(err_msg("bad_json", "unparseable message"))).await;
                    continue;
                };
                if let Some(reply) = handle_client_msg(&room, None, &ticket, &seats, &v).await {
                    if tx.send(Message::Text(reply)).await.is_err() {
                        break;
                    }
                }
            }
        }
    }

    // Socket gone: mark the seat disconnected. The seat stays bound to this
    // sub (a reconnect rebinds it); after the zombie-seat grace period the
    // keepalive-kicked bot driver plays for it (rooms::seat_bot_controlled).
    {
        let mut inner = room.state.lock().await;
        inner.mark_disconnected(&ticket.sub);
        let ev = seats_event(&room, &inner);
        drop(inner);
        room.broadcast(ev);
    }
    tracing::info!(event = "ws_left", sub = %ticket.sub, room = %room.id, "");
}

/// The parsed hello frame: the verified ticket plus protocol options.
struct Hello {
    ticket: Ticket,
    /// Set iff the hello carried `"bot":"random"` or `"bot":"rules"`
    /// (testing convenience: switches the table's bot backend, skipping
    /// BBA/BEN — see `rooms::BotMode`).
    bot_override: Option<crate::rooms::BotMode>,
    /// Set iff the hello carried `"as_player": true`. Lets the session OWNER
    /// (or a teacher-role ticket) join as a seated player — host-as-player —
    /// instead of the see-all controller. A seated owner still holds the host
    /// control frames from their seat (see handle_player).
    as_player: bool,
    /// Optional `"seat":"N|E|S|W"` — the `?seat=` invite link. Under Manual
    /// policy a free requested seat is taken directly instead of waiting.
    requested_seat: Option<Direction>,
    /// Set iff the hello carried `"watch_featured": true`: a console
    /// connection (the class recorder) that is sent a featured table's play
    /// like a student in the lobby. Players get it regardless.
    watch_featured: bool,
}

/// What the first frame asked for.
enum First {
    Hello(Hello),
    /// `{"t":"hello","stage_code":"123456"}` — a stage presenter.
    Presenter(String),
}

async fn wait_for_hello(socket: &mut WebSocket, state: &SharedState) -> Option<First> {
    let msg = socket.recv().await?.ok()?;
    let Message::Text(text) = msg else {
        let _ = socket
            .send(Message::Text(err_msg(
                "expected_hello",
                "first frame must be hello",
            )))
            .await;
        return None;
    };
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            let _ = socket
                .send(Message::Text(err_msg("bad_json", "unparseable hello")))
                .await;
            return None;
        }
    };
    if v["t"] != "hello" {
        let _ = socket
            .send(Message::Text(err_msg(
                "expected_hello",
                "first frame must be hello",
            )))
            .await;
        return None;
    }
    if let Some(code) = v["stage_code"].as_str() {
        return Some(First::Presenter(code.to_string()));
    }
    let Some(token) = v["ticket"].as_str() else {
        let _ = socket
            .send(Message::Text(err_msg("no_ticket", "hello.ticket missing")))
            .await;
        return None;
    };
    match verify_ticket(token, &state.ticket_secret) {
        Ok(ticket) => Some(First::Hello(Hello {
            ticket,
            bot_override: v["bot"].as_str().and_then(crate::rooms::BotMode::parse),
            as_player: v["as_player"].as_bool().unwrap_or(false),
            watch_featured: v["watch_featured"].as_bool().unwrap_or(false),
            requested_seat: v["seat"]
                .as_str()
                .and_then(|s| s.chars().next())
                .and_then(Direction::from_char),
        })),
        Err(e) => {
            let _ = socket
                .send(Message::Text(err_msg("bad_ticket", &e.to_string())))
                .await;
            None
        }
    }
}

/// Apply one client message to the room. Returns an error frame to send back
/// to *this* client only (successful actions broadcast to the whole room).
/// `session` is None for the demo room (no board rounds there).
async fn handle_client_msg(
    room: &Arc<Room>,
    session: Option<&Arc<Session>>,
    ticket: &Ticket,
    seats: &[Direction],
    v: &Value,
) -> Option<String> {
    match v["t"].as_str() {
        Some("pong") => None,
        // Host-only frames are routed away for hosts; if a non-host sends one
        // it lands here → refuse.
        Some("assign_seat")
        | Some("boot")
        | Some("force_advance")
        | Some("kick")
        | Some("set_pass_sides")
        | Some("reseat_all")
        | Some("remove_table") => Some(err_msg("not_host", "seat management is host-only")),
        Some("peek") => Some(err_msg("not_host", "peeking is for the teacher")),
        Some("claim_ruling") => Some(err_msg("not_host", "claim rulings are host-only")),
        // Stepping away: the seat stays theirs, a bot plays it until they're back.
        Some("away") => {
            let on = v["on"].as_bool().unwrap_or(true);
            let mut inner = room.state.lock().await;
            if !inner.set_away(&ticket.sub, on) {
                return None;
            }
            let ev = seats_event(room, &inner);
            drop(inner);
            room.broadcast(ev);
            if let (false, Some(session)) = (on, session) {
                // back on a board nobody has touched: the hot seat may be theirs
                session.seats_changed(room).await;
            }
            room.notify_session_lobby();
            crate::bots::kick(room.clone());
            None
        }
        Some("claim") => {
            if seats.is_empty() {
                return Some(err_msg("not_seated", "kibitzers cannot claim"));
            }
            let Some((tricks, plays_seen)) = claim_numbers(v) else {
                return Some(err_msg("bad_claim", "claim needs tricks and plays_seen"));
            };
            // The claiming seat: the one named, else the sender's own. A
            // declarer-side controller may claim for declarer or dummy (both
            // see the same two hands).
            let seat = match v["seat"].as_str() {
                Some(s) => match s.chars().next().and_then(Direction::from_char) {
                    Some(d) => d,
                    None => return Some(err_msg("bad_claim", "unknown seat")),
                },
                None => seats[0],
            };
            let entitled = seats.contains(&seat) || {
                let inner = room.state.lock().await;
                inner.table.fold().contract.as_ref().is_some_and(|c| {
                    (seat == c.declarer || seat == c.dummy())
                        && seats.contains(&inner.declarer_side_controller(
                            c.declarer,
                            true,
                            std::time::Instant::now(),
                        ))
                })
            };
            if !entitled {
                return Some(err_msg("rejected", "you can only claim for your own side"));
            }
            crate::claims::make_claim(
                room,
                crate::claims::ClaimRequest {
                    seat,
                    tricks,
                    plays_seen,
                    ruling: false,
                },
            )
            .await
            .err()
            .map(|r| err_msg(r.code, &r.msg))
        }
        Some("bid") => {
            if seats.is_empty() {
                return Some(err_msg("not_seated", "kibitzers cannot bid"));
            }
            let Some(call) = v["call"].as_str().and_then(Call::from_pbn) else {
                return Some(err_msg("bad_call", "unrecognized call"));
            };
            let mut inner = room.state.lock().await;
            if inner.board_mode == crate::rooms::BoardMode::PlayOnly {
                return Some(err_msg(
                    "play_only",
                    "the auction is automatic on this board",
                ));
            }
            // Membership turn-auth: bid as whichever of our seats is on turn.
            let Some(turn_seat) = inner.table.fold().next_to_act else {
                return Some(err_msg("rejected", "the auction is over"));
            };
            if !seats.contains(&turn_seat) {
                return Some(err_msg("rejected", "not your turn to call"));
            }
            match inner.table.apply(Action::Call {
                seat: turn_seat,
                call: call.clone(),
            }) {
                Ok(seq) => {
                    inner.human_acted = true;
                    let ev = json!({
                        "t": "event",
                        "table_id": room.id,
                        "seq": seq,
                        "kind": "bid_made",
                        "seat": turn_seat.to_char().to_string(),
                        "call": call.to_pbn(),
                        "next_to_act": inner.table.fold().next_to_act.map(|d| d.to_char().to_string()),
                    })
                    .to_string();
                    // A 4th pass completes a passed-out board.
                    let complete = board_complete_msg(&room.id, &inner);
                    drop(inner);
                    room.broadcast(ev);
                    if let Some(complete) = complete {
                        room.broadcast(complete);
                        // A finished board reveals the original deal for review
                        // (snapshot shows the complete state) — push a fresh
                        // snapshot to everyone.
                        room.broadcast_resync();
                    }
                    room.notify_session_lobby();
                    crate::bots::kick(room.clone());
                    None
                }
                Err(e) => Some(err_msg("rejected", &e)),
            }
        }
        Some("play") => {
            if seats.is_empty() {
                return Some(err_msg("not_seated", "kibitzers cannot play"));
            }
            let Some(card) = v["card"].as_str().and_then(parse_card) else {
                return Some(err_msg("bad_card", "unrecognized card"));
            };
            let mut inner = room.state.lock().await;
            if inner.board_mode == crate::rooms::BoardMode::BidOnly {
                return Some(err_msg(
                    "bid_only",
                    "this board ends at the contract — no cardplay",
                ));
            }
            // Server-authoritative seat resolution: a play always targets the
            // seat on turn. The sender is entitled if they occupy that seat
            // (membership — multi-seat), or if they control the declarer side
            // and the seat on turn is a declarer-side seat (declarer plays
            // dummy's cards; a human dummy plays the hand for a bot declarer).
            let f = inner.table.fold();
            let Some(turn_seat) = f.next_to_act else {
                return Some(err_msg("rejected", "no one is on turn"));
            };
            let entitled = seats.contains(&turn_seat)
                || f.contract.as_ref().is_some_and(|c| {
                    (turn_seat == c.declarer || turn_seat == c.dummy())
                        && seats.contains(&inner.declarer_side_controller(
                            c.declarer,
                            true,
                            std::time::Instant::now(),
                        ))
                });
            if !entitled {
                return Some(err_msg("rejected", "not your turn"));
            }
            match inner.apply(Action::Play {
                seat: turn_seat,
                card,
            }) {
                Ok(seq) => {
                    inner.human_acted = true;
                    let f = inner.table.fold();
                    // A trick just completed iff this play was a trick's 4th
                    // card: the current trick is now empty (or play is done).
                    let trick_just_completed = match &f.current_trick {
                        None => true,
                        Some((_, plays)) => plays.is_empty(),
                    };
                    let trick_winner = f
                        .completed_tricks
                        .last()
                        .filter(|_| trick_just_completed)
                        .map(|(_, _, w)| w.to_char().to_string());
                    let ev = json!({
                        "t": "event",
                        "table_id": room.id,
                        "seq": seq,
                        "kind": "card_played",
                        "seat": turn_seat.to_char().to_string(),
                        "card": v["card"].as_str(),
                        "next_to_act": f.next_to_act.map(|d| d.to_char().to_string()),
                        "trick_winner": trick_winner,
                        "tricks": { "ns": f.tricks_ns, "ew": f.tricks_ew },
                    })
                    .to_string();
                    // Note: the old opening-lead resync (dummy reveal) is gone —
                    // hands are un-redacted now, so the opening lead is an
                    // ordinary card_played with no visibility change.
                    let complete = board_complete_msg(&room.id, &inner);
                    drop(inner);
                    room.broadcast(ev);
                    if let Some(complete) = complete {
                        room.broadcast(complete);
                        // A finished board reveals the original deal for review
                        // (snapshot shows the complete state) — push a fresh
                        // snapshot to everyone.
                        room.broadcast_resync();
                    }
                    room.notify_session_lobby();
                    crate::bots::kick(room.clone());
                    None
                }
                Err(e) => Some(err_msg("rejected", &e)),
            }
        }
        Some("undo") => {
            // Unlimited, any-actor undo (Shark-style) per the project plan;
            // per-table policy knobs come with teacher sessions.
            //
            // Two shapes:
            //   {t:"undo", to_seq:N} — explicit rewind to seq N (unchanged;
            //     used by teacher/kibitz paths).
            //   {t:"undo"}           — rewind to the last human action: the
            //     state just before the most recent bid/play by a seat that a
            //     human currently occupies, so the table waits on that human
            //     instead of a bot instantly replaying a single-ply undo. Any
            //     human at the table may trigger it (table-wide, not
            //     sender-scoped).
            let mut inner = room.state.lock().await;
            let bots_paused = room.bots_stopped();
            let to_seq = match v["to_seq"].as_u64() {
                Some(n) => n as usize,
                // Bots PAUSED: step back ONE action (any actor) so the host /
                // teacher can undo a bot's call or play and override it.
                None if bots_paused => {
                    let seq = inner.table.seq();
                    if seq == 0 {
                        return Some(err_msg("nothing_to_undo", "nothing to undo"));
                    }
                    seq - 1
                }
                // Bots running: rewind to the last human action (a lone bot
                // undo would just be replayed instantly).
                None => match inner.last_human_action_seq(std::time::Instant::now()) {
                    Some(seq) => seq,
                    None => {
                        return Some(err_msg(
                            "no_human_action",
                            "no human has acted — pause bots to step back",
                        ))
                    }
                },
            };
            match inner.table.undo_to(to_seq) {
                Ok(seq) => {
                    let ev = json!({
                        "t": "event",
                        "table_id": room.id,
                        "seq": seq,
                        "kind": "undo",
                        "by": ticket.name,
                    })
                    .to_string();
                    drop(inner);
                    // A rewind INVALIDATES the cached BBA prediction:
                    // `continuation()` guards against divergence but not a
                    // rewind to a SHORTER prefix (an empty prefix matches any
                    // cache), so a stale prediction — e.g. one that began with
                    // a PassBot pass — would be re-served (a bot "passes" from
                    // the old auction). Drop it so the next bot bid re-requests
                    // BBA fresh.
                    *room.bba_cache.lock().await = None;
                    room.broadcast(ev);
                    // A rewind changes the board state (seq / auction /
                    // remaining cards), so every connection reloads a fresh
                    // snapshot.
                    room.broadcast_resync();
                    room.notify_session_lobby();
                    crate::bots::kick(room.clone());
                    None
                }
                Err(e) => Some(err_msg("rejected", &e)),
            }
        }
        Some("deal") => {
            // Deal-source controls (roadmap Phase 2). Demo room only: any
            // seated player may re-deal; session boards stay owned by the
            // teacher console's round flow.
            if seats.is_empty() {
                return Some(err_msg("not_seated", "kibitzers cannot deal"));
            }
            if session.is_some() {
                return Some(err_msg(
                    "session_table",
                    "session boards are managed by the teacher console",
                ));
            }
            let source = v["source"].as_str().unwrap_or("");
            // Script deals hit the dealer service over HTTP — resolve them
            // to PBN BEFORE taking the state lock.
            let script_pbn = if source == "script" {
                let Some(script) = v["script"].as_str() else {
                    return Some(err_msg("bad_script", "deal.script missing"));
                };
                if !crate::dealer::available() {
                    return Some(err_msg(
                        "dealer_unavailable",
                        "script deals aren't set up on this server yet",
                    ));
                }
                match crate::dealer::generate_board_pbn(script).await {
                    Ok(pbn) => Some(pbn),
                    Err(e) => {
                        tracing::warn!(event = "dealer_failed", error = %format!("{e:#}"), "");
                        return Some(err_msg("dealer_failed", &format!("{e:#}")));
                    }
                }
            } else {
                None
            };
            let ev = {
                let mut inner = room.state.lock().await;
                // Optional sticky board mode rides along with the deal.
                if let Some(m) = v["mode"].as_str().and_then(crate::rooms::BoardMode::parse) {
                    inner.board_mode = m;
                }
                match source {
                    // Same board again: the undo machinery truncated to 0.
                    "replay" => {
                        let _ = inner.table.undo_to(0);
                    }
                    "random" => {
                        let number = inner.table.board.number + 1;
                        inner.table =
                            crate::table::TableState::new(crate::rooms::random_board(number));
                    }
                    // Client-fetched deals (scenario/lesson PBNs, pasted PBN,
                    // URL-parameter deals) all come through this one door.
                    "pbn" => {
                        let Some(pbn) = v["pbn"].as_str() else {
                            return Some(err_msg("bad_pbn", "deal.pbn missing"));
                        };
                        if pbn.len() > 64 * 1024 {
                            return Some(err_msg("bad_pbn", "PBN too large"));
                        }
                        let rotate = (v["rotate"].as_u64().unwrap_or(0) % 4) as u8;
                        let number = inner.table.board.number + 1;
                        match crate::rooms::board_from_pbn(pbn, rotate, number) {
                            Ok(board) => inner.table = crate::table::TableState::new(board),
                            Err(e) => return Some(err_msg("bad_pbn", &e)),
                        }
                    }
                    // Dealer-script deals: the PBN was generated above.
                    "script" => {
                        let pbn = script_pbn.as_deref().unwrap_or("");
                        let rotate = (v["rotate"].as_u64().unwrap_or(0) % 4) as u8;
                        let number = inner.table.board.number + 1;
                        match crate::rooms::board_from_pbn(pbn, rotate, number) {
                            Ok(board) => inner.table = crate::table::TableState::new(board),
                            Err(e) => return Some(err_msg("bad_pbn", &e)),
                        }
                    }
                    _ => {
                        return Some(err_msg(
                            "bad_source",
                            "source must be random, replay, pbn, or script",
                        ))
                    }
                }
                json!({
                    "t": "event",
                    "table_id": room.id,
                    "seq": 0,
                    "kind": "board_advanced",
                    "board_no": inner.table.board.number,
                    "source": source,
                    "by": ticket.name,
                })
                .to_string()
            };
            tracing::info!(event = "deal_applied", source, room = %room.id, sub = %ticket.sub, "");
            // A new (or rewound) board invalidates the BBA prediction.
            *room.bba_cache.lock().await = None;
            room.broadcast(ev);
            // Per-viewer snapshots for the fresh board.
            room.broadcast_resync();
            crate::bots::kick(room.clone());
            None
        }
        _ => Some(err_msg("unknown", "unknown message type")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The teacher bids for the seat on turn at a named table; with no table
    // and none kibitzed, it is refused.
    #[tokio::test]
    async fn teacher_bids_for_the_seat_on_turn() {
        let pbn = "[Board \"1\"]\n[Dealer \"N\"]\n[Vulnerable \"None\"]\n\
            [Deal \"N:K843.T542.J6.863 AQJ7.K.Q75.AT942 962.AJ7.KT82.J75 T5.Q9863.A943.KQ\"]\n";
        let session = Session::new(
            "s1".into(),
            crate::sessions::SessionKind::TeacherSet,
            "owner-1".into(),
            crate::sessions::SeatPolicy::FirstFree,
            crate::sessions::parse_boards(pbn).unwrap(),
            2,
        );
        let ticket = Ticket {
            sub: "owner-1".into(),
            name: "Rick".into(),
            session_id: "s1".into(),
            role: "teacher".into(),
            exp: i64::MAX,
        };
        let room = session.rooms_snapshot().await[0].clone();
        let turn = room.state.lock().await.table.fold().next_to_act;
        assert_eq!(turn, Some(Direction::North));
        let reply = handle_teacher_msg(
            &session,
            None,
            &ticket,
            &json!({ "t": "bid", "table": room.id, "call": "1C" }),
        )
        .await;
        assert!(reply.is_none(), "accepted: {reply:?}");
        assert_eq!(
            room.state.lock().await.table.fold().next_to_act,
            Some(Direction::East)
        );
        let refused = handle_teacher_msg(
            &session,
            None,
            &ticket,
            &json!({ "t": "bid", "call": "1D" }),
        )
        .await;
        assert!(refused.unwrap().contains("no_table"));
    }

    #[test]
    fn is_host_control_covers_session_frames_not_play_frames() {
        // A seated host (owner) may send these session-control frames…
        for t in [
            "load_boards",
            "goto_board",
            "next_board",
            "prev_board",
            "open_boards",
            "force_advance",
            "seat_students",
            "wait_to_seat",
            "add_tables",
            "set_seat_policy",
            "set_bot_mode",
            "pause_bots",
            "assign_seat",
            "boot",
            "reseat_all",
            "remove_table",
            "peek",
        ] {
            assert!(
                is_host_control(&json!({ "t": t })),
                "{t} should be host-control"
            );
        }
        // …but play frames route through the normal seated-player path.
        for t in [
            "bid",
            "play",
            "undo",
            "pong",
            "kibitz",
            "hello",
            "nonsense",
            "peek_shot",
        ] {
            assert!(
                !is_host_control(&json!({ "t": t })),
                "{t} must NOT be host-control"
            );
        }
    }

    #[test]
    fn snapshot_includes_state_and_seats() {
        let room = crate::rooms::Room::new_for_test("t1");
        let mut inner = room.state.try_lock().unwrap();
        // Seat explicitly: this test is about the snapshot carrying one human and one
        // bot seat, not about which seat the fill order picks.
        inner.try_seat(Direction::South, "u1", "Alice");
        let msg = snapshot_msg("t1", &inner, &json!([]));
        let v: Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["t"], "snapshot");
        assert_eq!(v["table_id"], "t1");
        // Un-redacted: every seat is fully visible now.
        assert_eq!(v["state"]["hands"]["S"]["visible"], true);
        assert_eq!(v["state"]["hands"]["N"]["visible"], true);
        // Seats travel with every snapshot so late joiners see who is
        // human vs bot without waiting for a seat_update event.
        assert_eq!(v["seats"]["S"]["kind"], "human");
        assert_eq!(v["seats"]["S"]["name"], "Alice");
        // An absent, un-removed seat is a bot (default); host Remove would make
        // it "empty" (open, no bot).
        assert_eq!(v["seats"]["W"]["kind"], "bot");
        // And the roster rides along.
        assert!(v["roster"].is_array());
    }

    #[test]
    fn board_complete_msg_flattens_the_result() {
        use crate::table::{Action, TableState};
        use bridge_types::Direction::*;
        let room = crate::rooms::Room::new_for_test("t1");
        let mut inner = room.state.try_lock().unwrap();
        assert!(board_complete_msg("t1", &inner).is_none(), "in progress");
        // Pass the demo board out (dealer N).
        for seat in [North, East, South, West] {
            inner
                .table
                .apply(Action::Call {
                    seat,
                    call: Call::Pass,
                })
                .unwrap();
        }
        let msg = board_complete_msg("t1", &inner).unwrap();
        let v: Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["t"], "event");
        assert_eq!(v["kind"], "board_complete");
        assert_eq!(v["board_no"], 1);
        assert_eq!(v["passed_out"], true);
        assert!(v["contract"].is_null());
        // Fresh state for the next board would come via board_advanced.
        let _ = TableState::new(inner.table.board.clone());
    }

    fn student(sub: &str) -> Ticket {
        Ticket {
            sub: sub.into(),
            name: "Ann".into(),
            session_id: "s".into(),
            role: "student".into(),
            exp: i64::MAX,
        }
    }

    fn class() -> Arc<Session> {
        crate::sessions::Session::new(
            "s".into(),
            crate::sessions::SessionKind::TeacherSet,
            "owner".into(),
            crate::sessions::SeatPolicy::Manual,
            Vec::new(),
            1,
        )
    }

    #[tokio::test]
    async fn a_peek_shot_reaches_the_console_only_for_an_issued_id() {
        let s = class();
        s.register_conn("a", "u1", "Ann", false).await;
        let mut console = s.console.subscribe();
        let owner = Ticket {
            role: "teacher".into(),
            ..student("owner")
        };
        // the teacher asks, by roster token
        let reply = handle_teacher_msg(&s, None, &owner, &json!({"t":"peek","token":"a"}))
            .await
            .unwrap();
        let sent: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(sent["t"], "peek_sent");
        let id = sent["id"].as_str().unwrap().to_string();
        // asking again at once is refused
        let again = handle_teacher_msg(&s, None, &owner, &json!({"t":"peek","sub":"u1"}))
            .await
            .unwrap();
        assert!(again.contains("rate_limited"));
        // a student can't ask
        let room = s.rooms_snapshot().await[0].clone();
        let no = handle_client_msg(
            &room,
            Some(&s),
            &student("u1"),
            &[],
            &json!({"t":"peek","sub":"u1"}),
        )
        .await
        .unwrap();
        assert!(no.contains("not_host"));

        let shot = |id: &str, image: &str| json!({"t":"peek_shot","id":id,"image":image,"w":1280,"h":720,"dpr":2,"ua":"Safari"});
        let jpeg = "data:image/jpeg;base64,AAAA";
        // someone else answering Ann's peek, a made-up id, not an image, too big
        assert!(relay_peek_shot(&s, &student("u2"), "b", &shot(&id, jpeg))
            .unwrap()
            .contains("stale_peek"));
        assert!(
            relay_peek_shot(&s, &student("u1"), "a", &shot("nope", jpeg))
                .unwrap()
                .contains("stale_peek")
        );
        assert!(
            relay_peek_shot(&s, &student("u1"), "a", &shot(&id, "hello"))
                .unwrap()
                .contains("bad_peek")
        );
        let big = format!(
            "data:image/jpeg;base64,{}",
            "A".repeat(crate::sessions::PEEK_MAX_IMAGE)
        );
        assert!(relay_peek_shot(&s, &student("u1"), "a", &shot(&id, &big))
            .unwrap()
            .contains("too_large"));
        assert!(
            console.try_recv().is_err(),
            "nothing refused reaches the console"
        );
        // Ann's own answer goes through
        assert!(relay_peek_shot(&s, &student("u1"), "a", &shot(&id, jpeg)).is_none());
        let got: Value = serde_json::from_str(&console.try_recv().unwrap()).unwrap();
        assert_eq!(got["t"], "peek_shot");
        assert_eq!(got["sub"], "u1");
        assert_eq!(got["name"], "Ann");
        assert_eq!(got["token"], "a");
        assert_eq!(got["id"], id.as_str());
        assert_eq!(got["image"], jpeg);
        assert_eq!(
            (got["w"].as_f64(), got["dpr"].as_f64()),
            (Some(1280.0), Some(2.0))
        );
        assert_eq!(got["ua"], "Safari");
    }

    #[tokio::test]
    async fn the_teacher_removes_a_table_but_not_the_last() {
        let s = class();
        s.add_room().await;
        let owner = student("owner");
        assert!(handle_teacher_msg(
            &s,
            None,
            &owner,
            &json!({"t":"remove_table","table":"s-t2"})
        )
        .await
        .is_none());
        assert_eq!(s.table_count().await, 1);
        let refused = handle_teacher_msg(
            &s,
            None,
            &owner,
            &json!({"t":"remove_table","table":"s-t1"}),
        )
        .await
        .unwrap();
        assert!(refused.contains("rejected"));
        assert!(
            handle_teacher_msg(&s, None, &owner, &json!({"t":"reseat_all"}))
                .await
                .is_none()
        );
    }

    type Sent = Arc<std::sync::Mutex<Vec<Message>>>;

    /// A sink that keeps what is sent, to stand in for a socket.
    fn collector() -> (
        std::pin::Pin<
            Box<dyn futures_util::Sink<Message, Error = std::convert::Infallible> + Send>,
        >,
        Sent,
    ) {
        let sent: Sent = Default::default();
        let keep = sent.clone();
        let sink = futures_util::sink::unfold((), move |(), m: Message| {
            let keep = keep.clone();
            async move {
                keep.lock().unwrap().push(m);
                Ok::<_, std::convert::Infallible>(())
            }
        });
        (Box::pin(sink), sent)
    }

    fn texts(sent: &Sent) -> Vec<Value> {
        sent.lock()
            .unwrap()
            .drain(..)
            .map(|m| match m {
                Message::Text(t) => serde_json::from_str(&t).unwrap(),
                other => panic!("not text: {other:?}"),
            })
            .collect()
    }

    fn a_stage() -> crate::stage::Stage {
        let dir = std::env::temp_dir().join(format!("ws-feature-{}", std::process::id()));
        crate::stage::Stage::new(dir)
    }

    #[tokio::test]
    async fn a_featured_table_streams_to_everyone_not_playing_there() {
        let s = class();
        s.add_room().await; // s-t1 and s-t2
        let stage = a_stage().room("s").await;
        let owner = student("owner");

        // featuring an unknown table is refused, to the console only
        let err = set_stage_focus(
            &stage,
            &s,
            &json!({"t":"stage_focus","focus":"feature","table":"s-t9"}),
        )
        .await
        .unwrap();
        assert!(err.contains("bad_table"));
        let mut stage_rx = stage.tx.subscribe();
        assert!(set_stage_focus(
            &stage,
            &s,
            &json!({"t":"stage_focus","focus":"feature","table":"s-t1"})
        )
        .await
        .is_none());
        let ev: Value = serde_json::from_str(&stage_rx.try_recv().unwrap()).unwrap();
        assert_eq!(ev["focus"], "feature");
        assert_eq!(ev["feature"], json!({"table":"s-t1","show":["N","S"]}));

        // who watches: someone in the lobby and a player at another table;
        // a player at the featured table doesn't
        let featured = s.room_by_id("s-t1").await.unwrap();
        for at in [None, Some("s-t2")] {
            let want = featured_target(&stage, &s, at).await.unwrap();
            assert_eq!(want.id, "s-t1");
        }
        assert!(featured_target(&stage, &s, Some("s-t1")).await.is_none());

        // the stream: a wrapped snapshot, then each event wrapped
        let mut feed = FeaturedFeed::default();
        let (mut tx, sent) = collector();
        let want = featured_target(&stage, &s, None).await;
        assert!(feed.sync(&mut tx, &s, want).await);
        let got = texts(&sent);
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0]["t"].as_str(), got[0]["table"].as_str()),
            (Some("featured"), Some("s-t1"))
        );
        assert_eq!(got[0]["frame"]["t"], "snapshot");
        assert_eq!(got[0]["frame"]["table_id"], "s-t1");
        // the same table again sends nothing
        let want = featured_target(&stage, &s, Some("s-t2")).await;
        assert!(feed.sync(&mut tx, &s, want).await);
        assert!(sent.lock().unwrap().is_empty());

        featured.broadcast(json!({"t":"event","kind":"bid_made","call":"1H"}).to_string());
        let ev = feed.recv().await;
        assert!(feed.forward(&mut tx, &s, ev).await);
        let got = texts(&sent);
        assert_eq!(got[0]["t"], "featured");
        assert_eq!(got[0]["table"], "s-t1");
        assert_eq!(
            got[0]["frame"],
            json!({"t":"event","kind":"bid_made","call":"1H"})
        );
        // RESYNC → a fresh wrapped snapshot
        featured.broadcast_resync();
        let ev = feed.recv().await;
        assert!(feed.forward(&mut tx, &s, ev).await);
        assert_eq!(texts(&sent)[0]["frame"]["t"], "snapshot");

        // the shown hands change
        {
            let mut st = stage.state.lock().await;
            crate::stage::set_feature_show(&mut st, &json!({"show":["E","W","N","S"]})).unwrap();
            assert_eq!(st.feature.as_ref().unwrap().show, vec!['N', 'E', 'S', 'W']);
        }
        // moving the feature: off the old table, onto the new
        assert!(set_stage_focus(
            &stage,
            &s,
            &json!({"t":"stage_focus","focus":"feature","table":"s-t2"})
        )
        .await
        .is_none());
        let want = featured_target(&stage, &s, None).await;
        assert!(feed.sync(&mut tx, &s, want).await);
        let got = texts(&sent);
        assert_eq!(got[0], json!({"t":"featured","table":null}));
        assert_eq!(got[1]["table"], "s-t2");
        assert_eq!(got[1]["frame"]["table_id"], "s-t2");

        // turning it off: table null, and nothing more
        set_stage_focus(&stage, &s, &json!({"t":"stage_focus","focus":"tables"})).await;
        let want = featured_target(&stage, &s, None).await;
        assert!(want.is_none());
        assert!(feed.sync(&mut tx, &s, want).await);
        assert_eq!(texts(&sent), vec![json!({"t":"featured","table":null})]);

        // removing the featured table sends the class back to their tables
        set_stage_focus(
            &stage,
            &s,
            &json!({"t":"stage_focus","focus":"feature","table":"s-t2"}),
        )
        .await;
        while stage_rx.try_recv().is_ok() {}
        assert!(handle_teacher_msg(
            &s,
            None,
            &owner,
            &json!({"t":"remove_table","table":"s-t2"})
        )
        .await
        .is_none());
        drop_missing_feature(&stage, &s).await;
        let ev: Value = serde_json::from_str(&stage_rx.try_recv().unwrap()).unwrap();
        assert_eq!(
            (ev["focus"].as_str(), &ev["feature"]),
            (Some("tables"), &Value::Null)
        );
        assert_eq!(stage.state.lock().await.focus, crate::stage::Focus::Tables);
        // and with a table still there, nothing happens
        set_stage_focus(
            &stage,
            &s,
            &json!({"t":"stage_focus","focus":"feature","table":"s-t1"}),
        )
        .await;
        while stage_rx.try_recv().is_ok() {}
        drop_missing_feature(&stage, &s).await;
        assert!(stage_rx.try_recv().is_err());
    }
}
