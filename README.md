# hl-node-monitor

Auto-unjail for a Hyperliquid validator, in Rust.

Every few seconds it reads `validatorSummaries` from the info API. If the
validator is jailed and `unjailableAfter` has passed, it signs
`{"type":"CSignerAction","unjailSelf":null}` with the signer key and submits it to
`/exchange`, retrying at most once a minute.

Signing happens in-process (same scheme as `hl-outcome-voter-publisher`, verified
against the official Python SDK in `src/signing.rs` tests), so unlike the old
`hl-node --key … send-signed-action` call the key never appears on a command line.
The key is read from the node's own `node_config.json`, so the box keeps a single
copy of it. At startup it checks the key against the validator's on-chain signer
and warns if they differ.

Logs go to stdout (journald), on status changes plus an hourly heartbeat:
`journalctl -u hl-node-monitor -f`.

## Configuration

Lives in `~/hl-scripts/hl-node-monitor` (source, `bin/hl-node-monitor`, `.env`).
`.env` is loaded by systemd (`EnvironmentFile`). No secrets:

| Env | Default | Purpose |
| --- | --- | --- |
| `CHAIN` | required | `Mainnet` or `Testnet`; selects the API and signing domain |
| `VALIDATOR` | required | validator address (`0x…`) |
| `NODE_CONFIG_PATH` | `/home/ubuntu/hl/hyperliquid_data/node_config.json` | signer key, top-level `key` field |
| `POLL_INTERVAL_SECS` | `6` | poll interval |

## Deploy

On the AWS validator: `scripts/deploy-node-monitor.sh <ip>` from
`hl-aws-validator` (builds on the box, installs `deploy/hl-node-monitor.service`).

By hand:

```sh
cargo build --release
# in ~/hl-scripts/hl-node-monitor:
install -D -m 0755 target/release/hl-node-monitor bin/hl-node-monitor
# create .env with CHAIN and VALIDATOR
sudo cp deploy/hl-node-monitor.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now hl-node-monitor
```

## Test

```sh
cargo test   # signing matches the Python SDK byte-for-byte
```
