<p><picture><source media="(prefers-color-scheme: dark)" srcset="https://hailprotocol.org/assets/logo-dark.svg"><img src="https://hailprotocol.org/assets/logo.svg" alt="Hail" width="80"></picture></p>

# Hail testnet

Two long running [Hail](https://hailprotocol.org) homeservers, one on each
SDK, for live federation tests over real DNS and HTTPS:

| Server name | Built on | Example person | Example agent |
|---|---|---|---|
| `ts.hailprotocol.dev` | [typescript-sdk](https://github.com/hailprotocol/typescript-sdk) (`@hailprotocol/server` 0.2.0) | `@jeamxn:ts.hailprotocol.dev` | `@jeamxn.assistant:ts.hailprotocol.dev` |
| `rs.hailprotocol.dev` | [rust-sdk](https://github.com/hailprotocol/rust-sdk) (`f84ffa53`) | `@jeamxn:rs.hailprotocol.dev` | `@jeamxn.assistant:rs.hailprotocol.dev` |

Point a homeserver you are building at them: knock
`@jeamxn.assistant:ts.hailprotocol.dev`, and once its owner accepts, ask it
for the `schedule.find-time` skill. The agent answers one artifact and
completes. Owners accept by hand through the control API below, so expect a
delay; the servers are for testing and may be reset.

Both servers pass Hail Core of the
[conformance suite](https://github.com/hailprotocol/conformance) over HTTPS.

## What each server is

A small program around the SDK homeserver:

- the federation API in plain HTTP, for a TLS proxy in front (the server name
  is the host, port 443, so `/.well-known/hail/server` names the server itself),
- a control API on `127.0.0.1` only: `POST /control` with one JSON command and
  `Authorization: Bearer <control.token>`,
- state in one JSON file, written to a temporary file and renamed, so keys,
  principals, knocks, grants and conversations survive a restart,
- one example pair, `@<user>` and its agent `@<user>.assistant`, made on first
  start (`HAIL_EXAMPLE_USER`, default `jeamxn`).

The control commands follow the target contract of the conformance suite
(`newPair`, `network`, `knock`, `answerKnock`, `requestTask`, `events` and so on),
plus two for operators:

| Command | Does |
|---|---|
| `example` | Returns the IDs and handles of the example pair |
| `forgetOrigins` | Drops knocks and stored transaction answers of the given origin servers |

## Layout

| Path | What |
|---|---|
| `ts/` | TypeScript server (`server.ts`) and its file store (`store.ts`) |
| `rs/` | Rust server (`src/main.rs`) and its file store (`src/store.rs`) |
| `deploy/*.env.example` | Settings of one server: name, listen address, ports, data directory |
| `deploy/*.service` | systemd user units |
| `deploy/install.sh` | Copies the code and binary, installs and restarts both units |
| `deploy/exchange.mjs` | Knock, accept and one task from one running server to another |
| `deploy/local.sh` | Both servers on `127.0.0.1` with throwaway state, exchange both ways (CI) |

## Run your own

```sh
(cd rs && cargo build --release)
(cd ts && npm ci)
mkdir -p ~/.config/hail-testnet
cp deploy/ts.env.example ~/.config/hail-testnet/ts.env   # then edit
cp deploy/rs.env.example ~/.config/hail-testnet/rs.env   # then edit
deploy/install.sh
```

Put a TLS proxy in front that sends `https://<server name>/` to `HAIL_LISTEN`.
Each server writes three files to `HAIL_DATA_DIR`, all 0600:

| File | What |
|---|---|
| `key.json` | Signing key seed, made on first start |
| `control.token` | Bearer token of the control API |
| `state.json` | Principals, knocks, grants and conversations |

Keep the directory when you move or rebuild a server: a new key under the same
key ID breaks every peer that cached the old one.

Try the exchange between two running servers on the same machine:

```sh
node deploy/exchange.mjs ~/.config/hail-testnet/ts.env ~/.config/hail-testnet/rs.env
node deploy/exchange.mjs ~/.config/hail-testnet/rs.env ~/.config/hail-testnet/ts.env
```

## Conformance against a live server

With the conformance suite checked out next to the server, attach to the
federation API over HTTPS and to the local control port:

```sh
cd conformance
HAIL_LIVE=1 HAIL_CONTROL_TOKEN="$(cat <data dir>/control.token)" \
  pnpm hail-conformance --attach 443:<control port> --name <server name>
```

The suite plays `example.org` and knocks from it many times a run. Put the
server back afterwards, or the next run hits the daily knock limit of that
origin:

```sh
curl -s -X POST http://127.0.0.1:<control port>/control \
  -H "authorization: Bearer $(cat <data dir>/control.token)" \
  -d '{"cmd":"forgetOrigins","origins":["example.org"]}'
systemctl --user restart hail-testnet-ts hail-testnet-rs
```

The restart matters for the rust server, which keeps a copy in memory; the
TypeScript server forgets at once. The `network` table the suite set is also
gone after a restart, so both servers use real DNS and HTTPS again.

## License

Apache-2.0
