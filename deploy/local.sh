#!/usr/bin/env bash
# Runs both servers on 127.0.0.1 with throwaway state, points each at the
# other through the `network` control command (no DNS, no TLS), then runs
# deploy/exchange.mjs in both directions. Used by CI; needs the rust binary
# built (rs/target/release/hail-testnet-rust) and ts/node_modules installed.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  rm -rf "$work"
}
trap cleanup EXIT

write_env() { # side name api control
  cat > "$work/$1.env" <<EOF
HAIL_SERVER_NAME=$2
HAIL_API_HOST=$2
HAIL_LISTEN=127.0.0.1:$3
HAIL_CONTROL_PORT=$4
HAIL_DATA_DIR=$work/$1
HAIL_EXAMPLE_USER=jeamxn
EOF
}
write_env ts ts.example.com 28460 28470
write_env rs rs.example.com 28461 28471

start() { # side command...
  local side=$1; shift
  (set -a; . "$work/$side.env"; set +a; exec "$@") > "$work/$side.log" 2>&1 &
  pids+=($!)
}
start ts node "$root/ts/server.ts"
start rs "$root/rs/target/release/hail-testnet-rust"

for side in ts rs; do
  for _ in $(seq 1 50); do
    [ -s "$work/$side/control.token" ] && grep -q '"serverName"' "$work/$side.log" && break
    sleep 0.2
  done
  grep -q '"serverName"' "$work/$side.log" || { cat "$work/$side.log"; exit 1; }
done

network() { # side control other_host other_api other_ip
  curl -sf -X POST "http://127.0.0.1:$2/control" \
    -H "authorization: Bearer $(cat "$work/$1/control.token")" \
    -d "{\"cmd\":\"network\",\"routes\":{\"$3\":$4},\"addresses\":{\"$3\":[\"$5\"]},\"srv\":{\"_hail._tcp.$3\":{\"records\":[],\"ttlS\":3600}}}" >/dev/null
}
# Public looking addresses: the SDKs refuse private ones by default.
network ts 28470 rs.example.com 28461 34.64.20.2
network rs 28471 ts.example.com 28460 34.64.20.1

node "$root/deploy/exchange.mjs" "$work/ts.env" "$work/rs.env"
node "$root/deploy/exchange.mjs" "$work/rs.env" "$work/ts.env"
echo "exchange passed both ways"
