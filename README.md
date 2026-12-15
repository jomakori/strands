<div align="center">
  <img src="docs/media/banner.svg" alt="Strands — notes by tag" width="880">

  <p align="center">
    <img src="https://img.shields.io/github/actions/workflow/status/jomakori/strands/lint-test.yml?logo=githubactions&logoColor=white&label=CI" alt="CI">
    <img src="https://img.shields.io/github/license/jomakori/strands?logo=opensourceinitiative&logoColor=white&label=License" alt="License">
    <img src="https://img.shields.io/github/stars/jomakori/strands?logo=github&logoColor=white&label=Stars" alt="Stars">
    <img src="https://img.shields.io/github/last-commit/jomakori/strands?logo=git&logoColor=white&label=Last%20commit" alt="Last commit">
  </p>
</div>

## Quick Links

- [What is it?](#what-is-it) · [Features](#features) · [Layout](#layout) · [Quickstart](#quickstart) ·
  [Development](#development) · [Contributing](#contributing)

## What is it?

Strands is a notes-by-tag app in pure Rust: a Dioxus 0.7 WASM SPA on mobile and
desktop, talking to one self-hosted axum service that owns the store. Tags are the
navigation — a note is anything captured with a source attached.

## Features

- **Notes first** — capture text, links, photos, places; the store is the source of truth
- **Tag grid** — home is the tag surface, not a feed
- **Capture with sources** — every note records where it came from
- **Connectors** — plugin seam for new sources (Google Photos, WhatsApp, Maps in v1)
- **Server-owned** — one Rust service, Postgres via sqlx, no client-side database

## Keyboard

Every pointer action has a key. The map lives once in `crates/keymap/src/lib.rs`
(`BINDINGS`), and `?` prints that same table, so the docs cannot drift from the
bindings.

| Keys | Does |
| --- | --- |
| `Tab` / `Shift+Tab` | Move focus in visual order |
| `Enter` | Open the focused tag, or unfold the focused summary |
| `Esc`, `Alt+←` | Go back: close search or help first, then leave the detail screen |
| `/`, `Ctrl/⌘K` | Search |
| `?` | Show this map |
| `A` / `D` | Approve / discard the summary |
| `X` | Archive the thread |
| `C` | Quick capture |
| `H` | Toggle history |

Keys are ignored while a text field has focus, and while Control, Command or Alt
is held, so typing never fires a chord.

## Layout

- `crates/core` — domain types (`Note`, `Tag`, `Source`), no IO, no framework deps
- `crates/keymap` — the shortcut map and the pure `(key, screen, typing) → action` resolver
- `crates/server` — axum binary, serves the API and the SPA bundle (`GET /healthz`, Google OAuth login, session-backed `/api/v1/*`)
- `crates/web` — Dioxus 0.7 web-only SPA (no SSR), built to WASM with `dx build`

## Quickstart

```sh
cargo run -p strands-server
curl http://localhost:8080/healthz
# => {"commit":"<short sha>","status":"ok","version":"0.1.0"}
```

The SPA needs the dioxus CLI:

```sh
cargo install dioxus-cli --version 0.7.10 --locked
dx build --package strands-web --platform web --release

# Point the server at what `dx` just wrote; `dist` below is what the image
# uses, so a plain `cargo run` serves the API only.
STRANDS_ASSETS_DIR=$(find target/dx -type d -path '*/release/web/public' | head -n1) \
  cargo run -p strands-server
```

### The image

The deployable is one image: the same process answers `/api` and serves the
bundle, so there is no second web tier and no way for the two to disagree about
the release.

```sh
docker build -t strands .
docker run --rm -p 8080:8080 \
  -e DATABASE_URL=postgres://strands:***@host/strands \
  -e OIDC_ISSUER=https://dex.maklab.net -e OIDC_CLIENT_ID=strands \
  -e PUBLIC_BASE_URL=http://localhost:8080 -e SESSION_COOKIE_SECURE=false \
  strands
```

`.github/workflows/publish-image.yml` publishes to `ghcr.io/jomakori/strands`
for `linux/amd64` and `linux/arm64` on a `v*` tag (or by hand), tagging
`1.2.3`, `sha-<short>`, and `latest` — `latest` only on a tag, never on a bare
commit. Images run as uid `10001`, listen on `8080`, and carry the bundle at
`/app/dist`.

Migrations are **embedded** (`sqlx::migrate!("../../migrations")` in
`crates/server/src/db.rs`), so the schema travels inside the binary and the
runtime image ships no `migrations/` directory: adding a migration needs a new
image, not a new volume.

## Configuration

The server refuses to boot without its auth settings rather than starting up
half-configured: `main` exits with a clear message instead of failing on the
first login. Since T20c the app is a **public OIDC client of the cluster's Dex
broker** — Dex holds the one Google client the cluster registers, and every app
is a Dex client with PKCE and no secret. There is nothing secret to configure.

| Variable | Required | Default | Meaning |
|---|---|---|---|
| `DATABASE_URL` | yes | — | Postgres URL; migrations run on boot |
| `OIDC_ISSUER` | yes | — | Issuer URL of the broker, e.g. `https://dex.maklab.net`. Endpoints come from `${OIDC_ISSUER}/.well-known/openid-configuration`, fetched once at boot |
| `OIDC_CLIENT_ID` | yes | — | Public client id registered at that issuer (`strands`). Not a secret — it is in the browser's URL bar |
| `PUBLIC_BASE_URL` | no | `http://localhost:8080` | Public origin, no trailing slash. The redirect URI is `${PUBLIC_BASE_URL}/auth/google/callback` and must be registered byte for byte in the issuer's client config (`redirectURIs`) |
| `SESSION_COOKIE_SECURE` | no | `true` | `Secure` on the session cookie. Set `false` only for a local plain-HTTP run |
| `SESSION_TTL_DAYS` | no | `30` | Session lifetime, matching spec §6 |
| `STRANDS_ASSETS_DIR` | no | `dist` | The `dx` bundle to serve at the site root. Unset with no `dist/` is a plain API-only dev run; **set** and missing fails at boot, because that is a broken image rather than a missing dev build |
| `STRANDS_TEST_REQUIRE_DB` | no | unset | Test-only. When `1`, an unreachable `DATABASE_URL` fails a test instead of skipping; the CI `schema` job sets it so a broken service container cannot pass as "skipped" |
| `STRANDS_CONNECTOR_SECRET_KEY` | no | unset | 32 bytes, base64. Encrypts `connector_secrets` (the WhatsApp session row). Without it the WhatsApp endpoints answer "not configured" instead of half-working |
| `STRANDS_WHATSAPP_PAIR_PHONE` | no | unset | E.164 number to offer pairing-by-code as well as by QR |

There is no client-secret variable: a public client has no secret, so a deploy
that has no secret is complete. Nothing in this repository reads one.

```sh
export DATABASE_URL=postgres://strands:strands@localhost/strands
export OIDC_ISSUER=https://dex.maklab.net   # or a local stub's origin
export OIDC_CLIENT_ID=strands
export PUBLIC_BASE_URL=http://localhost:8080
export SESSION_COOKIE_SECURE=false         # local HTTP only
cargo run -p strands-server
```

### Auth flow

```
GET  /auth/google           → 303 to the issuer's authorize endpoint (state + nonce + PKCE S256;
                              the verifier is stored server-side against the state, never sent)
GET  /auth/google/callback  → exchange code + verifier (no secret), read identity from /userinfo,
                              upsert the user, seed 5 categories, set the session cookie, 303 to /
POST /auth/logout           → 204, session row deleted, cookie cleared
```

Identity is taken from the issuer's `/userinfo` endpoint with the access token,
never by parsing the `id_token` — an unverified claim would be worth nothing, and
verifying one properly needs JWKS/RS256 plumbing this app does not have. The
trust argument: the access token was returned to *this process* by the token
endpoint over TLS in the direct response to our own POST, and the code that
produced it was bound to this browser by the single-use `state` and the PKCE
verifier. A nonce is sent on the authorize request because OIDC asks for one, but
nothing compares it: there is no `id_token` consumption to compare it against.

The cookie (`strands_session`) carries only the opaque `sessions.id` — no access
token, no email, nothing a client could replay at Google. It is `HttpOnly;
SameSite=Lax` (the provider redirect is cross-site, so `Strict` would drop it on
the way back) and `Secure` unless explicitly disabled.

Handlers never parse a user id out of the request: they take the `CurrentUser`
extractor (`crates/server/src/auth/extractor.rs`), which resolves the cookie to a
live session row and rejects everything else with `401`. Every query takes that
id as a bound parameter, so another user's object id is simply a row that does
not exist — `404`, not `403`.

## Development

### Summary review

A generated summary is a *proposal*: it is committed or dropped, never silently
applied. The approved version is the tag's summary, and it is the only thing the
card shows as such.

```
POST /api/v1/tags/{id}/summary             → { "version": 1, "state": "proposed", ... }
GET  /api/v1/tags/{id}/summary/history     → { "versions": [...], "approved_version_id": ... }
POST /api/v1/tags/{id}/summary/{v}/approve → 200 with the new history (commits {v})
POST /api/v1/tags/{id}/summary/{v}/discard → 200 with the new history (drops {v})
POST /api/v1/tags/{id}/summary/{v}/edit    → { "body": "..." }, records a new `edited` version
```

An edit adds a row; it never rewrites the generated one, so the history always
shows what the model said and what a person changed it to. The card binds
`A` (approve), `D` (discard) and `H` (history) while it is open, and ignores
them whenever a text field has focus.

### WhatsApp import

Linking is opt-in and read-only: the server pairs a phone, reads the chats
you allowlist, and imports their history as notes. It never sends anything.

```
GET  /api/v1/whatsapp            → { state, qr?, pair_code?, allowlist: [...], ... }
POST /api/v1/whatsapp/pair       → starts (or reports) pairing; QR/pair code come back here
PUT  /api/v1/whatsapp/allowlist  → { "jids": ["15551230000@s.whatsapp.net", ...] }
POST /api/v1/whatsapp/import     → one pass over the inbox → { notes_created, chats_skipped, ... }
POST /api/v1/whatsapp/sync       → "Sync now": same pass, for the button
POST /api/v1/whatsapp/disconnect → logout on the phone, then forget the device
```

Three properties are enforced in code, not convention:

- **Allowlisted only.** `bridge::select` partitions the buffer and drops every
  chat that is not on the list before a transaction opens; non-allowlisted
  messages are counted in `chats_skipped`, never stored.
- **No send path.** The transport implements `WhatsAppSession`, which has no
  send method, and nothing in `crates/server/src/whatsapp/` calls one. A reply
  cannot be written by accident because there is no function to call.
- **Dedupe per `(chat id, message id)`.** Each note gets
  `dedupe_key = "whatsapp:{jid}:{message_id}"` under a unique
  `(user_id, dedupe_key)` index, inserted `ON CONFLICT DO NOTHING`, so a
  redelivery or a second "Sync now" inserts nothing twice.

The session is **durable across a graceful restart**: `live.rs` runs the client on
`whatsapp-rust-sqlite-storage`, parks the database bytes on shutdown, and the
server seals them in Postgres (`connector_secrets`). The next process restores
the device and reconnects without another QR scan. An abrupt kill between parks
still loses the latest device updates; `live.rs` documents the store lifecycle.

The toolchain is pinned in `rust-toolchain.toml` (stable plus the
`wasm32-unknown-unknown` target); `rustup` installs it on first use in this directory.

```sh
cargo fmt --all --check
cargo clippy --workspace --exclude strands-web --all-targets -- -D warnings
cargo test --workspace --exclude strands-web
```

`strands-web` has no native target, so the `lint-test` workflow builds and gates it:
the `wasm-build` job reports the release bundle size as an artifact and fails above
5 MiB.

`pre-commit install` wires the same fmt/clippy gate into git.

## Contributing

Pull requests follow `.github/pull_request_template.md` and conventional commit
messages. CI must be green before merge; UI changes carry visuals in the PR body.
