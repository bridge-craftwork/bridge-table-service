# bridge-table-service

Realtime multiplayer bridge table manager: server-authoritative bidding and play over WebSockets, with bot seats (Rusty bidding with explanations, BEN/CardBot cardplay).

This service follows the [bridge-craftwork service contract](https://github.com/bridge-craftwork/bridge-craftwork-platform/blob/main/docs/bridge-craftwork-plan.md): JSON logs, `/healthz`, `/metrics`, gated `/dashboard`, env-var config.

## What it does

Hosts live bridge tables for [Bridge Classroom](https://bridge-classroom.com): teacher-managed table sets (Shark-Bridge-style class sessions) and ad-hoc social tables. The server is the referee — auction legality, follow-suit enforcement, trick resolution, and per-viewer hand redaction all happen here; browsers are thin mirrors driven by WebSocket events.

- **Event-sourced tables**: each table's state is a fold over its action log; undo (unlimited, Shark-style) is truncate-and-refold.
- **Join tickets**: clients authenticate the WebSocket with a short-lived HMAC ticket minted by the bridge-classroom API (`TICKET_SECRET` shared between the two services); this service verifies offline.
- **Claims**: a seated player sends `claim` (their side takes N of the tricks still to play, with `plays_seen`, the card count their browser checked it at; a mismatch is refused as `claim_stale`); the teacher sends `claim_ruling`. Players' claims are checked first in the browser by [`bridge-solver`](https://github.com/bridge-craftwork/bridge-solver)'s claim checker (WASM) and, with `VERIFY_CLAIMS`, again here by the same crate at the same release. See `src/claims.rs`.
- **Sister crates**: bridge primitives come from [`bridge-types`](https://github.com/bridge-craftwork/bridge-types), PBN parsing from [`bridge-encodings`](https://github.com/bridge-craftwork/bridge-encodings), and rule-based cardplay from [`bridge-rulebot`](https://github.com/bridge-craftwork/bridge-rulebot) — only auction/play *legality* logic lives here (see `src/engine/`).

## Local development

Rust testing happens directly in cargo on the host — no container needed:

```sh
cp .env.example .env             # then edit
just dev                          # runs the service on localhost:8004
just test                         # cargo test against local sibling checkouts
```

The internal bridge crates (`bridge-types`, `bridge-encodings`, `bridge-rulebot`) are git dependencies pinned by `Cargo.lock`. For local development against sister-directory checkouts (`../bridge-types` etc.), gitignored `[patch]` overrides live in `.cargo/config.toml` and take effect through `./dev-build.sh` (which `just dev` / `just test` use) — see "Local development against sibling crates" below.

> **About the `justfile`:** it's organized into three audience-scoped sections. *Universal* recipes (`dev`, `test`, `check`, `release`) work on any platform. *Apple Silicon Mac* recipes (`build`, `push`) drive a Colima/Rosetta cross-build pipeline for the maintainer's amd64 droplet. *Maintainer droplet* recipes (`deploy`, `logs`, `shell`, …) ssh to a local SSH alias (`bridge-droplet`) defined in the maintainer's personal `~/.ssh/config`. If you're forking this service, you can ignore sections 2 and 3 — `docker build .` works directly, [`.github/workflows/ci.yml`](.github/workflows/ci.yml) is platform-agnostic and produces images on GitHub's amd64 runners.

Endpoints once running:

- `http://localhost:8004/healthz`
- `http://localhost:8004/metrics`
- `http://localhost:8004/dashboard?key=<DASHBOARD_SECRET>`
- `ws://localhost:8004/ws` — game traffic (first message must be `{"t":"hello","ticket":"…"}`)

## Deploy

The Docker pipeline exists to build droplet-bound images; there is no native-arch build. Every `just build` produces a linux/amd64 image suitable for the droplet.

```sh
just deploy           # build amd64, push :dev to ghcr.io, restart on droplet
just logs             # tail droplet logs
```

For tagged releases:

```sh
just release v0.1.0
# wait for CI (.github/workflows/ci.yml) to build and push
just deploy-version v0.1.0
```

### Apple Silicon prereq

`just build` cross-compiles to linux/amd64. On Apple Silicon Macs, this needs Rosetta-via-VZ enabled in colima:

```sh
colima stop && colima start --vz-rosetta   # one-time; persists across reboots
```

## Configuration

| Env var | Default | Purpose |
|---|---|---|
| `PORT` | `8004` | HTTP listen port |
| `LOG_LEVEL` | `info` | `debug` / `info` / `warn` / `error` |
| `LOG_FORMAT` | `json` | `json` for prod, `pretty` for local dev |
| `DATABASE_PATH` | `./data/bridge-table-service.db` | SQLite file path (observability events) |
| `DASHBOARD_SECRET` | *required* | Gate for `/dashboard?key=…` |
| `TICKET_SECRET` | *required* | HMAC key for join tickets, shared with the bridge-classroom API |
| `BEN_URL` | `https://ben.bridge-craftwork.com` | BEN cardplay engine. **On the droplet set `BEN_URL=http://ben:8085`** in the compose block — BEN runs on the same `bridge-net` docker network, so calls should stay internal instead of hairpinning through the public edge. |
| `BID_BOT` | `rusty` | Bidding engine for bot seats: `rusty` or `bba` (the pre-2026-12 engine, kept as a rollback switch) |
| `RUSTY_URL` | `https://rusty-seat.bridge-craftwork.com` | [rusty-seat-service](https://github.com/bridge-craftwork/rusty-seat-service) (Rusty's BEN-compatible seat API). **On the droplet set `RUSTY_URL=http://rusty-seat-service:8006`** — same `bridge-net` network. |
| `RUSTY_CARD` | `21GF-DEFAULT` | Stock convention card every Rusty bot seat bids with (`21GF-DEFAULT`, `Brill`, `21GF-GIB`, `SAYC`, …) |
| `BBA_URL` | `https://bba.harmonicsystems.com` | BBA bidding engine, used only with `BID_BOT=bba` (Windows-VM hosted; public URL is the only route) |
| `BOT_TIMEOUT_MS` | `20000` | Per-call budget for BEN cardplay requests — opening leads and early plays can legitimately take >8s even on a warm BEN |
| `VERIFY_CLAIMS` | `true` | Re-check players' claims with bridge-solver before applying them. `false` trusts the claimer's browser check (it always runs there). Teacher rulings are never checked. |

Bot seats bid with Rusty: one stateless `GET {RUSTY_URL}/bid` per call (seat-API encodings: BEN's `ctx`, an absolute `vul`, `card=RUSTY_CARD`, and the opponents' explained calls as `meanings`). Rusty's `alert` and `explanation` ride on the `bid_made` event (`"alert":false,"explanation":"3+ clubs; 10-21 HCP"`) and are kept for the snapshot's `auction_notes` (index-aligned with `auction`; `null` for calls no bot explained, e.g. humans'), so the table can show students what each bot call means. With `BID_BOT=bba` bidding goes to BBA instead (per-room predicted-auction prefix cache; divergence or undo re-requests with `auctionPrefix`; no explanations). Cardplay is BEN's API (encodings mirror the frontend's `benClient.js`); `BEN_URL` on the droplet serves Thorvald's CardBot. Every suggestion is validated through the legality engine; on timeout (`BOT_TIMEOUT_MS` for BEN, 8s for Rusty/BBA), error, or an illegal suggestion the seat falls back to Pass / a [`bridge-rulebot`](https://github.com/bridge-craftwork/bridge-rulebot) card (deterministic rule-based play — it also covers BEN's cold-start window), so a slow bot never freezes a table. BEN is pre-warmed at startup to absorb its ~20s model cold start. For testing, a client can send `"bot":"random"` (instant deterministic RandomLegal cardplay) or `"bot":"rules"` (instant bridge-rulebot cardplay, no BEN; the default) — bidding is real in every mode in its `hello` frame to switch the whole room to that backend; the `welcome` frame reports the active mode as `"bot_mode":"real"|"random"|"rules"`.

[`bridge-rulebot`](https://github.com/bridge-craftwork/bridge-rulebot) (sibling crate) is the cardplay fallback and the `"bot":"rules"` backend: a deterministic rule-based player (opening leads, second/third-hand play, defensive signals) whose every decision carries a reason code — see that repo's `docs/requirements.md`. Each decision is logged as a `rulebot_decision` event with its rule slug and duration.

## Local development against sibling crates

This service depends on `bridge-types`, `bridge-encodings`, and `bridge-rulebot` as git dependencies pinned by the committed `Cargo.lock`; Docker and CI always build those pinned, pushed revisions (no sibling checkouts or build-contexts). For local iteration against sister-directory checkouts, gitignored `[patch]` overrides in `.cargo/config.toml` redirect them to `../<sibling>` — but only through `./dev-build.sh` (see CLAUDE.md): bare cargo either ignores the patches or silently rewrites `Cargo.lock` with local paths that must never be committed. To pick up local sibling changes in a container image, push the sibling first and run `cargo update -p <crate>` via `./dev-build.sh --ci` to re-pin.

When you add a new internal crate: add the git dependency in `Cargo.toml` and a matching `[patch]` entry in `.cargo/config.toml`. Nothing in the `Dockerfile`, `justfile`, or CI needs to change.

Use [`record_event()`](src/observability/events.rs) for any domain-significant event — it writes to the SQLite `events` table *and* emits a JSON log line, so it shows up in both the dashboard and ops tooling.
