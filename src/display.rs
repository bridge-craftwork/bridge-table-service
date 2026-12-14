//! The display relay: GUI-only settings and messages, passed on without being
//! understood.
//!
//! The console (or a seated host) sends `{"t":"display","to":…,"key":…,
//! "op":"set"|"append"|"clear","value":…}`; every connection the frame is
//! addressed to receives it, stamped with who sent it. The service never reads
//! `key` or `value`: what "cards.show" or "claim.off" means is the clients'
//! business, so a new GUI-only feature needs no new release here. (Design:
//! Bridge-Classroom documentation/design/board-script-and-display-relay.md.)
//!
//! Addresses (`to`):
//! - `all` — every connection in the session;
//! - `table:<id>` — everyone at (or watching) that table;
//! - `seat:<id>:<N|E|S|W>` — whoever holds that seat;
//! - `teacher` — the console and any seated host.
//!
//! Who may send: the teacher or a host may address anyone. A player may write
//! only to the teacher, or to their own table (Help!, a question, table chat).
//!
//! `set` keeps the latest value per (to, key); `append` keeps the last
//! [`LOG_LEN`] entries per (to, key) (chat); `clear` forgets both. A client that
//! joins or reconnects gets everything addressed to it as one `display_state`
//! frame. Memory only: nothing is written to disk, and it all goes with the
//! session.

use serde_json::{json, Value};
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, Mutex};

use bridge_types::Direction;

/// Entries kept per (to, key) for `append`.
pub const LOG_LEN: usize = 50;
/// Largest `value`, serialized.
pub const MAX_VALUE: usize = 4096;
/// Most distinct (to, key) pairs a session may hold.
pub const MAX_ENTRIES: usize = 1000;
/// Per connection: at most this many display frames…
pub const RATE_MAX: usize = 20;
/// …in this window.
pub const RATE_WINDOW: Duration = Duration::from_secs(10);

/// A session's relay: what's been set, the logs, and the channel to every
/// connection.
pub struct Display {
    pub state: Mutex<DisplayState>,
    pub tx: broadcast::Sender<String>,
}

impl Default for Display {
    fn default() -> Self {
        let (tx, _) = broadcast::channel(256);
        Display {
            state: Mutex::new(DisplayState::default()),
            tx,
        }
    }
}

#[derive(Default)]
pub struct DisplayState {
    /// (to, key) → the latest stamped `set` frame.
    set: BTreeMap<(String, String), Value>,
    /// (to, key) → the last appended stamped frames, oldest first.
    logs: BTreeMap<(String, String), VecDeque<Value>>,
}

/// Who sent a frame, as the connection knows it (never taken from the frame).
pub struct Sender<'a> {
    pub is_host: bool,
    pub name: &'a str,
    pub role: &'a str,
    /// The sender's table, if they're at one.
    pub table: Option<&'a str>,
    /// The sender's seats there (a host may hold several).
    pub seats: &'a [Direction],
}

/// Who a connection is, for deciding which frames reach it.
pub struct Viewer<'a> {
    /// The console, or a seated host: receives everything.
    pub sees_all: bool,
    pub table: Option<&'a str>,
    pub seats: &'a [Direction],
}

/// Check a client's `display` frame and stamp it. `table_exists` answers
/// whether a `table:`/`seat:` address names a real table.
pub fn parse(
    v: &Value,
    from: &Sender,
    table_exists: impl Fn(&str) -> bool,
) -> Result<Value, &'static str> {
    let to = v["to"].as_str().ok_or("bad_to")?;
    let key = v["key"].as_str().ok_or("bad_key")?;
    if key.is_empty()
        || key.len() > 64
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    {
        return Err("bad_key");
    }
    let op = match v["op"].as_str().unwrap_or("set") {
        o @ ("set" | "append" | "clear") => o,
        _ => return Err("bad_op"),
    };
    let value = v.get("value").cloned().unwrap_or(Value::Null);
    if op != "clear" && value.to_string().len() > MAX_VALUE {
        return Err("too_big");
    }
    // The address must be well formed and name a real table.
    match address(to) {
        Some(Address::All | Address::Teacher) => {}
        Some(Address::Table(id) | Address::Seat(id, _)) => {
            if !table_exists(id) {
                return Err("bad_to");
            }
        }
        None => return Err("bad_to"),
    }
    if !from.is_host {
        let own_table = matches!(address(to), Some(Address::Table(id)) if Some(id) == from.table);
        if !(to == "teacher" || own_table) {
            return Err("not_allowed");
        }
    }
    let at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Ok(json!({
        "t": "display",
        "to": to,
        "key": key,
        "op": op,
        "value": value,
        "from": {
            "name": from.name,
            "role": from.role,
            "table": from.table,
            "seat": from.seats.first().map(|s| s.to_char().to_string()),
        },
        "at": at,
    }))
}

/// Apply a stamped frame to the state; returns the frame to broadcast.
pub fn apply(st: &mut DisplayState, frame: Value) -> Result<String, &'static str> {
    let k = (
        frame["to"].as_str().unwrap_or("").to_string(),
        frame["key"].as_str().unwrap_or("").to_string(),
    );
    let known = st.set.contains_key(&k) || st.logs.contains_key(&k);
    match frame["op"].as_str() {
        Some("clear") => {
            st.set.remove(&k);
            st.logs.remove(&k);
        }
        Some(op) => {
            if !known && st.set.len() + st.logs.len() >= MAX_ENTRIES {
                return Err("display_full");
            }
            if op == "append" {
                let log = st.logs.entry(k).or_default();
                log.push_back(frame.clone());
                while log.len() > LOG_LEN {
                    log.pop_front();
                }
            } else {
                st.set.insert(k, frame.clone());
            }
        }
        None => return Err("bad_op"),
    }
    Ok(frame.to_string())
}

/// Whether a frame addressed `to` reaches this viewer.
pub fn reaches(to: &str, viewer: &Viewer) -> bool {
    if viewer.sees_all {
        return true;
    }
    match address(to) {
        Some(Address::All) => true,
        Some(Address::Teacher) | None => false,
        Some(Address::Table(id)) => viewer.table == Some(id),
        Some(Address::Seat(id, seat)) => viewer.table == Some(id) && viewer.seats.contains(&seat),
    }
}

/// Everything held for this viewer, as one `display_state` frame (None when
/// there's nothing, so an unused relay costs a join nothing).
pub fn snapshot_for(st: &DisplayState, viewer: &Viewer) -> Option<String> {
    let mut items: Vec<&Value> = st
        .set
        .iter()
        .filter(|((to, _), _)| reaches(to, viewer))
        .map(|(_, f)| f)
        .collect();
    for ((to, _), log) in &st.logs {
        if reaches(to, viewer) {
            items.extend(log.iter());
        }
    }
    if items.is_empty() {
        return None;
    }
    items.sort_by_key(|f| f["at"].as_u64().unwrap_or(0));
    Some(json!({ "t": "display_state", "items": items }).to_string())
}

/// A connection's allowance of display frames.
#[derive(Default)]
pub struct RateLimit(VecDeque<Instant>);

impl RateLimit {
    pub fn allow(&mut self) -> bool {
        let now = Instant::now();
        while self
            .0
            .front()
            .is_some_and(|t| now.duration_since(*t) > RATE_WINDOW)
        {
            self.0.pop_front();
        }
        if self.0.len() >= RATE_MAX {
            return false;
        }
        self.0.push_back(now);
        true
    }
}

enum Address<'a> {
    All,
    Teacher,
    Table(&'a str),
    Seat(&'a str, Direction),
}

fn address(to: &str) -> Option<Address<'_>> {
    match to {
        "all" => Some(Address::All),
        "teacher" => Some(Address::Teacher),
        _ => {
            if let Some(id) = to.strip_prefix("table:") {
                return (!id.is_empty()).then_some(Address::Table(id));
            }
            let rest = to.strip_prefix("seat:")?;
            let (id, seat) = rest.rsplit_once(':')?;
            let mut ch = seat.chars();
            let d = Direction::from_char(ch.next()?)?;
            (ch.next().is_none() && !id.is_empty()).then_some(Address::Seat(id, d))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_types::Direction::*;

    fn teacher() -> Sender<'static> {
        Sender {
            is_host: true,
            name: "Rick",
            role: "teacher",
            table: None,
            seats: &[],
        }
    }
    fn ana() -> Sender<'static> {
        Sender {
            is_host: false,
            name: "Ana",
            role: "student",
            table: Some("s-t1"),
            seats: &[South],
        }
    }
    fn tables(id: &str) -> bool {
        matches!(id, "s-t1" | "s-t2")
    }
    fn at(table: &'static str, seats: &'static [Direction]) -> Viewer<'static> {
        Viewer {
            sees_all: false,
            table: Some(table),
            seats,
        }
    }

    #[test]
    fn a_teacher_setting_reaches_who_it_is_addressed_to() {
        let mut st = DisplayState::default();
        for (to, key) in [
            ("all", "cards.show"),
            ("table:s-t1", "claim.off"),
            ("seat:s-t2:S", "undo.off"),
        ] {
            let f = parse(
                &json!({ "t": "display", "to": to, "key": key, "value": true }),
                &teacher(),
                tables,
            )
            .unwrap();
            apply(&mut st, f).unwrap();
        }
        let keys = |v: &Viewer| -> Vec<String> {
            let Some(s) = snapshot_for(&st, v) else {
                return vec![];
            };
            let s: Value = serde_json::from_str(&s).unwrap();
            let mut k: Vec<String> = s["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["key"].as_str().unwrap().to_string())
                .collect();
            k.sort();
            k
        };
        assert_eq!(keys(&at("s-t1", &[South])), ["cards.show", "claim.off"]);
        assert_eq!(keys(&at("s-t2", &[South])), ["cards.show", "undo.off"]);
        assert_eq!(keys(&at("s-t2", &[North])), ["cards.show"]);
        assert_eq!(
            keys(&Viewer {
                sees_all: true,
                table: None,
                seats: &[]
            })
            .len(),
            3
        );
    }

    #[test]
    fn set_replaces_append_keeps_the_last_fifty_and_clear_forgets() {
        let mut st = DisplayState::default();
        let send = |st: &mut DisplayState, op: &str, value: Value| {
            let f = parse(
                &json!({ "to": "all", "key": "chat", "op": op, "value": value }),
                &teacher(),
                tables,
            )
            .unwrap();
            apply(st, f).unwrap();
        };
        for i in 0..60 {
            send(&mut st, "append", json!(i));
        }
        assert_eq!(st.logs[&("all".into(), "chat".into())].len(), LOG_LEN);
        assert_eq!(st.logs[&("all".into(), "chat".into())][0]["value"], 10);
        send(&mut st, "clear", Value::Null);
        assert!(snapshot_for(&st, &at("s-t1", &[South])).is_none());

        let f = parse(
            &json!({ "to": "all", "key": "cards.show", "value": "all" }),
            &teacher(),
            tables,
        )
        .unwrap();
        apply(&mut st, f).unwrap();
        let f = parse(
            &json!({ "to": "all", "key": "cards.show", "value": "none" }),
            &teacher(),
            tables,
        )
        .unwrap();
        apply(&mut st, f).unwrap();
        assert_eq!(st.set.len(), 1);
        assert_eq!(
            st.set[&("all".into(), "cards.show".into())]["value"],
            "none"
        );
    }

    #[test]
    fn a_player_writes_only_to_the_teacher_or_their_own_table_and_is_stamped() {
        let f = parse(&json!({ "to": "teacher", "key": "help", "op": "append", "value": "stuck", "from": { "name": "Teacher" } }), &ana(), tables).unwrap();
        assert_eq!(f["from"]["name"], "Ana"); // the connection's name, not the frame's
        assert_eq!(f["from"]["seat"], "S");
        assert!(parse(
            &json!({ "to": "table:s-t1", "key": "chat", "op": "append", "value": "hi" }),
            &ana(),
            tables
        )
        .is_ok());
        assert_eq!(
            parse(
                &json!({ "to": "table:s-t2", "key": "chat", "value": 1 }),
                &ana(),
                tables
            ),
            Err("not_allowed")
        );
        assert_eq!(
            parse(
                &json!({ "to": "all", "key": "cards.show", "value": "all" }),
                &ana(),
                tables
            ),
            Err("not_allowed")
        );
        // teacher frames don't reach a player; they reach the console
        assert!(!reaches("teacher", &at("s-t1", &[South])));
        assert!(reaches(
            "teacher",
            &Viewer {
                sees_all: true,
                table: Some("s-t1"),
                seats: &[South]
            }
        ));
    }

    #[test]
    fn bad_frames_are_refused() {
        let t = teacher();
        let bad = |v: Value| parse(&v, &t, tables).unwrap_err();
        assert_eq!(bad(json!({ "to": "everyone", "key": "x" })), "bad_to");
        assert_eq!(bad(json!({ "to": "table:nope", "key": "x" })), "bad_to");
        assert_eq!(bad(json!({ "to": "seat:s-t1:Q", "key": "x" })), "bad_to");
        assert_eq!(bad(json!({ "to": "all", "key": "has space" })), "bad_key");
        assert_eq!(
            bad(json!({ "to": "all", "key": "x", "op": "delete" })),
            "bad_op"
        );
        assert_eq!(
            bad(json!({ "to": "all", "key": "x", "value": "a".repeat(MAX_VALUE) })),
            "too_big"
        );
    }

    #[test]
    fn a_session_holds_a_bounded_number_of_entries_and_a_connection_is_rate_limited() {
        let mut st = DisplayState::default();
        for i in 0..MAX_ENTRIES {
            let f = parse(
                &json!({ "to": "all", "key": format!("k{i}"), "value": 1 }),
                &teacher(),
                tables,
            )
            .unwrap();
            apply(&mut st, f).unwrap();
        }
        let f = parse(
            &json!({ "to": "all", "key": "one-more", "value": 1 }),
            &teacher(),
            tables,
        )
        .unwrap();
        assert_eq!(apply(&mut st, f), Err("display_full"));
        // an existing key can still change
        let f = parse(
            &json!({ "to": "all", "key": "k0", "value": 2 }),
            &teacher(),
            tables,
        )
        .unwrap();
        assert!(apply(&mut st, f).is_ok());

        let mut r = RateLimit::default();
        assert!((0..RATE_MAX).all(|_| r.allow()));
        assert!(!r.allow());
    }
}
