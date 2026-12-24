//! Bot seats.
//!
//! Any unoccupied seat is a bot, and a seat whose human has been
//! disconnected past the zombie-seat grace period (see
//! `RoomInner::seat_bot_controlled`) is bot-driven until the human
//! reconnects. One exception: a human declarer plays the dummy's cards, so
//! the dummy seat is driven by whoever controls the declarer seat, not a
//! bot. This mirrors the frontend's pluggable-bot design (`cardplayBots.js`):
//! bidding is Rusty (see `rusty`; its alert and explanation travel with the
//! call to the table) or, with `BID_BOT=bba`, BBA (prefix-cached, see
//! `bba`); cardplay defaults to the instant
//! rule-based `bridge-rulebot` (BotMode::Rules), BEN (see `ben`) opt-in via
//! `bot:real`;
//! and every suggestion is validated through the engine with `RandomLegal`
//! (Pass, for bidding) as the always-available fallback — a slow or wrong
//! bot can never freeze or corrupt a table.
//!
//! The driver is undo-safe by construction: every iteration captures the
//! folded state under the lock, releases it for the (possibly slow) HTTP
//! call, then re-locks and applies only if the table's seq is unchanged —
//! a human action or undo that lands mid-think just discards the stale
//! suggestion and the next iteration re-decides. Exactly one driver task
//! runs per room (`bot_running` flag); every accepted action re-kicks it.

pub mod bba;
pub mod ben;
pub mod rusty;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bridge_types::{Call, Card, Direction, Vulnerability};
use once_cell::sync::OnceCell;
use serde_json::json;

use crate::engine::auction;
use crate::rooms::{BotMode, Room};
use crate::table::{Action, BidNote, BoardSetup, Phase, PlayLine};

/// Pacing, matching the solo client's feel (useCardPlay.js): a beat between
/// plays.
const BETWEEN_PLAYS: Duration = Duration::from_millis(300);
/// How long a finished trick stays on the table before a bot leads to the
/// next one, whoever played the trick's last card (`RoomInner::trick_done_at`).
/// People may still lead at once. 2026-12 class: at 300ms students never saw
/// what their partner or the opponents had played.
pub const TRICK_VIEW: Duration = Duration::from_millis(2000);

/// Process-wide bot backends, set once at startup. Absent (e.g. in unit
/// tests) every choice falls back to RandomLegal / Pass.
static CLIENTS: OnceCell<Clients> = OnceCell::new();

struct Clients {
    ben: ben::BenClient,
    bba: bba::BbaClient,
    rusty: rusty::RustyClient,
    bid_bot: BidBot,
}

/// Which engine bids for bot seats (`BID_BOT`), process-wide. Every
/// `BotMode` bids with it; the mode picks only the cardplay bot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BidBot {
    /// Rusty via rusty-seat-service's `/bid`, with explanations. Default.
    #[default]
    Rusty,
    /// BBA's predicted-auction API (the pre-2026-12 engine), kept as a
    /// fallback switch.
    Bba,
}

impl BidBot {
    /// `rusty` or `bba`, case-insensitive.
    pub fn parse(s: &str) -> Option<BidBot> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rusty" => Some(BidBot::Rusty),
            "bba" => Some(BidBot::Bba),
            _ => None,
        }
    }

    /// The env/log name.
    pub fn as_str(&self) -> &'static str {
        match self {
            BidBot::Rusty => "rusty",
            BidBot::Bba => "bba",
        }
    }
}

/// Startup configuration for the bot backends (from `Config`).
pub struct BotConfig<'a> {
    pub ben_url: &'a str,
    pub bba_url: &'a str,
    pub rusty_url: &'a str,
    pub rusty_card: &'a str,
    pub bid_bot: BidBot,
    /// Per-call BEN budget (`BOT_TIMEOUT_MS`); the bidding clients keep
    /// their own fixed budgets (bidding shouldn't stall an auction that long).
    pub ben_timeout: Duration,
}

/// Initialize the HTTP bot backends and fire the BEN pre-warm (the first
/// BEN call after idle costs ~10-20s; warming at startup absorbs it).
pub fn init(cfg: BotConfig<'_>) -> anyhow::Result<()> {
    let clients = Clients {
        ben: ben::BenClient::new(cfg.ben_url, cfg.ben_timeout),
        bba: bba::BbaClient::new(cfg.bba_url),
        rusty: rusty::RustyClient::new(cfg.rusty_url, cfg.rusty_card)?,
        bid_bot: cfg.bid_bot,
    };
    clients.ben.warm();
    if CLIENTS.set(clients).is_err() {
        tracing::warn!(event = "bots_already_initialized", "");
    }
    tracing::info!(
        event = "bots_initialized",
        ben_url = cfg.ben_url,
        bid_bot = cfg.bid_bot.as_str(),
        bba_url = cfg.bba_url,
        rusty_url = cfg.rusty_url,
        rusty_card = cfg.rusty_card,
        ben_timeout_ms = cfg.ben_timeout.as_millis() as u64,
        ""
    );
    Ok(())
}

fn clients() -> Option<&'static Clients> {
    CLIENTS.get()
}

/// Deterministic "random" pick: multiplicative hash of the action seq.
/// Deterministic fallbacks make failures replayable.
fn pick<T: Copy>(options: &[T], seq: usize) -> T {
    options[(seq.wrapping_mul(2654435761)) % options.len()]
}

/// Keepalive watchdog cadence — how often an idle room re-checks whether a
/// bot should act. This is what makes zombie-seat takeover happen without
/// another human action: the grace period expires, the next tick kicks the
/// driver, the bot plays.
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

/// Spawn the per-room keepalive watchdog (idempotent — at most one task per
/// room). It runs until the teacher removes the table (`Room::closed`); each
/// tick is one cheap lock-and-fold when nothing is pending.
pub fn ensure_keepalive(room: Arc<Room>) {
    if room.keepalive_running.swap(true, Ordering::SeqCst) {
        return; // already watching
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(KEEPALIVE_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if room.is_closed() {
                return; // the teacher removed this table
            }
            sweep_reservations(&room).await;
            kick(room.clone());
        }
    });
}

/// Release any expired seat reservations (friendship Phase 4) and, if any went,
/// re-broadcast the seats so a stale "reserved" chip clears; the following
/// `kick` lets a bot take the freed seat. Piggybacks on the keepalive tick so
/// there's no extra timer.
async fn sweep_reservations(room: &Arc<Room>) {
    let changed = {
        let mut inner = room.state.lock().await;
        !inner.sweep_reservations(Instant::now()).is_empty()
    };
    if changed {
        let ev = {
            let inner = room.state.lock().await;
            crate::routes::ws::seats_event(room, &inner)
        };
        room.broadcast(ev);
        if let Some(session) = room.session() {
            session.notify_lobby();
        }
    }
}

/// Kick the bot driver for a room. Cheap to call after every state change;
/// only one task runs at a time.
pub fn kick(room: Arc<Room>) {
    if room.is_closed() {
        return; // a removed table plays no more
    }
    if room.bot_running.swap(true, Ordering::SeqCst) {
        return; // already running
    }
    tokio::spawn(async move {
        loop {
            // Idle session (no deal loaded yet) or stopped (the master, or this
            // table's own switch): bots stay off until loaded / started.
            if let Some(s) = room.session() {
                // the file's auction (play-only) and lead aren't the bots' calls:
                // they go in even while the bots are stopped
                if !s.loaded().await
                    || room.is_closed()
                    || (room.bots_stopped() && !forced_due(&room).await)
                {
                    room.bot_running.store(false, Ordering::SeqCst);
                    return;
                }
            }
            let acted = act_once(&room).await;
            if !acted {
                room.bot_running.store(false, Ordering::SeqCst);
                // Re-check: a human action may have made it a bot's turn
                // again between our last look and clearing the flag.
                if bot_turn_pending(&room).await && !room.bot_running.swap(true, Ordering::SeqCst) {
                    continue;
                }
                return;
            }
        }
    });
}

/// The file's auction (a play-only board) or its opening lead is due now.
/// These follow the file, not the bots, so they run even at a table whose
/// bots are stopped or with nobody seated.
async fn forced_due(room: &Room) -> bool {
    let inner = room.state.lock().await;
    let f = inner.table.fold();
    f.next_to_act.is_some() && mode_allows_bot(&inner, &f) && mode_forces_bot(&inner, &f)
}

async fn bot_turn_pending(room: &Room) -> bool {
    let inner = room.state.lock().await;
    let f = inner.table.fold();
    if unattended(room, &inner) && !mode_forces_bot(&inner, &f) {
        return false;
    }
    match f.next_to_act {
        Some(seat) => {
            mode_allows_bot(&inner, &f)
                && (mode_forces_bot(&inner, &f) || is_bot_seat(&inner, &f, seat))
        }
        None => false,
    }
}

/// A class or friends table where no person holds a seat (connected, or
/// stepped away): its bots don't bid or play for nobody. They start again
/// when someone sits down (every seating path kicks the driver). The demo
/// room (no session) is exempt, and so is a table the teacher started on its
/// own (its switch says run: an all-bot table to watch or feature).
fn unattended(room: &Room, inner: &crate::rooms::RoomInner) -> bool {
    room.session.is_some() && !inner.has_people() && room.bots_local() != Some(true)
}

/// How much longer a bot must wait before leading to a new trick, so the
/// trick just finished stays in view for `TRICK_VIEW` (see `trick_done_at`).
/// None: not a lead to trick 2+, or the wait is over.
fn lead_wait(
    inner: &crate::rooms::RoomInner,
    f: &crate::table::Folded,
    now: Instant,
) -> Option<Duration> {
    let leading = f.phase == Phase::Play
        && !f.completed_tricks.is_empty()
        && f.current_trick
            .as_ref()
            .is_none_or(|(_, plays)| plays.is_empty());
    if !leading {
        return None;
    }
    let (count, at) = inner.trick_done_at?;
    if count != f.completed_tricks.len() {
        return None; // stamped for another trick (an undo went past it)
    }
    TRICK_VIEW
        .checked_sub(now.saturating_duration_since(at))
        .filter(|d| !d.is_zero())
}

/// Board-mode gate for the driver: bid-only boards have no bot cardplay
/// (the board is over at the contract); play-only boards let bots bid for
/// EVERY seat (the auction is automatic — see rooms::BoardMode).
fn mode_allows_bot(inner: &crate::rooms::RoomInner, f: &crate::table::Folded) -> bool {
    !(inner.board_mode == crate::rooms::BoardMode::BidOnly && f.phase == Phase::Play)
}

fn mode_forces_bot(inner: &crate::rooms::RoomInner, f: &crate::table::Folded) -> bool {
    (inner.board_mode == crate::rooms::BoardMode::PlayOnly && f.phase == Phase::Bidding)
        || file_lead_due(inner, f)
}

/// The file's opening lead is to be played now, whoever is on lead: the
/// teacher asked for it (`file_lead`), no card is down yet, and the file
/// records the leader's first card. (Whether it's legal is checked when the
/// card is chosen; `line_card` falls back to the real bot if not.)
fn file_lead_due(inner: &crate::rooms::RoomInner, f: &crate::table::Folded) -> bool {
    inner.file_lead
        && f.phase == Phase::Play
        && f.played.is_empty()
        && f.next_to_act.is_some_and(|seat| {
            // the file's lead, and it's in the leader's hand (a bad file must
            // never let a bot lead for a human)
            let board = &inner.table.board;
            board
                .play_line
                .as_ref()
                .and_then(|l| l.card_for(seat, 0))
                .is_some_and(|c| board.deal.hand(seat).cards().contains(&c))
        })
}

/// The file's next call for a bot (or, on a play-only board, for every seat),
/// while the auction so far is the file's: like the recorded play line, a
/// lesson's auction is followed until someone leaves it, then the bot bids as
/// usual. A made-up auction (from the contract alone) is only for play-only
/// boards, which skip the bidding anyway. None → the bot bids as usual.
fn script_call(inner: &crate::rooms::RoomInner, calls: &[Call]) -> Option<Call> {
    let script = inner.table.board.script_auction.as_ref()?;
    let play_only = inner.board_mode == crate::rooms::BoardMode::PlayOnly;
    if script.synthetic && !play_only {
        return None;
    }
    (script.calls.len() > calls.len() && script.calls[..calls.len()] == *calls)
        .then(|| script.calls[calls.len()].clone())
}

/// Whether the bot driver should act for `seat`. Control of the dummy
/// belongs to whoever controls the declarer seat (bridge: declarer plays
/// dummy's cards) — so the dummy is bot-driven iff the *declarer* seat is
/// bot-controlled, regardless of who sits at dummy. A seat is
/// bot-controlled when empty or when its human has been disconnected past
/// the zombie-seat grace period (`seat_bot_controlled`). This is only ever
/// asked about the seat on turn, so the on-turn grace period applies.
pub(crate) fn is_bot_seat(
    inner: &crate::rooms::RoomInner,
    f: &crate::table::Folded,
    seat: Direction,
) -> bool {
    let controller = match &f.contract {
        // Declarer-side seats resolve through the controller chain: human
        // declarer plays both; else a human dummy plays the hand for a bot
        // declarer; else the bot drives.
        Some(c) if seat == c.dummy() || seat == c.declarer => {
            inner.declarer_side_controller(c.declarer, true, Instant::now())
        }
        _ => seat,
    };
    inner.seat_bot_controlled(controller, true, Instant::now())
}

/// Everything a bot needs to decide, captured under the state lock so the
/// HTTP call can run without holding it.
enum Pending {
    Bid {
        seat: Direction,
        seq: usize,
        // Boxed to keep the enum small — a `BoardSetup` now carries an optional
        // recorded play line, and `Play` is already boxed (clippy large-enum).
        board: Box<BoardSetup>,
        calls: Vec<Call>,
        /// PassBot: this seat's side is set to always pass — skip the bidder.
        pass: bool,
        /// The file's call for this turn, while the auction follows it.
        script: Option<Call>,
        /// The opponents' explained calls, for Rusty's `meanings`.
        meanings: Option<String>,
    },
    Play(Box<PlayPending>),
}

struct PlayPending {
    seat: Direction,
    seq: usize,
    /// Engine-legal cards for `seat` — the validation set and the fallback pool.
    legal: Vec<Card>,
    opening_lead: bool,
    /// BEN's `seat`/`hand` are the decision-maker's: the declarer for
    /// declarer-side plays (incl. dummy's cards), the defender itself
    /// otherwise (see bots/ben.rs).
    decision_maker: Direction,
    declarer: Direction,
    hand_pbn: String,
    dummy_pbn: String,
    dealer: Direction,
    vul: Vulnerability,
    ctx: String,
    played: String,
    // Rulebot inputs (bridge-rulebot is stateless: full history per call).
    /// The acting seat's remaining cards (superset of `legal`).
    remaining: Vec<Card>,
    /// Dummy's ORIGINAL 13 cards.
    dummy_cards: Vec<Card>,
    /// The auction, in call order from the dealer.
    calls: Vec<Call>,
    /// Chronological play history, all seats.
    played_pairs: Vec<(Direction, Card)>,
    /// PBN contract string, e.g. "4S", "3N", "2HX".
    contract_pbn: String,
    /// The deal source's recorded `[Play]` line, when it shipped one. Drives the
    /// cardplay-first composite: follow the line while on-book, then hand off.
    line: Option<PlayLine>,
}

impl PlayPending {
    /// The recorded-line card for this seat, IF the play is still on-book AND
    /// that card is currently legal. `None` — the trigger to hand off to the
    /// room's real bot — when there is no line, the play has diverged from it,
    /// the line has run out, or the scripted card isn't legal here (absence).
    fn line_card(&self) -> Option<Card> {
        let line = self.line.as_ref()?;
        if line.diverged(&self.played_pairs) {
            return None;
        }
        let count = self
            .played_pairs
            .iter()
            .filter(|(s, _)| *s == self.seat)
            .count();
        let card = line.card_for(self.seat, count)?;
        self.legal.contains(&card).then_some(card)
    }
}

/// Make one bot action if it's a bot's turn. Returns false when it isn't
/// (human's turn, board complete, or empty room with nothing to do).
async fn act_once(room: &Room) -> bool {
    // Pace before acting so bots don't feel instant. The lock is NOT held
    // during the sleep — humans can act (or undo) meanwhile; we re-fold after.
    tokio::time::sleep(BETWEEN_PLAYS).await;

    // Phase A: under the lock, decide whether a bot must act and capture
    // what it needs. The lock is dropped before any HTTP.
    let (deal_no, pending) = {
        let inner = room.state.lock().await;
        let f = inner.table.fold();
        if unattended(room, &inner) && !mode_forces_bot(&inner, &f) {
            return false;
        }
        let Some(seat) = f.next_to_act else {
            return false;
        };
        if !mode_allows_bot(&inner, &f) {
            return false;
        }
        if !mode_forces_bot(&inner, &f) && !is_bot_seat(&inner, &f, seat) {
            return false;
        }
        // A bot is to lead the next trick: let the last one be seen first.
        // Sleep the rest of the view time (less the beat the next pass sleeps
        // anyway) with the lock released, then re-decide — a person may have
        // led meanwhile, or undone.
        if let Some(wait) = lead_wait(&inner, &f, Instant::now()) {
            drop(inner);
            tokio::time::sleep(wait.saturating_sub(BETWEEN_PLAYS)).await;
            return true;
        }
        let seq = inner.table.seq();
        let pending = match f.phase {
            Phase::Bidding => Pending::Bid {
                seat,
                seq,
                script: script_call(&inner, &f.calls),
                board: Box::new(inner.table.board.clone()),
                calls: f.calls.clone(),
                pass: inner.pass_sides.contains(&crate::sessions::Side::of(seat)),
                meanings: rusty::meanings_for(
                    seat,
                    inner.table.board.dealer,
                    &inner.table.auction_notes(&f.calls),
                ),
            },
            Phase::Play => {
                let remaining = inner.table.remaining(seat, &f);
                let lead = f
                    .current_trick
                    .as_ref()
                    .and_then(|(_, plays)| plays.first().map(|(_, c)| c.suit));
                let legal = crate::engine::play::legal_cards(&remaining, lead);
                if legal.is_empty() {
                    return false;
                }
                let c = f.contract.as_ref().expect("play phase has a contract");
                let decision_maker = if seat == c.declarer || seat == c.dummy() {
                    c.declarer
                } else {
                    seat
                };
                let board = &inner.table.board;
                Pending::Play(Box::new(PlayPending {
                    seat,
                    seq,
                    legal,
                    opening_lead: f.played.is_empty(),
                    decision_maker,
                    declarer: c.declarer,
                    hand_pbn: board.deal.hand(decision_maker).to_pbn(),
                    dummy_pbn: board.deal.hand(c.dummy()).to_pbn(),
                    dealer: board.dealer,
                    vul: board.vulnerable,
                    ctx: ben::calls_to_ctx(&f.calls),
                    played: ben::played_to_string(&f.played),
                    remaining,
                    dummy_cards: board.deal.hand(c.dummy()).cards().to_vec(),
                    calls: f.calls.clone(),
                    played_pairs: f.played.clone(),
                    contract_pbn: c.to_pbn(),
                    line: board.play_line.clone(),
                }))
            }
            Phase::Complete => return false,
        };
        (inner.deal_no, pending)
    };

    // Phase B: choose. May take seconds (BBA/BEN over HTTP; Rusty is fast); the state
    // lock is not held, so humans keep acting and undo keeps working.
    // Random and Rules cardplay is instant and never calls BEN.
    let mode = room.bot_mode();
    let mut note: Option<BidNote> = None;
    let (seq, action, via, opening_lead) = match pending {
        Pending::Bid {
            seat,
            seq,
            script,
            board,
            calls,
            pass,
            meanings,
        } => {
            // Bidding is ALWAYS real (Rusty, or BBA) in every bot mode — an all-pass
            // auction is useless for watching or practising cardplay, whatever
            // the cardplay engine. Bot mode selects only the CARDPLAY bot
            // (below). Rules/Slow adopted this 2026-07-02; Random was left
            // all-pass, which silently passed out every served table the moment
            // a "Test players" join flipped the sticky room mode to random
            // (Rick, 2026-07-06).
            // PassBot: this side always passes (BBO-style bidding practice) —
            // skip the bidder entirely. Cardplay is unaffected (handled below).
            let (call, via) = if let Some(call) = script {
                // the file's auction, while it's followed (every seat on play-only)
                (call, "script")
            } else if pass {
                (Call::Pass, "passbot")
            } else {
                match mode {
                    BotMode::Real | BotMode::Rules | BotMode::Slow | BotMode::Random => {
                        let (call, via, n) =
                            choose_call(room, seat, &board, &calls, meanings.as_deref()).await;
                        note = n;
                        (call, via)
                    }
                }
            };
            (seq, Action::Call { seat, call }, via, false)
        }
        Pending::Play(p) => {
            // Cardplay-first: while the deal source's recorded [Play] line is
            // still on-book, replay it verbatim regardless of bot mode (the
            // frontend composite does the same by wrapping the selected bot).
            // The instant `line` card skips even Slow mode's human-think delay —
            // a scripted replay isn't the bot "thinking." Once play goes
            // off-book (`line_card` → None) every remaining decision falls to the
            // room's real bot below.
            let (card, via) = if let Some(card) = p.line_card() {
                (card, "line")
            } else {
                match mode {
                    BotMode::Real => choose_card(&p).await,
                    BotMode::Random => (pick(&p.legal, p.seq), "random"),
                    BotMode::Rules => (rules_card(&p), "rules"),
                    // Slow mode mimics humans at N/S: rulebot card, then a
                    // random 3-10s think before it lands. E/W stay fast. The
                    // state lock is NOT held during the sleep and the seq guard
                    // below discards the play if a human acted meanwhile.
                    BotMode::Slow => {
                        let card = rules_card(&p);
                        if matches!(p.seat, Direction::North | Direction::South) {
                            let think_ms = 3000 + (rand::random::<u64>() % 7000);
                            tokio::time::sleep(Duration::from_millis(think_ms)).await;
                        }
                        (card, "rules")
                    }
                }
            };
            (
                p.seq,
                Action::Play { seat: p.seat, card },
                via,
                p.opening_lead,
            )
        }
    };

    // Phase C: re-lock and apply — unless the world moved while we were
    // thinking (human action, undo, or a new deal). Then the suggestion is stale:
    // discard it and let the next iteration re-decide from a fresh fold.
    let mut inner = room.state.lock().await;
    if inner.deal_no != deal_no || inner.table.seq() != seq {
        tracing::debug!(event = "bot_suggestion_stale", "state changed mid-think");
        return true;
    }
    let new_seq = match inner.apply(action.clone()) {
        Ok(s) => s,
        Err(e) => {
            // Unreachable in principle: suggestions are validated against
            // the same fold the seq guard just pinned.
            tracing::error!(event = "bot_action_rejected", error = %e, "");
            return false;
        }
    };
    let f2 = inner.table.fold();
    let event = match &action {
        Action::Call { seat, call } => {
            let mut ev = json!({
                "t": "event",
                "table_id": room.id,
                "seq": new_seq,
                "kind": "bid_made",
                "seat": seat.to_char().to_string(),
                "call": call.to_pbn(),
                "by_bot": true,
                "via": via,
                "next_to_act": f2.next_to_act.map(|d| d.to_char().to_string()),
            });
            // The bot's explanation of its call (Rusty): `alert` and
            // `explanation` on the event, and kept for snapshots'
            // `auction_notes`.
            if let Some(n) = note.take() {
                ev["alert"] = json!(n.alert);
                ev["explanation"] = json!(n.explanation);
                inner.table.set_note(f2.calls.len().saturating_sub(1), n);
            }
            ev
        }
        Action::Play { seat, card } => {
            let trick_done = match &f2.current_trick {
                None => true,
                Some((_, plays)) => plays.is_empty(),
            };
            let winner = f2
                .completed_tricks
                .last()
                .filter(|_| trick_done)
                .map(|(_, _, w)| w.to_char().to_string());
            json!({
                "t": "event",
                "table_id": room.id,
                "seq": new_seq,
                "kind": "card_played",
                "seat": seat.to_char().to_string(),
                "card": format!("{}{}", card.suit.to_char(), card.rank.to_char()),
                "by_bot": true,
                "via": via,
                "next_to_act": f2.next_to_act.map(|d| d.to_char().to_string()),
                "trick_winner": winner,
                "tricks": { "ns": f2.tricks_ns, "ew": f2.tricks_ew },
            })
        }
        // Bots never claim (yet): their suggestions are calls and cards.
        Action::Claim { .. } => {
            tracing::error!(event = "bot_action_rejected", error = "bot claim", "");
            return false;
        }
    };

    // A bot action can end the board (last card, or the 4th pass of a
    // passed-out deal): broadcast the result like a human action would.
    let complete = inner.result_json().map(|result| {
        let mut ev = json!({
            "t": "event",
            "table_id": room.id,
            "seq": new_seq,
            "kind": "board_complete",
        });
        ev.as_object_mut()
            .unwrap()
            .extend(result.as_object().unwrap().clone());
        ev.to_string()
    });
    drop(inner);
    room.broadcast(event.to_string());
    // A bot's opening lead reveals dummy to everyone — trigger the same
    // per-viewer resync a human opening lead (or an undo) does.
    if opening_lead {
        room.broadcast_resync();
    }
    if let Some(complete) = complete {
        room.broadcast(complete);
        // A finished board reveals the original deal to everyone for review
        // (snapshot() un-redacts at Phase::Complete) — push snapshots.
        room.broadcast_resync();
    }
    // Keep the teacher's lobby grid live (phase / trick counts / turn).
    room.notify_session_lobby();
    true
}

/// Pick a bot call with the configured bidder (`BID_BOT`), falling back to
/// Pass (always legal mid-auction) on any failure or illegal suggestion.
/// Rusty's answer comes with its explanation, returned as a `BidNote`.
async fn choose_call(
    room: &Room,
    seat: Direction,
    board: &BoardSetup,
    calls: &[Call],
    meanings: Option<&str>,
) -> (Call, &'static str, Option<BidNote>) {
    match clients().map(|c| c.bid_bot) {
        Some(BidBot::Rusty) => rusty_call(seat, board, calls, meanings).await,
        Some(BidBot::Bba) => {
            let (call, via) = bba_call(room, board, calls).await;
            (call, via, None)
        }
        None => (Call::Pass, "fallback", None),
    }
}

/// Rusty's call for `seat`: one stateless `/bid`, legality-checked.
async fn rusty_call(
    seat: Direction,
    board: &BoardSetup,
    calls: &[Call],
    meanings: Option<&str>,
) -> (Call, &'static str, Option<BidNote>) {
    let Some(clients) = clients() else {
        return (Call::Pass, "fallback", None);
    };
    let hand = board.deal.hand(seat).to_pbn();
    let ctx = ben::calls_to_ctx(calls);
    let req = rusty::BidRequest {
        hand_pbn: &hand,
        seat,
        dealer: board.dealer,
        vul: board.vulnerable,
        ctx: &ctx,
        meanings,
    };
    match clients.rusty.bid(&req).await {
        Ok(bid) if auction::is_legal(board.dealer, calls, &bid.call) => {
            let note = (!bid.explanation.is_empty() || bid.alert).then(|| BidNote {
                call: bid.call.clone(),
                alert: bid.alert,
                explanation: bid.explanation,
            });
            (bid.call, "rusty", note)
        }
        Ok(bid) => {
            tracing::warn!(event = "rusty_call_illegal", call = %bid.call.to_pbn(), ctx = %ctx, "falling back to Pass");
            (Call::Pass, "fallback", None)
        }
        Err(e) => {
            tracing::warn!(event = "rusty_failed", error = %format!("{e:#}"), "falling back to Pass");
            (Call::Pass, "fallback", None)
        }
    }
}

/// BBA via the room's prefix cache, falling back to Pass on any failure.
/// Holding the cache lock across the HTTP call serializes BBA requests per
/// room — deliberate: concurrent bot turns must not double-request. The
/// state mutex is NOT held here.
async fn bba_call(room: &Room, board: &BoardSetup, calls: &[Call]) -> (Call, &'static str) {
    let mut cache = room.bba_cache.lock().await;
    if let Some(call) = bba::continuation(&cache, calls) {
        if auction::is_legal(board.dealer, calls, &call) {
            return (call, "bba");
        }
        // A cached prediction the engine rejects can only recur — drop it.
        tracing::warn!(event = "bba_cached_call_illegal", call = %call.to_pbn(), "");
        *cache = None;
    }
    if let Some(clients) = clients() {
        match clients.bba.generate(board, calls).await {
            Ok(predicted) => {
                *cache = Some(predicted);
                match bba::continuation(&cache, calls) {
                    Some(call) if auction::is_legal(board.dealer, calls, &call) => {
                        return (call, "bba");
                    }
                    Some(call) => {
                        tracing::warn!(event = "bba_call_illegal", call = %call.to_pbn(), "")
                    }
                    None => tracing::warn!(event = "bba_no_continuation", ""),
                }
            }
            Err(e) => {
                tracing::warn!(event = "bba_failed", error = %format!("{e:#}"), "falling back to Pass")
            }
        }
    }
    (Call::Pass, "fallback")
}

/// Pick a bot card: BEN (/lead for the opening lead, /play otherwise),
/// falling back to a deterministic legal pick on timeout, error, an illegal
/// suggestion, or a `player` that maps to the wrong seat.
async fn choose_card(p: &PlayPending) -> (Card, &'static str) {
    if let Some(clients) = clients() {
        let vul = ben::vul_to_ben(p.vul, p.decision_maker);
        let result = if p.opening_lead {
            clients
                .ben
                .lead(&p.hand_pbn, p.seat, p.dealer, vul, &p.ctx)
                .await
                .map(|c| (c, None))
        } else {
            clients
                .ben
                .play(
                    &p.hand_pbn,
                    &p.dummy_pbn,
                    p.decision_maker,
                    p.dealer,
                    vul,
                    &p.ctx,
                    &p.played,
                )
                .await
        };
        match result {
            Ok((card, player)) => {
                // Live BEN names the DECISION-MAKER in `player`, not the
                // physical seat: dummy plays come back as 3 (declarer), not
                // 1 (benClient.js's comment assumes 1 — wrong empirically,
                // observed 2026-07-01). Accept either mapping; the legality
                // check against the acting seat's cards is the real guard.
                let mismatched = player
                    .map(|pl| ben::player_to_seat(pl, p.declarer))
                    .filter(|s| *s != p.seat && *s != p.decision_maker);
                if let Some(mapped) = mismatched {
                    tracing::warn!(
                        event = "ben_player_mismatch",
                        expected = %p.seat.to_char(),
                        got = %mapped.to_char(),
                        ""
                    );
                } else if p.legal.contains(&card) {
                    return (card, "ben");
                } else {
                    tracing::warn!(
                        event = "ben_card_illegal",
                        card = %format!("{}{}", card.suit.to_char(), card.rank.to_char()),
                        ""
                    );
                }
            }
            Err(e) => {
                // {:#} shows the anyhow cause chain (e.g. "operation timed
                // out"), which is what distinguishes a slow BEN from a down one.
                tracing::warn!(event = "ben_failed", error = %format!("{e:#}"), "falling back to rulebot")
            }
        }
    }
    (rules_card(p), "rules")
}

/// Rule-based card via bridge-rulebot: deterministic, sub-millisecond,
/// with a teachable reason for every pick. Serves as the Rules bot mode
/// and as the cardplay fallback while BEN is cold/slow/wrong. The rulebot
/// is stateless — the full play history goes in on every call — and only
/// ever returns a member of `legal`, so no re-validation is needed (the
/// deterministic pick guards the impossible error path anyway).
fn rules_card(p: &PlayPending) -> Card {
    let config = bridge_rulebot::SignalConfig::default();
    let decision = if p.opening_lead {
        bridge_rulebot::choose_opening_lead(
            &bridge_rulebot::LeadContext {
                seat: p.seat,
                hand: p.remaining.clone(),
                declarer: p.declarer,
                dealer: p.dealer,
                contract: p.contract_pbn.clone(),
                auction: p.calls.clone(),
                vulnerability: p.vul,
                legal: p.legal.clone(),
            },
            &config,
        )
    } else {
        bridge_rulebot::choose_card(
            &bridge_rulebot::PlayContext {
                seat: p.seat,
                hand: p.remaining.clone(),
                dummy: p.dummy_cards.clone(),
                declarer: p.declarer,
                dealer: p.dealer,
                contract: p.contract_pbn.clone(),
                auction: p.calls.clone(),
                vulnerability: p.vul,
                played: p
                    .played_pairs
                    .iter()
                    .map(|(seat, card)| bridge_rulebot::PlayedCard {
                        seat: *seat,
                        card: *card,
                    })
                    .collect(),
                legal: p.legal.clone(),
            },
            &config,
        )
    };
    match decision {
        Ok(d) => {
            // Info, not debug: this is the audit trail for evaluating the
            // bot's play (the droplet runs LOG_LEVEL=info). Low volume — at
            // most one line per bot card.
            tracing::info!(
                event = "rulebot_decision",
                rule = d.rule,
                legal_count = d.legal_count,
                micros = d.duration_micros,
                explanation = %d.explanation,
                ""
            );
            d.card
        }
        Err(e) => {
            // Only reachable with an empty legal set, which act_once
            // already screens out.
            tracing::error!(event = "rulebot_failed", error = %e, "");
            pick(&p.legal, p.seq)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_types::Direction::*;
    use bridge_types::{Rank, Suit};

    /// The rulebot path returns a legal card deterministically, and its
    /// choice is a *reasoned* one: third hand (partner led a low spade,
    /// dummy played low) goes up with the king, which no random pick can
    /// be trusted to do. Exercises the full PlayPending → PlayContext
    /// translation including the played-history mapping.
    #[test]
    fn rules_card_plays_third_hand_high() {
        let c = |s: Suit, r: Rank| Card::new(s, r);
        let legal = vec![
            c(Suit::Spades, Rank::King),
            c(Suit::Spades, Rank::Eight),
            c(Suit::Spades, Rank::Two),
        ];
        let p = PlayPending {
            seat: East,
            seq: 7,
            legal: legal.clone(),
            opening_lead: false,
            decision_maker: East,
            declarer: South,
            hand_pbn: String::new(),
            dummy_pbn: String::new(),
            dealer: North,
            vul: Vulnerability::None,
            ctx: String::new(),
            played: String::new(),
            remaining: legal,
            dummy_cards: vec![
                c(Suit::Spades, Rank::Seven),
                c(Suit::Spades, Rank::Four),
                c(Suit::Spades, Rank::Three),
            ],
            calls: vec![],
            played_pairs: vec![
                (West, c(Suit::Spades, Rank::Five)),
                (North, c(Suit::Spades, Rank::Three)),
            ],
            contract_pbn: "3N".to_string(),
            line: None,
        };
        let first = rules_card(&p);
        assert_eq!(first, c(Suit::Spades, Rank::King), "third hand high");
        assert_eq!(rules_card(&p), first, "deterministic");
    }

    // ── Cardplay-first composite (recorded line first, real bot on divergence) ──

    fn card(s: Suit, r: Rank) -> Card {
        Card::new(s, r)
    }

    /// A recorded line — trick 1: W leads ♣2, N ♣3, E ♣A (wins), S ♣K; trick 2:
    /// E leads ♦5, S ♦6, W ♦7, N ♦8. (`play_card` finishes a trick but doesn't
    /// auto-lead the next, so start each trick with its winner explicitly.)
    fn sample_line() -> PlayLine {
        use bridge_types::{PlaySequence, Suit::*};
        let mut seq = PlaySequence::new(West, None);
        seq.start_trick(West);
        for c in [
            card(Clubs, Rank::Two),
            card(Clubs, Rank::Three),
            card(Clubs, Rank::Ace),
            card(Clubs, Rank::King),
        ] {
            seq.play_card(c);
        }
        seq.start_trick(East);
        for c in [
            card(Diamonds, Rank::Five),
            card(Diamonds, Rank::Six),
            card(Diamonds, Rank::Seven),
            card(Diamonds, Rank::Eight),
        ] {
            seq.play_card(c);
        }
        PlayLine::from_sequence(Some(&seq)).expect("non-empty line")
    }

    fn play_pending(
        seat: Direction,
        played: Vec<(Direction, Card)>,
        legal: Vec<Card>,
    ) -> PlayPending {
        PlayPending {
            seat,
            seq: 0,
            legal,
            opening_lead: played.is_empty(),
            decision_maker: seat,
            declarer: South,
            hand_pbn: String::new(),
            dummy_pbn: String::new(),
            dealer: North,
            vul: Vulnerability::None,
            ctx: String::new(),
            played: String::new(),
            remaining: vec![],
            dummy_cards: vec![],
            calls: vec![],
            played_pairs: played,
            contract_pbn: "3N".to_string(),
            line: Some(sample_line()),
        }
    }

    #[test]
    fn line_card_follows_the_recorded_opening_lead() {
        let p = play_pending(
            West,
            vec![],
            vec![card(Suit::Clubs, Rank::Two), card(Suit::Hearts, Rank::Nine)],
        );
        assert_eq!(p.line_card(), Some(card(Suit::Clubs, Rank::Two)));
    }

    #[test]
    fn line_card_follows_each_seat_while_on_book() {
        // Trick 1 partway: W ♣2, N ♣3 down; E to play its scripted ♣A.
        let played = vec![
            (West, card(Suit::Clubs, Rank::Two)),
            (North, card(Suit::Clubs, Rank::Three)),
        ];
        let p = play_pending(
            East,
            played,
            vec![card(Suit::Clubs, Rank::Ace), card(Suit::Clubs, Rank::Queen)],
        );
        assert_eq!(p.line_card(), Some(card(Suit::Clubs, Rank::Ace)));
    }

    #[test]
    fn line_card_hands_off_once_play_diverges() {
        // North deviated on trick 1 (played ♣4, line said ♣3) — now off-book.
        let played = vec![
            (West, card(Suit::Clubs, Rank::Two)),
            (North, card(Suit::Clubs, Rank::Four)),
        ];
        let p = play_pending(East, played, vec![card(Suit::Clubs, Rank::Ace)]);
        assert_eq!(p.line_card(), None, "off-book → hand off to the real bot");
    }

    #[test]
    fn line_is_undo_safe_recomputed_from_history() {
        let line = sample_line();
        let off_book = vec![
            (West, card(Suit::Clubs, Rank::Two)),
            (North, card(Suit::Clubs, Rank::Four)), // deviation
        ];
        assert!(line.diverged(&off_book));
        // Rewind past the deviation: history is a clean on-book prefix again.
        let rewound = vec![(West, card(Suit::Clubs, Rank::Two))];
        assert!(!line.diverged(&rewound), "rewind puts play back on-book");
    }

    #[test]
    fn line_card_hands_off_when_scripted_card_is_not_legal() {
        // On-book history, but E can't legally play the scripted ♣A here.
        let played = vec![
            (West, card(Suit::Clubs, Rank::Two)),
            (North, card(Suit::Clubs, Rank::Three)),
        ];
        let p = play_pending(East, played, vec![card(Suit::Diamonds, Rank::Five)]);
        assert_eq!(
            p.line_card(),
            None,
            "absence (scripted card illegal) → hand off"
        );
    }

    #[test]
    fn play_line_is_none_for_a_board_without_a_play_section() {
        assert!(PlayLine::from_sequence(None).is_none());
    }

    /// Zombie-seat takeover through the driver's own gate: a fully human
    /// table has no pending bot turn until the seat on turn has been
    /// disconnected past the grace period, and a reconnect reclaims control
    /// instantly. The clock is injected by editing `disconnected_at`
    /// directly — no sleeps.
    #[tokio::test]
    async fn disconnected_seat_becomes_bot_driven_after_grace() {
        let room = crate::rooms::Room::new_for_test("t");
        {
            let mut inner = room.state.lock().await;
            // Seat explicitly so the premise below ("North is u3, and North is on
            // turn") doesn't ride on the arrival fill order.
            use Direction::*;
            for (sub, seat) in ["u1", "u2", "u3", "u4"]
                .iter()
                .zip([South, West, North, East])
            {
                inner.try_seat(seat, sub, sub);
            }
        }
        // Demo board's dealer is North (= "u3"), so North is on turn.
        assert!(!bot_turn_pending(&room).await, "all humans connected");

        room.state.lock().await.mark_disconnected("u3");
        assert!(
            !bot_turn_pending(&room).await,
            "freshly disconnected: still within grace"
        );

        // Backdate the disconnect past the on-turn grace period.
        room.state
            .lock()
            .await
            .seats
            .get_mut(&North)
            .unwrap()
            .disconnected_at =
            Some(Instant::now() - crate::rooms::TAKEOVER_AFTER_ON_TURN - Duration::from_secs(1));
        assert!(
            bot_turn_pending(&room).await,
            "grace expired: bot takes over"
        );

        // Reconnect: same sub rebinds the same seat, takeover ends.
        assert_eq!(
            room.state.lock().await.seat_or_rebind("u3", "u3"),
            Some(North)
        );
        assert!(!bot_turn_pending(&room).await, "human reclaimed the seat");
    }

    /// A play-only board with the file's auction bids it for every seat, humans
    /// included; the file's lead is played for a human leader.
    #[tokio::test]
    async fn the_files_auction_and_lead_are_played_for_every_seat() {
        use Direction::*;
        let pbn = "[Board \"1\"]\n[Dealer \"W\"]\n[Vulnerable \"None\"]\n[Deal \"N:742.8762.9763.54 63.AJ3.K52.KQJ62 KQT98.T95.T84.A3 AJ5.KQ4.AQJ.T987\"]\n[Auction \"W\"]\nPass Pass 1S Pass\nPass Pass\n[Play \"S\"]\nSK - - -\n";
        let board = crate::rooms::board_from_pbn(pbn, 0, 1).unwrap();
        let room = crate::rooms::Room::new_for_test("t");
        {
            let mut inner = room.state.lock().await;
            inner.table = crate::table::TableState::new(board);
            for (sub, seat) in ["u1", "u2", "u3", "u4"]
                .iter()
                .zip([South, West, North, East])
            {
                inner.try_seat(seat, sub, sub);
            }
        }
        // all human, bid-and-play: nobody bids for them (a bot would bid the file's call)
        assert!(!bot_turn_pending(&room).await);
        {
            let inner = room.state.lock().await;
            let f = inner.table.fold();
            assert_eq!(script_call(&inner, &f.calls), Some(Call::Pass));
        }
        {
            let mut inner = room.state.lock().await;
            inner.board_mode = crate::rooms::BoardMode::PlayOnly;
            let f = inner.table.fold();
            assert_eq!(script_call(&inner, &f.calls), Some(Call::Pass));
        }
        assert!(
            bot_turn_pending(&room).await,
            "play-only: the file's auction is bid"
        );
        // run the auction through the script
        loop {
            let mut inner = room.state.lock().await;
            let f = inner.table.fold();
            if f.phase != Phase::Bidding {
                break;
            }
            let call = script_call(&inner, &f.calls).unwrap();
            let seat = f.next_to_act.unwrap();
            inner.table.apply(Action::Call { seat, call }).unwrap();
        }
        let inner = room.state.lock().await;
        let f = inner.table.fold();
        assert_eq!(f.contract.as_ref().map(|c| c.declarer), Some(East));
        assert_eq!(f.next_to_act, Some(South), "South (a human) is on lead");
        assert!(!file_lead_due(&inner, &f), "no file lead asked for");
        drop(inner);
        room.state.lock().await.file_lead = true;
        let inner = room.state.lock().await;
        let f = inner.table.fold();
        assert!(file_lead_due(&inner, &f), "the file's ♠K is led for South");
        drop(inner);
        assert!(bot_turn_pending(&room).await);
    }

    /// Bid the demo board to 1NT by North (dealer N): 1N P P P → East leads.
    fn into_play(inner: &mut crate::rooms::RoomInner) {
        use Direction::*;
        for (seat, call) in [(North, "1N"), (East, "P"), (South, "P"), (West, "P")] {
            inner
                .apply(Action::Call {
                    seat,
                    call: Call::from_pbn(call).unwrap(),
                })
                .unwrap();
        }
    }

    /// Play the first legal card for whoever is on turn.
    fn play_one(inner: &mut crate::rooms::RoomInner) {
        let f = inner.table.fold();
        let seat = f.next_to_act.unwrap();
        let remaining = inner.table.remaining(seat, &f);
        let lead = f
            .current_trick
            .as_ref()
            .and_then(|(_, plays)| plays.first().map(|(_, c)| c.suit));
        let card = crate::engine::play::legal_cards(&remaining, lead)[0];
        inner.apply(Action::Play { seat, card }).unwrap();
    }

    #[tokio::test]
    async fn a_finished_trick_stays_in_view_before_a_bot_leads() {
        let room = crate::rooms::Room::new_for_test("t");
        let mut inner = room.state.lock().await;
        into_play(&mut inner);
        let now = Instant::now();
        let f = inner.table.fold();
        assert_eq!(
            lead_wait(&inner, &f, now),
            None,
            "the opening lead: no wait"
        );
        for _ in 0..3 {
            play_one(&mut inner);
            let f = inner.table.fold();
            assert_eq!(lead_wait(&inner, &f, Instant::now()), None, "mid-trick");
        }
        play_one(&mut inner); // the 4th card, whoever played it
        let (count, at) = inner.trick_done_at.unwrap();
        assert_eq!(count, 1);
        let f = inner.table.fold();
        assert_eq!(lead_wait(&inner, &f, at), Some(TRICK_VIEW));
        assert_eq!(
            lead_wait(&inner, &f, at + Duration::from_millis(1500)),
            Some(Duration::from_millis(500))
        );
        assert_eq!(lead_wait(&inner, &f, at + TRICK_VIEW), None);
        // the next lead is down: following cards don't wait
        play_one(&mut inner);
        let f = inner.table.fold();
        assert_eq!(lead_wait(&inner, &f, at), None);
        // an undo back past the trick: the stamp is for a trick no longer done
        inner.table.undo_to(4 + 2).unwrap();
        let f = inner.table.fold();
        assert_eq!(lead_wait(&inner, &f, at), None);
        // a new deal forgets it
        let board = inner.table.board.clone();
        inner.deal(0, &board, crate::hot_seat::SeatHot::AsDealt);
        assert!(inner.trick_done_at.is_none());
    }

    /// A session table where nobody holds a seat: the bots rest; a person
    /// sitting down (or stepping away) brings them back.
    #[tokio::test]
    async fn bots_rest_at_a_table_with_no_people() {
        use Direction::*;
        let pbn = "[Board \"1\"]\n[Dealer \"N\"]\n[Vulnerable \"None\"]\n[Deal \"N:K843.T542.J6.863 AQJ7.K.Q75.AT942 962.AJ7.KT82.J75 T5.Q9863.A943.KQ\"]\n";
        let s = crate::sessions::Session::new(
            "s".into(),
            crate::sessions::SessionKind::TeacherSet,
            "owner".into(),
            crate::sessions::SeatPolicy::Manual,
            crate::sessions::parse_boards(pbn).unwrap(),
            1,
        );
        let room = s.rooms_snapshot().await[0].clone();
        // North (a bot) is on turn, but nobody is here
        assert!(!bot_turn_pending(&room).await);
        assert!(!act_once(&room).await);
        // someone sits at South: North's bot bids again
        room.state.lock().await.try_seat(South, "u1", "Ann");
        assert!(bot_turn_pending(&room).await);
        // their connection drops: nobody left to play for
        room.state.lock().await.mark_disconnected("u1");
        assert!(!bot_turn_pending(&room).await);
        // stepped away still counts as here
        room.state.lock().await.set_away("u1", true);
        assert!(bot_turn_pending(&room).await);
        // a removed table never runs its bots
        room.closed.store(true, Ordering::SeqCst);
        kick(room.clone());
        assert!(!room.bot_running.load(Ordering::SeqCst));
    }

    /// The file's auction (a play-only board) isn't the bots' to make: it goes
    /// in with nobody seated and the class's bots stopped; the play then waits.
    #[tokio::test]
    async fn the_files_auction_runs_with_bots_stopped_and_nobody_seated() {
        let pbn = "[Board \"1\"]\n[Dealer \"N\"]\n[Vulnerable \"None\"]\n[Deal \"N:K843.T542.J6.863 AQJ7.K.Q75.AT942 962.AJ7.KT82.J75 T5.Q9863.A943.KQ\"]\n[Auction \"N\"]\nPass 1C Pass 1H\nPass 2NT Pass 3NT\nPass Pass Pass\n";
        let s = crate::sessions::Session::new(
            "s".into(),
            crate::sessions::SessionKind::TeacherSet,
            "owner".into(),
            crate::sessions::SeatPolicy::Manual,
            crate::sessions::parse_boards(pbn).unwrap(),
            1,
        );
        assert!(s.bots_paused());
        let room = s.rooms_snapshot().await[0].clone();
        assert!(!bot_turn_pending(&room).await, "bidding boards wait");
        s.set_board_mode(crate::rooms::BoardMode::PlayOnly).await;
        assert!(bot_turn_pending(&room).await);
        assert!(forced_due(&room).await);
        for _ in 0..12 {
            if !act_once(&room).await {
                break;
            }
        }
        let f = room.state.lock().await.table.fold();
        assert_eq!(f.phase, Phase::Play, "the file's auction is in");
        assert!(!forced_due(&room).await);
        assert!(
            !bot_turn_pending(&room).await,
            "the play waits for the bots"
        );
    }
}
