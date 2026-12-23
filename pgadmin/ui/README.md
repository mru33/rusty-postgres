# Rusty PostgreSQL admin UI

Angular single-page admin console for the Rusty PostgreSQL backend.

- Angular 22 standalone components, signals (`signal`, `computed`, `effect`) and
  the built-in `@if` / `@for` control flow
- HttpClient with typed models, router with an auth guard
- Hand-written CSS, no CSS framework, no extra npm libraries
- Vitest + jsdom unit tests through `@angular/build:unit-test`

## Backend

The Rust admin server lives in `../crates/pgadmin_server` and listens on
`http://127.0.0.1:5051` by default. The dev server proxies `/api` there via
`proxy.conf.json` (wired into `angular.json` serve options):

```json
{ "/api": { "target": "http://127.0.0.1:5051", "secure": false } }
```

`src/environments/environment.ts` contains the API base URL. It is empty by
default, meaning same origin: the dev proxy in development, or the Rust server
itself when it serves the built UI.

Endpoints used:

| Method | Path                    | Notes                                         |
| ------ | ----------------------- | --------------------------------------------- |
| GET    | `/api/health`           | status, version, uptime                       |
| GET    | `/api/status`           | server status (some counters are optional)    |
| POST   | `/api/session`          | login; returns `csrf_token`, sets cookie      |
| DELETE | `/api/session`          | logout; needs `X-CSRF-Token`                   |
| GET    | `/api/servers`          | connection profiles                           |
| POST   | `/api/servers`          | create profile                                |
| PUT    | `/api/servers/:id`      | update profile (blank password keeps it)       |
| DELETE | `/api/servers/:id`      | delete profile                                |
| POST   | `/api/servers/:id/test` | test connection; returns version/SQLSTATE      |
| POST   | `/api/query`            | run SQL; accepts `X-Request-Id`                |
| POST   | `/api/query/cancel`     | `{ request_id }`; cancels a running query      |
| POST   | `/api/servers/:id/backup` | streams an archive download (operator+)      |
| POST   | `/api/servers/:id/restore` | raw archive upload (admin; `?single_transaction=1`) |
| POST   | `/api/servers/:id/restore/preview` | raw archive upload, returns format + objects |
| GET    | `/api/jobs`             | own jobs, or all jobs for admins               |
| GET    | `/api/jobs/:id`         | job detail                                    |
| POST   | `/api/jobs/:id/cancel`  | cancel a queued/running job                   |

All requests use `withCredentials: true`. `ApiService` keeps the CSRF token in
a signal and attaches it to mutations; query tabs also send an `X-Request-Id`
header so they can be cancelled individually.

## Pages

- `/login` - session form
- `/dashboard` - connections, running queries, sessions, last error, service,
  database, uptime and version cards; auto-refresh with a configurable interval;
  Prometheus `/metrics` mini-dashboard with SVG sparklines and a duration histogram
- `/workbench` - object browser, multi-tab SQL editor, history, saved queries and
  results grid
- `/erd` - SVG ER diagram: tables from `pg_catalog`, foreign-key lines, draggable
  nodes, zoom/pan and an inspector
- `/backup` - operator+ archive download: profile, format, schema/data-only,
  optional table list, streamed blob download with byte progress
- `/restore` - admin-only archive upload: size-cap feedback, object preview with
  checkboxes, single-transaction option, job progress and cancel
- `/jobs` - own jobs (all jobs for admins): kind/profile/status/progress,
  timestamps, error/SQLSTATE, cancel, auto-refresh and a detail drawer
- `/activity` - `pg_stat_activity` dashboard with states, wait events, refresh
  interval and `pg_terminate_backend` action
- `/profiles` - connection profiles: create, edit, delete (confirmation),
  test connection, connect/disconnect
- `/users` - admin-only user administration: create, rename, role changes,
  password reset, enable/disable and delete with confirmation
- `/audit` - admin-only audit log with pagination, event/user/time filters,
  auto-refresh toggle and CSV export
- `/settings` - theme, page size, editor font size and refresh interval
- `/**` - 404 page

Users and audit routes are guarded by `adminGuard` and hidden from the sidebar
for non-admins. A `401`/`403` response triggers a toast and redirect through
`authErrorInterceptor`.

## State design

All state is signals-based:

- `CatalogStore` - flat catalog tree (`database -> schemas -> tables/views/functions`),
  per-node loading/expanded flags, SQLSTATE error state, depth-first visible list.
  Expansion lazily runs catalog SQL through `POST /api/query`; `refresh()` reloads
  the root after DDL.
- `QueryStore` - array of query tabs, active tab, per-tab SQL/context/result/error,
  running/cancelling flags and request ids, cancellable subscriptions, history
  mirrored to `localStorage`, and a `ddlVersion` signal used to refresh the
  object browser.
- `ProfilesStore` - server list, active (connected) profile, loading/saving/error,
  test results and testing id. Mutations are driven by server responses.
- `ErdStore` - tables, relations, selection, zoom and pan; schema/FK rows are
  derived into a graph and laid out by a deterministic grid + force relaxation.
- `BackupStore` - streamed backup state: running/done flags, bytes and total
  bytes (progress signal), SQLSTATE error, downloaded blob and filename.
- `RestoreStore` - selected archive and size-cap state, preview objects and
  checkbox selection, restore submission, job id/progress and job error signals.
- `JobsStore` - job list, loading/error/last-updated, detail drawer and cancel;
  list and detail always come from server responses.
- `ActivityStore` - parsed sessions, derived running queries, state/wait-event
  counts, refresh metadata and terminate result signals.
- `SettingsStore` - theme, result page size, editor font size and refresh
  interval, persisted to `localStorage` and applied through CSS variables.
- `SavedQueriesStore` - named snippets persisted to `localStorage`.
- `UsersStore` - admin user list plus create/rename/role/enabled/password/delete
  mutations driven by server responses and a shared error signal.
- `AuditStore` - audit page entries, total/offset/limit, filter signals
  (event class, user, time range) and a filtered-page CSV export.
- `SessionService` - authenticated flag plus the signed-in `AdminUser`, with
  `role`/`isAdmin` computed signals used by guards and the shell.
- `ToastService` - notification queue with a signal-held timer registry.
- Components use `input()`/`output()`/`model()` signals; `ResultGrid` derives
  filtered, sorted and paginated rows with `computed`.

## Known limitations

- PostgreSQL catalogs are per-database, so the object browser browses the
  database of the connected profile only.
- The current `/api/status` handler does not report connections, running
  queries, sessions or last error yet; the dashboard uses those fields when
  present and otherwise falls back to client-side signals (running tabs,
  current session, last query/refresh error).
- A cancelled query stays in the "cancelling" state until the server ends it
  (normally with SQLSTATE 57014).
- Restore preview checkboxes are a review aid: the server applies the whole
  archive, not a selected subset.
- The restore job reports the first failing statement as one job-level error
  with its SQLSTATE; the API does not return a per-statement error list.
- The 512 MiB upload cap shown in the restore page mirrors the server's default
  `BackupLimits.max_upload_bytes`; a differently configured server may reject
  earlier or later.
- Backup archives are held in memory in the browser tab before download, and
  jobs show profile ids rather than profile names.
- ERD queries are capped (1000 columns, 500 foreign keys); very large schemas are
  truncated. Node dragging/panning is pointer-based, with keyboard selection in
  the inspector.
- `pg_terminate_backend` requires a superuser or `pg_signal_backend`; permission
  errors are shown in the activity page.
- Settings and saved queries are per-browser; the dark theme swaps the core CSS
  variables, while a few accent controls keep light surface colors.
- `/api/audit` only supports offset/limit, so event/user/time filters apply to
  the currently loaded page rather than the whole audit log.
- Metric sparkline history is kept in memory for the last 24 dashboard
  refreshes; only the current `/metrics` text is parsed on each refresh.
- User changes invalidate server sessions. The UI refreshes its own session after
  changing itself, while other open tabs are redirected to login on the next
  `401`.

## Development

Node 24 LTS is required (Angular 22 supports Node 20.19+, 22.12+ and 24). In this
environment Node is user-local at `~/.local/node`:

```bash
export PATH="$HOME/.local/node/bin:$PATH"
cd pgadmin/ui
npm install
npm start
```

Open http://localhost:4200 after starting the backend:

```bash
cargo run -p pgadmin_server
```

## Build and test

```bash
npm run build      # ng build -> dist/
npm run test:ci    # ng test --watch=false (Vitest + jsdom, no browser needed)
```

There is no lint target configured in this workspace, so `ng lint` is not
available.

## Layout

```
src/app/
  core/          API client, stores (catalog/query/profiles/users/audit/erd/
                 backup/restore/jobs/activity/settings/saved queries/toasts),
                 guards, interceptor, models, metrics/query utilities
  components/    object browser, SQL editor, result grid, query error/history,
                 saved queries, profile list/form, connection picker, status bar,
                 toast host
  pages/         login, dashboard, workbench, erd, backup, restore, jobs,
                 activity, profiles, users, audit, settings, not-found
  app.ts         shell: role-aware sidebar, breadcrumbs, theme toggle, session
  app.routes.ts  guarded routes and 404
```
