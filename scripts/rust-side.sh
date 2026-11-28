#!/usr/bin/env bash
# Explicit opt-in helper. No command touches the production container/proxy.
set -euo pipefail
root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
compose=(docker compose --project-directory "$root" -p expenses-rust-side -f "$root/compose.rust.yml")
image="${EXPENSES_RUST_IMAGE:-expenses-api-rust:side}"

case "${1:-}" in
  build)
    "${compose[@]}" build rust-side
    ;;
  start)
    "${compose[@]}" up -d --no-build --wait
    ;;
  status)
    "${compose[@]}" ps
    "${compose[@]}" exec -T rust-side /usr/local/bin/expenses-api healthcheck </dev/null
    curl --fail --silent --show-error --max-time 5 --output /dev/null http://127.0.0.1:4001/healthz
    ;;
  stop)
    "${compose[@]}" stop
    ;;
  snapshot)
    # The source may be live/WAL-backed: create a completed online backup first.
    [[ $# == 2 && -f "$2" ]] || { echo 'snapshot requires one existing SQLite source file' >&2; exit 2; }
    [[ -z "$("${compose[@]}" ps --status running -q)" ]] || { echo 'Stop the side container before seeding' >&2; exit 2; }
    source_dir="$(cd -- "$(dirname -- "$2")" && pwd)"
    source_name="$(basename -- "$2")"
    temp="$(mktemp -d "${TMPDIR:-/tmp}/expenses-side-snapshot.XXXXXX")"
    trap 'rm -f -- "$temp"/expenses-*.db; rmdir -- "$temp"' EXIT
    docker run --rm --network none --read-only \
      --user "$(id -u):$(id -g)" \
      --mount "type=bind,src=$source_dir,dst=/source,readonly" \
      --mount "type=bind,src=$temp,dst=/backup" \
      -e "DB_PATH=/source/$source_name" -e BACKUP_DIR=/backup -e BACKUP_RETENTION=1 \
      "$image" backup-db
    shopt -s nullglob
    backups=("$temp"/expenses-*.db)
    [[ ${#backups[@]} == 1 ]] || { echo 'Expected exactly one completed online backup' >&2; exit 2; }
    chmod 0644 -- "${backups[0]}"
    "${compose[@]}" create --no-build rust-side
    docker run --rm --network none --read-only \
      --mount "type=bind,src=${backups[0]},dst=/snapshot.db,readonly" \
      --mount type=volume,src=expenses-rust-side-data,dst=/data \
      --entrypoint /bin/sh "$image" -ec \
      'test ! -e /data/expenses.db || { echo "Side DB exists; refusing overwrite" >&2; exit 2; }; cp /snapshot.db /data/expenses.db'
    echo 'Completed online snapshot copied to the separate side volume. Production unchanged.'
    ;;
  *)
    echo 'Usage: bash scripts/rust-side.sh build|start|status|stop|snapshot SOURCE_DB' >&2
    exit 2
    ;;
esac
