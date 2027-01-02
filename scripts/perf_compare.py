#!/usr/bin/env python3
"""Compare rusty-postgres against a stock PostgreSQL (docker) baseline.

Runs the same representative workload against both engines and reports
side-by-side timings. Dependency-free (stdlib only).

Usage examples:
  # Rusty-only (no docker needed)
  python3 scripts/perf_compare.py --mode rusty

  # Start docker postgres baseline and compare both
  python3 scripts/perf_compare.py --mode both

  # Compare against an already-running PostgreSQL
  python3 scripts/perf_compare.py --mode both --pg-host 127.0.0.1 --pg-port 55432 --no-docker-start

  # JSON output
  python3 scripts/perf_compare.py --mode rusty --json
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_COMPOSE = ROOT / "no_rust" / "docker-compose.yml"


def find_bin(name: str, explicit: str | None) -> Path:
    if explicit:
        p = Path(explicit)
        if not p.is_file():
            sys.exit(f"{name} not found: {p}")
        return p
    env = os.environ.get(f"RUSTY_{name.upper()}_BIN")
    if env and Path(env).is_file():
        return Path(env)
    candidates = []
    ctd = os.environ.get("CARGO_TARGET_DIR")
    if ctd:
        candidates.append(Path(ctd) / "debug" / name)
    candidates.append(ROOT / "target" / "debug" / name)
    candidates.append(Path.home() / "rusty_postgres" / "verify-target" / "debug" / name)
    for c in candidates:
        if c.is_file():
            return c
    sys.exit(f"could not find {name}; build it first or pass --{name}")


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Pg:
    """Tiny synchronous PG simple-query client (trust/passwordless auth only)."""

    def __init__(self, host: str, port: int, user: str, db: str):
        self.sock = socket.create_connection((host, port), timeout=10)
        self.sock.settimeout(60)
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
                raise RuntimeError(f"unsupported auth code {code} (configure trust auth)")
            elif typ in (b"S", b"K"):
                continue
            elif typ == b"Z":
                return
            elif typ == b"E":
                raise RuntimeError(self._parse_error(payload))
            else:
                continue

    def _parse_error(self, payload: bytes) -> str:
        fields = {}
        for part in payload.split(b"\x00"):
            if len(part) < 2:
                continue
            fields[chr(part[0])] = part[1:].decode(errors="replace")
        return fields.get("M", repr(payload))

    def query(self, sql: str) -> tuple[list[str], list[list[str | None]], str]:
        self._send(b"Q", sql.encode() + b"\x00")
        columns: list[str] = []
        rows: list[list[str | None]] = []
        tag = ""
        while True:
            typ, payload = self._recv_msg()
            if typ == b"T":
                nfields = struct.unpack("!H", payload[:2])[0]
                off = 2
                cols = []
                for _ in range(nfields):
                    end = payload.index(b"\x00", off)
                    cols.append(payload[off:end].decode(errors="replace"))
                    off = end + 1
                    off += 18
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
                raise RuntimeError(err)
            elif typ == b"Z":
                return columns, rows, tag
            else:
                continue

    def close(self) -> None:
        try:
            self._send(b"X", b"")
        except Exception:
            pass
        try:
            self.sock.close()
        except Exception:
            pass


def wait_ready(host: str, port: int, user: str, db: str, timeout: float) -> float:
    deadline = time.perf_counter() + timeout
    last_err = None
    while time.perf_counter() < deadline:
        try:
            c = Pg(host, port, user, db)
            c.query("SELECT 1")
            c.close()
            return time.perf_counter()
        except Exception as e:
            last_err = e
            time.sleep(0.1)
    raise RuntimeError(f"server not ready after {timeout}s: {last_err}")


def fmt_ms(ms: float) -> str:
    if ms >= 1000:
        return f"{ms/1000:.2f}s"
    return f"{ms:.2f}ms"


def check_result(sql: str, rows: list[list[str | None]], tag: str,
                 expected_rows: list[list[str | None]], expected_tag: str) -> None:
    if rows != expected_rows or tag != expected_tag:
        raise RuntimeError(
            f"unexpected result for {sql!r}: rows={rows!r}, tag={tag!r}; "
            f"expected rows={expected_rows!r}, tag={expected_tag!r}"
        )


def bench_query(conn: Pg, name: str, sql: str, expected_rows: list[list[str | None]],
                expected_tag: str, iters: int = 1, warmup: bool = True) -> dict:
    if warmup:
        _cols, rows_out, tag = conn.query(sql)
        check_result(sql, rows_out, tag, expected_rows, expected_tag)
    times = []
    rows = 0
    tag = ""
    for _ in range(iters):
        t0 = time.perf_counter()
        _cols, rows_out, tag = conn.query(sql)
        times.append(time.perf_counter() - t0)
        check_result(sql, rows_out, tag, expected_rows, expected_tag)
        rows = len(rows_out)
    total = sum(times)
    avg = total / len(times)
    return {
        "name": name,
        "iters": iters,
        "rows_last": rows,
        "tag": tag,
        "avg_ms": avg * 1000.0,
        "best_ms": min(times) * 1000.0,
        "total_ms": total * 1000.0,
        "ops_per_sec": (iters / total) if total > 0 else 0.0,
    }


def run_workload(conn: Pg, rows_n: int, point_selects: int, payload_padding: int = 0) -> list[dict]:
    results: list[dict] = []

    conn.query("DROP TABLE IF EXISTS bench_items")
    conn.query("DROP TABLE IF EXISTS bench_groups")
    conn.query("CREATE TABLE bench_groups (id int primary key, name text)")
    conn.query("CREATE TABLE bench_items (id int primary key, grp int, v int, payload text)")
    values = ",".join(f"({i},'g{i}')" for i in range(1, 101))
    conn.query(f"INSERT INTO bench_groups VALUES {values}")

    # insert batch
    padding = "x" * payload_padding
    value_sql = ",".join(
        f"({i},{(i % 100) + 1},{i * 7 % 1000},'payload-{i}{padding}')"
        for i in range(1, rows_n + 1)
    )
    insert_sql = f"INSERT INTO bench_items VALUES {value_sql}"
    t0 = time.perf_counter()
    _cols, _rows, tag = conn.query(insert_sql)
    insert_ms = (time.perf_counter() - t0) * 1000.0
    check_result("insert batch", _rows, tag, [], f"INSERT 0 {rows_n}")
    results.append({
        "name": f"insert batch ({rows_n} rows)",
        "iters": 1,
        "rows_last": 0,
        "tag": tag,
        "avg_ms": insert_ms,
        "best_ms": insert_ms,
        "total_ms": insert_ms,
        "ops_per_sec": rows_n / (insert_ms / 1000.0) if insert_ms > 0 else 0.0,
    })

    # point selects
    conn.query("SELECT id, v, payload FROM bench_items WHERE id = 1")
    point_ms = 0.0
    for i in range(1, point_selects + 1):
        pk = ((i - 1) % rows_n) + 1
        t0 = time.perf_counter()
        _cols, rows, _tag = conn.query(f"SELECT id, v, payload FROM bench_items WHERE id = {pk}")
        point_ms += (time.perf_counter() - t0) * 1000.0
        check_result(f"point select id={pk}", rows, _tag,
                     [[str(pk), str(pk * 7 % 1000), f"payload-{pk}{padding}"]], "SELECT 1")
    results.append({
        "name": f"point selects ({point_selects} by PK)",
        "iters": point_selects,
        "rows_last": 1,
        "tag": "SELECT 1",
        "avg_ms": point_ms / point_selects,
        "best_ms": 0.0,
        "total_ms": point_ms,
        "ops_per_sec": point_selects / (point_ms / 1000.0) if point_ms > 0 else 0.0,
    })

    # seq scan aggregate
    results.append(bench_query(
        conn,
        f"seq scan aggregate ({rows_n} rows)",
        "SELECT count(*), sum(v) FROM bench_items",
        [[str(rows_n), str(sum(i * 7 % 1000 for i in range(1, rows_n + 1)))]],
        "SELECT 1",
        iters=5,
    ))

    # join aggregate
    results.append(bench_query(
        conn,
        f"join aggregate ({rows_n} rows)",
        "SELECT count(*), sum(i.v) FROM bench_items i JOIN bench_groups g ON g.id = i.grp",
        [[str(rows_n), str(sum(i * 7 % 1000 for i in range(1, rows_n + 1)))]],
        "SELECT 1",
        iters=5,
    ))

    # simple update
    results.append(bench_query(
        conn,
        "update (indexed/filter by PK range)",
        f"UPDATE bench_items SET v = v + 1 WHERE id <= {max(1, rows_n // 10)}",
        [],
        f"UPDATE {max(1, rows_n // 10)}",
        iters=5,
        warmup=False,
    ))
    update_n = max(1, rows_n // 10)
    sql = f"SELECT sum(v) FROM bench_items WHERE id <= {update_n}"
    _cols, rows, tag = conn.query(sql)
    check_result(sql, rows, tag,
                 [[str(sum(i * 7 % 1000 for i in range(1, update_n + 1)) + 5 * update_n)]],
                 "SELECT 1")

    # simple delete + count (delete a small slice each time is messy with warmup; do deterministic ops)
    # Use a dedicated table for delete benchmark.
    conn.query("DROP TABLE IF EXISTS bench_delete")
    conn.query("CREATE TABLE bench_delete (id int primary key, v int)")
    del_n = min(rows_n, 1000)
    values = ",".join(f"({i},{i})" for i in range(1, del_n + 1))
    conn.query(f"INSERT INTO bench_delete VALUES {values}")
    t0 = time.perf_counter()
    _cols, _rows, tag = conn.query(f"DELETE FROM bench_delete WHERE id <= {del_n}")
    del_ms = (time.perf_counter() - t0) * 1000.0
    check_result("delete", _rows, tag, [], f"DELETE {del_n}")
    sql = "SELECT count(*) FROM bench_delete"
    _cols, rows, tag = conn.query(sql)
    check_result(sql, rows, tag, [["0"]], "SELECT 1")
    results.append({
        "name": f"delete ({del_n} rows)",
        "iters": 1,
        "rows_last": 0,
        "tag": tag,
        "avg_ms": del_ms,
        "best_ms": del_ms,
        "total_ms": del_ms,
        "ops_per_sec": del_n / (del_ms / 1000.0) if del_ms > 0 else 0.0,
    })

    return results


def docker_available() -> bool:
    return shutil.which("docker") is not None


def docker_compose_cmd(compose_file: Path) -> list[str]:
    # Prefer `docker compose` (v2) then `docker-compose`.
    if shutil.which("docker"):
        return ["docker", "compose", "-f", str(compose_file)]
    if shutil.which("docker-compose"):
        return ["docker-compose", "-f", str(compose_file)]
    return ["docker", "compose", "-f", str(compose_file)]


def start_docker_postgres(compose_file: Path, host: str, port: int, user: str, db: str, timeout: float) -> dict:
    if not compose_file.is_file():
        raise RuntimeError(f"compose file not found: {compose_file}")
    cmd = docker_compose_cmd(compose_file)
    t0 = time.perf_counter()
    up = subprocess.run(cmd + ["up", "-d"], capture_output=True, text=True)
    if up.returncode != 0:
        raise RuntimeError(f"docker compose up failed:\n{up.stdout}\n{up.stderr}")
    wait_ready(host, port, user, db, timeout=timeout)
    ready_ms = (time.perf_counter() - t0) * 1000.0
    return {"startup_to_ready_ms": ready_ms, "compose_file": str(compose_file)}


def stop_docker_postgres(compose_file: Path, remove_volumes: bool = False) -> None:
    cmd = docker_compose_cmd(compose_file)
    args = cmd + ["down"]
    if remove_volumes:
        args.append("-v")
    subprocess.run(args, capture_output=True, text=True)


def start_rusty_native(postgres_bin: Path, initdb_bin: Path, workdir: Path) -> dict:
    data_dir = workdir / "data"
    sock_dir = workdir / "sock"
    sock_dir.mkdir(parents=True, exist_ok=True)
    log_path = workdir / "server.log"
    port = free_port()

    t0 = time.perf_counter()
    r = subprocess.run(
        [str(initdb_bin), "-D", str(data_dir), "-U", "postgres", "--auth=trust", "--no-locale"],
        capture_output=True,
        text=True,
    )
    initdb_ms = (time.perf_counter() - t0) * 1000.0
    if r.returncode != 0:
        raise RuntimeError(f"initdb failed:\n{r.stdout}\n{r.stderr}")

    logf = open(log_path, "w")
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        [
            str(postgres_bin), "-D", str(data_dir), "-p", str(port), "-h", "127.0.0.1",
            "-k", str(sock_dir), "-c", "default_table_access_method=heap",
        ],
        stdin=subprocess.PIPE,
        stdout=logf,
        stderr=subprocess.STDOUT,
    )
    wait_ready("127.0.0.1", port, "postgres", "postgres", timeout=60)
    startup_ms = (time.perf_counter() - t0) * 1000.0
    return {
        "proc": proc,
        "logf": logf,
        "log_path": str(log_path),
        "host": "127.0.0.1",
        "port": port,
        "user": "postgres",
        "db": "postgres",
        "initdb_ms": initdb_ms,
        "startup_to_ready_ms": startup_ms,
    }


def stop_rusty_native(info: dict) -> None:
    proc = info.get("proc")
    logf = info.get("logf")
    if proc is not None:
        try:
            proc.send_signal(signal.SIGTERM)
        except Exception:
            pass
        try:
            proc.wait(timeout=10)
        except Exception:
            try:
                proc.kill()
                proc.wait(timeout=5)
            except Exception:
                pass
    if logf is not None:
        try:
            logf.close()
        except Exception:
            pass


def fmt_num(v: float, kind: str) -> str:
    if kind == "ms":
        return fmt_ms(v)
    if kind == "qps":
        return f"{v:,.1f} q/s"
    if kind == "rps":
        return f"{v:,.0f} rows/s"
    return str(v)


def print_table(rusty: dict | None, pg: dict | None) -> None:
    rows = []
    names = []
    seen = set()
    for src in (rusty, pg):
        if not src:
            continue
        for r in src.get("results", []):
            if r["name"] not in seen:
                seen.add(r["name"])
                names.append(r["name"])
    by_name = {
        "rusty-postgres": {r["name"]: r for r in (rusty or {}).get("results", [])},
        "postgres": {r["name"]: r for r in (pg or {}).get("results", [])},
    }

    def metric(r: dict) -> str:
        if not r:
            return "-"
        if "insert batch" in r["name"] or r["name"].startswith("delete"):
            return f"{fmt_ms(r['avg_ms'])} ({r['ops_per_sec']:,.0f} rows/s)"
        if "point selects" in r["name"]:
            return f"avg {fmt_ms(r['avg_ms'])} ({r['ops_per_sec']:,.0f} q/s)"
        return f"avg {fmt_ms(r['avg_ms'])} ({r['ops_per_sec']:,.1f} q/s)"

    print("| workload | rusty-postgres | postgres (docker/baseline) | ratio (rusty/pg) |")
    print("|---|---:|---:|---:|")
    for name in names:
        rr = by_name["rusty-postgres"].get(name)
        pr = by_name["postgres"].get(name)
        ratio = "-"
        if rr and pr and pr.get("avg_ms"):
            ratio = f"{rr['avg_ms'] / pr['avg_ms']:.2f}x"
        print(f"| {name} | {metric(rr)} | {metric(pr)} | {ratio} |")


def summarize_env(info: dict, label: str) -> None:
    print(f"## {label}")
    for k in ["postgres_bin", "initdb_bin", "compose_file", "host", "port", "user", "db", "initdb_ms", "startup_to_ready_ms", "log_path"]:
        if k in info and info[k] is not None:
            v = info[k]
            if k.endswith("_ms"):
                print(f"- {k}: {fmt_ms(float(v))} ({float(v):.2f} ms)")
            else:
                print(f"- {k}: {v}")
    print()


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--mode", choices=["both", "rusty", "postgres"], default="both")
    ap.add_argument("--rows", type=int, default=1000)
    ap.add_argument("--point-selects", type=int, default=200)
    ap.add_argument("--payload-padding", type=int, default=0,
                    help="number of extra ASCII bytes per payload (default: 0)")
    ap.add_argument("--json", action="store_true")
    ap.add_argument("--keep", action="store_true")
    ap.add_argument("--workdir", help="parent directory for the temporary benchmark directory")
    # rusty native
    ap.add_argument("--postgres", help="path to rusty postgres binary")
    ap.add_argument("--initdb", help="path to rusty initdb binary")
    # postgres baseline
    ap.add_argument("--docker-compose", default=str(DEFAULT_COMPOSE))
    ap.add_argument("--pg-host", default="127.0.0.1")
    ap.add_argument("--pg-port", type=int, default=55432)
    ap.add_argument("--pg-user", default="postgres")
    ap.add_argument("--pg-db", default="postgres")
    ap.add_argument("--no-docker-start", action="store_true", help="assume postgres baseline is already running")
    ap.add_argument("--docker-down", action="store_true", help="stop docker compose after run (keeps volumes unless --docker-down-volumes)")
    ap.add_argument("--docker-down-volumes", action="store_true", help="also remove docker volumes on --docker-down")
    ap.add_argument("--docker-timeout", type=float, default=120.0)
    args = ap.parse_args()
    if args.rows < 1 or args.point_selects < 1:
        ap.error("--rows and --point-selects must be positive")
    if args.payload_padding < 0:
        ap.error("--payload-padding must be nonnegative")

    mode = args.mode
    docker_ok = docker_available()
    compose_file = Path(args.docker_compose)

    if mode == "both" and (not docker_ok or (not args.no_docker_start and not compose_file.is_file())):
        reason = "docker not found" if not docker_ok else f"compose file missing: {compose_file}"
        print(f"# perf_compare: falling back to rusty-only ({reason})", file=sys.stderr)
        mode = "rusty"

    if args.workdir:
        Path(args.workdir).mkdir(parents=True, exist_ok=True)
    workdir = Path(tempfile.mkdtemp(prefix="rusty-perf-cmp-", dir=args.workdir))

    report: dict = {
        "mode_requested": args.mode,
        "mode_actual": mode,
        "rows": args.rows,
        "point_selects": args.point_selects,
        "payload_padding": args.payload_padding,
        "rusty": None,
        "postgres": None,
    }

    rusty_info = None
    pg_info = None
    started_docker = False
    try:
        if mode in ("both", "rusty"):
            postgres_bin = find_bin("postgres", args.postgres)
            initdb_bin = find_bin("initdb", args.initdb)
            rusty_info = start_rusty_native(postgres_bin, initdb_bin, workdir / "rusty")
            rusty_info["postgres_bin"] = str(postgres_bin)
            rusty_info["initdb_bin"] = str(initdb_bin)
            conn = Pg(rusty_info["host"], rusty_info["port"], rusty_info["user"], rusty_info["db"])
            try:
                results = run_workload(conn, args.rows, args.point_selects, args.payload_padding)
            finally:
                conn.close()
            report["rusty"] = {
                k: v for k, v in rusty_info.items() if k not in ("proc", "logf")
            }
            report["rusty"]["results"] = results

        if mode in ("both", "postgres"):
            if not docker_ok and not args.no_docker_start:
                raise RuntimeError("docker is required for postgres baseline (or use --no-docker-start with a running postgres)")
            pg_info = {
                "host": args.pg_host,
                "port": args.pg_port,
                "user": args.pg_user,
                "db": args.pg_db,
                "compose_file": str(compose_file),
            }
            if not args.no_docker_start:
                up = start_docker_postgres(compose_file, args.pg_host, args.pg_port, args.pg_user, args.pg_db, timeout=args.docker_timeout)
                pg_info.update(up)
                started_docker = True
            else:
                # just wait for readiness; do not report as startup time
                wait_ready(args.pg_host, args.pg_port, args.pg_user, args.pg_db, timeout=args.docker_timeout)
                pg_info["startup_to_ready_ms"] = None
                pg_info["note"] = "baseline was already running (--no-docker-start)"
            conn = Pg(args.pg_host, args.pg_port, args.pg_user, args.pg_db)
            try:
                results = run_workload(conn, args.rows, args.point_selects, args.payload_padding)
            finally:
                conn.close()
            report["postgres"] = pg_info
            report["postgres"]["results"] = results

    finally:
        if rusty_info is not None:
            stop_rusty_native(rusty_info)
        if started_docker and args.docker_down:
            stop_docker_postgres(compose_file, remove_volumes=args.docker_down_volumes)
        if not args.keep:
            shutil.rmtree(workdir, ignore_errors=True)
        else:
            report["workdir"] = str(workdir)

    if args.json:
        print(json.dumps(report, indent=2))
        return

    print("# rusty-postgres vs PostgreSQL baseline")
    print()
    print(f"- mode: {report['mode_actual']} (requested: {report['mode_requested']})")
    print(f"- rows: {args.rows}")
    print(f"- point_selects: {args.point_selects}")
    print(f"- payload_padding: {args.payload_padding} bytes")
    if "workdir" in report:
        print(f"- workdir: {report['workdir']}")
    print()
    if report.get("rusty"):
        summarize_env(report["rusty"], "rusty-postgres")
    if report.get("postgres"):
        summarize_env(report["postgres"], "postgres (baseline)")
    print("## Results")
    print()
    print_table(report.get("rusty"), report.get("postgres"))
    print()
    print("Notes:")
    print("- Same SQL/workload is run against each engine with a minimal stdlib PG client.")
    print("- rusty-postgres numbers are from a fresh initdb+server process; docker baseline uses the configured postgres container.")
    print("- For comparable numbers, run both in release mode / same host / warmed state and record CPU+disk details.")


if __name__ == "__main__":
    main()
