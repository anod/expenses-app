# Copilot instructions for `expenses`

Small web app around a OneDrive Excel workbook: reads it via Microsoft Graph,
keeps forecast state in SQLite behind a Rust API, edits via an Angular PWA.
Cargo workspace (`api`, `core`) + npm workspaces (`shared`, `web`).

## Layout

- `api/` — Rust HTTP API (axum/hyper, rusqlite, ring JWT/JWKS), binary
  `expenses-api` (`serve` | `healthcheck` | `backup-db`).
- `core/` — Rust forecast engine + workbook/ESOP parsers, incl. JS/V8 date
  quirks in `js_date.rs`.
- `web/` — Angular 21 standalone, signals, zoneless, OnPush, `@switch`/`@for`,
  service worker (`ngsw-worker.js`), MSAL.js (auth-code + PKCE), `sessionStorage`.
- `shared/` — TypeScript contracts + browser-side forecast/ESOP helpers (no
  runtime deps), imported by web as `@expenses/shared`.
- `migrations/` — SQLite schema `NNN-*.sql`, embedded into the binary by
  `api/build.rs`.
- `scripts/test-graph-connection.mjs` — device-code MSAL workbook dumper.
- `Dockerfile` — production image (SPA + API), published by CI as
  `ghcr.io/anod/expenses-app`.

## Commands

Run from the repo root unless noted.

| Task | Command |
| --- | --- |
| Install JS deps | `npm install` |
| Dev (api :4000 + web :4200, proxied) | `npm run dev` |
| Build shared + web | `npm run build` |
| JS tests (shared + web, build shared first) | `npm test` |
| Shared tests only | `npm run -s test --workspace=shared` |
| Web tests only | `npm run -s test --workspace=web` |
| Single vitest test by name | append `-- -t "pattern"` to a workspace `test` command |
| Rust tests (API + core) | `cargo test --locked --workspace` |
| Single Rust test | `cargo test -p expenses-api <name>` (or `-p expenses-core`) |
| Release binary | `cargo build --release --locked -p expenses-api` |
| Dump workbook to `dumps/` | `npm run dump` |
| SQLite online backup (production) | `docker exec expenses expenses-api backup-db` |

## Agent workflow

- Always create and work from a dedicated git worktree for each task/session,
  rather than editing the shared checkout directly. This avoids conflicts with
  other local or agent sessions. Use a unique branch/worktree name, and only
  merge/push back to `main` after the task is complete and validated.
- After a task branch is merged to `main`, clean up its dedicated worktree and
  delete the merged local and remote task branches. Prune stale worktree and
  remote-tracking refs as part of the cleanup.

## Architecture (the parts that span files)

- **Wire contract.** The Rust API reproduces the former Express API's HTTP
  contract byte-for-byte (status codes, headers, JSON number formatting, zod-style
  validation issues). The `js*.rs`, `zod.rs`, `schemas.rs` and `http/` modules
  exist for that; keep responses compatible with what `web/` expects.
- **Two data sources, one API.** `EXPENSES_SOURCE` selects between `dump`
  (newest `dumps/dump-*.json` via `api/src/dump_reader.rs`) and `graph` (live,
  via `api/src/graph/client.rs` + `graph/resolver.rs`). `api/src/config.rs`
  decides which routes get the bearer guard.
- **Token pass-through.** In graph mode the SPA gets `clientId`/authority/scopes
  from `GET /api/config`, signs in via MSAL popup, and sends `Authorization:
  Bearer <user token>` on every `/api/*` call. `api/src/auth.rs`
  (`BearerGuard`, `require_graph_token`) validates it against Microsoft's JWKS
  and the same token is forwarded verbatim to Graph. No server-side token
  storage; do not introduce any.
- **SQLite as state.** `api/src/db` (`open.rs`, `repo.rs`) applies
  `migrations/NNN-*.sql` in order. Add new schema as the next-numbered
  migration; do not edit prior ones.
- **Historical `excel:` IDs.** Rows seeded from the workbook use deterministic
  IDs prefixed `excel:`; non-`excel:` IDs are user-created. The DB is the
  sole source of truth (no workbook→DB import) — both kinds are user-managed
  and edited directly.
- **Demo mode.** Toggled from the in-app Settings page; persisted in
  `data/demo-mode.json`. When on, the API serves in-memory fake data through
  `api/src/demo/` — real DB and workbook are not touched. Header shows a
  `DEMO MODE` badge.
- **Routing.** `api/src/server.rs` (`dispatch` → `route`) applies CORS,
  no-store headers and auth, then matches each group's `ROUTES` table and calls
  its `handle` (`api/src/{forecast,esop,backup,demo}/routes.rs`). Follow that
  pattern for new route groups. Excel backup is one-way (DB→workbook).
- **Runtime.** The server runs on a single-threaded (current_thread) tokio
  runtime on purpose, to keep request ordering deterministic; blocking SQLite
  work goes through `spawn_blocking`.
- **Web shell.** `app.config.ts` is zoneless and uses `provideAppInitializer`
  to fetch `/api/config` and initialize `AuthService` before bootstrap; the
  HTTP `authInterceptor` attaches the bearer and retries once on 401 with a
  silent refresh.

## Conventions

- Config is parsed and validated in `api/src/config.rs`. New env vars go
  through `Config` there, then `.env.example` (with a comment), then the code
  that needs them.
- Logging uses `tracing` (`api/src/logging.rs`) with no automatic redaction:
  never log `Authorization`/`X-MS-Graph-Token` headers, tokens, or the OneDrive
  sharing URL.
- `shared`/`web` are ESM (`"type": "module"`); relative imports in `shared`
  use the `.js` extension even though the source is `.ts` (NodeNext resolution).
- Web prettier: `printWidth: 100`, `singleQuote: true`, HTML parsed as
  `angular` (see `web/.prettierrc`).
- Angular components are standalone with OnPush + signals; templates use
  `@if`/`@for`/`@switch` (not `*ngIf`/`*ngFor`). Follow existing feature
  components such as `web/src/app/forecast/forecast-home.ts`.
- JS tests use `vitest` (`vitest run`), co-located as `*.test.ts`. Rust unit
  tests live in `#[cfg(test)]` modules or `*tests.rs` next to the code;
  integration tests in `api/tests` and `core/tests`.

## Chart reference

Use `docs/projected-balance.vl.json` as the reference layout for projected
balance experiments in the online Vega editor. The x-axis is ordinal by anchor
date so each anchor day appears once instead of using a continuous monthly time
scale. Inline values are sample-shaped data; replace them with forecast anchor
rows.

## Privacy / safety

- **Never commit financial data.** `.env`, `.token-cache.json`, `dumps/`,
  `*.xlsx`, `*.db`, and `data/` are gitignored — keep it that way.
- The OneDrive sharing URL contains a capability token and is treated as a
  secret throughout this repo. Don't log it, don't echo it in errors.
- One-off reports/artifacts belong in the session folder
  (`~/.copilot/session-state/<id>/files/`), not in the repo.

## Docs worth reading before non-trivial changes

- `README.md` — overall stack, dev flow, endpoint table.
- `SETUP_GRAPH.md` — Entra app registration.
- `docs/deploy.md` — Docker image, Proxmox LXC, Tailscale TLS, backups, rollback.
