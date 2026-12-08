#!/usr/bin/env bash
# Installs or updates the two test homeservers as systemd user units.
#   deploy/install.sh
# Needs the rust binary (cd rs && cargo build --release) and one env file per
# server in ~/.config/hail-testnet/{ts,rs}.env (see deploy/*.env.example).
set -euo pipefail
here=$(cd "$(dirname "$0")/.." && pwd)
lib=$HOME/.local/lib/hail-testnet
conf=$HOME/.config/hail-testnet
units=$HOME/.config/systemd/user

for side in ts rs; do
  if [ ! -f "$conf/$side.env" ]; then
    echo "missing $conf/$side.env; copy deploy/$side.env.example and edit it" >&2
    exit 1
  fi
  chmod 600 "$conf/$side.env"
done

mkdir -p "$lib/ts" "$lib/rs" "$lib/page" "$units"
rsync -a --delete --exclude node_modules "$here/ts/" "$lib/ts/"
rsync -a --delete "$here/page/" "$lib/page/"
(cd "$lib/ts" && npm ci --omit=dev --no-audit --no-fund >/dev/null)
install -m 0755 "$here/rs/target/release/hail-testnet-rust" "$lib/rs/hail-testnet-rust.new"
mv "$lib/rs/hail-testnet-rust.new" "$lib/rs/hail-testnet-rust"

install -m 0644 "$here/deploy/hail-testnet-ts.service" "$units/"
install -m 0644 "$here/deploy/hail-testnet-rs.service" "$units/"
systemctl --user daemon-reload
systemctl --user enable hail-testnet-ts.service hail-testnet-rs.service >/dev/null
systemctl --user restart hail-testnet-ts.service hail-testnet-rs.service
sleep 2
systemctl --user --no-pager --lines=0 status hail-testnet-ts.service hail-testnet-rs.service
