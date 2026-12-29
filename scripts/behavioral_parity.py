#!/usr/bin/env python3
"""Behavioral parity harness for rusty-postgres.

Runs a curated set of SQL compatibility cases against a freshly initialized
rusty-postgres server (initdb + postgres binaries) and reports pass/fail/skip
by category. Dependency-free (stdlib only).

Outputs:
  - human-readable summary to stdout (default)
  - machine-readable JSON report (--json-out FILE, or --json to stdout)

Usage:
  python3 scripts/behavioral_parity.py [--postgres BIN] [--initdb BIN] \
      [--cases FILE] [--json-out report.json]

Build (shared target, locked):
  CARGO_TARGET_DIR="$HOME/rusty_postgres/verify-target" CARGO_INCREMENTAL=0 \
    flock /tmp/opencode/build.lock cargo build -p rusty_server -p rusty_initdb --bins
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


def find_bin(name: str, explicit: str | None) -> Path:
    if explicit:
        p = Path(explicit)
        if not p.is_file():
            sys.exit(f"{name} not found: {p}")
        return p
    env = os.environ.get(f"RUSTY_{name.upper()}_BIN")
    if env and Path(env).is_file():
        return Path(env)
    candidates: list[Path] = []
    ctd = os.environ.get("CARGO_TARGET_DIR")
    if ctd:
        candidates.append(Path(ctd) / "debug" / name)
    root = Path(__file__).resolve().parents[1]
    candidates.append(root / "target" / "debug" / name)
    candidates.append(Path.home() / "rusty_postgres" / "verify-target" / "debug" / name)
    for c in candidates:
        if c.is_file():
            return c
    sys.exit(f"could not find {name}; build it first or pass --{name}")


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class PgError(RuntimeError):
    def __init__(self, message: str, sqlstate: str | None = None, fields: dict[str, str] | None = None):
        super().__init__(message)
        self.message = message
        self.sqlstate = sqlstate
        self.fields = fields or {}


class Pg:
    """Tiny synchronous PG simple-query client (trust auth only, stdlib only)."""

    def __init__(self, host: str, port: int, user: str, db: str, timeout: float = 10.0):
        self.sock = socket.create_connection((host, port), timeout=timeout)
        self.sock.settimeout(30)
        self._startup(user, db)

    def _send(self, msg_type: bytes, payload: bytes) -> None:
        self.sock.sendall(msg_type + struct.pack("!I", 4 + len(payload)) + payload)

    def _send_startup(self, params: dict[str, str]) -> None:
        body = bytearray()
        body += struct.pack("!I", 196608)  # protocol 3.0
        for k, v in params.items():
            body += k.encode() + b"\x00" + v.encode() + b"\x00"
        body += b"\x00"
        self.sock.sendall(struct.pack("!I", 4 + len(body)) + body)

    def _recv_msg(self) -> tuple[bytes, bytes]:
        hdr = self._readexact(5)
        typ = hdr[:1]
        length = struct.unpack("!I", hdr[1:])[0]
        payload = self._readexact(length - 4)
        return typ, payload

    def _readexact(self, n: int) -> bytes:
        buf = bytearray()
        while len(buf) < n:
            chunk = self.sock.recv(n - len(buf))
            if not chunk:
                raise RuntimeError("server closed connection")
            buf += chunk
        return bytes(buf)

    def _startup(self, user: str, db: str) -> None:
        self._send_startup({"user": user, "database": db})
        while True:
            typ, payload = self._recv_msg()
            if typ == b"R":
                code = struct.unpack("!I", payload[:4])[0]
                if code == 0:
                    continue
                raise RuntimeError(f"unsupported auth code {code}")
            elif typ == b"Z":
                return
            elif typ == b"E":
                raise self._parse_error(payload)
            # S/K/N etc. ignored

    def _parse_error(self, payload: bytes) -> PgError:
        fields: dict[str, str] = {}
        for part in payload.split(b"\x00"):
            if len(part) < 2:
                continue
            fields[chr(part[0])] = part[1:].decode(errors="replace")
        return PgError(fields.get("M", repr(payload)), sqlstate=fields.get("C"), fields=fields)

    def query(self, sql: str) -> dict[str, Any]:
        """Run a simple query. Returns dict with columns, rows, tag."""
        self._send(b"Q", sql.encode() + b"\x00")
        columns: list[str] = []
        rows: list[list[str | None]] = []
        tag = ""
        while True:
            typ, payload = self._recv_msg()
            if typ == b"T":
                nfields = struct.unpack("!H", payload[:2])[0]
                off = 2
                cols: list[str] = []
                for _ in range(nfields):
                    end = payload.index(b"\x00", off)
                    cols.append(payload[off:end].decode(errors="replace"))
                    off = end + 1
                    off += 18  # tableoid(4) attnum(2) typeoid(4) typlen(2) typmod(4) fmt(2)
                columns = cols
            elif typ == b"D":
                ncols = struct.unpack("!H", payload[:2])[0]
                off = 2
                row: list[str | None] = []
                for _ in range(ncols):
                    size = struct.unpack("!i", payload[off : off + 4])[0]
                    off += 4
                    if size == -1:
                        row.append(None)
                    else:
                        row.append(payload[off : off + size].decode(errors="replace"))
                        off += size
                rows.append(row)
            elif typ == b"C":
                tag = payload.rstrip(b"\x00").decode(errors="replace")
            elif typ == b"E":
                err = self._parse_error(payload)
                while True:
                    t2, _ = self._recv_msg()
                    if t2 == b"Z":
                        break
                raise err
            elif typ == b"Z":
                return {"columns": columns, "rows": rows, "tag": tag}
            # ignore notices/param status/etc.

    def close(self) -> None:
        try:
            self._send(b"X", b"")
        except Exception:
            pass
        try:
            self.sock.close()
        except Exception:
            pass


def wait_ready(host: str, port: int, user: str, db: str, timeout: float) -> None:
    deadline = time.perf_counter() + timeout
    last_err: Exception | None = None
    while time.perf_counter() < deadline:
        try:
            c = Pg(host, port, user, db, timeout=2)
            c.query("SELECT 1")
            c.close()
            return
        except Exception as e:
            last_err = e
            time.sleep(0.05)
    raise RuntimeError(f"server not ready after {timeout}s: {last_err}")


def start_server(postgres: Path, data_dir: Path, port: int, log_path: Path) -> subprocess.Popen[bytes]:
    logf = open(log_path, "w")
    proc = subprocess.Popen(
        [
            str(postgres),
            "-D",
            str(data_dir),
            "-p",
            str(port),
            "-h",
            "127.0.0.1",
            "-k",
            str(data_dir),  # unix socket dir inside temp data area
            "-c",
            "default_table_access_method=heap",
        ],
        stdin=subprocess.PIPE,
        stdout=logf,
        stderr=subprocess.STDOUT,
    )
    proc._logf = logf  # type: ignore[attr-defined]
    return proc


def stop_server(proc: subprocess.Popen[bytes] | None) -> None:
    if proc is None:
        return
    try:
        proc.terminate()
        proc.wait(timeout=5)
    except Exception:
        try:
            proc.kill()
            proc.wait(timeout=2)
        except Exception:
            pass
    logf = getattr(proc, "_logf", None)
    if logf:
        try:
            logf.close()
        except Exception:
            pass


def normalize_rows(rows: list[list[str | None]]) -> list[list[str | None]]:
    # Normalize to strings/None as-is; the case expectations use strings/null.
    return rows


def run_case(conn: Pg, case: dict[str, Any]) -> dict[str, Any]:
    cid = case["id"]
    category = case["category"]
    description = case.get("description", "")
    result: dict[str, Any] = {
        "id": cid,
        "category": category,
        "description": description,
        "status": "fail",
    }
    # Setup
    for sql in case.get("setup", []):
        try:
            conn.query(sql)
        except Exception as e:
            err = e if isinstance(e, PgError) else PgError(str(e))
            result["status"] = "fail"
            result["phase"] = "setup"
            result["error"] = err.message
            result["sqlstate"] = err.sqlstate
            result["sql"] = sql
            _cleanup(conn, case)
            return result

    sql = case["sql"]
    if "expect_error" in case:
        expected = case["expect_error"]
        try:
            res = conn.query(sql)
            result["status"] = "fail"
            result["phase"] = "query"
            result["error"] = f"expected error SQLSTATE {expected.get('sqlstate')} but query succeeded"
            result["actual"] = {"tag": res["tag"], "row_count": len(res["rows"])}
        except PgError as e:
            exp_state = expected.get("sqlstate")
            if exp_state is None or e.sqlstate == exp_state:
                result["status"] = "pass"
                result["actual_sqlstate"] = e.sqlstate
                result["actual_error"] = e.message
            else:
                result["status"] = "fail"
                result["phase"] = "query"
                result["error"] = f"expected SQLSTATE {exp_state}, got {e.sqlstate}"
                result["actual_sqlstate"] = e.sqlstate
                result["actual_error"] = e.message
        except Exception as e:
            result["status"] = "fail"
            result["phase"] = "query"
            result["error"] = f"unexpected client/runtime error: {e}"
    else:
        expect = case.get("expect", {})
        try:
            res = conn.query(sql)
            problems: list[str] = []
            if "columns" in expect:
                if res["columns"] != expect["columns"]:
                    problems.append(f"columns: expected {expect['columns']!r}, got {res['columns']!r}")
            if "rows" in expect:
                if res["rows"] != expect["rows"]:
                    problems.append(f"rows: expected {expect['rows']!r}, got {res['rows']!r}")
            if "row_count" in expect:
                if len(res["rows"]) != expect["row_count"]:
                    problems.append(f"row_count: expected {expect['row_count']}, got {len(res['rows'])}")
            if "tag" in expect:
                if res["tag"] != expect["tag"]:
                    problems.append(f"tag: expected {expect['tag']!r}, got {res['tag']!r}")
            if problems:
                result["status"] = "fail"
                result["phase"] = "query"
                result["error"] = "; ".join(problems)
                result["actual"] = {"columns": res["columns"], "rows": res["rows"], "tag": res["tag"]}
            else:
                result["status"] = "pass"
                result["actual"] = {"row_count": len(res["rows"]), "tag": res["tag"]}
        except PgError as e:
            result["status"] = "fail"
            result["phase"] = "query"
            result["error"] = e.message
            result["sqlstate"] = e.sqlstate
        except Exception as e:
            result["status"] = "fail"
            result["phase"] = "query"
            result["error"] = f"unexpected client/runtime error: {e}"

    _cleanup(conn, case)
    return result


def _cleanup(conn: Pg, case: dict[str, Any]) -> None:
    for sql in case.get("cleanup", []):
        try:
            conn.query(sql)
        except Exception:
            # Cleanup is best-effort; a failed case should not mask the result.
            try:
                conn.query("ROLLBACK")
            except Exception:
                pass


def summarize(results: list[dict[str, Any]]) -> dict[str, Any]:
    by_category: dict[str, dict[str, int]] = {}
    totals = {"pass": 0, "fail": 0, "skip": 0, "total": 0}
    for r in results:
        cat = r.get("category", "uncategorized")
        st = r.get("status", "fail")
        bucket = by_category.setdefault(cat, {"pass": 0, "fail": 0, "skip": 0, "total": 0})
        bucket[st] = bucket.get(st, 0) + 1
        bucket["total"] += 1
        totals[st] = totals.get(st, 0) + 1
        totals["total"] += 1
    return {"totals": totals, "by_category": by_category}


def print_human(report: dict[str, Any]) -> None:
    print("# Behavioral parity report (rusty-postgres)")
    print()
    print(f"cases: {report['cases_file']}")
    print(f"server: {report['server']['postgres']}")
    print(f"initdb: {report['server']['initdb']}")
    print(f"initdb_time_ms: {report['server'].get('initdb_ms', 'n/a')}")
    print(f"startup_time_ms: {report['server'].get('startup_ms', 'n/a')}")
    print()
    totals = report["summary"]["totals"]
    print(
        f"Result: {totals['pass']}/{totals['total']} passed, "
        f"{totals['fail']} failed, {totals['skip']} skipped"
    )
    print()
    print("By category:")
    for cat, s in sorted(report["summary"]["by_category"].items()):
        print(f"  - {cat}: {s['pass']}/{s['total']} pass, {s['fail']} fail, {s['skip']} skip")
    print()
    print("Cases:")
    for r in report["results"]:
        label = r["status"].upper()
        line = f"  [{label}] {r['id']} ({r['category']})"
        if r["status"] != "pass":
            err = r.get("error") or r.get("actual_error") or ""
            if err:
                line += f" - {err}"
        print(line)
    print()
    print("Notes:")
    for note in report.get("notes", []):
        print(f"- {note}")


def main() -> None:
    ap = argparse.ArgumentParser(description="Run behavioral parity cases against rusty-postgres.")
    ap.add_argument("--postgres", help="path to postgres binary")
    ap.add_argument("--initdb", help="path to initdb binary")
    ap.add_argument("--cases", help="path to cases JSON file")
    ap.add_argument("--json-out", help="write machine-readable JSON report to this file")
    ap.add_argument("--json", action="store_true", help="print JSON report to stdout instead of human summary")
    ap.add_argument("--timeout", type=float, default=60.0, help="server ready timeout seconds")
    ap.add_argument("--keep-workdir", action="store_true", help="keep temp data/log dir")
    args = ap.parse_args()

    root = Path(__file__).resolve().parents[1]
    cases_path = Path(args.cases) if args.cases else root / "scripts" / "behavioral_cases.json"
    if not cases_path.is_file():
        sys.exit(f"cases file not found: {cases_path}")
    cases = json.loads(cases_path.read_text())
    if not isinstance(cases, list):
        sys.exit("cases file must contain a JSON array")

    postgres = find_bin("postgres", args.postgres)
    initdb = find_bin("initdb", args.initdb)

    workdir = Path(tempfile.mkdtemp(prefix="rusty-behpar-"))
    data_dir = workdir / "data"
    log_path = workdir / "server.log"
    proc: subprocess.Popen[bytes] | None = None
    results: list[dict[str, Any]] = []
    initdb_ms = None
    startup_ms = None
    run_error = None
    try:
        t0 = time.perf_counter()
        r = subprocess.run(
            [str(initdb), "-D", str(data_dir), "-U", "postgres", "--auth=trust", "--no-locale"],
            capture_output=True,
            text=True,
        )
        initdb_ms = (time.perf_counter() - t0) * 1000.0
        if r.returncode != 0:
            sys.stderr.write(r.stdout)
            sys.stderr.write(r.stderr)
            sys.exit("initdb failed")

        port = free_port()
        t0 = time.perf_counter()
        proc = start_server(postgres, data_dir, port, log_path)
        wait_ready("127.0.0.1", port, "postgres", "postgres", timeout=args.timeout)
        startup_ms = (time.perf_counter() - t0) * 1000.0

        for case in cases:
            if case.get("skip"):
                results.append({
                    "id": case.get("id", "<missing-id>"),
                    "category": case.get("category", "uncategorized"),
                    "description": case.get("description", ""),
                    "status": "skip",
                    "error": case.get("skip_reason", "skipped"),
                })
                continue
            # fresh connection per case for isolation
            conn = None
            try:
                conn = Pg("127.0.0.1", port, "postgres", "postgres")
                results.append(run_case(conn, case))
            except Exception as e:
                results.append({
                    "id": case.get("id", "<missing-id>"),
                    "category": case.get("category", "uncategorized"),
                    "description": case.get("description", ""),
                    "status": "fail",
                    "phase": "connection",
                    "error": str(e),
                })
            finally:
                if conn is not None:
                    conn.close()
    except Exception as e:
        run_error = str(e)
    finally:
        stop_server(proc)
        if not args.keep_workdir:
            shutil.rmtree(workdir, ignore_errors=True)

    report = {
        "harness": "scripts/behavioral_parity.py",
        "cases_file": str(cases_path.relative_to(root)) if cases_path.is_relative_to(root) else str(cases_path),
        "server": {
            "postgres": str(postgres),
            "initdb": str(initdb),
            "initdb_ms": round(initdb_ms, 1) if initdb_ms is not None else None,
            "startup_ms": round(startup_ms, 1) if startup_ms is not None else None,
        },
        "summary": summarize(results),
        "results": results,
        "notes": [
            "Behavioral parity is measured against curated rusty-postgres SQL cases, not against a live PostgreSQL 18 reference.",
            "Pass means the observed result/SQLSTATE matched the expected case in this harness; it does not prove full PostgreSQL semantic equivalence.",
            "Cases cover a small representative surface: types, aggregates, joins, window, DDL, DML, txns, errors/SQLSTATE, and basic meta/psql commands.",
            "Run with built binaries only; no external deps.",
        ],
    }
    if run_error:
        report["run_error"] = run_error

    if args.json_out:
        out_path = Path(args.json_out)
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(report, indent=2) + "\n")

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print_human(report)
        if args.json_out:
            print(f"JSON report: {args.json_out}")

    if run_error:
        sys.exit(2)
    totals = report["summary"]["totals"]
    sys.exit(0 if totals["fail"] == 0 and totals["skip"] == 0 else 1)


if __name__ == "__main__":
    main()
