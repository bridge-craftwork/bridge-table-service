//! In-memory table registry.
//!
//! Phase 0 shape: one process-wide registry of rooms; each room owns a
//! `TableState` behind a mutex plus a broadcast channel that fans server
//! events out to every connected socket. When bots and pacing land
//! (Phase 1), each room's mutation moves into a dedicated tokio task
//! (actor) and the mutex disappears; the registry and broadcast surface
//! stay as they are.
//!
//! State is deliberately in-memory only — v1 table sessions are ephemeral
//! (no persistence), per the project plan.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bridge_types::{Call, Direction, Vulnerability};
use tokio::sync::{broadcast, Mutex, RwLock};

use crate::hot_seat::HotSeat;
use crate::sessions::{Session, Side};
use crate::table::{BoardSetup, TableState};

/// Zombie-seat policy: how long a disconnected occupant keeps their seat
/// human-driven before the bot driver takes over. The seat binding itself
/// is never released — the human reclaims control simply by reconnecting
/// (takeover is a mode check, not a re-seat).
pub const TAKEOVER_AFTER: Duration = Duration::from_secs(60);
/// Shorter grace when the table is blocked waiting on the disconnected
/// seat's turn.
pub const TAKEOVER_AFTER_ON_TURN: Duration = Duration::from_secs(20);

/// Per-room bot-takeover grace. Classroom (`TeacherSet`) sessions keep the
/// generous `DEFAULT` window — students refresh a lot and a lockstep set is
/// teacher-paced. Adhoc friends tables use `FAST`: a closed tab becomes a bot
/// almost immediately, since the host wants play to continue rather than wait
/// out a reconnect that usually isn't coming (Rick, 2026-07-10).
#[derive(Clone, Copy)]
pub struct TakeoverGrace {
    /// Grace while the table is on the disconnected seat's turn (blocking).
    pub on_turn: Duration,
    /// Grace while the seat is not on turn.
    pub off_turn: Duration,
}

impl TakeoverGrace {
    pub const DEFAULT: Self = Self {
        on_turn: TAKEOVER_AFTER_ON_TURN,
        off_turn: TAKEOVER_AFTER,
    };
    /// Friends-table grace: ~3s — long enough to ride out a quick reconnect,
    /// short enough to kill the jarring 20–30s stall.
    pub const FAST: Self = Self {
        on_turn: Duration::from_secs(3),
        off_turn: Duration::from_secs(3),
    };
}

impl Default for TakeoverGrace {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Internal broadcast marker telling every connection to send its own
/// per-viewer redacted snapshot (a broadcast can't carry a snapshot because
/// snapshots are per-viewer). Never forwarded to clients. Used after undo
/// (a rewind can re-hide info) and after the opening lead (dummy goes face
/// up for everyone).
pub const RESYNC: &str = "__resync__";

/// Which backend drives the room's bot seats. **Rules is the default**
/// (instant rulebot cardplay — BEN's cold opening lead was ~57s in the
/// field, Rick 2026-07-03); the others are set via `"bot":"real"` /
/// `"bot":"random"` / `"bot":"slow"` in a hello frame (or `?bot=` on the
/// table URL) and are sticky for the room's lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum BotMode {
    /// BBA bidding + BEN cardplay, with bridge-rulebot as the cardplay
    /// fallback (Pass for bidding). Opt-in via `bot:real` — BEN is slow
    /// (~10-60s cold), so only when you specifically want its cardplay.
    Real = 0,
    /// Instant deterministic RandomLegal cardplay. Bidding is real (BBA), like
    /// every mode — an all-pass auction leaves nothing to play. Fast-bot testing.
    Random = 1,
    /// BBA bidding + instant rule-based cardplay (bridge-rulebot) — real
    /// contracts defended without BEN in the loop. **Default.**
    #[default]
    Rules = 2,
    /// Rules mode with human-mimicking pacing: N/S play each card after a
    /// random 3-10s think, E/W stay fast. For teacher-console testing —
    /// boards last long enough to observe and interact (Rick 2026-07-02).
    Slow = 3,
}

impl BotMode {
    pub fn parse(s: &str) -> Option<BotMode> {
        match s {
            "real" => Some(BotMode::Real),
            "random" => Some(BotMode::Random),
            "rules" => Some(BotMode::Rules),
            "slow" => Some(BotMode::Slow),
            _ => None,
        }
    }

    pub fn from_u8(v: u8) -> BotMode {
        match v {
            1 => BotMode::Random,
            2 => BotMode::Rules,
            3 => BotMode::Slow,
            _ => BotMode::Real,
        }
    }

    /// Wire name, echoed in the welcome frame's `bot_mode`.
    pub fn as_str(&self) -> &'static str {
        match self {
            BotMode::Real => "real",
            BotMode::Random => "random",
            BotMode::Rules => "rules",
            BotMode::Slow => "slow",
        }
    }
}

/// How a board runs (Rick 2026-07-02, deal-source requirements): full
/// bridge, auction-only drills, or cardplay-only drills. Sticky per room,
/// set via the `deal` message's optional `mode`; demo-room only for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BoardMode {
    #[default]
    BidAndPlay,
    /// Board completes at the final contract; all hands revealed for
    /// discussion. No cardplay (bots don't act, plays are rejected).
    BidOnly,
    /// The auction is automatic, for EVERY seat (humans included, silently):
    /// the source file's auction when the board has one (`script_auction`),
    /// otherwise BBA's. Play starts at the resulting contract.
    PlayOnly,
}

impl BoardMode {
    pub fn parse(s: &str) -> Option<BoardMode> {
        match s {
            "bid-and-play" => Some(BoardMode::BidAndPlay),
            "bid-only" => Some(BoardMode::BidOnly),
            "play-only" => Some(BoardMode::PlayOnly),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            BoardMode::BidAndPlay => "bid-and-play",
            BoardMode::BidOnly => "bid-only",
            BoardMode::PlayOnly => "play-only",
        }
    }

    pub fn from_u8(v: u8) -> BoardMode {
        match v {
            1 => BoardMode::BidOnly,
            2 => BoardMode::PlayOnly,
            _ => BoardMode::BidAndPlay,
        }
    }
}

/// A seated (or recently seated) occupant.
#[derive(Debug, Clone)]
pub struct Occupant {
    /// Ticket subject (user or guest id).
    pub sub: String,
    pub name: String,
    pub connected: bool,
    /// When the occupant's socket dropped (None while connected). Drives
    /// the bot-takeover grace periods above.
    pub disconnected_at: Option<Instant>,
    /// They stepped away ({"t":"away"}): the seat stays theirs and a bot plays
    /// it, at once, until they say they're back. Survives a reconnect.
    pub away: bool,
}

/// A seat held for an invited friend (friendship Phase 4) until they redeem it
/// — a joining ticket whose `sub` matches seats directly (see
/// `Session::place_seat`) — or `expires_at` passes. Created by the Mac API over
/// the admin channel *after* it has verified the friendship; the table service
/// itself has no friend graph, so it only holds the seat. A reserved seat is
/// absent from `seats` (a bot fills it until the friend arrives), so it never
/// blocks play; it just renders as `reserved` and can't be auto-seated by
/// someone else.
#[derive(Debug, Clone)]
pub struct Reservation {
    /// The invitee's future ticket subject (their account/user id).
    pub sub: String,
    pub name: String,
    pub expires_at: Instant,
}

pub struct Room {
    pub id: String,
    pub state: Mutex<RoomInner>,
    /// Serialized ServerMsg JSON, fanned out to every socket in the room.
    pub events: broadcast::Sender<String>,
    /// True while a bot-driver task is live for this room (see bots::kick).
    pub bot_running: std::sync::atomic::AtomicBool,
    /// True once the per-room keepalive watchdog is spawned (see
    /// bots::ensure_keepalive) — it periodically re-kicks the driver so a
    /// disconnected seat's bot takeover happens without another human action.
    pub keepalive_running: std::sync::atomic::AtomicBool,
    /// Bot backend for this room, stored as `BotMode as u8` (see `BotMode`;
    /// read via `Room::bot_mode()`).
    pub bot_mode_raw: std::sync::atomic::AtomicU8,
    /// BBA's predicted auction for the current board (complete, from call
    /// 1). Bot calls are served from it while the actual auction remains a
    /// prefix; divergence or undo re-requests (see bots/bba.rs). Separate
    /// from `state` so an in-flight BBA request never blocks humans.
    pub bba_cache: Mutex<Option<Vec<Call>>>,
    /// Back-reference to the owning session (None for the demo room). Weak
    /// so removing a session from the registry actually frees it; used to
    /// push lobby refreshes to the teacher after any table change.
    pub session: Option<Weak<Session>>,
    /// The teacher removed this table (`Session::remove_table`). Its keepalive
    /// loop exits and `bots::kick` does nothing from then on.
    pub closed: std::sync::atomic::AtomicBool,
    /// The teacher's switch for this table's bots, over the session's master
    /// Start/Stop (Shark-style): 0 = follow the master, 1 = run, 2 = stopped.
    /// Pressing the master clears it on every table (see
    /// `Session::set_bots_paused`).
    pub bots_local: std::sync::atomic::AtomicU8,
}

pub struct RoomInner {
    pub table: TableState,
    pub seats: HashMap<Direction, Occupant>,
    /// Index into the owning session's board list (always 0 for the demo
    /// room). The session's `advance` moves it forward.
    pub board_index: usize,
    /// Seats the current board is turned from its file, clockwise (hot_seat.rs).
    pub rotation: u8,
    /// A person (or the teacher for them) has bid, played or claimed on this
    /// board, so it must not be dealt again under them.
    pub human_acted: bool,
    /// Counts deals, so a bot's answer for the last board is never applied to
    /// this one (`seq` alone can't tell: both start at 0).
    pub deal_no: u64,
    /// How boards run at this table (see `BoardMode`).
    pub board_mode: BoardMode,
    /// Play the source file's opening lead for whoever is on lead (third-hand
    /// lessons), then play on as usual. See bots.rs `mode_forces_bot`.
    pub file_lead: bool,
    /// Bot-takeover grace for this room's seats (see `TakeoverGrace`); set
    /// from the owning session's kind.
    pub takeover: TakeoverGrace,
    /// Seats the host has explicitly left EMPTY (open, no bot). An absent seat
    /// is normally bot-driven; a seat in here is nobody's — the table pauses on
    /// its turn until a human sits or the host seats a bot. Cleared when a seat
    /// is occupied. This is the third seat state beyond human / bot.
    pub no_bot: HashSet<Direction>,
    /// Seats held for an invited friend (friendship Phase 4), keyed by
    /// direction. A reserved seat renders as `reserved` and is redeemed when a
    /// ticket with the matching `sub` joins; a bot fills it meanwhile. Never
    /// coexists with an occupant in `seats` (reserving requires the seat vacant;
    /// seating clears the reservation).
    pub reservations: HashMap<Direction, Reservation>,
    /// Sides whose BOT seats always pass in the auction (PassBot) instead of
    /// bidding via BBA. Cardplay is unaffected (still the room's cardplay bot).
    /// For BBO-style bidding practice where you don't want the opponents
    /// getting creative. Human seats bid normally regardless.
    pub pass_sides: HashSet<Side>,
    /// When the last trick finished: (completed tricks at the time, instant).
    /// No bot leads the next trick until `bots::TRICK_VIEW` has passed, so
    /// everyone sees the finished trick (whoever played its last card).
    pub trick_done_at: Option<(usize, Instant)>,
}

impl Room {
    pub fn new(
        id: String,
        board: BoardSetup,
        session: Option<Weak<Session>>,
        takeover: TakeoverGrace,
    ) -> Arc<Self> {
        let (events, _) = broadcast::channel(256);
        Arc::new(Self {
            id,
            state: Mutex::new(RoomInner {
                table: TableState::new(board),
                seats: HashMap::new(),
                board_index: 0,
                rotation: 0,
                human_acted: false,
                deal_no: 0,
                board_mode: BoardMode::default(),
                file_lead: false,
                takeover,
                no_bot: HashSet::new(),
                reservations: HashMap::new(),
                pass_sides: HashSet::new(),
                trick_done_at: None,
            }),
            events,
            bot_running: std::sync::atomic::AtomicBool::new(false),
            keepalive_running: std::sync::atomic::AtomicBool::new(false),
            bot_mode_raw: std::sync::atomic::AtomicU8::new(BotMode::Rules as u8),
            bba_cache: Mutex::new(None),
            session,
            closed: std::sync::atomic::AtomicBool::new(false),
            bots_local: std::sync::atomic::AtomicU8::new(0),
        })
    }

    /// True once the teacher has removed this table.
    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// This table's own bot switch: None follows the session's master,
    /// Some(true) runs, Some(false) is stopped.
    pub fn bots_local(&self) -> Option<bool> {
        match self.bots_local.load(std::sync::atomic::Ordering::SeqCst) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }
    pub fn set_bots_local(&self, on: Option<bool>) {
        let raw = match on {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        };
        self.bots_local
            .store(raw, std::sync::atomic::Ordering::SeqCst);
    }
    /// Whether this table's bots are stopped: its own switch, else the master.
    pub fn bots_stopped(&self) -> bool {
        match self.bots_local() {
            Some(run) => !run,
            None => self.session().is_some_and(|s| s.bots_paused()),
        }
    }

    /// The owning session, if this room belongs to one (and it's alive).
    pub fn session(&self) -> Option<Arc<Session>> {
        self.session.as_ref().and_then(|w| w.upgrade())
    }

    /// The room's current bot backend.
    pub fn bot_mode(&self) -> BotMode {
        BotMode::from_u8(self.bot_mode_raw.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Switch the room's bot backend (sticky; see `BotMode`).
    pub fn set_bot_mode(&self, mode: BotMode) {
        self.bot_mode_raw
            .store(mode as u8, std::sync::atomic::Ordering::Relaxed);
    }

    /// Push a lobby refresh to the session's teacher connections (no-op for
    /// the demo room). Cheap; called after any state change worth showing
    /// on the teacher grid.
    pub fn notify_session_lobby(&self) {
        if let Some(s) = self.session() {
            s.notify_lobby();
        }
    }

    /// Broadcast a serialized event to everyone in the room. Errors (no
    /// receivers) are fine — an empty room still accepts actions.
    pub fn broadcast(&self, msg: String) {
        let _ = self.events.send(msg);
    }

    /// Ask every connection to rebuild and send its own redacted snapshot.
    pub fn broadcast_resync(&self) {
        self.broadcast(RESYNC.to_string());
    }

    /// A room on the demo board, for unit tests in other modules.
    #[cfg(test)]
    pub fn new_for_test(id: &str) -> Arc<Self> {
        Self::new(id.to_string(), demo_board(), None, TakeoverGrace::DEFAULT)
    }
}

impl RoomInner {
    /// Deal `board` (0-based `index` in the set) fresh, turned so its hot seat
    /// lands where the setting puts it at this table.
    pub fn deal(&mut self, index: usize, board: &BoardSetup, hot: crate::hot_seat::SeatHot) {
        self.board_index = index;
        self.rotation = hot.rotation(board.hot_seat, &self.people(), index);
        let turned = (0..self.rotation).fold(board.clone(), |b, _| rotate_board_one(b));
        self.table = TableState::new(turned);
        self.human_acted = false;
        self.deal_no += 1;
        self.trick_done_at = None;
    }

    /// Apply a bid, play or claim to the table, noting when a play finishes a
    /// trick (`trick_done_at`). Every call and card goes through here.
    pub fn apply(&mut self, action: crate::table::Action) -> Result<usize, String> {
        let is_play = matches!(action, crate::table::Action::Play { .. });
        let seq = self.table.apply(action)?;
        if is_play {
            let f = self.table.fold();
            let trick_done = f
                .current_trick
                .as_ref()
                .is_none_or(|(_, plays)| plays.is_empty());
            if trick_done && !f.completed_tricks.is_empty() {
                self.trick_done_at = Some((f.completed_tricks.len(), Instant::now()));
            }
        }
        Ok(seq)
    }

    /// A person holds a seat here: connected, or stepped away (they'll be
    /// back). A table without one has nobody to play for, so its bots rest.
    pub fn has_people(&self) -> bool {
        self.seats.values().any(|o| o.connected || o.away)
    }

    /// The seats people are playing (a student gone past the bot-takeover
    /// grace doesn't count).
    pub fn people(&self) -> Vec<Direction> {
        let now = Instant::now();
        self.seats
            .keys()
            .copied()
            .filter(|&s| !self.seat_bot_controlled(s, false, now))
            .collect()
    }

    /// Seat `sub` at the first free seat in the order N, S, W, E. If the sub was
    /// already seated (reconnect), rebind that seat instead.
    pub fn seat_or_rebind(&mut self, sub: &str, name: &str) -> Option<Direction> {
        use Direction::*;
        if let Some((&seat, _)) = self.seats.iter().find(|(_, o)| o.sub == sub) {
            let occ = self.seats.get_mut(&seat).unwrap();
            occ.connected = true;
            occ.disconnected_at = None;
            occ.name = name.to_string();
            return Some(seat);
        }
        // Fill order N, S, W, E (Rick, 2026-07-30). The session owner is seated at South
        // explicitly (`place_seat`), so in practice the FIRST arrival takes North — the
        // owner's PARTNER — and bots hold the opposition. Two friends at a table end up
        // playing together, which is what they came for; the old South-first order
        // handed the first guest West, an opponent.
        //
        // A seat is taken only when it has no OCCUPANT, and an unoccupied seat is
        // exactly what "a bot plays it" means here — so this fills bot seats and can
        // never displace a person. A fifth arrival gets None and kibitzes.
        for seat in [North, South, West, East] {
            if let std::collections::hash_map::Entry::Vacant(e) = self.seats.entry(seat) {
                e.insert(Occupant {
                    sub: sub.to_string(),
                    name: name.to_string(),
                    connected: true,
                    disconnected_at: None,
                    away: false,
                });
                self.no_bot.remove(&seat); // occupied → no longer an open seat
                return Some(seat);
            }
        }
        None // table full → kibitzer
    }

    /// Seat `sub` at `seat` iff it's vacant. Used by the seat policies and
    /// the teacher's assign_seat (which vacates first).
    pub fn try_seat(&mut self, seat: Direction, sub: &str, name: &str) -> bool {
        self.try_place(
            seat,
            Occupant {
                sub: sub.to_string(),
                name: name.to_string(),
                connected: true,
                disconnected_at: None,
                away: false,
            },
        )
    }

    /// Place a pre-built occupant (preserves connected/disconnected state
    /// when the teacher moves someone between seats) iff the seat is
    /// vacant.
    pub fn try_place(&mut self, seat: Direction, occ: Occupant) -> bool {
        if let std::collections::hash_map::Entry::Vacant(e) = self.seats.entry(seat) {
            e.insert(occ);
            self.no_bot.remove(&seat); // occupied → no longer an open seat
            true
        } else {
            false
        }
    }

    /// Mark an (already-vacated) seat as EMPTY — open, no bot. The table pauses
    /// on this seat's turn until someone sits or a bot is placed.
    pub fn set_empty(&mut self, seat: Direction) {
        self.no_bot.insert(seat);
    }

    /// Mark an (already-vacated) seat as BOT — the default absent state. Undoes
    /// `set_empty` so the bot driver takes the seat.
    pub fn set_bot(&mut self, seat: Direction) {
        self.no_bot.remove(&seat);
    }

    // ── Seat reservations (friendship Phase 4) ──────────────────────────────

    /// The live (unexpired) reservation for a seat, if any. Lazy expiry: an
    /// entry past `expires_at` reads as absent so displays/redemption are correct
    /// even before the sweep removes it.
    pub fn active_reservation(&self, seat: Direction, now: Instant) -> Option<&Reservation> {
        self.reservations.get(&seat).filter(|r| r.expires_at > now)
    }

    /// Hold a vacant seat for `sub` until `expires_at`. Fails if a human already
    /// occupies it; replaces any prior reservation for the same seat (re-invite).
    /// Clears the `no_bot` flag so the seat isn't ALSO an explicit-empty.
    pub fn try_reserve(
        &mut self,
        seat: Direction,
        sub: &str,
        name: &str,
        expires_at: Instant,
    ) -> bool {
        if self.seats.contains_key(&seat) {
            return false;
        }
        self.no_bot.remove(&seat);
        self.reservations.insert(
            seat,
            Reservation {
                sub: sub.to_string(),
                name: name.to_string(),
                expires_at,
            },
        );
        true
    }

    /// Release a reservation (decline / host cancel / redeemed). Returns whether
    /// one was present.
    pub fn cancel_reservation(&mut self, seat: Direction) -> bool {
        self.reservations.remove(&seat).is_some()
    }

    /// Drop expired reservations; returns the seats that changed (for a
    /// re-broadcast). Called by the keepalive sweep.
    pub fn sweep_reservations(&mut self, now: Instant) -> Vec<Direction> {
        let expired: Vec<Direction> = self
            .reservations
            .iter()
            .filter(|(_, r)| r.expires_at <= now)
            .map(|(&s, _)| s)
            .collect();
        for seat in &expired {
            self.reservations.remove(seat);
        }
        expired
    }

    /// The seat reserved for `sub` (unexpired), if any — the redemption lookup.
    pub fn reserved_seat_for(&self, sub: &str, now: Instant) -> Option<Direction> {
        self.reservations
            .iter()
            .find(|(_, r)| r.sub == sub && r.expires_at > now)
            .map(|(&s, _)| s)
    }

    /// Vacate a seat (teacher boot / assign away). Returns the removed
    /// occupant.
    pub fn vacate(&mut self, seat: Direction) -> Option<Occupant> {
        self.seats.remove(&seat)
    }

    /// `sub` stepped away from the table (a bot plays their seats) or came
    /// back. Returns whether anything changed.
    pub fn set_away(&mut self, sub: &str, away: bool) -> bool {
        let mut changed = false;
        for occ in self.seats.values_mut().filter(|o| o.sub == sub) {
            changed |= occ.away != away;
            occ.away = away;
        }
        changed
    }

    pub fn mark_disconnected(&mut self, sub: &str) {
        for occ in self.seats.values_mut() {
            if occ.sub == sub {
                occ.connected = false;
                occ.disconnected_at = Some(Instant::now());
            }
        }
    }

    /// Zombie-seat policy: should the bot driver act for `seat` right now?
    /// True for an empty seat, and for a seat whose occupant has been
    /// disconnected past the grace period (`TAKEOVER_AFTER_ON_TURN` when the
    /// table is waiting on this seat, `TAKEOVER_AFTER` otherwise). The seat
    /// binding is untouched — a reconnect (seat_or_rebind) instantly returns
    /// control to the human. `now` is injected for testability.
    /// Who controls a declarer-side seat's cards during play. Bridge:
    /// declarer plays dummy's cards. Teaching twist (Shark-style, Rick
    /// 2026-07-02): when the DECLARER seat is bot-controlled but a human
    /// sits at dummy, that human plays the hand — declarer's cards and
    /// dummy's both.
    pub fn declarer_side_controller(
        &self,
        declarer: Direction,
        on_turn: bool,
        now: Instant,
    ) -> Direction {
        if !self.seat_bot_controlled(declarer, on_turn, now) {
            return declarer;
        }
        let dummy = declarer.partner();
        if !self.seat_bot_controlled(dummy, on_turn, now) {
            return dummy;
        }
        declarer
    }

    /// Mode-aware board result: on a bid-only board the board is complete
    /// as soon as the auction lands on a contract (no tricks to report);
    /// everything else defers to the table's own result.
    pub fn result_json(&self) -> Option<serde_json::Value> {
        if self.board_mode == BoardMode::BidOnly {
            let f = self.table.fold();
            if f.phase == crate::table::Phase::Play {
                let c = f.contract.as_ref().expect("play phase has a contract");
                return Some(serde_json::json!({
                    "passed_out": false,
                    "bid_only": true,
                    "contract": {
                        "text": c.to_pbn(),
                        "declarer": c.declarer.to_char().to_string(),
                    },
                }));
            }
        }
        self.table.board_result_json()
    }

    /// The seq to rewind to for "undo to the last human action": the index
    /// of the most recent action (bid OR card play) in the log whose ACTOR
    /// seat is currently human-controlled. Rewinding `undo_to` to this seq
    /// drops that action and everything after it, leaving the human seat on
    /// turn (so the bot driver, which only acts for bot-controlled seats,
    /// won't immediately replay it).
    ///
    /// "Human-controlled" uses CURRENT occupancy via `seat_bot_controlled`
    /// (on-turn grace): a connected occupant is human; an empty seat, or one
    /// whose occupant disconnected past the takeover grace, is a bot. This is
    /// deliberately the inverse of the bot-driver's own control test, so the
    /// seat we rewind to is by construction one the driver will wait on.
    ///
    /// Returns None when no logged action was performed by a human-controlled
    /// seat (nobody human has acted yet on this board, or every seat is a bot).
    pub fn last_human_action_seq(&self, now: Instant) -> Option<usize> {
        for (i, action) in self.table.actions.iter().enumerate().rev() {
            let seat = match action {
                crate::table::Action::Call { seat, .. } => *seat,
                crate::table::Action::Play { seat, .. } => *seat,
                crate::table::Action::Claim { seat, .. } => *seat,
            };
            if !self.seat_bot_controlled(seat, true, now) {
                return Some(i);
            }
        }
        None
    }

    pub fn seat_bot_controlled(&self, seat: Direction, on_turn: bool, now: Instant) -> bool {
        let Some(occ) = self.seats.get(&seat) else {
            // Absent seat: normally a bot — UNLESS the host marked it empty
            // (open, no bot), in which case nobody drives it and the table
            // pauses on its turn until someone sits.
            return !self.no_bot.contains(&seat);
        };
        if occ.away {
            return true;
        }
        if occ.connected {
            return false;
        }
        let grace = if on_turn {
            self.takeover.on_turn
        } else {
            self.takeover.off_turn
        };
        occ.disconnected_at
            .is_some_and(|t| now.duration_since(t) >= grace)
    }

    pub fn seats_json(&self) -> serde_json::Value {
        let now = Instant::now();
        let mut m = serde_json::Map::new();
        for seat in Direction::ALL {
            let v = match self.seats.get(&seat) {
                Some(o) => serde_json::json!({
                    "kind": "human",
                    "name": o.name,
                    "connected": o.connected,
                    "away": o.away,
                }),
                // Held for an invited friend until they redeem it (a bot fills it
                // meanwhile). Checked before the bot/empty fallthrough.
                None => match self.active_reservation(seat, now) {
                    Some(r) => serde_json::json!({ "kind": "reserved", "name": r.name }),
                    // Absent: a bot by default, or "empty" (open, no bot) if the
                    // host removed the occupant without seating a bot.
                    None if self.no_bot.contains(&seat) => serde_json::json!({ "kind": "empty" }),
                    None => serde_json::json!({ "kind": "bot" }),
                },
            };
            m.insert(seat.to_char().to_string(), v);
        }
        serde_json::Value::Object(m)
    }

    /// Sides whose bots always pass (PassBot), as `["NS","EW"]` for the client.
    pub fn pass_sides_json(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.pass_sides
                .iter()
                .map(|s| serde_json::Value::String(s.key().to_string()))
                .collect(),
        )
    }
}

pub struct Registry {
    rooms: RwLock<HashMap<String, Arc<Room>>>,
    /// Live sessions by id (hello tickets route on `session_id`). Session
    /// rooms live inside their session, not in `rooms` (which now only
    /// holds the dev demo room).
    sessions: RwLock<HashMap<String, Arc<Session>>>,
}

impl Registry {
    pub fn new() -> Self {
        Self {
            rooms: RwLock::new(HashMap::new()),
            sessions: RwLock::new(HashMap::new()),
        }
    }

    pub async fn get(&self, id: &str) -> Option<Arc<Room>> {
        self.rooms.read().await.get(id).cloned()
    }

    pub async fn get_session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.read().await.get(id).cloned()
    }

    /// Register a session. If the id is already live, the existing session
    /// is kept and returned (idempotent create: a retried admin POST must
    /// not nuke a session with people at its tables).
    pub async fn insert_session(&self, session: Arc<Session>) -> (Arc<Session>, bool) {
        let mut sessions = self.sessions.write().await;
        if let Some(existing) = sessions.get(&session.id) {
            return (existing.clone(), false);
        }
        sessions.insert(session.id.clone(), session.clone());
        (session, true)
    }

    pub async fn remove_session(&self, id: &str) -> Option<Arc<Session>> {
        self.sessions.write().await.remove(id)
    }

    /// Get the demo room, creating it on first use. Kept for dev: a ticket
    /// with `session_id == "demo"` lands here without any admin setup.
    pub async fn demo_room(&self) -> Arc<Room> {
        let mut rooms = self.rooms.write().await;
        if let Some(r) = rooms.get("demo") {
            return r.clone();
        }
        let board = demo_board();
        let room = Room::new("demo".to_string(), board, None, TakeoverGrace::DEFAULT);
        rooms.insert("demo".to_string(), room.clone());
        room
    }
}

/// Standard duplicate vulnerability for a board number (16-board cycle).
fn vulnerability_for(number: u32) -> Vulnerability {
    const CYCLE: [Vulnerability; 16] = [
        Vulnerability::None,
        Vulnerability::NorthSouth,
        Vulnerability::EastWest,
        Vulnerability::Both,
        Vulnerability::NorthSouth,
        Vulnerability::EastWest,
        Vulnerability::Both,
        Vulnerability::None,
        Vulnerability::EastWest,
        Vulnerability::Both,
        Vulnerability::None,
        Vulnerability::NorthSouth,
        Vulnerability::Both,
        Vulnerability::None,
        Vulnerability::NorthSouth,
        Vulnerability::EastWest,
    ];
    CYCLE[((number.max(1) - 1) % 16) as usize]
}

/// A uniformly random board: 52-card shuffle, standard dealer rotation and
/// vulnerability cycle for `number`. Plain `rand` — deliberately NOT the
/// dealer3 constraint engine (that's the "dealer script" source).
pub fn random_board(number: u32) -> BoardSetup {
    use bridge_types::{Card, Deal, Hand};
    use rand::seq::SliceRandom;

    let mut cards: Vec<Card> = (0..52).filter_map(Card::from_index).collect();
    cards.shuffle(&mut rand::thread_rng());
    let mut deal = Deal::new();
    for (i, seat) in Direction::ALL.iter().enumerate() {
        let mut hand = Hand::new();
        for c in &cards[i * 13..(i + 1) * 13] {
            hand.add_card(*c);
        }
        hand.sort();
        deal.set_hand(*seat, hand);
    }
    BoardSetup {
        number,
        dealer: Direction::ALL[((number.max(1) - 1) % 4) as usize],
        vulnerable: vulnerability_for(number),
        deal,
        play_line: None,
        script_auction: None,
        hot_seat: HotSeat::dealer(Direction::ALL[((number.max(1) - 1) % 4) as usize]),
    }
}

/// Parse a client-supplied single-board PBN into a BoardSetup, optionally
/// rotating the deal `rotate` seats clockwise (each hand's owner moves
/// N→E→S→W; dealer rotates with it — "auto-rotate rotates the deal, not
/// the players"). Rejects anything without a complete 52-card deal.
pub fn board_from_pbn(pbn: &str, rotate: u8, number: u32) -> Result<BoardSetup, String> {
    let boards = bridge_encodings::pbn::read_pbn(pbn).map_err(|e| format!("PBN parse: {e}"))?;
    let b = boards.first().ok_or("PBN contains no boards")?;
    let mut setup = BoardSetup {
        number: b.number.unwrap_or(number),
        dealer: b.dealer.unwrap_or(Direction::North),
        vulnerable: b.vulnerable,
        deal: b.deal.clone(),
        play_line: crate::table::PlayLine::from_sequence(b.play.as_ref()),
        script_auction: crate::table::ScriptAuction::from_board(
            b,
            b.dealer.unwrap_or(Direction::North),
        ),
        hot_seat: HotSeat::of_board(b, b.dealer.unwrap_or(Direction::North)),
    };
    if setup.deal.total_cards() != 52 {
        return Err(format!(
            "deal has {} cards, expected 52",
            setup.deal.total_cards()
        ));
    }
    for _ in 0..(rotate % 4) {
        setup = rotate_board_one(setup);
    }
    Ok(setup)
}

/// Rotate every hand (and the dealer) one seat clockwise. The vulnerability
/// turns with the deal (North-South's hands are now East-West's), and so do
/// the file's play line and auction (the auction is dealer-relative, so its
/// calls stay as they are).
fn rotate_board_one(b: BoardSetup) -> BoardSetup {
    use bridge_types::{Deal, Vulnerability};
    let mut deal = Deal::new();
    for seat in Direction::ALL {
        deal.set_hand(seat.next(), b.deal.hand(seat).clone());
    }
    let vulnerable = match b.vulnerable {
        Vulnerability::NorthSouth => Vulnerability::EastWest,
        Vulnerability::EastWest => Vulnerability::NorthSouth,
        v => v,
    };
    BoardSetup {
        number: b.number,
        dealer: b.dealer.next(),
        vulnerable,
        deal,
        play_line: b.play_line.as_ref().map(crate::table::PlayLine::rotated),
        script_auction: b.script_auction,
        hot_seat: HotSeat {
            seat: b.hot_seat.seat.next(),
            ..b.hot_seat
        },
    }
}

/// A deliberately fake "no deal loaded" placeholder: each seat holds one full
/// suit (N=♠, E=♥, S=♦, W=♣) so it reads as an obvious placeholder, not a real
/// hand, if it ever shows through the client's waiting overlay (Rick
/// 2026-07-04). Board 0 = the not-a-real-board sentinel.
pub fn placeholder_board() -> BoardSetup {
    let pbn = "[Board \"0\"]\n[Dealer \"N\"]\n[Vulnerable \"None\"]\n[Deal \"N:AKQJT98765432... .AKQJT98765432.. ..AKQJT98765432. ...AKQJT98765432\"]\n";
    let boards = bridge_encodings::pbn::read_pbn(pbn).expect("placeholder PBN parses");
    let b = &boards[0];
    BoardSetup {
        number: b.number.unwrap_or(0),
        dealer: b.dealer.unwrap_or(Direction::North),
        vulnerable: b.vulnerable,
        deal: b.deal.clone(),
        play_line: None,
        script_auction: None,
        hot_seat: HotSeat::dealer(b.dealer.unwrap_or(Direction::North)),
    }
}

/// Board 1 of the PBN spec's example deal — a fixed, valid deal so the demo
/// table is deterministic.
fn demo_board() -> BoardSetup {
    let pbn = "[Board \"1\"]\n[Dealer \"N\"]\n[Vulnerable \"None\"]\n[Deal \"N:K843.T542.J6.863 AQJ7.K.Q75.AT942 962.AJ7.KT82.J75 T5.Q9863.A943.KQ\"]\n";
    let boards = bridge_encodings::pbn::read_pbn(pbn).expect("demo PBN parses");
    let b = &boards[0];
    BoardSetup {
        number: b.number.unwrap_or(1),
        dealer: b.dealer.unwrap_or(Direction::North),
        vulnerable: b.vulnerable,
        deal: b.deal.clone(),
        play_line: None,
        script_auction: None,
        hot_seat: HotSeat::dealer(b.dealer.unwrap_or(Direction::North)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_board_parses_and_is_full() {
        let b = demo_board();
        assert_eq!(b.deal.total_cards(), 52);
        assert_eq!(b.dealer, Direction::North);
    }

    #[test]
    fn random_board_is_complete_with_standard_rotation() {
        let b = random_board(2);
        assert_eq!(b.deal.total_cards(), 52);
        assert!(b.deal.is_valid());
        assert_eq!(b.dealer, Direction::East); // board 2 dealer
        assert_eq!(b.vulnerable, Vulnerability::NorthSouth); // board 2 vul
                                                             // Two shuffles almost surely differ (collision odds are astronomical).
        let b2 = random_board(2);
        assert_ne!(
            b.deal.hand(Direction::North).cards(),
            b2.deal.hand(Direction::North).cards()
        );
    }

    #[test]
    fn board_from_pbn_parses_and_rotates() {
        let pbn = "[Board \"7\"]\n[Dealer \"S\"]\n[Vulnerable \"Both\"]\n[Deal \"N:K843.T542.J6.863 AQJ7.K.Q75.AT942 962.AJ7.KT82.J75 T5.Q9863.A943.KQ\"]\n";
        let b = board_from_pbn(pbn, 0, 99).unwrap();
        assert_eq!(b.number, 7);
        assert_eq!(b.dealer, Direction::South);
        assert_eq!(b.vulnerable, Vulnerability::Both);
        let north_cards = b.deal.hand(Direction::North).cards().to_vec();

        // Rotate 1: every hand moves one seat clockwise, dealer too.
        let r = board_from_pbn(pbn, 1, 99).unwrap();
        assert_eq!(r.dealer, Direction::West);
        assert_eq!(r.deal.hand(Direction::East).cards().to_vec(), north_cards);
        assert_eq!(r.deal.total_cards(), 52);

        // The vulnerability and the file's play turn with the deal.
        let pbn_ns = "[Board \"7\"]\n[Dealer \"S\"]\n[Vulnerable \"NS\"]\n[Deal \"N:K843.T542.J6.863 AQJ7.K.Q75.AT942 962.AJ7.KT82.J75 T5.Q9863.A943.KQ\"]\n[Contract \"2S\"]\n[Declarer \"N\"]\n[Play \"E\"]\nHK - - -\n";
        let r = board_from_pbn(pbn_ns, 1, 99).unwrap();
        assert_eq!(r.vulnerable, Vulnerability::EastWest);
        let hk = bridge_types::Card::new(bridge_types::Suit::Hearts, bridge_types::Rank::King);
        assert_eq!(
            r.play_line.as_ref().unwrap().card_for(Direction::South, 0),
            Some(hk)
        );
        assert!(r.deal.hand(Direction::South).cards().contains(&hk));
        assert!(r.script_auction.as_ref().unwrap().synthetic);

        // Garbage and short deals are rejected.
        assert!(board_from_pbn("not pbn at all", 0, 1).is_err());
    }

    #[test]
    fn seating_fills_south_first_and_rebinds() {
        let board = demo_board();
        let mut inner = RoomInner {
            table: TableState::new(board),
            seats: HashMap::new(),
            board_index: 0,
            rotation: 0,
            human_acted: false,
            deal_no: 0,
            board_mode: BoardMode::default(),
            file_lead: false,
            takeover: TakeoverGrace::DEFAULT,
            no_bot: HashSet::new(),
            reservations: HashMap::new(),
            pass_sides: HashSet::new(),
            trick_done_at: None,
        };
        // N, S, W, E: with the owner pinned to South by place_seat, the first arrival
        // lands at North — partnering the host rather than opposing them.
        assert_eq!(inner.seat_or_rebind("u1", "Alice"), Some(Direction::North));
        assert_eq!(inner.seat_or_rebind("u2", "Bob"), Some(Direction::South));
        // Reconnect keeps the seat.
        assert_eq!(inner.seat_or_rebind("u1", "Alice"), Some(Direction::North));
        assert_eq!(inner.seat_or_rebind("u3", "Cam"), Some(Direction::West));
        assert_eq!(inner.seat_or_rebind("u4", "Dee"), Some(Direction::East));
        // Fifth person kibitzes.
        assert_eq!(inner.seat_or_rebind("u5", "Eve"), None);
    }

    #[test]
    fn reservation_holds_a_vacant_seat_and_renders_reserved() {
        let mut inner = inner_with(&[]);
        let now = Instant::now();
        let future = now + Duration::from_secs(120);
        assert!(inner.try_reserve(Direction::North, "u-friend", "Alice", future));
        let seats = inner.seats_json();
        assert_eq!(seats["N"]["kind"], "reserved");
        assert_eq!(seats["N"]["name"], "Alice");
        // Redemption lookup finds the seat by sub, and only that sub.
        assert_eq!(
            inner.reserved_seat_for("u-friend", now),
            Some(Direction::North)
        );
        assert_eq!(inner.reserved_seat_for("someone-else", now), None);
    }

    #[test]
    fn cannot_reserve_an_occupied_seat() {
        let mut inner = inner_with(&["u1"]); // seats u1 at South
        let future = Instant::now() + Duration::from_secs(120);
        assert!(!inner.try_reserve(Direction::South, "u-friend", "Alice", future));
    }

    #[test]
    fn expired_reservation_reads_as_absent_then_sweeps() {
        let mut inner = inner_with(&[]);
        let past = Instant::now() - Duration::from_secs(1);
        inner.reservations.insert(
            Direction::East,
            Reservation {
                sub: "u".into(),
                name: "A".into(),
                expires_at: past,
            },
        );
        let now = Instant::now();
        // Lazy expiry: reads as absent → the seat shows as a bot, redemption misses.
        assert!(inner.active_reservation(Direction::East, now).is_none());
        assert_eq!(inner.seats_json()["E"]["kind"], "bot");
        assert_eq!(inner.reserved_seat_for("u", now), None);
        // The sweep then actually removes it.
        assert_eq!(inner.sweep_reservations(now), vec![Direction::East]);
        assert!(inner.reservations.is_empty());
    }

    fn inner_with(subs: &[&str]) -> RoomInner {
        let mut inner = RoomInner {
            table: TableState::new(demo_board()),
            seats: HashMap::new(),
            board_index: 0,
            rotation: 0,
            human_acted: false,
            deal_no: 0,
            board_mode: BoardMode::default(),
            file_lead: false,
            takeover: TakeoverGrace::DEFAULT,
            no_bot: HashSet::new(),
            reservations: HashMap::new(),
            pass_sides: HashSet::new(),
            trick_done_at: None,
        };
        // Seat EXPLICITLY (S, W, N, E) rather than through seat_or_rebind. These tests
        // are about takeover/grace/bot-control at a given seat, not about arrival
        // order — coupling them to the fill order meant changing that order (N,S,W,E,
        // 2026-07-30) broke ten tests that had no opinion on it. `seat_order_and_kibitz`
        // is where the fill order itself is pinned.
        for (sub, seat) in subs.iter().zip([
            Direction::South,
            Direction::West,
            Direction::North,
            Direction::East,
        ]) {
            inner.try_seat(seat, sub, sub);
        }
        inner
    }

    #[test]
    fn declarer_side_controller_prefers_declarer_then_human_dummy() {
        use Direction::*;
        let now = Instant::now();
        // u1 → South (declarer), u2 → West, u3 → North (dummy), u4 → East.
        let mut inner = inner_with(&["u1", "u2", "u3", "u4"]);
        assert_eq!(inner.declarer_side_controller(South, true, now), South);

        // Declarer seat empty (bot): the human dummy plays the hand.
        inner.seats.remove(&South);
        assert_eq!(inner.declarer_side_controller(South, true, now), North);

        // Both bot: the bot declarer drives.
        inner.seats.remove(&North);
        assert_eq!(inner.declarer_side_controller(South, true, now), South);
    }

    #[test]
    fn bid_only_board_completes_at_the_contract() {
        use crate::table::Action;
        use Direction::*;
        let mut inner = inner_with(&[]);
        inner.board_mode = BoardMode::BidOnly;
        assert!(inner.result_json().is_none(), "auction in progress");
        // Demo board, dealer N: 1S - P - P - P.
        for (seat, call) in [
            (North, Call::from_pbn("1S").unwrap()),
            (East, Call::Pass),
            (South, Call::Pass),
            (West, Call::Pass),
        ] {
            inner.table.apply(Action::Call { seat, call }).unwrap();
        }
        let r = inner.result_json().expect("contract reached = complete");
        assert_eq!(r["bid_only"], true);
        assert_eq!(r["contract"]["text"], "1S");
        assert_eq!(r["contract"]["declarer"], "N");

        // The snapshot presents the board as complete with every hand
        // revealed (discussion view).
        let snap = inner.table.snapshot(true);
        assert_eq!(snap["phase"], "complete");
        for seat in ["N", "E", "S", "W"] {
            assert_eq!(snap["hands"][seat]["visible"], true, "seat {seat}");
        }
    }

    #[test]
    fn empty_seat_is_always_bot_controlled() {
        let inner = inner_with(&[]);
        let now = Instant::now();
        assert!(inner.seat_bot_controlled(Direction::South, true, now));
        assert!(inner.seat_bot_controlled(Direction::South, false, now));
    }

    #[test]
    fn a_bot_plays_for_someone_who_stepped_away() {
        use Direction::*;
        let room = Room::new_for_test("t");
        let mut inner = room.state.try_lock().unwrap();
        inner.try_seat(South, "u1", "Ana");
        inner.try_seat(North, "u2", "Ben");
        let now = Instant::now();
        assert!(inner.set_away("u1", true));
        assert!(!inner.set_away("u1", true), "already away");
        assert!(inner.seat_bot_controlled(South, true, now));
        assert!(!inner.seat_bot_controlled(North, true, now));
        assert_eq!(inner.people(), [North]);
        // their partner plays the hand if they were declaring
        assert_eq!(inner.declarer_side_controller(South, true, now), North);
        let seats = inner.seats_json();
        assert_eq!(seats["S"]["name"], "Ana");
        assert_eq!(seats["S"]["away"], true);
        assert_eq!(seats["N"]["away"], false);
        // a dropped connection doesn't bring them back; saying so does
        inner.mark_disconnected("u1");
        assert_eq!(inner.seat_or_rebind("u1", "Ana"), Some(South));
        assert!(inner.seat_bot_controlled(South, true, now));
        assert!(inner.set_away("u1", false));
        assert!(!inner.seat_bot_controlled(South, true, now));
        assert!(!inner.set_away("nobody", true));
    }

    #[test]
    fn connected_occupant_is_never_bot_controlled() {
        let inner = inner_with(&["u1"]); // u1 → South
        let now = Instant::now();
        assert!(!inner.seat_bot_controlled(Direction::South, true, now));
        assert!(!inner.seat_bot_controlled(Direction::South, false, now));
    }

    #[test]
    fn takeover_waits_out_the_grace_period() {
        let mut inner = inner_with(&["u1"]);
        inner.mark_disconnected("u1");
        let dropped = inner.seats[&Direction::South].disconnected_at.unwrap();

        // Within both grace periods: still human-driven.
        let t = dropped + Duration::from_secs(19);
        assert!(!inner.seat_bot_controlled(Direction::South, true, t));
        assert!(!inner.seat_bot_controlled(Direction::South, false, t));

        // Past the on-turn grace (20s) but not the idle one (60s).
        let t = dropped + Duration::from_secs(21);
        assert!(inner.seat_bot_controlled(Direction::South, true, t));
        assert!(!inner.seat_bot_controlled(Direction::South, false, t));

        // Past both.
        let t = dropped + Duration::from_secs(61);
        assert!(inner.seat_bot_controlled(Direction::South, true, t));
        assert!(inner.seat_bot_controlled(Direction::South, false, t));
    }

    #[test]
    fn reconnect_reclaims_the_seat_immediately() {
        let mut inner = inner_with(&["u1"]);
        inner.mark_disconnected("u1");
        let dropped = inner.seats[&Direction::South].disconnected_at.unwrap();
        let long_gone = dropped + Duration::from_secs(300);
        assert!(inner.seat_bot_controlled(Direction::South, true, long_gone));

        // Same sub reconnecting rebinds the SAME seat and ends the takeover
        // (mode check, not a re-seat — the binding never moved).
        assert_eq!(inner.seat_or_rebind("u1", "u1"), Some(Direction::South));
        assert!(!inner.seat_bot_controlled(Direction::South, true, long_gone));
    }

    // --- last_human_action_seq (undo-to-last-human) -----------------------

    // Deal the demo board's dealer-N auction 1S-P-P-P into `inner`.
    fn bid(inner: &mut RoomInner, seq: &[(Direction, Call)]) {
        use crate::table::Action;
        for (seat, call) in seq {
            inner
                .table
                .apply(Action::Call {
                    seat: *seat,
                    call: call.clone(),
                })
                .unwrap();
        }
    }

    #[test]
    fn last_human_action_none_when_no_actions() {
        let inner = inner_with(&["u1"]); // South human, no calls yet
        assert_eq!(inner.last_human_action_seq(Instant::now()), None);
    }

    #[test]
    fn last_human_action_none_when_only_bots_acted() {
        use Direction::*;
        // Only South is human; the auction so far is all bot seats (N, E).
        let mut inner = inner_with(&["u1"]); // u1 → South
        bid(
            &mut inner,
            &[(North, Call::from_pbn("1S").unwrap()), (East, Call::Pass)],
        );
        assert_eq!(inner.last_human_action_seq(Instant::now()), None);
    }

    #[test]
    fn last_human_action_finds_latest_human_seat_across_bot_actions() {
        use Direction::*;
        // South is the only human. Auction: N(bot) 1S, E(bot) P, S(human) 2S,
        // W(bot) P. The most recent human action is South's 2S at index 2, so
        // we rewind to seq 2 (undoing S's 2S and W's P).
        let mut inner = inner_with(&["u1"]); // u1 → South
        bid(
            &mut inner,
            &[
                (North, Call::from_pbn("1S").unwrap()),
                (East, Call::Pass),
                (South, Call::from_pbn("2S").unwrap()),
                (West, Call::Pass),
            ],
        );
        assert_eq!(inner.last_human_action_seq(Instant::now()), Some(2));
    }

    #[test]
    fn last_human_action_ignores_seat_vacated_to_bot() {
        use Direction::*;
        // South acts, then South is vacated (now a bot). Its earlier action no
        // longer counts as human — with no other human seat, result is None.
        let mut inner = inner_with(&["u1"]); // u1 → South
        bid(
            &mut inner,
            &[
                (North, Call::from_pbn("1S").unwrap()),
                (East, Call::Pass),
                (South, Call::from_pbn("2S").unwrap()),
            ],
        );
        assert_eq!(inner.last_human_action_seq(Instant::now()), Some(2));
        inner.vacate(South);
        assert_eq!(inner.last_human_action_seq(Instant::now()), None);
    }

    #[test]
    fn last_human_action_skips_disconnected_past_grace() {
        use Direction::*;
        let mut inner = inner_with(&["u1"]); // u1 → South
        bid(
            &mut inner,
            &[
                (North, Call::from_pbn("1S").unwrap()),
                (East, Call::Pass),
                (South, Call::from_pbn("2S").unwrap()),
            ],
        );
        inner.mark_disconnected("u1");
        let dropped = inner.seats[&South].disconnected_at.unwrap();
        // Within grace: still human-driven, still found.
        assert_eq!(
            inner.last_human_action_seq(dropped + Duration::from_secs(5)),
            Some(2)
        );
        // Past the on-turn grace: South is a bot now, so no human action.
        assert_eq!(
            inner.last_human_action_seq(dropped + Duration::from_secs(61)),
            None
        );
    }
}
