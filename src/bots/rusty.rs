//! Rusty bidding client: rusty-seat-service's BEN-compatible `GET /bid`.
//!
//! The seat API (rusty-seat-service `docs/seat-api.txt`) is the same
//! stateless contract BEN and Brill implement: every request carries the
//! bidding seat's hand, the dealer, the vulnerability and the auction so far
//! (`ctx`, BEN's concatenated two-character tokens — see `ben::calls_to_ctx`).
//! Rusty adds `card` (a stock convention card name, e.g. `21GF-DEFAULT`) and
//! answers with the call plus an `alert` flag and a plain-English
//! `explanation`, which the table shows students as the bot's explanation.
//!
//! Differences from BEN's encodings, learned from the spec and the live
//! service: `vul` is ABSOLUTE (`None`/`NS`/`EW`/`All`; BEN's seat-relative
//! `@v` form is rejected with a 400), and the optional `meanings` parameter
//! carries the opponents' alerts as a JSON array index-aligned with `ctx`.
//!
//! Rusty is deterministic, stateless and answers in tens of milliseconds, so
//! unlike BBA there is no predicted-auction cache: one request per bot call.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use bridge_types::{Call, Direction, Vulnerability};

use crate::table::BidNote;

/// Per-call budget. Rusty answers in tens of ms; anything this slow is a
/// down or wedged service, and the call site falls back to Pass.
const TIMEOUT: Duration = Duration::from_secs(8);

/// The seat API's absolute vulnerability token.
pub fn vul_to_seat_api(v: Vulnerability) -> &'static str {
    match v {
        Vulnerability::None => "None",
        Vulnerability::NorthSouth => "NS",
        Vulnerability::EastWest => "EW",
        Vulnerability::Both => "All",
    }
}

/// Parse a seat-API `bid`: the `ctx` dialect (`--`, `Db`, `Rd`, `1N`) or
/// the PBN one (`Pass`, `X`, `XX`, `1NT`), both of which the spec allows.
pub fn parse_bid(s: &str) -> Option<Call> {
    match s.trim() {
        "--" => Some(Call::Pass),
        "Db" => Some(Call::Double),
        "Rd" => Some(Call::Redouble),
        other => match Call::from_pbn(other)? {
            Call::Continue | Call::Blank => None,
            call => Some(call),
        },
    }
}

/// The `meanings` parameter for `seat`: what the OPPONENTS announced, as a
/// JSON array index-aligned with the auction. Own and partner entries are
/// always blank (partner's explanation is unauthorised information).
/// `None` — omit the parameter — when no visible entry carries text, which
/// the spec reads as "unknown", not "all natural".
pub fn meanings_for(
    seat: Direction,
    dealer: Direction,
    notes: &[Option<BidNote>],
) -> Option<String> {
    let mut caller = dealer;
    let mut any = false;
    let entries: Vec<&str> = notes
        .iter()
        .map(|note| {
            let opponent = caller != seat && caller != seat.partner();
            caller = caller.next();
            match note {
                Some(n) if opponent && !n.explanation.is_empty() => {
                    any = true;
                    n.explanation.as_str()
                }
                _ => "",
            }
        })
        .collect();
    if any {
        serde_json::to_string(&entries).ok()
    } else {
        None
    }
}

/// One bot call: everything `/bid` needs, captured under the room lock.
pub struct BidRequest<'a> {
    /// The bidding seat's 13 cards, dot format.
    pub hand_pbn: &'a str,
    pub seat: Direction,
    pub dealer: Direction,
    pub vul: Vulnerability,
    /// The auction so far, BEN `ctx` encoding.
    pub ctx: &'a str,
    /// See `meanings_for`.
    pub meanings: Option<&'a str>,
}

/// Rusty's answer: the call and, when it gave one, its explanation.
pub struct RustyBid {
    pub call: Call,
    pub alert: bool,
    pub explanation: String,
}

pub struct RustyClient {
    base: String,
    card: String,
    http: reqwest::Client,
}

impl RustyClient {
    /// `base` is rusty-seat-service's root URL; `card` the stock convention
    /// card every bot seat bids with.
    pub fn new(base: &str, card: &str) -> Result<Self> {
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            card: card.to_string(),
            http: reqwest::Client::builder()
                .timeout(TIMEOUT)
                .build()
                .context("building the Rusty HTTP client")?,
        })
    }

    /// GET /bid — the next call for `req.seat`. Errors (transport, non-2xx,
    /// an unparseable `bid`) are the caller's cue to fall back to Pass.
    pub async fn bid(&self, req: &BidRequest<'_>) -> Result<RustyBid> {
        let started = Instant::now();
        let seat = req.seat.to_char().to_string();
        let dealer = req.dealer.to_char().to_string();
        let mut params: Vec<(&str, &str)> = vec![
            ("hand", req.hand_pbn),
            ("seat", &seat),
            ("dealer", &dealer),
            ("vul", vul_to_seat_api(req.vul)),
            ("ctx", req.ctx),
            ("card", &self.card),
        ];
        if let Some(m) = req.meanings {
            params.push(("meanings", m));
        }
        let resp = self
            .http
            .get(format!("{}/bid", self.base))
            .query(&params)
            .send()
            .await
            .context("Rusty /bid request failed")?;
        let status = resp.status();
        let json: serde_json::Value = resp
            .json()
            .await
            .with_context(|| format!("Rusty /bid returned non-JSON (HTTP {status})"))?;
        tracing::info!(
            event = "rusty_call",
            status = %status,
            seat = %seat,
            ctx = req.ctx,
            bid = json["bid"].as_str().unwrap_or_default(),
            rule = json["rule"].as_str().unwrap_or_default(),
            ms = started.elapsed().as_millis() as u64,
            ""
        );
        if !status.is_success() {
            bail!(
                "Rusty /bid: {}",
                json["error"].as_str().unwrap_or(status.as_str())
            );
        }
        let call = json["bid"]
            .as_str()
            .and_then(parse_bid)
            .ok_or_else(|| anyhow!("Rusty /bid returned unparseable bid: {}", json["bid"]))?;
        Ok(RustyBid {
            call,
            alert: json["alert"].as_bool().unwrap_or(false),
            explanation: json["explanation"].as_str().unwrap_or_default().to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_types::Direction::*;

    fn call(s: &str) -> Call {
        Call::from_pbn(s).unwrap()
    }

    fn note(c: &str, text: &str) -> Option<BidNote> {
        Some(BidNote {
            call: call(c),
            alert: false,
            explanation: text.to_string(),
        })
    }

    #[test]
    fn bids_parse_in_both_dialects() {
        assert_eq!(parse_bid("--"), Some(Call::Pass));
        assert_eq!(parse_bid("Db"), Some(Call::Double));
        assert_eq!(parse_bid("Rd"), Some(Call::Redouble));
        assert_eq!(parse_bid("1N"), Some(call("1NT")));
        assert_eq!(parse_bid("1NT"), Some(call("1NT")));
        assert_eq!(parse_bid("Pass"), Some(Call::Pass));
        assert_eq!(parse_bid("X"), Some(Call::Double));
        assert_eq!(parse_bid("7C"), Some(call("7C")));
        assert_eq!(parse_bid(""), None);
        assert_eq!(parse_bid("8C"), None);
        assert_eq!(parse_bid("+"), None);
        assert_eq!(parse_bid("___"), None);
    }

    #[test]
    fn vul_is_absolute() {
        assert_eq!(vul_to_seat_api(Vulnerability::None), "None");
        assert_eq!(vul_to_seat_api(Vulnerability::NorthSouth), "NS");
        assert_eq!(vul_to_seat_api(Vulnerability::EastWest), "EW");
        assert_eq!(vul_to_seat_api(Vulnerability::Both), "All");
    }

    #[test]
    fn meanings_carry_only_the_opponents_text() {
        // Dealer N: N 1C, E 1S, S Pass, W 2S; West... South to call again.
        let notes = vec![
            note("1C", "3+ clubs"),
            note("1S", "5+ spades"),
            note("Pass", "No bid"),
            note("2S", "3-card support"),
        ];
        // South: opponents are E and W.
        assert_eq!(
            meanings_for(South, North, &notes).as_deref(),
            Some(r#"["","5+ spades","","3-card support"]"#)
        );
        // East: opponents are N and S.
        assert_eq!(
            meanings_for(East, North, &notes).as_deref(),
            Some(r#"["3+ clubs","","No bid",""]"#)
        );
    }

    #[test]
    fn meanings_absent_when_nothing_visible() {
        assert_eq!(meanings_for(North, North, &[]), None);
        // Only partner explained: withheld, so absent.
        let notes = vec![note("1C", "3+ clubs"), None];
        assert_eq!(meanings_for(South, North, &notes), None);
        // A human's call (no note) and an empty explanation stay blank.
        let notes = vec![None, note("1S", "")];
        assert_eq!(meanings_for(North, North, &notes), None);
    }
}
