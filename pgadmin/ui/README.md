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

| Method | Path           | Notes                                     |
| ------ | -------------- | ----------------------------------------- |
| GET    | `/api/health`  | status, version, uptime                   |
| GET    | `/api/status`  | adds profile count and database state     |
| POST   | `/api/session` | login; returns `csrf_token`, sets cookie  |
| DELETE | `/api/session` | logout; needs `X-CSRF-Token`               |
| GET    | `/api/servers` | connection profiles                      |
| POST   | `/api/servers` | create profile; needs `X-CSRF-Token`       |
| POST   | `/api/query`   | run SQL; needs `X-CSRF-Token`              |

All requests use `withCredentials: true`. `ApiService` keeps the CSRF token in
a signal and attaches it to mutations.

## Pages

- `/login` - session form
- `/dashboard` - status/health cards with a configurable poll interval
- `/workbench` - object browser, multi-tab SQL editor, history and results grid
- `/profiles` - connection profiles, connect/disconnect status
- `/**` - 404 page

## State design

All state is signals-based:

- `CatalogStore` - flat catalog tree (`database -> schemas -> tables/views/functions`),
  per-node loading/expanded flags, SQLSTATE error state, depth-first visible list.
  Expansion lazily runs catalog SQL through `POST /api/query`.
- `QueryStore` - array of query tabs, active tab, per-tab SQL/context/result/error/running,
  cancellable subscriptions, history mirrored to `localStorage`.
- `ProfilesStore` - server list, active (connected) profile, loading/saving/error.
- `ToastService` - notification queue.
- Components use `input()`/`output()`/`model()` signals; `ResultGrid` derives
  filtered, sorted and paginated rows with `computed`.

## Known backend gaps

- The API exposes no update or delete for `/api/servers`, so profile edits and
  deletions are applied to the in-memory session only (clearly noted in the UI).
- PostgreSQL catalogs are per-database, so the object browser browses the
  database of the connected profile only.
- There is no "cancel query" endpoint; cancelling unsubscribes/aborts the
  in-flight HTTP request.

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
  core/          API client, stores, guard, models, query/CSV utilities, toasts
  components/    object browser, SQL editor, result grid, query error,
                 query history, profile list/form, status bar, toast host
  pages/         login, dashboard, workbench, profiles, not-found
  app.ts         shell: sidebar, breadcrumbs, session controls
  app.routes.ts  guarded routes and 404
```
