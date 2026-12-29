#!/usr/bin/env bash
set -euo pipefail

: "${PGDATA:=/data}"
: "${PGUSER:=postgres}"
: "${PGDATABASE:=postgres}"
: "${PGPORT:=5432}"
: "${PGHOST:=0.0.0.0}"

if [ "$(id -u)" = "0" ]; then
  mkdir -p "$PGDATA"
  chown -R postgres:postgres "$PGDATA"
  if [ ! -s "$PGDATA/PG_VERSION" ]; then
    echo "Initializing rusty-postgres data directory in $PGDATA"
    runuser -u postgres -- initdb -D "$PGDATA" -U "$PGUSER" --auth=trust --no-locale
  fi
  exec runuser -u postgres -- postgres -D "$PGDATA" -p "$PGPORT" -h "$PGHOST" -c default_table_access_method=heap
fi

if [ ! -s "$PGDATA/PG_VERSION" ]; then
  echo "Initializing rusty-postgres data directory in $PGDATA"
  mkdir -p "$PGDATA"
  initdb -D "$PGDATA" -U "$PGUSER" --auth=trust --no-locale
fi

exec postgres -D "$PGDATA" -p "$PGPORT" -h "$PGHOST" -c default_table_access_method=heap
