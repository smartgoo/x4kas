# x4kas - Kaspa Terminal

A Bloomberg Terminal inspired all-in-one Kaspa desktop app. 

> [!CAUTION]
> **EXPERIMENTAL: do NOT use x4kas for mainnet funds.** x4kas is experimental software and its wallet has not been audited. Bugs could lose funds. Use the wallet on a testnet only.

> [!WARNING]
> **Beta:** x4kas is in beta. Expect bugs, inaccurate data, and changes. Please report issues.

x4kas currently includes features for monitoring & analyzing the Kaspa network. See [Features](#features) below for more information. Over time, this will grow into an amalgamation of (probably far) too much in one mono-app. See the [Roadmap](#roadmap) below for more information.

Two binaries are provided to support different modes of interaction:
- GUI
- CLI (an attempt at giving local agents something to work with)

![x4kas Dashboard](docs/images/dashboard.png)

## Features

- **Dashboard**: live BlockDAG visualizer, supply, mining, markets, fees, mempool and transaction analytics
- **Explorer**: tabbed block, transaction, address and protocol pages, plus an info pane that opens from any link
- **Address index**: local index of the chain with balances, history, counterparties, ownership clustering and peel chains
- **Queries**: query builder and text language over transactions, blocks, payouts and addresses, with saved queries and alerts
- **Watchlists**: named lists of addresses monitored in real time, with alert rules per list
- **Wallet** (experimental, not for mainnet funds): HD wallets on rusty-kaspa's wallet SDK: several open at once, BIP44 accounts with their receive and change addresses, address scanning, a UTXO view with freezing, and sends with automatic or manual UTXO selection
- **RPC console**: 39 read-only node RPC methods with a JSON viewer
- **Export**: CSV/JSON for transactions, flows, blocks and query results
- **CLI**: `x4kas-cli` for headless RPC, indexing, queries, address lookups, watching and wallets

## Getting Started

### Install

**Prebuilt binaries**: download the archive for your platform from [Releases](https://github.com/smartgoo/x4kas/releases) (`x4kas-<version>-<target>.tar.gz`, `.zip` on Windows). Releases contains both `x4kas` (GUI) and `x4kas-cli`.

- macOS: the GUI is `x4kas.app`; drag it to Applications. It isn't notarized yet, so macOS blocks it on first launch ("Apple could not verify…"). Clear the download's quarantine flag in the unpacked folder:
  ```bash
  xattr -dr com.apple.quarantine .
  ```
  Or try to open it once, then allow it in System Settings → Privacy & Security → Open Anyway.
- Linux: needs X11 or Wayland, `libxkbcommon` and OpenSSL 3 (glibc 2.35+, e.g. Ubuntu 22.04 or newer).

**From source** (Rust 1.91+):

On Debian/Ubuntu, first install the GUI's build dependencies: `sudo apt install pkg-config libssl-dev libxkbcommon-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev`

Install via `cargo install` or clone the repo and build locally.

Cargo install:
```bash
cargo install --locked --git https://github.com/smartgoo/x4kas x4kas-gui x4kas-cli
```

For CLI usage, see [CLI usage](#cli-usage) below.

## Indexing

x4kas builds its own index of the chain locally. Most other app features (analytics, the Explorer's address pages, flows and queries) read from this index.

- **Source**: polls VSPCv2 via `get_virtual_chain_from_block_v2` with full verbosity.
- **Start**: resumes where it left off. A fresh index backfills the last 24h, or the retention period when that is longer and the node still has the data (`--backfill-hours` in the CLI).
- **Store**: an embedded [fjall](https://github.com/fjall-rs/fjall) database located at `~/.x4kas/index/<network>/`, split into 6-hour slabs and pruned.
- **Contents**: transactions, blocks, miners, per-address history and stats, counterparties, ownership clusters and dashboard analytics. Full payloads and P2SH redeem scripts are opt-in (Settings › Index, or `x4kas-cli index settings`).
- **Reorgs**: changes to the selected chain are undone and reapplied, committed atomically.
- **Owned by**: the GUI while connected to a node, or `x4kas-cli index run` headless. **Only one of these processes at a time holds exclusive access to the index (this will be fixed in the future)**

### Pruning

By default the index prunes like a Kaspa node: it keeps what the node keeps. To keep a fixed number of days instead, set it in Settings › DAG Index › Retention or with `x4kas-cli index settings --retention 7d` (`--retention node` sets it back). Fewer days save disk space. More days keep data the node has already pruned. A longer period doesn't fetch older data: the index grows into it from then on.

- After every batch, any slab that ends before the retention floor is deleted as a whole. By default the floor is the node's pruning point; with a fixed period it is that many days ago. Deleting a slab removes its transactions, blocks, per-address history and stats, counterparties, and opt-in payloads and redeem scripts. Because whole slabs are dropped, up to one extra slab (six hours by default) can stay on disk until the next slab boundary passes.
- A node started with `--retention-period-days` keeps data past its pruning point, but RPC doesn't expose that, so "mirror the node" still follows the pruning point.
- Address totals, balance history and query results cover the retained slabs only, not the address's full lifetime. The Analyzer hover and `x4kas-cli index status` show how far back the index reaches.
- Dashboard analytics keep their own 24-hour window and are pruned separately.
- Not pruned yet: the address-to-id table and the ownership clusters. They grow for as long as the index runs.
- If the index falls behind the node's pruning point, for example after being offline for a long time, it restarts from the pruning point. The time in between is never indexed. The same goes for a restart after a stop longer than the backfill window, which skips ahead to it. The index records each such gap: the Analyzer hover and `x4kas-cli index status` list them, and a query whose window overlaps one says so. A gap is forgotten once pruning has deleted everything before it.

## CLI Usage

`x4kas-cli` runs headless (no display needed). Global options: `--url ws://host:17110` (default: public resolver), `--network mainnet|testnet-10|testnet-11`.

```bash
# Node RPC (39 read-only methods)
x4kas-cli rpc get_block_dag_info

# Build/update the local index from your node (until Ctrl+C)
x4kas-cli --url ws://127.0.0.1:17110 index run --backfill-hours 24
x4kas-cli index status

# Addresses (reads the index, no node needed)
x4kas-cli address profile kaspa:qq...
x4kas-cli address txs kaspa:qq... --all --format csv
x4kas-cli address flows kaspa:qq... --hops 2 --collapse

# Queries
x4kas-cli query run "tx last 1d where fee > 1 KAS order by fee desc limit 20"
x4kas-cli query fields tx
x4kas-cli query save big-fees "tx last 1h where fee > 1 KAS" --watch

# Watchlists
x4kas-cli watchlist create Exchanges
x4kas-cli watchlist add Exchanges kaspa:qq...
x4kas-cli watchlist ls

# Live address watching (JSON lines): addresses, one list, or every list
x4kas-cli watch kaspa:qq...
x4kas-cli watch --list Exchanges

# Labels
x4kas-cli labels set kaspa:qq... "My wallet"

# Wallets (~/.x4kas/wallets/; passwords are asked for, or read with --password-file)
x4kas-cli wallet create "Savings" --words 24
x4kas-cli --url ws://127.0.0.1:17110 wallet balance
x4kas-cli wallet address list --chain receive
x4kas-cli --url ws://127.0.0.1:17110 wallet utxo list
x4kas-cli --url ws://127.0.0.1:17110 wallet send kaspa:qq... 12.5 --utxo <txid>:0
x4kas-cli wallet receive --amount 5 --qr      # a payment link and its QR code
x4kas-cli wallet backup                       # show the recovery phrase, confirm it
x4kas-cli wallet label import sparrow-labels.jsonl   # BIP329 labels
x4kas-cli wallet pskb create kaspa:qq... 10 > unsigned.pskb   # watch-only: sign elsewhere
x4kas-cli wallet pskb sign unsigned.pskb > signed.pskb        # on the offline machine
x4kas-cli wallet speed-up <txid> --fee-rate 5                 # replace a stuck transaction
x4kas-cli wallet message sign "I own this address"

# Logs
x4kas-cli logs settings --level debug
x4kas-cli logs tail -f --level warn
```

Index-reading commands (`address`, `query run`) need the index to be free: they can't run while the GUI (connected to a node) or `index run` holds it. Run `x4kas-cli <command> --help` for details.

## Wallets

> [!CAUTION]
> **EXPERIMENTAL: do NOT use the wallet for mainnet funds.** It has not been audited. Use it on a testnet only.

Wallets are rusty-kaspa wallet SDK files (the format kaspa-ng and kaspa-cli use), encrypted with their password, under `~/.x4kas/wallets/`. To use a kaspa-ng or kaspa-cli wallet, import a copy of its file from `~/.kaspa/`. Several wallets can be open at once. Each follows the node x4kas is connected to (a URL or the public resolver), which needs a UTXO index (`--utxoindex`), on a connection of its own. Accounts are BIP44 (`m/44'/111111'/<account>'`, hardened to the account, then `/<chain>/<index>`), so their extended public key can be imported elsewhere as a watch-only account. Frozen UTXOs are kept beside the wallet file (`<wallet>.coins.toml`) and only x4kas respects them. A reset never deletes the wallets.

- **Backups:** a key counts as backed up once three of its words were asked back. Until then the wallet reminds you; its recovery phrase can be shown again with the password (right-click the key, or `x4kas-cli wallet backup`).
- **Auto-lock:** open wallets close after 15 minutes without input and when the computer wakes from sleep (Settings › Wallets).
- **Before sending:** the confirmation shows each destination in groups of four characters and warns about an address of your own wallet, one never paid before, a send taking half the balance or more, and fees of 5% of the amount or more.
- **Receiving:** the receive card makes a `kaspa:` payment link with an amount and its QR code, and warns once more than 20 unused receive addresses in a row would hide funds from other wallets restoring the words. A payment link pasted into Send fills the address and the amount.
- **Privacy:** through the public resolver, a node someone else runs sees every address of your open wallets. Use your own node with `--utxoindex`.
- **Labels:** label your addresses, transactions and UTXOs; they show as "Wallet / Account" across the app while the wallet is open, and import and export as BIP329 (Sparrow, Electrum). Labels are kept beside the wallet file, not encrypted.
- **Before sending:** a privacy check shows which of your addresses the send links together and whether its change output stands out, using x4kas's own clustering heuristics.
- **Offline signing:** a watch-only account makes an unsigned PSKB, a wallet with the key signs it offline, and a connected one broadcasts it.
- **Also:** USD values and amounts typed in USD (CoinGecko), speeding up a stuck transaction (replace by fee), message signing and verification, history export to CSV, and a UTXO list you can filter and sort, with ages, and freeze by address.

## Logs

The GUI writes a log file per day to `~/.x4kas/logs/` (`x4kas.<date>.log`, the last 7 days kept). The CLI logs to stderr, never stdout, and to `x4kas-cli.<date>.log` with `--log-file`. In the GUI, the heartbeat on the health icon (right of ⚙) turns amber or red when something is failing or a warning was logged; clicking the icon opens the Health page: charts of the app's CPU, memory, disk, index and node poll, what this session logs, live, and every log file (the CLI's too), opened, filtered by level and searched, one file or all of them. Both apps read `~/.x4kas/logging.toml`, which Settings › Logs (the level applies at once) and `x4kas-cli logs settings` edit: the level (`error`, `warn`, `info` (default), `debug`, `trace`), extra filter directives such as `fjall=info`, text or JSON lines, and how many days to keep. For one CLI run, `--log-level`, `-v`/`-vv` and `-q` override the level. `X4KAS_LOG` or `RUST_LOG` replaces the level and filter for either app, e.g. `RUST_LOG=x4kas=trace,kaspa_notify=debug`. A reset keeps the logs.

## Roadmap
- Split indexer off to its own daemon. With built in API to serve CLI and GUI requests
- Historical charts for data
- Embedded Kaspa node
- Analysis against local node's RocksDB instance
- Wallet: multisig accounts, hardware wallets
- Full support for KCCs
- SilverScript/Argent (no idea what this looks like yet but needs to be on roadmap :) )
- Ecosystem integrations (Name services, messaging, etc)
- "Desktop" / "Workspace" view