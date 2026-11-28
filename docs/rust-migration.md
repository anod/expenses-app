# Rust parity, side deployment, and rollback

**Rust is production.** CI publishes `Dockerfile.rust` as
`ghcr.io/anod/expenses-app`, and `compose.deploy.yml` runs it (see
[deploy.md](deploy.md)). The Node API in `apps/api` stays as the parity baseline
and the rollback image (`Dockerfile.app`). Keep both APIs in step and keep
these gates green until the Node source is retired. A passing reference
self-test is **not** Rust parity and a read-only match is **not** a release gate.
`compose.rust.yml` remains a separate, isolated side deployment for testing
candidates; it never touches the production volume or the proxy.

## Endpoint inventory and gate

Run `npm run parity:inventory` for the source-checked inventory, exact
file/line references, auth/source behavior and every required gate. The
inventory uses the existing TypeScript compiler to inspect real route
declarations, not a hand-maintained count alone. Unknown, dynamic, computed or
chained routes fail inventory verification rather than disappearing. Update
the inventory and executable scenarios together whenever routing changes.

| Methods | Path | Behavior beyond normal state CRUD |
| --- | --- | --- |
| GET | `/healthz` | Public; source, demo flag and uptime |
| GET | `/api/config` | Public; dump/demo/graph auth configuration |
| GET, POST | `/api/demo` | Public; strict boolean body; Origin/Referer check; flag restart persistence |
| GET, PATCH | `/api/account` | Future snapshot dates rejected |
| GET, POST | `/api/cards` | Generated UUID or supplied ID; credit/debit mode |
| PATCH, DELETE | `/api/cards/:id` | Upsert/delete; preserved historical ownership |
| GET, POST | `/api/pots` | Nonnegative snapshot, generated UUID |
| PATCH, DELETE | `/api/pots/:id` | Deletion cascades channel-owned state |
| GET, POST | `/api/ledger` | Channel/recurring reference validation |
| PATCH, DELETE | `/api/ledger/:id` | Upsert/delete |
| POST | `/api/ledger/:id/clear` | Persisted row or materialized virtual occurrence; missing row/template 404 |
| GET, POST | `/api/recurring` | Monthly/weekly/prediction cadence; generated UUID |
| PATCH, DELETE | `/api/recurring/:id` | Upsert/delete |
| POST, DELETE | `/api/recurring/:id/skips/:date` | Date/schedule validation; missing template 404; cleared override 409 |
| GET, PATCH | `/api/settings` | Partial update; spending budget null/preserve, cents/date validation |
| GET | `/api/forecast` | Full derived forecast |
| GET | `/api/expenses` | Latest dump or Graph workbook; demo 409 |
| GET | `/api/workbook/status` | Dump or Graph metadata; demo 409 |
| POST | `/api/backup/excel` | Graph write; dump 503; demo 409 |
| GET | `/api/esop` | Graph calculation or demo; unconfigured 501; validated overrides |
| GET | `/api/esop/status` | Graph metadata or demo; unconfigured 501 |
| GET | `/api/esop/market` | Yahoo quotes even in dump/demo; validation and upstream failures |
| POST | `/api/esop/market/update` | Yahoo plus Graph writes, or demo calculation; unconfigured 501 |
| POST | `/api/esop/market-values/update` | Explicit prices to Graph or demo; unconfigured 501 |
| POST | `/api/esop/settings/update` | Assumptions to Graph or demo; unconfigured 501 |

These are 37 explicit method/path pairs. Express also supplies HEAD for every
GET; CORS middleware handles OPTIONS globally before auth/cache middleware.
The suite covers those plus unknown API 404, SPA navigation, hashed assets,
service-worker/manifest cache headers, malformed JSON and the 100-kB body limit.

In graph mode, non-public API routes require a validated API Bearer only when
`REQUIRE_AUTH=true`; demo bypasses it. Graph passthrough reads and Excel backup
also require `X-MS-Graph-Token` (400 when absent). ESOP write handlers read that
header themselves (401 when absent), after checking configuration. Market
reads need no Graph token. These distinctions and middleware ordering are
intentional parity targets, not opportunities to redesign the API.

The executable modes include auth enabled/disabled, missing/invalid/expired
tokens, audience/issuer/not-before/version/scope/allowlist failures, real RSA
signature verification and JWKS rotation. Graph fixtures exercise 401, 403,
404, 429, 5xx-to-502 and timeout-to-504 handling. Market success, failure and
timeout are deterministic. Because failure text names the failing symbol, an
HTTP failure answers one quote immediately and holds the other until both APIs
have responded; both stock-first and FX-first orders must pass. A quote held
past five seconds fails the case, since the API waited instead of failing fast.
Timeouts leave both quotes unanswered; their message names no symbol. The
underlying API/shared Vitest suites continue to cover calculation and adapter
edge cases; no Angular test infrastructure is added.

## Run deterministic differential checks

Requires Node 22, existing npm dependencies and the built Node reference API,
plus the release Rust binary. From the repository root:

```sh
npm ci
npm run build --workspace=packages/shared
npm run build --workspace=apps/api
npm run parity:test
cargo build --release --locked -p expenses-api
PARITY_RUST_BINARY="$PWD/target/release/expenses-api" npm run parity:e2e
```

On PowerShell, set `$env:PARITY_RUST_BINARY` to the absolute Windows `.exe`
path before running `npm run parity:e2e`. Respect host resource headroom;
on a busy PC run only the focused JS tests locally and use CI for release/
image builds. `.github/workflows/rust-parity.yml` performs existing tests,
locked Rust tests/release build, the full endpoint suite, rollback rehearsal,
image build and a non-root runtime/assets/CA/healthcheck smoke test. It never
pushes an image or deploys.

The harness creates an owned temporary directory and two **separate DB
directories**, launches both servers itself on temporary loopback ports,
uses synthetic inputs, and shuts down its children before deleting only that
temporary directory. It never accepts write-target URLs. It copies the built
Node runtime into that directory so repository `.env` files are not loaded.
Neither child inherits operator tokens, proxy configuration or `NODE_OPTIONS`.
Server stdout/stderr are suppressed, including for private snapshot runs.

The explicitly test-only `scripts/parity/node-preload.mjs` is passed via
`node --import` only by this runner. It checks the disposable-directory marker,
DB containment and loopback fixture origin, redirects the exact Microsoft
JWKS and Yahoo endpoints to local fixtures, and rejects other outbound fetch/
legacy HTTP calls. Deployed Node startup never imports it. Rust uses:

- `EXPENSES_JWKS_URL=<loopback>/jwks`
- `EXPENSES_MARKET_DATA_BASE_URL=<loopback>/rust/market`
- `GRAPH_BASE_URL=<loopback>/rust/graph`
- `NODE_ENV=test`, synthetic Entra configuration, and a synthetic Graph token

JWT keys/tokens exist only in process memory; no real credentials are acquired,
captured, stored or replayed. Each target has its own mock workbook. Real Graph
and Yahoo integration acceptance remains separate from deterministic mock
evidence; **never replay mutation cases against a production workbook**.

If Rust is not yet built, validate the harness itself with:

```sh
node scripts/api-parity.mjs test --reference-self-test
```

That runs Node against an independently launched Node reference and labels
the result `REFERENCE_SELF_TEST_NOT_RUST_PARITY`. It does not certify Rust.

### Comparison rules

Status, parsed JSON, significant cache/CORS/auth/content-type/security headers,
post-mutation API state and mock workbook state must match. Expected status is
checked as well, so identical 500s do not pass a success case. Object key order
and order of HTTP list-header tokens are irrelevant; array order, missing vs
null, numeric vs string, dates and financial values are not normalized.
Numbers must be exactly equal IEEE-754 values: no tolerance or rounding.
Non-finite or unsafe integer JSON values fail rather than being compared
lossily. Generated UUID v4 values are paired only at explicit create/virtual
materialization responses, checked bijectively and substituted consistently in
later IDs, channels and occurrence keys. Unknown IDs never auto-match.

The only volatile JSON fields are explicitly listed in `compare.mjs`: health
uptime; workbook/status fetch timestamps; market fetch timestamps; ESOP
price-refresh timestamps; Excel `syncedAt`. Their types/formats are checked
before normalization. Financial dates, grant dates, workbook modified times,
amounts and the forecast remain exact. In mock post-write state only ESOP
refresh cells E4/E5 are timestamp-normalized. SQLite migration `applied_at`
is normalized only when comparing persisted metadata. UTC day rollover
invalidates a run rather than hiding a forecast difference.

Test/snapshot exit codes: **0** complete match, **1** observed mismatch, **2** blocked/setup/
uncovered route or mode. Reports contain case identifiers and mismatch
categories, never response bodies or compared values. Any failed case fails
the run even if another case passed its gate; uncovered gates are always
listed as blocked. No skip flag can turn a partial suite green.

## Performance measurement (opt-in)

`npm run parity:bench` (`node scripts/api-parity.mjs benchmark`) measures
loopback HTTP latency of Node vs the candidate Rust binary. It is never part of
the CI gate and asserts no thresholds. It reuses the same isolation as the
differential suite (owned temp dir, separate DB dirs, loopback ports, test-only
Node preload, mocks, `EXPENSES_GRAPH_WRITES=false`), so it never reads or
writes live data and makes no external requests.

```sh
# Validate the benchmark harness itself (Node vs independent Node; NOT a speedup claim)
node scripts/api-parity.mjs benchmark --reference-self-test --samples 40 --warmup 5

# Candidate run (absolute path to the release binary; PowerShell: $env:PARITY_RUST_BINARY)
PARITY_RUST_BINARY="$PWD/target/release/expenses-api" npm run parity:bench
PARITY_RUST_BINARY="$PWD/target/release/expenses-api" npm run parity:bench -- --samples 500 --warmup 50
```

Options: `--samples 20..5000` (default 200 measured rounds), `--warmup 1..1000`
(default 30 rounds). Workloads, per deterministic synthetic size (`small`: 2
cards, 1 pot, 8 recurring, 25 ledger, 3-month horizon; `large`: 6 cards, 4 pots,
60 recurring, 400 ledger, 24-month horizon, ~1.3 MB forecast):

- `GET /api/account` — minimal single-row DB read (per-request overhead);
- `GET /api/ledger` — DB list read that scales with the workload;
- `GET /api/forecast` — full forecast pipeline.

Method: seed once through the genuine Node handlers (fixed-seed generator,
whole-cent amounts, deterministic IDs, monthly/weekly/prediction cadences,
installments, card/pot channels), then give each implementation its own SQLite
online-backup copy so both serve identical IDs. Before timing, each endpoint
must return 200 on both sides with strictly equal parsed JSON (the comparison
rules above) and a meaningful dataset (row count, non-empty forecast charges).
Each round then requests both implementations sequentially over one keep-alive
HTTP/1.1 connection each, alternating which goes first; warm-up rounds are
discarded. Every sample, warm-up included, must be 200 and byte-identical to
its verified response, otherwise the run fails instead of timing a changed
output. Timing covers request start until the full body is received.

The JSON report lists, per workload and size: dataset counts/shape, response
bytes, `samples`, `medianMs`, nearest-rank `p95Ms`, `minMs`, `maxMs` for each
side, and an observational `nodeMedianOverCandidateMedian` (> 1 means the
candidate median was lower). It contains host runtime facts but never response
bodies or financial values. `mode` is `SYNTHETIC_HTTP_BENCHMARK` for a Rust
candidate and `REFERENCE_SELF_TEST_NOT_SPEEDUP_CLAIM` for the self-test, whose
ratios should be near 1. Exit codes: **0** `MEASURED`, **1** `FAIL` (status or
output mismatch, drift during timing), **2** `BLOCKED` (setup, missing binary,
seed rejection, non-meaningful dataset, UTC day change).

Interpret results only relative to runs on the same host, build and load.
Run the self-test on that host first: the spread of its ratios around 1 (about
±15% for the large forecast under `--cpus=0.5` during validation) is the noise
floor, so a candidate difference inside it is not evidence of a speedup.
CPU quotas such as `docker run --cpus=0.5` throttle in ~100 ms periods and
inflate p95/max (tens of ms) for both sides; for a speed comparison prefer an
idle host or a pinned whole core (`--cpuset-cpus`), and compare medians first.
This is loopback latency on synthetic data, not production capacity.

## Private snapshot-copy comparison

Use the source DB only through SQLite's **online backup API**, never `cp` of a
live DB/WAL/SHM trio. The snapshot mode first opens the supplied DB read-only,
backs it up once, then makes independent online-backup copies for each target:

```sh
PARITY_SNAPSHOT_DB=/private/path/expenses.db \
PARITY_RUST_BINARY="$PWD/target/release/expenses-api" \
node scripts/api-parity.mjs snapshot
```

All mutations are confined to those disposable copies; Graph exports go only
to the isolated in-process mock. The source never becomes a server's DB.
Do this on the machine already authorized to hold the data, not an untrusted
CI runner. No snapshot or financial response is committed, uploaded or included
in a report. The copies are removed after both servers stop.

For a separate explicitly read-only observation against existing servers:

```sh
node scripts/api-parity.mjs read-only https://node.example.invalid https://rust.example.invalid
```

Only a fixed GET allowlist (health/config/demo/state/forecast) is permitted.
Graph/market routes, writes, URL credentials, redirects and insecure remote
HTTP are rejected. Optional operator-supplied `PARITY_NODE_BEARER` and
`PARITY_RUST_BEARER` are held in memory only; unset them afterward. This mode
does not normalize random IDs because shared snapshot IDs should already
match. `MATCH` is an observation, never migration approval. Concurrent live
writes may legitimately produce a mismatch; the snapshot workflow is the
consistent comparison.

## Side image and deployment

`Dockerfile.rust` builds Angular and a locked `expenses-api` release separately.
The final Debian runtime contains the binary, Angular assets, CA certificates
and timezone data, not Node/npm/Cargo or build tools. It runs as UID/GID 1000,
uses `/data`, and listens on 4000. Migration SQL is embedded by the Rust build;
the runtime requires no migration files. Healthcheck is
`expenses-api healthcheck`; online backup is `expenses-api backup-db`.
`DB_PATH`, `BACKUP_DIR` and numeric `BACKUP_RETENTION` follow the existing
Node helper. Rust rejects non-numeric retention before writing or pruning:
Node would delete every backup. Standard server env names remain unchanged.

Build on a machine with headroom (or use the CI-built artifact), not a
storage-constrained production host:

```sh
bash scripts/rust-side.sh build
# Optional: create an online snapshot and seed a NEW, empty side volume.
bash scripts/rust-side.sh snapshot /private/path/expenses.db
bash scripts/rust-side.sh start
bash scripts/rust-side.sh status
bash scripts/rust-side.sh stop
```

The helper uses only the standalone `compose.rust.yml` project. The service is
`expenses-rust-side`, with separate named volume `expenses-rust-side-data`.
A non-root HAProxy TCP relay publishes **127.0.0.1:4001** and forwards only
to that service. Docker does not publish ports on internal-only bridges;
only the relay joins the ingress bridge. The API has an internal/no-egress network, no production
env file, dump mode, and `EXPENSES_GRAPH_WRITES=false`; the Rust client itself
must reject non-GET Graph operations. The root filesystem is read-only,
capabilities are dropped, and `/data` and `/tmp` are writable. Node keeps its
4000 production binding and volume. Seeding refuses an existing side DB and a
running side container. Stop retains side state; no helper deletes volumes,
switches a proxy, publishes an image or touches the production container.

The side listener is **unauthenticated** and reachable by processes on the
host. Use synthetic data there on a shared host. For private validation, run
`snapshot` on the authorized host in a no-egress container with no published
ports. Mount only the completed backup read-only, with a writable private
parent directory (e.g. `/tmp/source.db` inside tmpfs) so SQLite can create
WAL sidecars. Do not mount the production data directory into the test runner.

## Cutover checklist and rollback rehearsal

1. Require every source inventory and endpoint gate to pass against the exact
   candidate Rust binary and baseline Node revision, with zero skips/blocked
   modes. Require all existing tests, image smoke checks and the private
   snapshot comparison. Keep immutable image digests, baseline commit and
   sanitized reports. Read-only matches alone are insufficient.
2. Rehearse rollback on disposable state. The suite has Rust write account,
   cards, pots, recurring, ledger and spending-budget state, stops Rust, then
   launches **Node against that very same Rust-written DB**, not an exported
   or restored copy. All state/forecast responses must match; SQLite schema and
   persisted rows must be unchanged by Node startup. Any schema change or
   failure to read Rust-written state blocks cutover.
3. Separately verify runtime Graph-write denial, correct auth allowlist,
   Origin/Referer policy, Angular/PWA assets, backup schedule, graceful shutdown
   and healthcheck in the intended environment. Exercise actual Graph writes
   only on an explicitly disposable workbook with independent credentials.
4. For an approved maintenance window, quiesce writes, take an online backup
   to a **separate backup directory** (do not prune the normal retention set),
   and record the current immutable Node image and proxy configuration.
   Stop the old writer before starting the new writer. Never run both against
   the production DB simultaneously. Only an explicitly approved cutover
   changes the proxy and enables Rust Graph writes.
5. On rollback, quiesce/stop Rust, preserve an online backup of its latest DB,
   and start the pinned Node image against the unchanged current DB. Verify
   health, settings, entities and forecast, then switch the proxy back.
   Restoring the pre-cutover snapshot is a separate disaster-recovery decision
   that loses intervening writes; it is not normal application rollback.

Do not perform these production steps until the gates and rehearsal pass.
This tooling does not execute cutover or live mutation replay.
