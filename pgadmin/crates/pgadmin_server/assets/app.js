/* Rusty pgAdmin UI shell. No frameworks, no build step. */
(() => {
  "use strict";

  const state = {
    csrf: sessionStorage.getItem("pgadmin.csrf") || "",
    servers: [],
    selected: null,
    authenticated: false,
  };

  const $ = (id) => document.getElementById(id);

  function setStatus(message, isError) {
    const el = $("status");
    el.textContent = message;
    el.className = isError ? "error" : "";
  }

  function setSessionState() {
    $("session-state").textContent = state.authenticated
      ? "session: authenticated"
      : "session: anonymous";
    $("logout").disabled = !state.authenticated;
  }

  async function api(method, path, payload) {
    const headers = { Accept: "application/json" };
    if (payload !== undefined) headers["Content-Type"] = "application/json";
    if (state.csrf) headers["X-CSRF-Token"] = state.csrf;
    const response = await fetch(path, {
      method,
      headers,
      credentials: "same-origin",
      body: payload === undefined ? undefined : JSON.stringify(payload),
    });
    const text = await response.text();
    let data = null;
    if (text) {
      try {
        data = JSON.parse(text);
      } catch (_) {
        data = { error: text };
      }
    }
    if (!response.ok) {
      const message = data && data.error ? data.error : response.status + " " + response.statusText;
      throw new Error(message);
    }
    return data;
  }

  async function refreshHealth() {
    const pill = $("health");
    try {
      const health = await api("GET", "/api/health");
      pill.textContent = "server " + health.status + " · v" + health.version;
      pill.className = "pill pill-ok";
    } catch (error) {
      pill.textContent = "server unreachable";
      pill.className = "pill pill-bad";
      setStatus(error.message, true);
    }
  }

  function renderServers() {
    const list = $("server-list");
    list.innerHTML = "";
    if (state.servers.length === 0) {
      const item = document.createElement("li");
      item.className = "empty";
      item.textContent = "No connection profiles yet.";
      list.appendChild(item);
      return;
    }
    for (const server of state.servers) {
      const item = document.createElement("li");
      if (state.selected === server.id) item.className = "selected";
      item.dataset.id = String(server.id);
      const title = document.createElement("strong");
      title.textContent = server.name;
      const meta = document.createElement("span");
      meta.className = "server-meta";
      meta.textContent =
        server.user + "@" + server.host + ":" + server.port + "/" + server.database +
        (server.read_only ? " · read-only" : "");
      item.append(title, meta);
      item.addEventListener("click", () => {
        state.selected = server.id;
        renderServers();
        setStatus("selected server " + server.name);
      });
      list.appendChild(item);
    }
  }

  async function loadServers() {
    try {
      const data = await api("GET", "/api/servers");
      state.servers = data.servers || [];
      if (state.servers.length > 0 && state.selected === null) {
        state.selected = state.servers[0].id;
      }
      renderServers();
    } catch (error) {
      setStatus(error.message, true);
    }
  }

  function renderResults(result) {
    const target = $("results");
    target.innerHTML = "";

    if (!result || !result.columns) {
      const pre = document.createElement("pre");
      pre.textContent = JSON.stringify(result, null, 2);
      target.appendChild(pre);
      return;
    }

    const table = document.createElement("table");
    const head = document.createElement("thead");
    const headRow = document.createElement("tr");
    for (const column of result.columns) {
      const th = document.createElement("th");
      th.textContent = typeof column === "string" ? column : column.name;
      if (column && column.type_oid) th.title = "type OID " + column.type_oid;
      headRow.appendChild(th);
    }
    head.appendChild(headRow);
    table.appendChild(head);

    const body = document.createElement("tbody");
    for (const row of result.rows || []) {
      const tr = document.createElement("tr");
      for (const cell of row) {
        const td = document.createElement("td");
        if (cell === null) {
          td.className = "null";
          td.textContent = "NULL";
        } else {
          td.textContent = String(cell);
        }
        tr.appendChild(td);
      }
      body.appendChild(tr);
    }
    table.appendChild(body);
    target.appendChild(table);

    const summary = document.createElement("p");
    summary.className = "muted";
    summary.textContent =
      (result.command || "") + " · " + (result.row_count || (result.rows || []).length) +
      " row(s) in " + (result.elapsed_ms || 0) + " ms";
    target.appendChild(summary);
  }

  $("login-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const form = new FormData(event.target);
    try {
      const data = await api("POST", "/api/session", {
        username: form.get("username"),
        password: form.get("password"),
      });
      state.csrf = data.csrf_token || "";
      state.authenticated = true;
      sessionStorage.setItem("pgadmin.csrf", state.csrf);
      setSessionState();
      setStatus("signed in");
      await loadServers();
    } catch (error) {
      setStatus(error.message, true);
    }
  });

  $("logout").addEventListener("click", async () => {
    try {
      await api("DELETE", "/api/session");
      state.csrf = "";
      state.authenticated = false;
      sessionStorage.removeItem("pgadmin.csrf");
      setSessionState();
      setStatus("signed out");
    } catch (error) {
      setStatus(error.message, true);
    }
  });

  $("server-form").addEventListener("submit", async (event) => {
    event.preventDefault();
    const form = new FormData(event.target);
    const payload = {
      name: form.get("name"),
      host: form.get("host"),
      port: Number(form.get("port")),
      user: form.get("user"),
      database: form.get("database"),
      password: form.get("password") || undefined,
      read_only: form.get("read_only") === "on",
    };
    try {
      await api("POST", "/api/servers", payload);
      event.target.reset();
      setStatus("connection profile saved");
      await loadServers();
    } catch (error) {
      setStatus(error.message, true);
    }
  });

  $("run").addEventListener("click", async () => {
    const sql = $("sql").value;
    if (!state.selected) {
      setStatus("select a server first", true);
      return;
    }
    $("query-status").textContent = "running…";
    try {
      const result = await api("POST", "/api/query", {
        profile_id: String(state.selected),
        sql,
      });
      renderResults(result);
      $("query-status").textContent = "";
      setStatus("query finished");
    } catch (error) {
      $("query-status").textContent = "failed";
      $("results").innerHTML = "";
      const pre = document.createElement("pre");
      pre.className = "error";
      pre.textContent = error.message;
      $("results").appendChild(pre);
      setStatus(error.message, true);
    }
  });

  $("clear").addEventListener("click", () => {
    $("results").innerHTML = '<p class="muted">Run a query to see results here.</p>';
    $("query-status").textContent = "";
  });

  setSessionState();
  refreshHealth();
  loadServers();
})();
