# Google Photos connector

How the connector is wired, as built: the OAuth client Google needs, the one
redirect URI to register for it, the scope the code asks for, and the paths that
refuse on purpose.

## Connection model: Picker only

Photos arrive **only through a pick**. There is no library listing, and no
scope that would grant one — the connector cannot enumerate anything the user
did not choose in Google's Picker UI.

- The scope list says so in one line: "the Picker API is the only photos path
  (no library listing)" (`crates/server/src/connectors/photos.rs:30-33`).
- The Picker client restates it: "There is no way to read a library directly"
  (`crates/connector-photos/src/picker.rs:1-8`).
- The Pick is three requests: create a session, the user picks in Google's UI,
  poll until the items are ready, then read what was picked
  (`crates/server/src/photos/mod.rs:1-20`).

The full round trip:

1. `GET /api/v1/connectors/google_photos/connect` mints a state row (single use,
   carrying the PKCE verifier) and answers `302` to Google's consent screen
   (`crates/server/src/connectors/photos_connect.rs`, `connect`).
2. `GET /auth/google/callback` — the login flow's callback — claims the state,
   swaps the code (with the verifier) at Google's token endpoint, seals the
   access token under the account's key, marks the connector row connected, and
   answers `303` to `/settings`
   (`crates/server/src/connectors/photos_connect.rs`, `finish_connect`; branched
   from `crates/server/src/auth/routes.rs`, `callback`).
3. `POST /api/v1/connectors/photos/sessions` opens a pick with that token;
   `GET /api/v1/connectors/photos/sessions/{session_id}` reports where the pick
   stands and imports the picked items as notes when they are ready
   (`crates/server/src/photos/mod.rs:62-66`, `:84-92`).
4. The web client only ever calls those two session routes — it has no other
   photos path (`crates/web/src/api.rs:262-278`).

Tokens live in `connector_secrets`: `ciphertext` holds the sealed access token,
and the same per-account key seals `refresh_token_encrypted`, with `expires_at`
recording when the access token dies (`migrations/0014_connector_oauth_states.sql:30-47`).

## Redirect URI to register

Register this exact string on the Google OAuth client — byte for byte, no
trailing slash:

```
https://strands.maklab.net/auth/google/callback
```

It is the **login** callback, not a connector-specific one: Google matches a
redirect URI against the client's registered list, and a client can only carry
URIs it was issued for, so both flows come back through the one path.
`{PUBLIC_BASE_URL}/auth/google/callback` is derived in one place,
`AuthConfig::redirect_uri` (`crates/server/src/config.rs`), and
`PUBLIC_BASE_URL` is the deploy's public origin, no trailing slash.
Production's host is `strands` (`gke_GitOps` `apps/helm/values.yaml:264`) under
the cluster domain `maklab.net` (`gke_GitOps` `apps/helm/templates/_helpers.tpl:22`),
so the string above is what the production deploy sends.

There is no override and no per-connector default: the consent URL and the token
exchange both take `AuthConfig::redirect_uri` at the moment they run, so the two
can never disagree and Google can never answer `redirect_uri_mismatch`. A
`GOOGLE_OAUTH_REDIRECT_URI` in a deploy's environment is now ignored — delete it.

Staging (`staging-strands.maklab.net`) derives the same path but runs with no
Google client, since staging has no accounts.

## Scope the code requests

Exactly one:

```
https://www.googleapis.com/auth/photospicker.mediaitems.readonly
```

The single source is the connector's `SCOPES` (`crates/server/src/connectors/photos.rs:30-33`);
the Picker crate carries the same value as `PHOTOS_SCOPE`
(`crates/connector-photos/src/picker.rs:14-15`). The consent URL joins that list
with a space into `scope=` and sends it with `response_type=code`,
`code_challenge_method=S256`, `access_type=offline` and `prompt=consent`
(`crates/server/src/connectors/photos_connect.rs:110-125`). The same list is
written to `connectors.scopes` on a successful connect, so the row states what
the token allows (`crates/server/src/connectors/photos_connect.rs:368-384`).

## Preview and import answer 503 by design

`GET /api/v1/connectors/{id}/preview` and `POST /api/v1/connectors/{id}/import`
are the generic connector path, and for Photos both refuse:

- `preview()` returns `ConnectorError("Google Photos only imports through a pick;
  there is nothing to preview")` (`crates/server/src/connectors/photos.rs:127-140`).
- `import()` returns the same class of error — "nothing to sync"
  (`crates/server/src/connectors/photos.rs:142-150`).

A `ConnectorError` maps to `AppError::Unavailable` (`crates/server/src/error.rs:91-100`),
which is `503 Service Unavailable` (`crates/server/src/error.rs:131`). The
refusal is deliberate: the pick *is* the preview and the import, in one round
trip, so the generic path has nothing truthful to return. A `503` here is not a
missing token, not a misconfiguration, and not something a reconnect fixes.

The UI does not take that path: the Photos import screen browses albums and
starts picks from them (`crates/web/src/collections_pick.rs`), and the connector
screen starts an unbound pick (`crates/web/src/photos_pick.rs:11-20`); both poll
the session routes, so the `503` is reachable only by calling the generic
endpoints directly.

## Albums: where a pick lands

Google's library API exposes no albums, so the albums on the import screen are
Strands' own: a row in `collections`, filled by picks the account makes.

- `migrations/0016_collections.sql` holds `collections` (id, user_id, name,
  created_at) and `collection_items` (collection_id, note_id, added_at), both
  scoped by `user_id` like every other table.
- `GET /api/v1/collections` lists them with a count and a cover note
  (`store::list_summaries`), and `POST /api/v1/collections` names a new one
  (`crates/server/src/collections/{mod,store}.rs`).
- `GET /api/v1/collections/{id}/items` lists what an album holds, and
  `POST /api/v1/collections/{id}/pick` opens a pick **bound to that collection**,
  so the import files each picked photo into it instead of a guessed tag
  (`crates/server/src/collections/mod.rs:42`, `:170`).

The screen is `crates/web/src/collections_pick.rs`, mounted at
`/connectors/photos/import` (`crates/web/src/import.rs`, `ImportWizard`): a grid
of albums with counts and covers, a name field for a new one, and an album view
that owns the add-photos button and the receipt of the last pick. An account
with no albums sees an empty notice, not an empty grid.

Browsing the account's own albums replaces Google's picker screen, which showed
nothing for an account with no app-created content. Google still owns the
choosing: "Add photos" starts a pick, and what comes back is filed into the
album that started it. A lapsed pick resumes on the server's replacement
session, exactly as an unbound pick does.

An album is optional. The grid's footer links to the connector screen, which
still hosts the unbound pick for photos that belong in the library but in no
album.

## Tags come from the photo's content

A picked photo is categorized by the same tagging path as any other strand; the
connector is provenance, never a category. No `google-photos` tag is created on
import.

- **Captioned photo:** the caption text alone goes to the text tagger. The note
  body's provenance lines (`Google Photos · …`) and capture dates are never sent.
- **Captionless photo:** the stored preview bytes, with their real MIME type, go
  to the vision alias (`claude-haiku-4-5`) for one short tag name.
- **Reuse and budget:** a name matching an existing tag after normalization is
  attached, not recreated; at most ten new tag names are created per pick.
- **Failure:** if the tagger is unreachable the photo still imports, filed under
  `Inbox`.
- **Dedupe:** a photo already imported is skipped before any tagging call, and a
  skipped or failed write creates no tag row.

## Credentials the deploy supplies

- `GOOGLE_CLIENT_ID` and `GOOGLE_CLIENT_SECRET`
  (`crates/server/src/connectors/photos_connect.rs:33-39`). This is a
  confidential client: the secret is sent to Google's token endpoint beside the
  PKCE verifier (`:130-140`).
- No client id means no connect route: `from_env` returns `None` and the route
  reports that instead of redirecting to a client that does not exist
  (`crates/server/src/connectors/photos_connect.rs:84-104`, `:356-366`).

## Refresh and disconnect

- Every Photos request reads its token through one function; an expired token is
  refreshed once and re-sealed before use, and a revoked grant is reported as
  "reconnect required" rather than `503`
  (`crates/server/src/connectors/photos_refresh.rs:1-46`).
- Disconnect revokes the grant, deletes the sealed token row and marks the
  connector disconnected in one transaction; a second call is a no-op
  (`crates/server/src/connectors/photos.rs:152-193`).
