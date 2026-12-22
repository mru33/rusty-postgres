# Rusty PostgreSQL admin UI

Angular single-page admin console for the Rusty PostgreSQL backend.

- Angular 22 (standalone components, signals, new `@if` / `@for` control flow)
- State lives in signals (`signal`, `computed`, `effect`); no state library
- Hand-written CSS, no CSS framework
- Unit tests with Vitest + jsdom through `@angular/build:unit-test`

## Backend

The Rust admin server lives in `../crates/pgadmin_server` and listens on
`http://127.0.0.1:5051` by default. During development the Angular dev server
proxies `/api` to that address using `proxy.conf.json`:

```json
{ "/api": { "target": "http://127.0.0.1:5051", "secure": false } }
```

`src/environments/environment.ts` holds the API base URL. It is empty by
default, meaning "same origin": the proxy in development, or the Rust server
itself when it serves the built UI. Set it to an absolute origin only when the
UI is hosted elsewhere and CORS is configured.

API endpoints used:

| Method | Path            | Notes                                      |
| ------ | --------------- | ------------------------------------------ |
| GET    | `/api/health`   | status, version, uptime                    |
| GET    | `/api/status`   | adds servers count and database state      |
| POST   | `/api/session`  | login; returns `csrf_token`, sets cookie   |
| DELETE | `/api/session`  | logout; needs `X-CSRF-Token`                |
| GET    | `/api/servers`  | connection profiles                       |
| POST   | `/api/servers`  | create profile; needs `X-CSRF-Token`        |
| POST   | `/api/query`    | run SQL; needs `X-CSRF-Token`               |

All requests use `withCredentials: true` so the HttpOnly session cookie is
sent. `ApiService` keeps the CSRF token in a signal and attaches it to
mutations.

## Development

Node 24 LTS is required (Angular 22 supports Node 20.19+, 22.12+ and 24).
In this environment Node is user-local at `~/.local/node`:

```bash
export PATH="$HOME/.local/node/bin:$PATH"
cd pgadmin/ui
npm install
npm start          # ng serve --proxy-config is wired in angular.json
```

Open http://localhost:4200. The proxy forwards `/api` to the Rust server, so
start the backend first:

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
  core/            ApiService, SessionService, auth guard, typed models
  components/      profile list/form, SQL editor, result table, status bar
  pages/           login, workbench
  app.routes.ts    /login and /workbench (guarded)
```
