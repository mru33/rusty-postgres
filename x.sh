#!/usr/bin/env bash
# Shared build environment for every checkout and worktree of this project.
#
# All lanes build into one cargo target directory so that dependencies are
# compiled once and the working set on disk stays bounded. Override the
# location with RUSTY_TARGET_DIR if a different shared directory is wanted.
#
# Usage: ./x.sh cargo test --workspace
set -euo pipefail

export CARGO_TARGET_DIR="${RUSTY_TARGET_DIR:-$HOME/rusty_postgres/verify-target}"
export CARGO_INCREMENTAL=0

mkdir -p "$CARGO_TARGET_DIR"

exec cargo "$@"
