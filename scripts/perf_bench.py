#!/usr/bin/env python3
"""Reproducible rusty-postgres micro-benchmark.

Measures startup, insert batch, point select, seq scan aggregate, and join
against a freshly initialized rusty-postgres server. Dependency-free (stdlib).

Usage:
  python3 scripts/perf_bench.py [--postgres BIN] [--initdb BIN] [--workdir DIR]

If binaries are not given, uses RUSTY_POSTGRES_BIN/RUSTY_INITDB_BIN or looks in
$CARGO_TARGET_DIR/debug then target/debug.
"""
from __future__ import annotations

import argparse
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


class Pg:
    """Tiny synchronous PG simple-query client (trust auth only)."""

    def __init__(self, host: str, port: int, user: str, db: str):
        self.sock = socket.create_connection((host, port), timeout=10)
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
            if typ == b"R":  # Authentication
                code = struct.unpack("!I", payload[:4])[0]
                if code == 0:
                    continue  # AuthenticationOk
                raise RuntimeError(f"unsupported auth code {code}")
            elif typ == b"S":  # ParameterStatus
                continue
            elif typ == b"K":  # BackendKeyData
                continue
            elif typ == b"Z":  # ReadyForQuery
                return
            elif typ == b"E":
                raise RuntimeError(self._parse_error(payload))
            else:
                # ignore
                continue

    def _parse_error(self, payload: bytes) -> str:
        fields = {}
        for part in payload.split(b"\x00"):
            if len(part) < 2:
                continue
            fields[chr(part[0])] = part[1:].decode(errors="replace")
        return fields.get("M", repr(payload))

    def query(self, sql: str) -> tuple[list[str], list[list[str]], str]:
        """Run a simple query, return (columns, rows, tag)."""
        self._send(b"Q", sql.encode() + b"\x00")
        columns: list[str] = []
        rows: list[list[str]] = []
        tag = ""
        while True:
            typ, payload = self._recv_msg()
            if typ == b"T":  # RowDescription
                nfields = struct.unpack("!H", payload[:2])[0]
                off = 2
                cols = []
                for _ in range(nfields):
                    end = payload.index(b"\x00", off)
                    cols.append(payload[off:end].decode(errors="replace"))
                    off = end + 1
                    # field tableoid(4) attnum(2) typeoid(4) typlen(2) typmod(4) fmt(2)
                    off += 18
                columns = cols
            elif typ == b"D":  # DataRow
                ncols = struct.unpack("!H", payload[:2])[0]
                off = 2
                row = []
                for _ in range(ncols):
                    size = struct.unpack("!i", payload[off : off + 4])[0]
                    off += 4
                    if size == -1:
                        row.append(None)  # type: ignore[arg-type]
                    else:
                        row.append(payload[off : off + size].decode(errors="replace"))
                        off += size
                rows.append(row)
            elif typ == b"C":  # CommandComplete
                tag = payload.rstrip(b"\x00").decode(errors="replace")
            elif typ == b"E":
                err = self._parse_error(payload)
                # consume until ReadyForQuery
                while True:
                    t2, _ = self._recv_msg()
                    if t2 == b"Z":
                        break
                raise RuntimeError(err)
            elif typ == b"Z":
                return columns, rows, tag
            elif typ in (b"I", b"N", b"S", b"K", b"1", b"2", b"n", b"c", b"s"):
                continue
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
            time.sleep(0.05)
    raise RuntimeError(f"server not ready after {timeout}s: {last_err}")


def time_query(conn: Pg, sql: str) -> tuple[float, str, int]:
    t0 = time.perf_counter()
    _cols, rows, tag = conn.query(sql)
    dt = time.perf_counter() - t0
    return dt, tag, len(rows)


def bench_once(conn: Pg, name: str, sql: str, iters: int = 1) -> dict:
    # warmup
    conn.query(sql)
    times = []
    rows = 0
    tag = ""
    for _ in range(iters):
        dt, tag, nrows = time_query(conn, sql)
        times.append(dt)
        rows = nrows
    total = sum(times)
    avg = total / len(times)
    best = min(times)
    return {
        "name": name,
        "iters": iters,
        "rows_last": rows,
        "tag": tag,
        "avg_ms": avg * 1000.0,
        "best_ms": best * 1000.0,
        "total_ms": total * 1000.0,
        "ops_per_sec": (iters / total) if total > 0 else 0.0,
    }


def fmt_ms(ms: float) -> str:
    if ms >= 1000:
        return f"{ms/1000:.2f}s"
    return f"{ms:.2f}ms"


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--postgres")
    ap.add_argument("--initdb")
    ap.add_argument("--workdir")
    ap.add_argument("--rows", type=int, default=5000)
    ap.add_argument("--point-selects", type=int, default=2000)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    postgres = find_bin("postgres", args.postgres)
    initdb = find_bin("initdb", args.initdb)

    workdir = Path(args.workdir) if args.workdir else Path(tempfile.mkdtemp(prefix="rusty-perf-"))
    workdir.mkdir(parents=True, exist_ok=True)
    data_dir = workdir / "data"
    sock_dir = workdir / "sock"
    sock_dir.mkdir(parents=True, exist_ok=True)
    log_path = workdir / "server.log"

    print(f"# rusty-postgres micro-benchmark")
    print(f"postgres: {postgres}")
    print(f"initdb:   {initdb}")
    print(f"workdir:  {workdir}")
    print()

    # initdb
    t0 = time.perf_counter()
    r = subprocess.run(
        [str(initdb), "-D", str(data_dir), "-U", "postgres", "--auth=trust", "--no-locale"],
        capture_output=True,
        text=True,
    )
    initdb_ms = (time.perf_counter() - t0) * 1000.0
    if r.returncode != 0:
        print(r.stdout)
        print(r.stderr)
        sys.exit("initdb failed")
    print(f"initdb: {fmt_ms(initdb_ms)}")

    # start server
    port = free_port()
    logf = open(log_path, "w")
    t0 = time.perf_counter()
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
            str(sock_dir),
            "-c",
            "default_table_access_method=heap",
        ],
        stdin=subprocess.PIPE,
        stdout=logf,
        stderr=subprocess.STDOUT,
    )
    try:
        ready_at = wait_ready("127.0.0.1", port, "postgres", "postgres", timeout=60)
        startup_ms = (ready_at - t0) * 1000.0
        print(f"server startup to ready: {fmt_ms(startup_ms)}")
        print()

        conn = Pg("127.0.0.1", port, "postgres", "postgres")

        # setup
        conn.query("DROP TABLE IF EXISTS bench_items")
        conn.query("DROP TABLE IF EXISTS bench_groups")
        conn.query(
            "CREATE TABLE bench_groups (id int primary key, name text)"
        )
        conn.query(
            "CREATE TABLE bench_items (id int primary key, grp int, v int, payload text)"
        )
        # seed groups
        values = ",".join(f"({i},'g{i}')" for i in range(1, 101))
        conn.query(f"INSERT INTO bench_groups VALUES {values}")

        results = []

        # insert batch
        rows_n = args.rows
        # build a single multi-row INSERT
        value_sql = ",".join(
            f"({i},{(i % 100) + 1},{i * 7 % 1000},'payload-{i}')"
            for i in range(1, rows_n + 1)
        )
        insert_sql = f"INSERT INTO bench_items VALUES {value_sql}"
        t0 = time.perf_counter()
        _cols, _rows, tag = conn.query(insert_sql)
        insert_ms = (time.perf_counter() - t0) * 1000.0
        results.append({
            "name": f"insert batch ({rows_n} rows, single INSERT)",
            "avg_ms": insert_ms,
            "best_ms": insert_ms,
            "iters": 1,
            "rows_last": 0,
            "tag": tag,
            "ops_per_sec": rows_n / (insert_ms / 1000.0) if insert_ms > 0 else 0,
        })

        # point selects
        nsel = args.point_selects
        # use one prepared-style literal per call; measure N round trips
        # warmup
        conn.query("SELECT id, v, payload FROM bench_items WHERE id = 1")
        t0 = time.perf_counter()
        for i in range(1, nsel + 1):
            pk = ((i - 1) % rows_n) + 1
            _cols, rows, _tag = conn.query(
                f"SELECT id, v, payload FROM bench_items WHERE id = {pk}"
            )
            if len(rows) != 1:
                raise RuntimeError(f"point select id={pk} returned {len(rows)} rows")
        point_ms = (time.perf_counter() - t0) * 1000.0
        results.append({
            "name": f"point selects ({nsel} queries by PK)",
            "avg_ms": point_ms / nsel,
            "best_ms": 0.0,
            "iters": nsel,
            "rows_last": 1,
            "tag": "SELECT 1",
            "ops_per_sec": nsel / (point_ms / 1000.0) if point_ms > 0 else 0,
            "total_ms": point_ms,
        })

        # seq scan aggregate
        agg = bench_once(
            conn,
            f"seq scan aggregate (count/sum over {rows_n} rows)",
            "SELECT count(*), sum(v) FROM bench_items",
            iters=5,
        )
        results.append(agg)

        # join
        join = bench_once(
            conn,
            f"join (items x groups, {rows_n} rows)",
            "SELECT count(*), sum(i.v) FROM bench_items i JOIN bench_groups g ON g.id = i.grp",
            iters=5,
        )
        results.append(join)

        # print report
        print("## Results")
        print()
        print("| workload | iters | avg latency | total | throughput | notes |")
        print("|---|---:|---:|---:|---:|---|")
        for r in results:
            iters = r["iters"]
            avg = fmt_ms(r["avg_ms"])
            total = fmt_ms(r.get("total_ms", r["avg_ms"] * iters))
            ops = r["ops_per_sec"]
            if "insert batch" in r["name"]:
                thr = f"{ops:,.0f} rows/s"
            elif "point selects" in r["name"]:
                thr = f"{ops:,.0f} q/s"
            else:
                thr = f"{ops:,.1f} q/s"
            notes = r.get("tag", "")
            print(f"| {r['name']} | {iters} | {avg} | {total} | {thr} | {notes} |")

        # also machine-readable
        print()
        print("## Machine-readable")
        print(f"rows={rows_n} point_selects={nsel}")
        print(f"initdb_ms={initdb_ms:.2f}")
        print(f"startup_to_ready_ms={startup_ms:.2f}")
        for r in results:
            key = r["name"].split("(")[0].strip().lower().replace(" ", "_")
            print(f"{key}_avg_ms={r['avg_ms']:.2f}")
            print(f"{key}_ops_per_sec={r['ops_per_sec']:.2f}")
            if "total_ms" in r:
                print(f"{key}_total_ms={r['total_ms']:.2f}")

        conn.close()
    finally:
        # stop server
        try:
            proc.send_signal(signal.SIGTERM)
        except Exception:
            pass
        try:
            proc.wait(timeout=10)
        except Exception:
            proc.kill()
            proc.wait(timeout=5)
        logf.close()
        if not args.keep:
            # keep workdir only on failure? we clean up
            shutil.rmtree(workdir, ignore_errors=True)
        else:
            print(f"kept workdir: {workdir}")


if __name__ == "__main__":
    main()
