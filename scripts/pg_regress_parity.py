#!/usr/bin/env python3
"""PG regress compatibility (small subset) for rusty-postgres.

Runs a small tracked subset of PostgreSQL-style regress SQL cases against a
freshly initialized rusty-postgres server and reports pass/fail/skip per test.
Dependency-free (stdlib only).

This is a behavioral compatibility metric over a selected subset, not a full
PostgreSQL pg_regress run and not a differential comparison against a live
PostgreSQL reference server.

Usage:
  python3 scripts/pg_regress_parity.py [--postgres BIN] [--initdb BIN] \
      [--subset-dir DIR] [--json-out report.json] [--capture]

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

    def _parse_error(self, payload: bytes) -> PgError:
        fields: dict[str, str] = {}
        for part in payload.split(b"\x00"):
            if len(part) < 2:
                continue
            fields[chr(part[0])] = part[1:].decode(errors="replace")
        return PgError(fields.get("M", repr(payload)), sqlstate=fields.get("C"), fields=fields)

    def query_multi(self, sql: str) -> list[dict[str, Any]]:
        """Run a simple query string; return one result per completed command."""
        self._send(b"Q", sql.encode() + b"\x00")
        results: list[dict[str, Any]] = []
        columns: list[str] = []
        rows: list[list[str | None]] = []
        saw_rowdesc = False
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
                    off += 18
                columns = cols
                rows = []
                saw_rowdesc = True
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
                if saw_rowdesc:
                    results.append({"kind": "rows", "columns": columns, "rows": rows, "tag": tag})
                else:
                    results.append({"kind": "command", "tag": tag})
                columns = []
                rows = []
                saw_rowdesc = False
            elif typ == b"I":
                results.append({"kind": "empty"})
            elif typ == b"E":
                err = self._parse_error(payload)
                # drain until ReadyForQuery
                while True:
                    t2, _ = self._recv_msg()
                    if t2 == b"Z":
                        break
                results.append({"kind": "error", "sqlstate": err.sqlstate, "message": err.message})
                return results
            elif typ == b"Z":
                return results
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


def split_sql_statements(sql: str) -> list[str]:
    """Very small splitter for the tracked subset (no dollar-quoted bodies)."""
    stmts: list[str] = []
    buf: list[str] = []
    in_single = False
    in_line_comment = False
    i = 0
    while i < len(sql):
        ch = sql[i]
        nxt = sql[i + 1] if i + 1 < len(sql) else ""
        if in_line_comment:
            buf.append(ch)
            if ch == "\n":
                in_line_comment = False
            i += 1
            continue
        if in_single:
            buf.append(ch)
            if ch == "'" and nxt == "'":
                buf.append(nxt)
                i += 2
                continue
            if ch == "'":
                in_single = False
            i += 1
            continue
        if ch == "-" and nxt == "-":
            in_line_comment = True
            buf.append(ch)
            buf.append(nxt)
            i += 2
            continue
        if ch == "'":
            in_single = True
            buf.append(ch)
            i += 1
            continue
        if ch == ";":
            stmt = "".join(buf).strip()
            if stmt and not is_comment_only(stmt):
                stmts.append(stmt)
            buf = []
            i += 1
            continue
        buf.append(ch)
        i += 1
    tail = "".join(buf).strip()
    if tail and not is_comment_only(tail):
        stmts.append(tail)
    return stmts


def is_comment_only(s: str) -> bool:
    for line in s.splitlines():
        line = line.strip()
        if not line or line.startswith("--"):
            continue
        return False
    return True


def normalize_message(msg: str) -> str:
    # keep it stable but readable; collapse whitespace
    return " ".join(msg.strip().split())


def display_sql(sql: str) -> str:
    # Drop leading comment lines for display; keep the actual SQL.
    kept = []
    for line in sql.strip().splitlines():
        if line.strip().startswith('--') and not kept:
            continue
        kept.append(line.strip())
    text = ' '.join(kept).strip()
    return ' '.join(text.split())


def render_result(sql: str, result: dict[str, Any]) -> str:
    lines: list[str] = []
    lines.append(f"SQL: {display_sql(sql)}")
    kind = result["kind"]
    if kind == "rows":
        cols = result["columns"]
        lines.append("COLUMNS: " + "\t".join(cols))
        for row in result["rows"]:
            lines.append("ROW: " + "\t".join("" if v is None else v for v in row))
        lines.append(f"TAG: {result['tag']}")
    elif kind == "command":
        lines.append(f"TAG: {result['tag']}")
    elif kind == "error":
        # Keep SQLSTATE as the compatibility contract; message text may vary.
        lines.append(f"ERROR: {result.get('sqlstate') or ''}".rstrip())
    elif kind == "empty":
        lines.append("EMPTY")
    else:
        lines.append(f"UNKNOWN: {kind}")
    return "\n".join(lines)


def run_sql_file(conn: Pg, path: Path) -> tuple[str, list[dict[str, Any]]]:
    sql = path.read_text()
    statements = split_sql_statements(sql)
    blocks: list[str] = []
    details: list[dict[str, Any]] = []
    for stmt in statements:
        try:
            results = conn.query_multi(stmt)
        except Exception as e:
            # connection-level failure; try to reconnect is caller's job
            blocks.append(f"SQL: {' '.join(stmt.strip().split())}\nFATAL: {type(e).__name__}: {e}")
            details.append({"sql": stmt, "fatal": str(e)})
            return "\n\n".join(blocks) + "\n", details
        if not results:
            blocks.append(f"SQL: {' '.join(stmt.strip().split())}\nEMPTY")
            details.append({"sql": stmt, "results": []})
            continue
        for r in results:
            blocks.append(render_result(stmt, r))
            details.append({"sql": stmt, "result": r})
    return "\n\n".join(blocks) + ("\n" if blocks else ""), details


def discover_tests(subset_dir: Path) -> list[Path]:
    sql_dir = subset_dir / "sql"
    if not sql_dir.is_dir():
        sys.exit(f"subset sql dir not found: {sql_dir}")
    return sorted(sql_dir.glob("*.sql"))


def wait_ready(host: str, port: int, user: str, db: str, timeout: float) -> None:
    deadline = time.perf_counter() + timeout
    last_err: Exception | None = None
    while time.perf_counter() < deadline:
        try:
            c = Pg(host, port, user, db, timeout=2)
            c.query_multi("SELECT 1")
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
            str(data_dir),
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


def main() -> int:
    ap = argparse.ArgumentParser(description="PG regress compatibility subset for rusty-postgres")
    ap.add_argument("--postgres", help="path to postgres binary")
    ap.add_argument("--initdb", help="path to initdb binary")
    ap.add_argument("--subset-dir", default=None, help="subset dir containing sql/ and expected/ (default: scripts/pg_regress_subset)")
    ap.add_argument("--json-out", help="write JSON report to this file")
    ap.add_argument("--json", action="store_true", help="print JSON report to stdout")
    ap.add_argument("--capture", action="store_true", help="write actual output as expected (use to (re)generate expected files)")
    ap.add_argument("--timeout", type=float, default=30.0, help="server ready timeout seconds")
    args = ap.parse_args()

    root = Path(__file__).resolve().parents[1]
    subset_dir = Path(args.subset_dir) if args.subset_dir else root / "scripts" / "pg_regress_subset"
    tests = discover_tests(subset_dir)
    if not tests:
        sys.exit(f"no .sql tests found in {subset_dir / 'sql'}")

    postgres = find_bin("postgres", args.postgres)
    initdb = find_bin("initdb", args.initdb)

    tmp_base = Path(os.environ.get("TMPDIR") or ("/tmp/opencode" if Path("/tmp/opencode").is_dir() else "/tmp"))
    work = Path(tempfile.mkdtemp(prefix="rusty-pg-regress-", dir=str(tmp_base)))
    data_dir = work / "data"
    log_path = work / "server.log"
    proc: subprocess.Popen[bytes] | None = None
    results: list[dict[str, Any]] = []
    try:
        init = subprocess.run(
            [str(initdb), "-D", str(data_dir), "-U", "postgres", "--auth=trust", "--no-sync"],
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        if init.returncode != 0:
            print(init.stdout)
            sys.exit(f"initdb failed with exit code {init.returncode}")

        port = free_port()
        proc = start_server(postgres, data_dir, port, log_path)
        wait_ready("127.0.0.1", port, "postgres", "postgres", args.timeout)

        # Run each test file in its own connection to avoid state leakage.
        for path in tests:
            name = path.stem
            expected_path = subset_dir / "expected" / f"{name}.out"
            entry: dict[str, Any] = {
                "name": name,
                "sql_file": str(path.relative_to(root)) if path.is_relative_to(root) else str(path),
                "expected_file": str(expected_path.relative_to(root)) if expected_path.is_relative_to(root) else str(expected_path),
                "status": "fail",
            }
            try:
                conn = Pg("127.0.0.1", port, "postgres", "postgres")
            except Exception as e:
                entry["status"] = "fail"
                entry["detail"] = f"connect failed: {e}"
                results.append(entry)
                continue
            try:
                actual, details = run_sql_file(conn, path)
            except Exception as e:
                entry["status"] = "fail"
                entry["detail"] = f"run failed: {e}"
                results.append(entry)
                try:
                    conn.close()
                except Exception:
                    pass
                continue
            finally:
                try:
                    conn.close()
                except Exception:
                    pass

            entry["statements"] = len(details)
            if args.capture:
                expected_path.parent.mkdir(parents=True, exist_ok=True)
                expected_path.write_text(actual)
                entry["status"] = "captured"
                results.append(entry)
                continue

            if not expected_path.exists():
                entry["status"] = "skip"
                entry["detail"] = f"missing expected file: {expected_path}"
                results.append(entry)
                continue

            expected = expected_path.read_text()
            if actual == expected:
                entry["status"] = "pass"
            else:
                entry["status"] = "fail"
                # small diff summary
                actual_lines = actual.splitlines()
                expected_lines = expected.splitlines()
                diff_lines: list[str] = []
                maxn = max(len(actual_lines), len(expected_lines))
                shown = 0
                for i in range(maxn):
                    a = actual_lines[i] if i < len(actual_lines) else "<EOF>"
                    e = expected_lines[i] if i < len(expected_lines) else "<EOF>"
                    if a != e:
                        diff_lines.append(f"line {i+1} expected: {e}")
                        diff_lines.append(f"line {i+1} actual:   {a}")
                        shown += 1
                        if shown >= 20:
                            diff_lines.append("... diff truncated ...")
                            break
                entry["detail"] = "\n".join(diff_lines) if diff_lines else "output differs"
                entry["actual_lines"] = len(actual_lines)
                entry["expected_lines"] = len(expected_lines)
            results.append(entry)

    finally:
        stop_server(proc)
        # keep work dir only when there were failures? no - keep small/cleaned.
        shutil.rmtree(work, ignore_errors=True)

    summary: dict[str, Any] = {
        "total": len(results),
        "passed": sum(1 for r in results if r["status"] == "pass"),
        "failed": sum(1 for r in results if r["status"] == "fail"),
        "skipped": sum(1 for r in results if r["status"] == "skip"),
        "captured": sum(1 for r in results if r["status"] == "captured"),
    }
    # "ok" for the metric means no fails and no skips (captures are a manual mode)
    summary["ok"] = summary["failed"] == 0 and summary["skipped"] == 0 and summary["captured"] == 0

    report = {
        "harness": "pg_regress_subset",
        "scope": "Small tracked subset of PostgreSQL-style regress SQL cases run against rusty-postgres (not full pg_regress, not differential vs live PostgreSQL).",
        "subset_dir": str(subset_dir.relative_to(root)) if subset_dir.is_relative_to(root) else str(subset_dir),
        "binaries": {"postgres": str(postgres), "initdb": str(initdb)},
        "summary": summary,
        "tests": results,
    }

    # Human summary
    lines: list[str] = []
    lines.append("PG regress compatibility (subset)")
    lines.append("=" * 34)
    lines.append(f"subset:  {report['subset_dir']}")
    lines.append(f"total:   {summary['total']}")
    lines.append(f"passed:  {summary['passed']}")
    lines.append(f"failed:  {summary['failed']}")
    lines.append(f"skipped: {summary['skipped']}")
    if summary['captured']:
        lines.append(f"captured:{summary['captured']}")
    lines.append("")
    for r in results:
        label = r["status"].upper()
        lines.append(f"[{label}] {r['name']}" + (f" ({r.get('statements',0)} stmts)" if r.get("statements") is not None else ""))
        if r["status"] == "fail" and r.get("detail"):
            for dl in str(r["detail"]).splitlines()[:12]:
                lines.append(f"  {dl}")
    lines.append("")
    lines.append("Notes:")
    lines.append("- Selected subset only; not full PostgreSQL regress suite.")
    lines.append("- Expected outputs are checked-in for this harness format; pass means rusty-postgres matched those expected results.")
    lines.append("- Not a differential run against a live PostgreSQL 18 server.")
    text = "\n".join(lines) + "\n"

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(text, end="")

    if args.json_out:
        out = Path(args.json_out)
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(json.dumps(report, indent=2) + "\n")

    return 0 if (summary["failed"] == 0 and summary["skipped"] == 0) else 1


if __name__ == "__main__":
    raise SystemExit(main())
