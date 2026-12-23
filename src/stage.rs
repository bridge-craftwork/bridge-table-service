//! The stage: what the teacher is presenting, mirrored to everyone in a session.
//!
//! lesson-stage on the teacher's iPad (or the browser presenter page) is the
//! presenter. It joins a session with a short pairing code the console shows,
//! uploads each PDF or picture once (by content hash), then sends the page it
//! is on and every Pencil stroke as data. Every connection in the session —
//! students and teachers — receives a snapshot on join and the changes after.
//! No video: students' pages redraw the page and the ink themselves.
//!
//! The class video (Zoom Video SDK, run in each browser) rides along: the
//! console posts the session name and a participant token, and every
//! connection gets them in the snapshot, so students join the teacher's video
//! without a Zoom account. The teacher's shared window is the third place the
//! class can be sent (Present | Screen | Tables).
//!
//! Protocol: docs/stage-protocol.md.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, Mutex};

/// How long a pairing code stays valid.
pub const CODE_TTL: Duration = Duration::from_secs(12 * 3600);
/// Largest PDF / picture accepted.
pub const MAX_BLOB: usize = 40 * 1024 * 1024;
/// Most strokes kept per page (a runaway sender can't grow memory without bound).
pub const MAX_STROKES_PER_PAGE: usize = 4000;
/// Most points in one stroke.
pub const MAX_POINTS: usize = 5000;

/// The document on stage: a PDF, or a picture (a web-page snapshot).
#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    pub hash: String,
    pub kind: String, // "pdf" | "image"
    pub name: String,
    pub pages: u32,
}

#[derive(Default)]
pub struct StageState {
    pub doc: Option<Doc>,
    pub page: u32,
    /// Strokes by (doc hash, page), in drawing order. Kept per document, so
    /// going back to an earlier PDF in the same class shows its ink again.
    pub strokes: HashMap<(String, u32), Vec<Value>>,
    pub presenter_connected: bool,
    /// Presenters connected now (the iPad and the console's own presenter can
    /// both be): one leaving mustn't mark the stage presenter-less.
    pub presenters: u32,
    /// The presenter's zoom: `{"z":zoom,"cx":x,"cy":y}` (page-relative centre),
    /// or None for the whole page. Turning the page or a new document resets it.
    pub view: Option<Value>,
    /// What the class is looking at. The console's Present | Screen | Tables
    /// switch sets it; a new document turns it to the stage and taking the
    /// stage down turns it back. Students can still peek at the others; this
    /// is where everyone is sent.
    pub focus: Focus,
    /// The featured table and the hands the watching class sees, set only
    /// while `focus` is `Feature` (every other focus clears it).
    pub feature: Option<Feature>,
    /// The class video: `{"session": Zoom session name, "token": participant
    /// token}`, or None while the teacher's video is off.
    pub video: Option<Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Focus {
    #[default]
    Tables,
    /// The stage (lesson-stage or the console's presenter).
    Present,
    /// The teacher's shared window, through the class video.
    Screen,
    /// One table's live play, featured: everyone not playing at it watches it.
    Feature,
}

/// The featured table: its id and the hands the watching class sees face up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Feature {
    pub table: String,
    /// Seats whose hands are shown, a subset of N, E, S, W in that order.
    pub show: Vec<char>,
}

/// The hands shown when the console doesn't say: North and South.
pub const DEFAULT_SHOW: [char; 2] = ['N', 'S'];

/// A `show` list: any subset of "N", "E", "S", "W" (either case), deduplicated
/// and put in N, E, S, W order. Anything else is `bad_show`.
pub fn parse_show(v: &Value) -> Result<Vec<char>, &'static str> {
    let list = v.as_array().ok_or("bad_show")?;
    let mut on = [false; 4];
    for x in list {
        let seat = x.as_str().ok_or("bad_show")?;
        let i = match seat.to_ascii_uppercase().as_str() {
            "N" => 0,
            "E" => 1,
            "S" => 2,
            "W" => 3,
            _ => return Err("bad_show"),
        };
        on[i] = true;
    }
    Ok(['N', 'E', 'S', 'W']
        .into_iter()
        .zip(on)
        .filter_map(|(c, on)| on.then_some(c))
        .collect())
}

/// The console's switch: `{"t":"stage_focus","focus":"present"|"screen"|"tables"}`,
/// or `{"focus":"feature","table":ID,"show"?:["N","S"]}` to feature a table
/// (the caller checks the table is in the session; `show` defaults to N and S).
/// Any focus but `feature` clears the featured table.
pub fn set_focus(s: &mut StageState, v: &Value) -> Result<String, &'static str> {
    let (focus, feature) = match v["focus"].as_str() {
        Some("present") => (Focus::Present, None),
        Some("screen") => (Focus::Screen, None),
        Some("tables") => (Focus::Tables, None),
        Some("feature") => {
            let table = v["table"]
                .as_str()
                .filter(|t| !t.is_empty() && t.len() <= 64)
                .ok_or("bad_table")?;
            let show = match &v["show"] {
                Value::Null => DEFAULT_SHOW.to_vec(),
                x => parse_show(x)?,
            };
            (
                Focus::Feature,
                Some(Feature {
                    table: table.to_string(),
                    show,
                }),
            )
        }
        _ => return Err("focus"),
    };
    s.focus = focus;
    s.feature = feature;
    Ok(focus_event(s))
}

/// The console changes which of the featured table's hands the class sees:
/// `{"t":"stage_feature_show","show":["N","E","S","W"]}`. `not_featuring`
/// unless a table is featured, `bad_show` on a bad list.
pub fn set_feature_show(s: &mut StageState, v: &Value) -> Result<String, &'static str> {
    let show = parse_show(&v["show"])?;
    let f = s.feature.as_mut().ok_or("not_featuring")?;
    f.show = show;
    Ok(json!({ "t": "stage_ev", "kind": "feature", "feature": feature_json(s) }).to_string())
}

/// Stop featuring `table` (it was removed): the class goes back to their
/// tables. Returns the focus event to broadcast, or None if `table` isn't the
/// featured one.
pub fn unfeature(s: &mut StageState, table: &str) -> Option<String> {
    if s.feature.as_ref().map(|f| f.table.as_str()) != Some(table) {
        return None;
    }
    s.focus = Focus::Tables;
    s.feature = None;
    Some(focus_event(s))
}

/// The featured table's id, while one is featured.
pub fn featured_table(s: &StageState) -> Option<String> {
    s.feature.as_ref().map(|f| f.table.clone())
}

/// `{"table":ID,"show":["N","S"]}`, or null when no table is featured.
pub fn feature_json(s: &StageState) -> Value {
    match &s.feature {
        Some(f) => json!({
            "table": f.table,
            "show": f.show.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
        }),
        None => Value::Null,
    }
}

fn focus_name(s: &StageState) -> &'static str {
    match s.focus {
        Focus::Tables => "tables",
        Focus::Present => "present",
        Focus::Screen => "screen",
        Focus::Feature => "feature",
    }
}

/// The console turns the class video on or off:
/// `{"t":"stage_video","video":{"session":"…","token":"…"}}`, or `"video":null`.
/// Turning it off while the class is on the shared screen sends them back to
/// their tables. Returns the frames to broadcast.
pub fn set_video(s: &mut StageState, v: &Value) -> Result<Vec<String>, &'static str> {
    let video = match &v["video"] {
        Value::Null => None,
        o => {
            let session = o["session"]
                .as_str()
                .filter(|x| !x.is_empty() && x.len() <= 200)
                .ok_or("video.session")?;
            let token = o["token"]
                .as_str()
                .filter(|x| !x.is_empty() && x.len() <= 4096)
                .ok_or("video.token")?;
            Some(json!({ "session": session, "token": token }))
        }
    };
    let mut frames = Vec::new();
    if video.is_none() && s.focus == Focus::Screen {
        s.focus = Focus::Tables;
        frames.push(focus_event(s));
    }
    s.video = video;
    frames.insert(
        0,
        json!({ "t": "stage_ev", "kind": "video", "video": s.video }).to_string(),
    );
    Ok(frames)
}

/// Whether a joining connection needs the snapshot (anything beyond an empty stage).
pub fn worth_sending(s: &StageState) -> bool {
    s.doc.is_some() || s.video.is_some() || s.focus != Focus::Tables
}

/// `{"t":"stage_ev","kind":"focus","focus":…,"feature":{…}|null}`.
pub fn focus_event(s: &StageState) -> String {
    json!({ "t": "stage_ev", "kind": "focus", "focus": focus_name(s), "feature": feature_json(s) })
        .to_string()
}

pub struct StageRoom {
    pub state: Mutex<StageState>,
    pub tx: broadcast::Sender<String>,
}

impl StageRoom {
    fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        StageRoom {
            state: Mutex::new(StageState::default()),
            tx,
        }
    }
}

pub struct Stage {
    rooms: Mutex<HashMap<String, Arc<StageRoom>>>,
    codes: Mutex<HashMap<String, (String, Instant)>>,
    pub blob_dir: PathBuf,
}

impl Stage {
    pub fn new(blob_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&blob_dir);
        Stage {
            rooms: Mutex::new(HashMap::new()),
            codes: Mutex::new(HashMap::new()),
            blob_dir,
        }
    }

    /// The stage for a session (created on first use).
    pub async fn room(&self, session_id: &str) -> Arc<StageRoom> {
        let mut rooms = self.rooms.lock().await;
        rooms
            .entry(session_id.to_string())
            .or_insert_with(|| Arc::new(StageRoom::new()))
            .clone()
    }

    /// The stage for a session only if something has been put on it.
    pub async fn existing(&self, session_id: &str) -> Option<Arc<StageRoom>> {
        self.rooms.lock().await.get(session_id).cloned()
    }

    /// A fresh six-digit pairing code for a session (replaces any earlier one).
    pub async fn pair(&self, session_id: &str) -> String {
        let mut codes = self.codes.lock().await;
        codes.retain(|_, (sid, at)| sid != session_id && at.elapsed() < CODE_TTL);
        loop {
            let n: u32 = rand::random::<u32>() % 1_000_000;
            let code = format!("{n:06}");
            if !codes.contains_key(&code) {
                codes.insert(code.clone(), (session_id.to_string(), Instant::now()));
                return code;
            }
        }
    }

    /// The session a pairing code belongs to, if it is current.
    pub async fn session_for(&self, code: &str) -> Option<String> {
        let codes = self.codes.lock().await;
        codes
            .get(code.trim())
            .filter(|(_, at)| at.elapsed() < CODE_TTL)
            .map(|(sid, _)| sid.clone())
    }

    /// Store a blob by content hash; returns the hash (hex sha256).
    pub fn put_blob(&self, bytes: &[u8]) -> std::io::Result<String> {
        let hash = hex(&Sha256::digest(bytes));
        let path = self.blob_dir.join(&hash);
        if !path.exists() {
            std::fs::write(&path, bytes)?;
        }
        Ok(hash)
    }

    pub fn blob_path(&self, hash: &str) -> Option<PathBuf> {
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let p = self.blob_dir.join(hash);
        p.exists().then_some(p)
    }

    pub async fn end_session(&self, session_id: &str) {
        self.rooms.lock().await.remove(session_id);
        self.codes
            .lock()
            .await
            .retain(|_, (sid, _)| sid != session_id);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The full stage, for a connection that has just joined (or after a new document).
pub fn snapshot(s: &StageState) -> String {
    let doc = s.doc.as_ref();
    let strokes: Value = match doc {
        Some(d) => {
            let mut by_page = serde_json::Map::new();
            for ((h, p), list) in &s.strokes {
                if h == &d.hash && !list.is_empty() {
                    by_page.insert(p.to_string(), Value::Array(list.clone()));
                }
            }
            Value::Object(by_page)
        }
        None => json!({}),
    };
    json!({
        "t": "stage",
        "doc": doc.map(|d| json!({ "hash": d.hash, "kind": d.kind, "name": d.name, "pages": d.pages })),
        "page": s.page,
        "strokes": strokes,
        "presenter": s.presenter_connected,
        "view": s.view,
        "focus": focus_name(s),
        "feature": feature_json(s),
        "video": s.video,
    })
    .to_string()
}

/// Validate a stroke from the presenter: id, tool, colour, width, and points in 0..1 page units.
pub fn clean_stroke(v: &Value) -> Result<Value, &'static str> {
    let id = v["id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .ok_or("stroke.id")?;
    let tool = match v["tool"].as_str().unwrap_or("pen") {
        t @ ("pen" | "highlighter" | "marker") => t,
        _ => return Err("stroke.tool"),
    };
    let color = v["color"]
        .as_str()
        .filter(|c| c.len() <= 9 && c.starts_with('#'))
        .unwrap_or("#d32f2f");
    let width = v["width"]
        .as_f64()
        .filter(|w| *w > 0.0 && *w <= 0.2)
        .ok_or("stroke.width")?;
    let pts = v["points"].as_array().ok_or("stroke.points")?;
    if pts.is_empty() || pts.len() > MAX_POINTS {
        return Err("stroke.points");
    }
    let mut out = Vec::with_capacity(pts.len());
    for p in pts {
        let a = p.as_array().ok_or("stroke.points")?;
        let x = a.first().and_then(Value::as_f64).ok_or("stroke.points")?;
        let y = a.get(1).and_then(Value::as_f64).ok_or("stroke.points")?;
        if !(-0.05..=1.05).contains(&x) || !(-0.05..=1.05).contains(&y) {
            return Err("stroke.points");
        }
        // four decimals (~0.06pt on a letter page): three made visible steps
        // in a stroke once the presenter zoomed in a few times
        let (x, y) = (
            (x * 10000.0).round() / 10000.0,
            (y * 10000.0).round() / 10000.0,
        );
        // an optional third number: the nib's width at this point (pressure),
        // as a fraction of the page width
        match a.get(2) {
            None => out.push(json!([x, y])),
            Some(w) => {
                let w = w
                    .as_f64()
                    .filter(|w| *w > 0.0 && *w <= 0.2)
                    .ok_or("stroke.points")?;
                out.push(json!([x, y, (w * 100000.0).round() / 100000.0]));
            }
        }
    }
    Ok(json!({ "id": id, "tool": tool, "color": color, "width": width, "points": out }))
}

/// Apply one presenter message. Returns the frame to broadcast (or an error code).
/// The furthest the presenter can zoom in.
pub const MAX_ZOOM: f64 = 8.0;

/// Check a zoom. The view is the region of the page the presenter can see:
/// `w` × `h` (fractions of the page's width and height, so a landscape iPad at
/// its fit width is `w` 1 and `h` about 0.5) centred on `cx`, `cy`. A sender
/// that only knows a zoom sends `z`, meaning a page-shaped region `1/z` across.
/// The region is kept on the page, at most MAX_ZOOM in. None means the whole
/// page. `z` is always filled in (as `1/w`) for viewers that only read it.
pub fn clean_view(v: &Value) -> Result<Option<Value>, &'static str> {
    let num = |key: &'static str| v[key].as_f64().filter(|x| x.is_finite());
    let r = |x: f64| (x * 10000.0).round() / 10000.0;
    let side = |x: f64| x.clamp(1.0 / MAX_ZOOM, 1.0);
    let (w, h) = match (num("w"), num("h")) {
        (Some(w), Some(h)) => (side(w), side(h)),
        (None, None) => {
            let z = num("z").ok_or("view.z")?.clamp(1.0, MAX_ZOOM);
            (1.0 / z, 1.0 / z)
        }
        _ => return Err("view.w"),
    };
    if w > 0.999 && h > 0.999 {
        return Ok(None);
    }
    let c = |key: &'static str, span: f64| -> Result<f64, &'static str> {
        let x = num(key).ok_or(key)?;
        Ok(r(x.clamp(span / 2.0, 1.0 - span / 2.0)))
    };
    Ok(Some(json!({
        "z": r(1.0 / w),
        "cx": c("cx", w)?,
        "cy": c("cy", h)?,
        "w": r(w),
        "h": r(h),
    })))
}

pub fn apply(s: &mut StageState, v: &Value) -> Result<String, &'static str> {
    match v["t"].as_str().unwrap_or("") {
        "stage_doc" => {
            let d = &v["doc"];
            let hash = d["hash"]
                .as_str()
                .filter(|h| h.len() == 64)
                .ok_or("doc.hash")?;
            let kind = match d["kind"].as_str().unwrap_or("pdf") {
                k @ ("pdf" | "image") => k,
                _ => return Err("doc.kind"),
            };
            let pages = d["pages"]
                .as_u64()
                .filter(|p| *p >= 1 && *p <= 5000)
                .ok_or("doc.pages")? as u32;
            let name: String = d["name"].as_str().unwrap_or("").chars().take(120).collect();
            // a different document brings the class to the stage; the same one
            // again (a presenter reconnecting) leaves them where they are
            if s.doc.as_ref().map(|d| d.hash.as_str()) != Some(hash) {
                s.focus = Focus::Present;
                s.feature = None;
            }
            s.doc = Some(Doc {
                hash: hash.into(),
                kind: kind.into(),
                name,
                pages,
            });
            s.page = v["page"]
                .as_u64()
                .map(|p| p as u32)
                .unwrap_or(1)
                .clamp(1, pages);
            s.view = None;
            Ok(snapshot(s))
        }
        "stage_page" => {
            let d = s.doc.as_ref().ok_or("no_doc")?;
            let p = v["page"].as_u64().ok_or("page")? as u32;
            s.page = p.clamp(1, d.pages);
            s.view = None;
            Ok(json!({ "t": "stage_ev", "kind": "page", "page": s.page }).to_string())
        }
        "stage_view" => {
            s.doc.as_ref().ok_or("no_doc")?;
            s.view = if v["view"].is_null() {
                None
            } else {
                clean_view(&v["view"])?
            };
            Ok(json!({ "t": "stage_ev", "kind": "view", "view": s.view }).to_string())
        }
        "stage_stroke" => {
            let d = s.doc.as_ref().ok_or("no_doc")?.clone();
            let page = v["page"]
                .as_u64()
                .map(|p| p as u32)
                .unwrap_or(s.page)
                .clamp(1, d.pages);
            let stroke = clean_stroke(&v["stroke"])?;
            let list = s.strokes.entry((d.hash.clone(), page)).or_default();
            // A stroke whose id is already on the page replaces it, so a
            // presenter that reconnects can resend its ink without doubling it.
            if let Some(existing) = list.iter_mut().find(|st| st["id"] == stroke["id"]) {
                *existing = stroke.clone();
            } else {
                if list.len() >= MAX_STROKES_PER_PAGE {
                    return Err("too_many_strokes");
                }
                list.push(stroke.clone());
            }
            Ok(
                json!({ "t": "stage_ev", "kind": "stroke", "page": page, "stroke": stroke })
                    .to_string(),
            )
        }
        "stage_erase" => {
            let d = s.doc.as_ref().ok_or("no_doc")?.clone();
            let page = v["page"].as_u64().map(|p| p as u32).unwrap_or(s.page);
            let ids: Vec<String> = v["ids"]
                .as_array()
                .ok_or("ids")?
                .iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect();
            if let Some(list) = s.strokes.get_mut(&(d.hash.clone(), page)) {
                list.retain(|st| !ids.iter().any(|i| st["id"].as_str() == Some(i)));
            }
            Ok(json!({ "t": "stage_ev", "kind": "erase", "page": page, "ids": ids }).to_string())
        }
        "stage_clear" => {
            let d = s.doc.as_ref().ok_or("no_doc")?.clone();
            let page = v["page"].as_u64().map(|p| p as u32).unwrap_or(s.page);
            s.strokes.remove(&(d.hash.clone(), page));
            Ok(json!({ "t": "stage_ev", "kind": "clear", "page": page }).to_string())
        }
        "stage_end" => {
            s.doc = None;
            s.page = 0;
            s.view = None;
            if s.focus == Focus::Present {
                s.focus = Focus::Tables;
            }
            Ok(snapshot(s))
        }
        _ => Err("unknown_stage_msg"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc_msg() -> Value {
        json!({ "t": "stage_doc", "doc": { "hash": "a".repeat(64), "kind": "pdf", "name": "Lesson 3", "pages": 12 }, "page": 1 })
    }

    #[test]
    fn a_document_then_strokes_then_a_snapshot() {
        let mut s = StageState::default();
        let snap: Value = serde_json::from_str(&apply(&mut s, &doc_msg()).unwrap()).unwrap();
        assert_eq!(snap["doc"]["pages"], 12);
        let st = json!({ "t": "stage_stroke", "page": 2, "stroke": { "id": "s1", "tool": "pen", "color": "#d32f2f", "width": 0.004, "points": [[0.1, 0.2], [0.300049, 0.4]] } });
        let ev: Value = serde_json::from_str(&apply(&mut s, &st).unwrap()).unwrap();
        assert_eq!(ev["kind"], "stroke");
        assert_eq!(ev["stroke"]["points"][1][0], 0.3); // rounded to four places
        let snap: Value = serde_json::from_str(&snapshot(&s)).unwrap();
        assert_eq!(snap["strokes"]["2"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn focus_follows_the_switch_a_new_document_and_the_end() {
        let mut s = StageState::default();
        let snap: Value = serde_json::from_str(&snapshot(&s)).unwrap();
        assert_eq!(snap["focus"], "tables");
        apply(&mut s, &doc_msg()).unwrap();
        assert_eq!(
            s.focus,
            Focus::Present,
            "a new document brings the class to the stage"
        );
        let ev: Value = serde_json::from_str(
            &set_focus(&mut s, &json!({ "t": "stage_focus", "focus": "tables" })).unwrap(),
        )
        .unwrap();
        assert_eq!(
            (ev["kind"].as_str(), ev["focus"].as_str()),
            (Some("focus"), Some("tables"))
        );
        apply(&mut s, &doc_msg()).unwrap();
        assert_eq!(
            s.focus,
            Focus::Tables,
            "the same document again (a reconnect) leaves the class at their tables"
        );
        let snap: Value = serde_json::from_str(&snapshot(&s)).unwrap();
        assert_eq!(snap["focus"], "tables");
        set_focus(&mut s, &json!({ "focus": "present" })).unwrap();
        assert_eq!(s.focus, Focus::Present);
        assert_eq!(set_focus(&mut s, &json!({ "focus": "zoom" })), Err("focus"));
        apply(&mut s, &json!({ "t": "stage_end" })).unwrap();
        assert_eq!(s.focus, Focus::Tables);
    }

    #[test]
    fn the_class_video_and_the_shared_screen() {
        let mut s = StageState::default();
        assert!(!worth_sending(&s));
        let on =
            json!({ "t": "stage_video", "video": { "session": "sess-1", "token": "abc.def.ghi" } });
        let frames = set_video(&mut s, &on).unwrap();
        assert_eq!(frames.len(), 1);
        let ev: Value = serde_json::from_str(&frames[0]).unwrap();
        assert_eq!(
            (ev["kind"].as_str(), ev["video"]["session"].as_str()),
            (Some("video"), Some("sess-1"))
        );
        assert!(worth_sending(&s), "a student joining now needs the video");
        let snap: Value = serde_json::from_str(&snapshot(&s)).unwrap();
        assert_eq!(snap["video"]["token"], "abc.def.ghi");

        set_focus(&mut s, &json!({ "focus": "screen" })).unwrap();
        // the stage coming down doesn't move a class that is watching the screen
        apply(&mut s, &json!({ "t": "stage_end" })).unwrap();
        assert_eq!(s.focus, Focus::Screen);
        // the video going off does: the class goes back to their tables
        let frames = set_video(&mut s, &json!({ "video": null })).unwrap();
        assert_eq!(frames.len(), 2);
        let focus: Value = serde_json::from_str(&frames[1]).unwrap();
        assert_eq!(focus["focus"], "tables");
        assert_eq!(s.video, None);
        assert!(!worth_sending(&s));

        assert_eq!(
            set_video(&mut s, &json!({ "video": { "session": "", "token": "x" } })),
            Err("video.session")
        );
        assert_eq!(
            set_video(&mut s, &json!({ "video": { "session": "s" } })),
            Err("video.token")
        );
    }

    #[test]
    fn featuring_a_table() {
        let mut s = StageState::default();
        let ev: Value = serde_json::from_str(
            &set_focus(&mut s, &json!({ "focus": "feature", "table": "s-t2" })).unwrap(),
        )
        .unwrap();
        assert_eq!(
            ev,
            json!({ "t": "stage_ev", "kind": "focus", "focus": "feature",
                    "feature": { "table": "s-t2", "show": ["N", "S"] } })
        );
        assert!(worth_sending(&s), "a student joining now needs the feature");
        let snap: Value = serde_json::from_str(&snapshot(&s)).unwrap();
        assert_eq!(snap["focus"], "feature");
        assert_eq!(snap["feature"]["table"], "s-t2");

        // the shown hands: any subset, deduplicated, in N E S W order
        let ev: Value = serde_json::from_str(
            &set_feature_show(&mut s, &json!({ "show": ["w", "S", "N", "S"] })).unwrap(),
        )
        .unwrap();
        assert_eq!(
            ev,
            json!({ "t": "stage_ev", "kind": "feature",
                    "feature": { "table": "s-t2", "show": ["N", "S", "W"] } })
        );
        set_feature_show(&mut s, &json!({ "show": [] })).unwrap();
        assert_eq!(s.feature.as_ref().unwrap().show, Vec::<char>::new());
        assert_eq!(
            set_feature_show(&mut s, &json!({ "show": ["X"] })),
            Err("bad_show")
        );
        assert_eq!(set_feature_show(&mut s, &json!({})), Err("bad_show"));
        // featuring with an explicit list; a bad one or no table is refused
        set_focus(
            &mut s,
            &json!({ "focus": "feature", "table": "s-t1", "show": ["E", "W"] }),
        )
        .unwrap();
        assert_eq!(s.feature.as_ref().unwrap().show, vec!['E', 'W']);
        assert_eq!(
            set_focus(&mut s, &json!({ "focus": "feature" })),
            Err("bad_table")
        );
        assert_eq!(
            set_focus(
                &mut s,
                &json!({ "focus": "feature", "table": "t", "show": "NS" })
            ),
            Err("bad_show")
        );
        assert_eq!(featured_table(&s).as_deref(), Some("s-t1"));

        // any other focus clears it, and the event says so
        let ev: Value =
            serde_json::from_str(&set_focus(&mut s, &json!({ "focus": "tables" })).unwrap())
                .unwrap();
        assert_eq!(ev["feature"], Value::Null);
        assert_eq!(s.feature, None);
        assert_eq!(
            set_feature_show(&mut s, &json!({ "show": ["N"] })),
            Err("not_featuring")
        );
        let snap: Value = serde_json::from_str(&snapshot(&s)).unwrap();
        assert_eq!(snap["feature"], Value::Null);

        // a new document on stage takes the class to it
        set_focus(&mut s, &json!({ "focus": "feature", "table": "s-t1" })).unwrap();
        apply(&mut s, &doc_msg()).unwrap();
        assert_eq!((s.focus, s.feature.is_none()), (Focus::Present, true));

        // removing the featured table sends the class back to their tables
        set_focus(&mut s, &json!({ "focus": "feature", "table": "s-t1" })).unwrap();
        assert_eq!(unfeature(&mut s, "s-t9"), None);
        let ev: Value = serde_json::from_str(&unfeature(&mut s, "s-t1").unwrap()).unwrap();
        assert_eq!(ev["focus"], "tables");
        assert_eq!((s.focus, s.feature.is_none()), (Focus::Tables, true));
    }

    #[test]
    fn erase_and_clear() {
        let mut s = StageState::default();
        apply(&mut s, &doc_msg()).unwrap();
        for id in ["a", "b", "c"] {
            apply(&mut s, &json!({ "t": "stage_stroke", "page": 1, "stroke": { "id": id, "width": 0.01, "points": [[0.5, 0.5]] } })).unwrap();
        }
        apply(
            &mut s,
            &json!({ "t": "stage_erase", "page": 1, "ids": ["b"] }),
        )
        .unwrap();
        assert_eq!(s.strokes[&("a".repeat(64), 1)].len(), 2);
        apply(&mut s, &json!({ "t": "stage_clear", "page": 1 })).unwrap();
        assert!(!s.strokes.contains_key(&("a".repeat(64), 1)));
    }

    #[test]
    fn rejects_bad_input() {
        let mut s = StageState::default();
        assert_eq!(
            apply(&mut s, &json!({ "t": "stage_page", "page": 3 })),
            Err("no_doc")
        );
        apply(&mut s, &doc_msg()).unwrap();
        let far = json!({ "t": "stage_stroke", "stroke": { "id": "x", "width": 0.01, "points": [[3.0, 0.5]] } });
        assert_eq!(apply(&mut s, &far), Err("stroke.points"));
        let fat = json!({ "t": "stage_stroke", "stroke": { "id": "x", "width": 0.9, "points": [[0.3, 0.5]] } });
        assert_eq!(apply(&mut s, &fat), Err("stroke.width"));
        let page: Value = serde_json::from_str(
            &apply(&mut s, &json!({ "t": "stage_page", "page": 99 })).unwrap(),
        )
        .unwrap();
        assert_eq!(page["page"], 12); // clamped
    }

    #[test]
    fn a_resent_stroke_replaces_its_earlier_copy() {
        let mut s = StageState::default();
        apply(&mut s, &doc_msg()).unwrap();
        let st = |x: f64| json!({ "t": "stage_stroke", "page": 1, "stroke": { "id": "k1", "width": 0.004, "points": [[x, 0.5]] } });
        apply(&mut s, &st(0.1)).unwrap();
        apply(&mut s, &st(0.2)).unwrap();
        let list = &s.strokes[&("a".repeat(64), 1)];
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["points"][0][0], 0.2);
    }

    #[test]
    fn zoom_is_checked_and_reset_by_a_page_turn() {
        let mut s = StageState::default();
        assert_eq!(
            apply(
                &mut s,
                &json!({ "t": "stage_view", "view": { "z": 2, "cx": 0.5, "cy": 0.5 } })
            ),
            Err("no_doc")
        );
        apply(&mut s, &doc_msg()).unwrap();
        let ev: Value = serde_json::from_str(
            &apply(
                &mut s,
                &json!({ "t": "stage_view", "view": { "z": 20, "cx": 0.0, "cy": 0.71234567 } }),
            )
            .unwrap(),
        )
        .unwrap();
        // zoom capped at 8; the centre kept where the page still fills the view
        assert_eq!(
            ev["view"],
            json!({ "z": 8.0, "cx": 0.0625, "cy": 0.7123, "w": 0.125, "h": 0.125 })
        );
        let snap: Value = serde_json::from_str(&snapshot(&s)).unwrap();
        assert_eq!(snap["view"]["z"], 8.0);
        apply(&mut s, &json!({ "t": "stage_page", "page": 2 })).unwrap();
        assert!(s.view.is_none());
        // z of 1 (or null) is the whole page
        apply(
            &mut s,
            &json!({ "t": "stage_view", "view": { "z": 1, "cx": 0.3, "cy": 0.3 } }),
        )
        .unwrap();
        assert!(s.view.is_none());
        assert_eq!(
            apply(
                &mut s,
                &json!({ "t": "stage_view", "view": { "z": "big" } })
            ),
            Err("view.z")
        );
    }

    #[test]
    fn a_view_can_be_a_region_of_any_shape() {
        let mut s = StageState::default();
        apply(&mut s, &doc_msg()).unwrap();
        // a landscape iPad at its fit width: the whole width, the top half
        let ev: Value = serde_json::from_str(
            &apply(
                &mut s,
                &json!({ "t": "stage_view", "view": { "w": 1.0, "h": 0.5, "cx": 0.5, "cy": 0.1 } }),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            ev["view"],
            json!({ "z": 1.0, "cx": 0.5, "cy": 0.25, "w": 1.0, "h": 0.5 })
        );
        // the whole page either way is no zoom
        apply(
            &mut s,
            &json!({ "t": "stage_view", "view": { "w": 1.0, "h": 1.2, "cx": 0.5, "cy": 0.5 } }),
        )
        .unwrap();
        assert!(s.view.is_none());
        // one side without the other is a mistake
        assert_eq!(
            apply(
                &mut s,
                &json!({ "t": "stage_view", "view": { "w": 0.5, "cx": 0.5, "cy": 0.5 } })
            ),
            Err("view.w")
        );
    }

    #[test]
    fn a_point_can_carry_its_own_width() {
        let ok =
            json!({ "id": "k1", "width": 0.004, "points": [[0.1, 0.2, 0.0021234], [0.3, 0.4]] });
        let st = clean_stroke(&ok).unwrap();
        assert_eq!(st["points"][0], json!([0.1, 0.2, 0.00212]));
        assert_eq!(st["points"][1], json!([0.3, 0.4]));
        let bad = json!({ "id": "k1", "width": 0.004, "points": [[0.1, 0.2, 5.0]] });
        assert_eq!(clean_stroke(&bad), Err("stroke.points"));
    }

    #[tokio::test]
    async fn pairing_codes() {
        let dir = std::env::temp_dir().join(format!("stage-test-{}", std::process::id()));
        let st = Stage::new(dir);
        let c1 = st.pair("sess-1").await;
        assert_eq!(c1.len(), 6);
        assert_eq!(st.session_for(&c1).await.as_deref(), Some("sess-1"));
        let c2 = st.pair("sess-1").await; // a new code replaces the old
        assert!(st.session_for(&c1).await.is_none() || c1 == c2);
        assert_eq!(st.session_for(&c2).await.as_deref(), Some("sess-1"));
        assert!(st.session_for("000000x").await.is_none());
    }

    #[test]
    fn blobs_by_hash() {
        let dir = std::env::temp_dir().join(format!("stage-blob-{}", std::process::id()));
        let st = Stage::new(dir);
        let h = st.put_blob(b"%PDF-1.7 test").unwrap();
        assert_eq!(h.len(), 64);
        assert!(st.blob_path(&h).is_some());
        assert!(st.blob_path("../etc/passwd").is_none());
    }
}
