//! `x4kas-cli wallet …`: the HD wallets of `~/.x4kas/wallets/` (the GUI's), on rusty-kaspa's
//! wallet SDK. Commands that read funds or send connect to the node (`--url`, else the
//! public resolver) and wait for the wallet to sync. Passwords are read from the terminal
//! without echo, or for scripts from `--password-file` (and `--passphrase-file`): never
//! from the environment, which any process of the same user can read.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use clap::{Subcommand, ValueEnum};
use serde_json::json;
use tokio::sync::RwLock;

use x4kas_core::app::App;
use x4kas_core::controller::RemoteTarget;
use x4kas_core::format::{format_kas_exact, format_usd_exact, kas_unit, sompi_to_usd};
use x4kas_core::wallet::{
    AccountView, AmountUnit, Chain, CoinControl, CreateWallet, GAP_LIMIT, KeyView, LabelKind,
    OpenWalletView, Outpoint, PaymentUri, PskbDone, PskbSummary, QrMatrix, Secret, SendDraft,
    SendPreview, SendTarget, UtxoRow, WalletRegistry, address_groups, check_positions,
    generate_mnemonic, parse_send_amount, validate_mnemonic,
};

#[derive(Subcommand, Debug, Clone)]
pub enum WalletCommand {
    /// List the wallet files
    List,
    /// Create a wallet: a new mnemonic (shown once on the terminal, three words asked
    /// back) or an imported one
    Create {
        /// The wallet's title
        title: String,
        /// Import an existing mnemonic (asked for) instead of making one
        #[arg(long)]
        import: bool,
        /// Words in a new mnemonic
        #[arg(long, default_value = "24", value_parser = ["12", "24"])]
        words: String,
        /// Protect the key with a BIP39 passphrase (asked for)
        #[arg(long)]
        passphrase: bool,
        /// How many HD accounts to create (indices 0..N)
        #[arg(long, default_value = "1", conflicts_with = "discover")]
        accounts: u32,
        /// With --import: look on the node for the mnemonic's funded accounts and create
        /// up to the last one
        #[arg(long, requires = "import")]
        discover: bool,
    },
    /// Copy a .wallet file (kaspa-ng, kaspa-cli: ~/.kaspa/) into the wallets folder
    ImportFile { path: PathBuf },
    /// Rename a wallet
    Rename { wallet: String, title: String },
    /// Change a wallet's password
    Passwd { wallet: String },
    /// Move a wallet file to the wallets folder's trash
    Rm { wallet: String },
    /// Show a key's recovery phrase on the terminal, ask three words back and mark the
    /// key backed up
    Backup {
        #[arg(long)]
        wallet: Option<String>,
        /// The key (its id, or its position from 1); the first not backed up by default
        #[arg(long)]
        key: Option<String>,
    },
    /// An account's receive address, or a payment link with an amount, and its QR code
    Receive {
        #[command(flatten)]
        target: Target,
        /// Ask for this amount in KAS (makes a `kaspa:…?amount=` payment link)
        #[arg(long)]
        amount: Option<String>,
        /// A message in the payment link
        #[arg(long)]
        message: Option<String>,
        /// Print the QR code too
        #[arg(long)]
        qr: bool,
    },
    /// Balances of every account
    Balance {
        #[arg(long)]
        wallet: Option<String>,
        /// With USD values (CoinGecko)
        #[arg(long)]
        usd: bool,
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
    },
    /// Keys and HD accounts
    Account {
        #[command(subcommand)]
        cmd: AccountCommand,
    },
    /// An account's derived addresses (receive and change chains)
    Address {
        #[command(subcommand)]
        cmd: AddressCommand,
    },
    /// An account's UTXOs and their freeze marks
    Utxo {
        #[command(subcommand)]
        cmd: UtxoCommand,
    },
    /// Send KAS from an account
    Send(SendArgs),
    /// Compound UTXOs back into the account (all spendable ones, or those given)
    Consolidate {
        #[command(flatten)]
        target: Target,
        /// Spend exactly these outpoints (txid:index, repeatable)
        #[arg(long = "utxo", value_name = "OUTPOINT")]
        utxos: Vec<String>,
        #[command(flatten)]
        fees: FeeArgs,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// An account's transaction history as the wallet recorded it
    History {
        #[command(flatten)]
        target: Target,
        #[arg(long, default_value = "50")]
        limit: u64,
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
        /// The whole history as CSV (for accounting), labels included
        #[arg(long, conflicts_with_all = ["format", "limit"])]
        csv: bool,
    },
    /// Wallet labels for addresses, transactions and outputs, and BIP329 files
    Label {
        #[command(subcommand)]
        cmd: LabelCommand,
    },
    /// Sign a message with an address's key, or verify a signature
    Message {
        #[command(subcommand)]
        cmd: MessageCommand,
    },
    /// Offline signing: make an unsigned PSKB, sign it, broadcast it
    Pskb {
        #[command(subcommand)]
        cmd: PskbCommand,
    },
    /// Replace an outgoing transaction still in the mempool with a higher fee (RBF)
    SpeedUp {
        #[command(flatten)]
        target: Target,
        txid: String,
        /// Sompi per gram of mass; the node's priority rate doubled by default
        #[arg(long)]
        fee_rate: Option<f64>,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabelKindArg {
    Address,
    Tx,
    Output,
}

impl From<LabelKindArg> for LabelKind {
    fn from(k: LabelKindArg) -> Self {
        match k {
            LabelKindArg::Address => LabelKind::Address,
            LabelKindArg::Tx => LabelKind::Transaction,
            LabelKindArg::Output => LabelKind::Output,
        }
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum LabelCommand {
    /// The wallet's labels
    List {
        #[arg(long)]
        wallet: Option<String>,
    },
    /// Label an address, a transaction (its id) or an output (txid:index)
    Set {
        #[arg(long)]
        wallet: Option<String>,
        #[arg(value_enum)]
        kind: LabelKindArg,
        key: String,
        label: String,
    },
    /// Remove a label
    Rm {
        #[arg(long)]
        wallet: Option<String>,
        #[arg(value_enum)]
        kind: LabelKindArg,
        key: String,
    },
    /// Apply a BIP329 file (Sparrow, Electrum…): labels, and freezes for outputs marked
    /// unspendable
    Import {
        #[arg(long)]
        wallet: Option<String>,
        path: PathBuf,
    },
    /// Print the wallet's labels as BIP329 (JSON lines)
    Export {
        #[arg(long)]
        wallet: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum MessageCommand {
    /// Sign a message with the key of one of the account's addresses
    Sign {
        #[command(flatten)]
        target: Target,
        /// The address (the account's receive address by default)
        #[arg(long)]
        address: Option<String>,
        message: String,
    },
    /// Check a signature against an address (no wallet needed)
    Verify {
        address: String,
        signature: String,
        message: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum PskbCommand {
    /// Make the unsigned bundle of a send (a watch-only account can); printed to stdout
    Create(SendArgs),
    /// What a bundle does (a file, or - for stdin), its outputs marked as the
    /// account's own or not
    Show {
        #[command(flatten)]
        target: Target,
        file: PathBuf,
    },
    /// Sign a bundle with an account's keys (no node needed) after showing what it does
    /// and asking; printed to stdout
    Sign {
        #[command(flatten)]
        target: Target,
        file: PathBuf,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Submit a signed bundle's transactions
    Broadcast {
        #[command(flatten)]
        target: Target,
        file: PathBuf,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum AccountCommand {
    /// The wallet's keys and accounts
    List {
        #[arg(long)]
        wallet: Option<String>,
    },
    /// Create an HD account on a key, at the next BIP44 index
    Create {
        #[arg(long)]
        wallet: Option<String>,
        /// The key (its id, or its position from 1); the first by default
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
    /// Look on the node for a key's used accounts and create those the wallet lacks
    Find {
        #[arg(long)]
        wallet: Option<String>,
        /// The key (its id, or its position from 1); the first by default
        #[arg(long)]
        key: Option<String>,
    },
    /// Add a key (a mnemonic, asked for) to a wallet, with its first account
    AddKey {
        #[arg(long)]
        wallet: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        passphrase: bool,
        #[arg(long, default_value = "1")]
        accounts: u32,
    },
    /// Add a watch-only account from an extended public key
    ImportXpub {
        xpub: String,
        #[arg(long)]
        wallet: Option<String>,
        #[arg(long)]
        name: Option<String>,
    },
    /// Rename an account
    Rename {
        #[command(flatten)]
        target: Target,
        name: String,
    },
    /// Print an account's extended public key
    Xpub {
        #[command(flatten)]
        target: Target,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum AddressCommand {
    /// The derived addresses with their paths and balances
    List {
        #[command(flatten)]
        target: Target,
        #[arg(long, value_enum)]
        chain: Option<ChainArg>,
        /// Only addresses holding funds
        #[arg(long)]
        funded: bool,
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
    },
    /// Derive the next receive (or change) address
    New {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        change: bool,
    },
    /// Scan the account's addresses for funds: by the gap window past the last used
    /// address, or up to a derivation index on both chains
    Rescan {
        #[command(flatten)]
        target: Target,
        /// Scan up to this index on both chains
        #[arg(long)]
        depth: Option<u32>,
        /// The gap window (addresses without funds before the scan stops)
        #[arg(long)]
        window: Option<usize>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum UtxoCommand {
    /// The account's UTXOs
    List {
        #[command(flatten)]
        target: Target,
        #[arg(long, value_enum, default_value_t = Format::Table)]
        format: Format,
        /// The order: newest (default), oldest, largest or smallest first
        #[arg(long, value_enum, default_value_t = UtxoSortArg::Newest)]
        sort: UtxoSortArg,
        /// Only the UTXOs on this address
        #[arg(long)]
        address: Option<String>,
        /// With their USD value (CoinGecko)
        #[arg(long)]
        usd: bool,
    },
    /// Freeze UTXOs: automatic selection won't spend them
    Freeze {
        #[command(flatten)]
        target: Target,
        #[arg(value_name = "OUTPOINT", required_unless_present = "address")]
        outpoints: Vec<String>,
        /// Every UTXO on this address
        #[arg(long)]
        address: Option<String>,
    },
    /// Unfreeze UTXOs
    Unfreeze {
        #[command(flatten)]
        target: Target,
        #[arg(value_name = "OUTPOINT", required_unless_present = "address")]
        outpoints: Vec<String>,
        /// Every UTXO on this address
        #[arg(long)]
        address: Option<String>,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum UtxoSortArg {
    Newest,
    Oldest,
    Largest,
    Smallest,
}

#[derive(clap::Args, Debug, Clone)]
pub struct Target {
    /// The wallet (its file name); the only one when there is one
    #[arg(long)]
    pub wallet: Option<String>,
    /// The account (its name, BIP44 index or id); the first by default
    #[arg(long)]
    pub account: Option<String>,
}

#[derive(clap::Args, Debug, Clone)]
pub struct FeeArgs {
    /// Sompi per gram of mass (see --priority for the node's estimate)
    #[arg(long, conflicts_with = "priority")]
    pub fee_rate: Option<f64>,
    /// Pay the node's priority fee rate
    #[arg(long)]
    pub priority: bool,
    /// An extra fee in KAS on the final transaction
    #[arg(long, default_value = "0")]
    pub priority_fee: String,
}

#[derive(clap::Args, Debug, Clone)]
pub struct SendArgs {
    #[command(flatten)]
    pub target: Target,
    /// The destination address, or a `kaspa:` payment link (which may carry the amount)
    pub address: String,
    /// The amount in KAS, or `max` for everything the inputs hold minus the fees; may be
    /// left out when the payment link has one
    pub amount: Option<String>,
    /// More outputs: `--to <address> <amount>` (repeatable)
    #[arg(long = "to", num_args = 2, value_names = ["ADDRESS", "AMOUNT"])]
    pub more: Vec<String>,
    /// Spend these outpoints (txid:index, repeatable): exactly them, or with --prefer
    /// first and then automatic selection
    #[arg(long = "utxo", value_name = "OUTPOINT")]
    pub utxos: Vec<String>,
    #[arg(long, requires = "utxos")]
    pub prefer: bool,
    #[command(flatten)]
    pub fees: FeeArgs,
    /// A payload (hex) on the final transaction
    #[arg(long)]
    pub payload: Option<String>,
    /// The amounts are in USD, converted at CoinGecko's price
    #[arg(long)]
    pub usd: bool,
    /// Don't ask for confirmation
    #[arg(long)]
    pub yes: bool,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Table,
    Json,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainArg {
    Receive,
    Change,
}

const SYNC_TIMEOUT: Duration = Duration::from_secs(120);

struct Session {
    app: Arc<RwLock<App>>,
    reg: Arc<WalletRegistry>,
    url: Option<String>,
    network: String,
}

/// An amount as the wallet shows it: exact decimals, thousands separators, no unit.
fn kas(sompi: u64) -> String {
    format_kas_exact(sompi)
}

/// The coin's unit on the session's network, set once the network is known: `KAS`, or
/// `TKAS` on a testnet. Captured as `{U}` by the messages below.
static UNIT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// The unit in a format string: `{U}`.
struct Unit;

impl std::fmt::Display for Unit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(UNIT.get().copied().unwrap_or("{U}"))
    }
}

const U: Unit = Unit;

/// Where `--password-file` and `--passphrase-file` point.
#[derive(Debug, Default)]
pub struct SecretFiles {
    pub password: Option<PathBuf>,
    pub passphrase: Option<PathBuf>,
}

/// The secrets read from `SecretFiles`, once at the start (a descriptor reads only once).
struct FileSecrets {
    password: Option<Secret>,
    passphrase: Option<Secret>,
}

static FILE_SECRETS: std::sync::OnceLock<FileSecrets> = std::sync::OnceLock::new();

/// The environment variables earlier versions read secrets from.
const RETIRED_VARS: [(&str, &str); 2] = [
    ("X4KAS_WALLET_SECRET", "--password-file"),
    ("X4KAS_WALLET_PASSPHRASE", "--passphrase-file"),
];

/// Read the secret files, refusing a regular file others can read and the retired
/// environment variables (any process of the user can read a process's environment, so
/// a secret there is no secret: refused rather than ignored, so a script relying on one
/// stops instead of waiting for a password typed).
fn load_secret_files(files: &SecretFiles) -> Result<()> {
    for (var, flag) in RETIRED_VARS {
        if std::env::var_os(var).is_some() {
            bail!(
                "{var} is no longer read: any process of yours can read a program's environment. \
                 Unset it and use {flag} instead"
            );
        }
    }
    let read = |path: &Option<PathBuf>| -> Result<Option<Secret>> {
        path.as_deref().map(read_secret_file).transpose()
    };
    let secrets = FileSecrets {
        password: read(&files.password)?,
        passphrase: read(&files.passphrase)?,
    };
    let _ = FILE_SECRETS.set(secrets);
    Ok(())
}

/// A secret from the first line of `path`.
fn read_secret_file(path: &std::path::Path) -> Result<Secret> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = file.metadata()?;
        if meta.is_file() && meta.permissions().mode() & 0o077 != 0 {
            bail!(
                "{} is readable by others: make it private (chmod 600) first",
                path.display()
            );
        }
    }
    let mut text = String::new();
    let read = file.read_to_string(&mut text);
    let line = text.lines().next().unwrap_or("").to_string();
    x4kas_core::wallet::zeroize_string(&mut text);
    read.map_err(|e| anyhow!("{}: {e}", path.display()))?;
    if line.is_empty() {
        bail!("{} holds no secret on its first line", path.display());
    }
    Ok(Secret::from(line))
}

fn file_secrets() -> Option<&'static FileSecrets> {
    FILE_SECRETS.get()
}

fn password_from_file_or_prompt(prompt: &str) -> Result<Secret> {
    if let Some(s) = file_secrets().and_then(|f| f.password.clone()) {
        return Ok(s);
    }
    let s = rpassword::prompt_password(prompt)?;
    Ok(Secret::from(s))
}

/// A new password, typed twice, or from `--password-file` when `from_file` (never for
/// `passwd`, where the file holds the old one).
fn new_password(from_file: bool) -> Result<Secret> {
    if from_file && let Some(s) = file_secrets().and_then(|f| f.password.clone()) {
        let text = String::from_utf8_lossy(s.as_ref()).to_string();
        if let Some(p) = x4kas_core::wallet::password_problem(&text) {
            bail!("{}", p.to_lowercase());
        }
        return Ok(s);
    }
    let a = rpassword::prompt_password("New wallet password: ")?;
    if let Some(p) = x4kas_core::wallet::password_problem(&a) {
        bail!("{}", p.to_lowercase());
    }
    let b = rpassword::prompt_password("Again: ")?;
    if a != b {
        bail!("the passwords differ");
    }
    Ok(Secret::from(a))
}

fn passphrase(wanted: bool) -> Result<Option<Secret>> {
    if !wanted {
        return Ok(None);
    }
    if let Some(s) = file_secrets().and_then(|f| f.passphrase.clone()) {
        return Ok(Some(s));
    }
    Ok(Some(Secret::from(rpassword::prompt_password(
        "BIP39 passphrase: ",
    )?)))
}

/// Show a new mnemonic on the terminal (never stdout, which may be a pipe or a log)
/// and ask three of its words back, so the wallet isn't created before it is written
/// down.
fn show_new_mnemonic(phrase: &str) -> Result<()> {
    use std::io::IsTerminal;
    if !std::io::stderr().is_terminal() || !std::io::stdin().is_terminal() {
        bail!(
            "a new mnemonic is only shown on a terminal; run this in one, or use --import with a mnemonic made elsewhere"
        );
    }
    eprintln!("Write these words down and keep them offline. They are shown once,");
    eprintln!("and anyone who has them controls the funds:\n");
    let checked = ask_words_back(phrase);
    clear_terminal();
    checked.map_err(|e| anyhow!("{e}; nothing was created"))
}

/// Print a mnemonic's words numbered, on stderr, then ask three of them back.
fn ask_words_back(phrase: &str) -> Result<()> {
    use std::io::Write;
    let words: Vec<&str> = phrase.split_whitespace().collect();
    for (i, row) in words.chunks(6).enumerate() {
        let line: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(j, w)| format!("{:>2}. {w:<9}", i * 6 + j + 1))
            .collect();
        eprintln!("  {}", line.join(" "));
    }
    eprintln!();
    for position in check_positions(words.len()) {
        eprint!("Word #{}: ", position + 1);
        std::io::stderr().flush()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim().to_lowercase() != words[position] {
            bail!("word #{} doesn't match", position + 1);
        }
    }
    Ok(())
}

/// Clear the words off a terminal (the screen and its scrollback).
fn clear_terminal() {
    eprint!("\x1b[2J\x1b[3J\x1b[H");
}

fn confirm(question: &str) -> Result<bool> {
    use std::io::Write;
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// Ask on the terminal itself (`/dev/tty`), for a command whose stdin is data (a PSKB
/// piped in): `false` without a terminal to ask on.
fn confirm_on_tty(question: &str) -> Result<bool> {
    use std::io::{BufRead, Write};
    #[cfg(unix)]
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty");
    #[cfg(windows)]
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("CONIN$");
    let Ok(mut tty) = tty else {
        bail!("no terminal to confirm on: pass --yes once you've checked the summary");
    };
    write!(tty, "{question} [y/N] ")?;
    tty.flush()?;
    let mut line = String::new();
    std::io::BufReader::new(&tty).read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

fn parse_amount(s: &str) -> Result<u64> {
    parse_send_amount(s, AmountUnit::Kas)
}

fn parse_outpoints(list: &[String]) -> Result<Vec<Outpoint>> {
    list.iter()
        .map(|s| s.parse::<Outpoint>().map_err(|e| anyhow!(e)))
        .collect()
}

impl Session {
    fn new(url: Option<&str>, network: &str) -> Self {
        let _ = UNIT.set(kas_unit(network));
        let app = Arc::new(RwLock::new(App::default()));
        let reg = WalletRegistry::new(app.clone(), network.to_string());
        Session {
            app,
            reg,
            url: url.map(str::to_string),
            network: network.to_string(),
        }
    }

    /// Check the node answers (the wallet's own client retries quietly), then point the
    /// wallets at it.
    async fn connect(&self) -> Result<()> {
        let probe = x4kas_core::rpc::client::RpcManager::new(
            self.url.as_deref(),
            &self.network,
            self.app.clone(),
        )?;
        probe.connect_once(Duration::from_secs(20)).await?;
        let _ = probe.disconnect().await;
        if self.url.is_none() {
            eprintln!(
                "note: through the public resolver, a node someone else runs sees the wallet's \
                 addresses; use --url with your own node for privacy"
            );
        } else if self
            .url
            .as_deref()
            .is_some_and(x4kas_core::config::unencrypted_remote)
        {
            eprintln!(
                "warning: ws:// to another machine isn't encrypted: anyone on the way sees the \
                 wallet's addresses and can answer in the node's place; prefer wss://"
            );
        }
        self.reg
            .set_target(Some(RemoteTarget {
                url: self.url.clone(),
                network: self.network.clone(),
            }))
            .await;
        Ok(())
    }

    /// The wallet named, or the only one.
    async fn pick(&self, wallet: Option<&str>) -> Result<String> {
        let files = self.reg.list().await?;
        match wallet {
            Some(w) => files
                .iter()
                .find(|f| f.file == w || f.title.as_deref() == Some(w))
                .map(|f| f.file.clone())
                .ok_or_else(|| anyhow!("no wallet `{w}` (see `x4kas-cli wallet list`)")),
            None => match files.as_slice() {
                [only] => Ok(only.file.clone()),
                [] => bail!("no wallet yet: create one with `x4kas-cli wallet create <title>`"),
                _ => bail!("several wallets: pick one with --wallet"),
            },
        }
    }

    /// Open a wallet (asking for its password), and with `online` connect and sync.
    async fn open(&self, wallet: Option<&str>, online: bool) -> Result<(String, Secret)> {
        let file = self.pick(wallet).await?;
        let secret = password_from_file_or_prompt(&format!("Password for `{file}`: "))?;
        if online {
            self.connect().await?;
        }
        self.reg.open(&file, secret.clone()).await?;
        if online {
            eprintln!("syncing with the node…");
            self.reg.wait_ready(&file, SYNC_TIMEOUT).await?;
            self.reg.refresh(&file).await;
        }
        Ok((file, secret))
    }

    async fn view(&self, file: &str) -> Result<OpenWalletView> {
        self.app
            .read()
            .await
            .wallets
            .open
            .get(file)
            .cloned()
            .ok_or_else(|| anyhow!("the wallet `{file}` isn't open"))
    }

    async fn account(&self, file: &str, account: Option<&str>) -> Result<AccountView> {
        let view = self.view(file).await?;
        let found = match account {
            None => view.accounts.first(),
            Some(a) => view.accounts.iter().find(|acc| {
                acc.id == a
                    || acc.name.as_deref() == Some(a)
                    || acc.account_index.map(|i| i.to_string()).as_deref() == Some(a)
            }),
        };
        found
            .cloned()
            .ok_or_else(|| anyhow!("no such account (see `x4kas-cli wallet account list`)"))
    }

    /// A key by its id or its position from 1; the first when none is given.
    async fn key(&self, file: &str, key: Option<&str>) -> Result<KeyView> {
        let view = self.view(file).await?;
        match key {
            None => view.keys.first(),
            Some(k) => view
                .keys
                .iter()
                .enumerate()
                .find(|(i, kv)| kv.id == k || (i + 1).to_string() == k)
                .map(|(_, kv)| kv),
        }
        .cloned()
        .ok_or_else(|| anyhow!("no such key (see `x4kas-cli wallet account list`)"))
    }

    async fn close(&self) {
        self.reg.close_all().await;
    }
}

fn fee_rate(
    fees: &FeeArgs,
    rates: Option<x4kas_core::wallet::FeeRates>,
) -> Result<(Option<f64>, u64)> {
    let priority_fee = match fees.priority_fee.trim() {
        "0" | "" => 0,
        s => parse_amount(s)?,
    };
    let rate = if fees.priority {
        // Never the minimum in place of the priority rate asked for.
        Some(rates.map(|r| r.priority).ok_or_else(|| {
            anyhow!("--priority needs the node's fee estimate, which it didn't give")
        })?)
    } else {
        fees.fee_rate
    };
    Ok((rate, priority_fee))
}

/// Run a wallet command; `main` has called `init_storage`.
pub async fn run(
    url: Option<&str>,
    network: &str,
    cmd: WalletCommand,
    files: SecretFiles,
) -> Result<()> {
    load_secret_files(&files)?;
    let s = Session::new(url, network);
    let result = run_in(&s, cmd).await;
    s.close().await;
    result
}

async fn run_in(s: &Session, cmd: WalletCommand) -> Result<()> {
    match cmd {
        WalletCommand::List => {
            for f in s.reg.list().await? {
                match &f.title {
                    Some(t) if t != &f.file => println!("{} | {t}", f.file),
                    _ => println!("{}", f.file),
                }
            }
            Ok(())
        }
        WalletCommand::Create {
            title,
            import,
            words,
            passphrase: want_passphrase,
            accounts,
            discover,
        } => {
            let mnemonic = if import {
                let phrase = rpassword::prompt_password("Mnemonic (hidden): ")?;
                validate_mnemonic(&phrase)?;
                phrase
            } else {
                let phrase = generate_mnemonic(words.parse().unwrap_or(24))?;
                show_new_mnemonic(&phrase)?;
                phrase
            };
            let passphrase = passphrase(want_passphrase)?;
            let accounts = if discover {
                s.connect().await?;
                eprintln!("looking for funded accounts…");
                let found = s
                    .reg
                    .discover(
                        Secret::from(mnemonic.clone()),
                        passphrase.clone(),
                        x4kas_core::wallet::DISCOVER_ADDRESSES,
                        x4kas_core::wallet::DISCOVER_ACCOUNTS,
                    )
                    .await?;
                eprintln!("searched {}", found.searched());
                match found.last_used {
                    Some(last) => {
                        eprintln!("accounts 0..={last} will be created");
                        last + 1
                    }
                    None => {
                        eprintln!(
                            "no used account found: account 0 will be created (if funds turn up later, `wallet account find` adds their accounts)"
                        );
                        1
                    }
                }
            } else {
                accounts
            };
            let secret = new_password(true)?;
            let file = s
                .reg
                .create(CreateWallet {
                    title,
                    wallet_secret: secret,
                    mnemonic: Secret::from(mnemonic),
                    passphrase,
                    accounts,
                    // Asked back, or typed in.
                    backed_up: true,
                })
                .await?;
            let view = s.view(&file).await?;
            eprintln!("created `{file}` in {}", s.reg.folder().display());
            for a in &view.accounts {
                println!(
                    "{} | {} | {}",
                    a.display_name(),
                    a.kind_label(),
                    a.receive_address.as_deref().unwrap_or("—")
                );
            }
            Ok(())
        }
        WalletCommand::ImportFile { path } => {
            let file = s.reg.import_file(&path).await?;
            println!("{file}");
            Ok(())
        }
        WalletCommand::Rename { wallet, title } => {
            let (file, secret) = s.open(Some(&wallet), false).await?;
            s.reg.rename_wallet(&file, &title, secret).await
        }
        WalletCommand::Passwd { wallet } => {
            let file = s.pick(Some(&wallet)).await?;
            // The current one from `--password-file` when given, as every other command;
            // the new one is always typed.
            let old = password_from_file_or_prompt(&format!("Current password for `{file}`: "))?;
            s.reg.open(&file, old.clone()).await?;
            let new = new_password(false)?;
            s.reg.change_secret(&file, old, new).await?;
            eprintln!("password changed");
            Ok(())
        }
        WalletCommand::Rm { wallet } => {
            let file = s.pick(Some(&wallet)).await?;
            if !confirm(&format!(
                "Move `{file}` to the trash folder? Its keys go with it unless you have the mnemonic."
            ))? {
                bail!("cancelled");
            }
            s.reg.delete(&file).await?;
            eprintln!("moved to {}", s.reg.folder().join("trash").display());
            Ok(())
        }
        WalletCommand::Backup { wallet, key } => {
            use std::io::IsTerminal;
            if !std::io::stderr().is_terminal() || !std::io::stdin().is_terminal() {
                bail!("a recovery phrase is only shown on a terminal");
            }
            let (file, secret) = s.open(wallet.as_deref(), false).await?;
            let view = s.view(&file).await?;
            let k = match key.as_deref() {
                None => view
                    .keys
                    .iter()
                    .find(|k| !k.backed_up)
                    .or(view.keys.first()),
                Some(k) => view
                    .keys
                    .iter()
                    .enumerate()
                    .find(|(i, kv)| kv.id == k || (i + 1).to_string() == k)
                    .map(|(_, kv)| kv),
            }
            .ok_or_else(|| anyhow!("no such key (see `x4kas-cli wallet account list`)"))?
            .clone();
            let pass = passphrase(k.has_passphrase)?;
            let revealed = s.reg.recovery_secret(&file, &k.id, secret, pass, 0).await?;
            eprintln!("Write this down, in order, and keep it offline. Anyone who has it");
            eprintln!("controls the funds.\n");
            if k.has_passphrase {
                eprintln!("The BIP39 passphrase is needed too: back it up apart.\n");
            }
            let checked = if revealed.is_mnemonic() {
                ask_words_back(&revealed.text)
            } else {
                eprintln!(
                    "This key is a {}, not a mnemonic:\n\n  {}\n",
                    revealed.kind, revealed.text
                );
                confirm("Written down?").and_then(|ok| {
                    if ok {
                        Ok(())
                    } else {
                        bail!("not marked as backed up")
                    }
                })
            };
            clear_terminal();
            checked?;
            s.reg.mark_backed_up(&file, &k.id).await?;
            eprintln!("the key is marked as backed up");
            Ok(())
        }
        WalletCommand::Receive {
            target,
            amount,
            message,
            qr,
        } => {
            let (file, _) = s.open(target.wallet.as_deref(), false).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            let address = acc
                .receive_address
                .clone()
                .ok_or_else(|| anyhow!("this account has no receive address"))?;
            let uri = PaymentUri {
                address,
                amount: amount.as_deref().map(parse_amount).transpose()?,
                label: None,
                message,
            }
            .to_uri();
            println!("{uri}");
            if qr {
                print!("{}", QrMatrix::encode(&uri)?.to_terminal());
            }
            gap_note(&acc);
            Ok(())
        }
        WalletCommand::Balance {
            wallet,
            usd,
            format,
        } => {
            let (file, _) = s.open(wallet.as_deref(), true).await?;
            let view = s.view(&file).await?;
            backup_note(&view);
            let price = if usd { Some(price_usd().await?) } else { None };
            let fiat = |sompi: u64| {
                price
                    .map(|p| format!(" ({})", format_usd_exact(sompi_to_usd(sompi, p))))
                    .unwrap_or_default()
            };
            if format == Format::Json {
                let rows: Vec<_> = view
                    .accounts
                    .iter()
                    .map(|a| {
                        let b = a.balance.unwrap_or_default();
                        json!({"account": a.id, "name": a.display_name(), "index": a.account_index,
                               "mature": b.mature, "pending": b.pending, "outgoing": b.outgoing,
                               "receive_address": a.receive_address,
                               "mature_usd": price.map(|p| sompi_to_usd(b.mature, p))})
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for a in &view.accounts {
                    let b = a.balance.unwrap_or_default();
                    println!(
                        "{} | {} {U}{} | pending {} | outgoing {} | {}",
                        a.display_name(),
                        kas(b.mature),
                        fiat(b.mature),
                        kas(b.pending),
                        kas(b.outgoing),
                        a.receive_address.as_deref().unwrap_or("—")
                    );
                }
                let t = view.total();
                println!(
                    "total | {} {U}{} | pending {}",
                    kas(t.mature),
                    fiat(t.mature),
                    kas(t.pending)
                );
            }
            Ok(())
        }
        WalletCommand::Account { cmd } => account(s, cmd).await,
        WalletCommand::Address { cmd } => address(s, cmd).await,
        WalletCommand::Utxo { cmd } => utxo(s, cmd).await,
        WalletCommand::Label { cmd } => label(s, cmd).await,
        WalletCommand::Message { cmd } => message(s, cmd).await,
        WalletCommand::Pskb { cmd } => pskb(s, cmd).await,
        WalletCommand::SpeedUp {
            target,
            txid,
            fee_rate,
            yes,
        } => speed_up(s, target, &txid, fee_rate, yes).await,
        WalletCommand::Send(args) => send(s, args).await,
        WalletCommand::Consolidate {
            target,
            utxos,
            fees,
            yes,
        } => {
            let (file, secret) = s.open(target.wallet.as_deref(), true).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            let rates = s.reg.fee_rates().await.ok();
            let (fee_rate, priority_fee) = fee_rate(&fees, rates)?;
            let coins = if utxos.is_empty() {
                CoinControl::Auto
            } else {
                CoinControl::Exactly(parse_outpoints(&utxos)?)
            };
            let draft = SendDraft {
                account: acc.id.clone(),
                target: SendTarget::Consolidate,
                fee_rate,
                priority_fee,
                payload: None,
                coins,
            };
            execute(s, &file, &acc, draft, secret, yes).await
        }
        WalletCommand::History {
            target,
            limit,
            format,
            csv,
        } => {
            let (file, _) = s.open(target.wallet.as_deref(), false).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            if csv {
                print!("{}", s.reg.history_csv(&file, &acc.id).await?);
                return Ok(());
            }
            let (rows, total) = s.reg.history(&file, &acc.id, 0, limit).await?;
            if format == Format::Json {
                let rows: Vec<_> = rows
                    .iter()
                    .map(|r| json!({"txid": r.txid, "kind": r.kind.label(), "value": r.value, "fees": r.fees,
                                    "block_daa_score": r.block_daa_score, "time_ms": r.time_ms, "addresses": r.addresses,
                                    "label": r.label}))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"total": total, "rows": rows}))?
                );
            } else {
                for r in &rows {
                    let time = r
                        .time_ms
                        .map(x4kas_core::format::format_utc)
                        .unwrap_or_else(|| format!("DAA {}", r.block_daa_score));
                    println!(
                        "{time} | {} | {} {U} | {}{}",
                        r.kind.label(),
                        kas(r.value),
                        r.txid,
                        r.label
                            .as_deref()
                            .map(|l| format!(" | {l}"))
                            .unwrap_or_default()
                    );
                }
                eprintln!("{} of {total} records", rows.len());
            }
            Ok(())
        }
    }
}

async fn account(s: &Session, cmd: AccountCommand) -> Result<()> {
    match cmd {
        AccountCommand::List { wallet } => {
            let (file, _) = s.open(wallet.as_deref(), false).await?;
            let view = s.view(&file).await?;
            for (i, k) in view.keys.iter().enumerate() {
                println!(
                    "key {} | {} | {}{}{}",
                    i + 1,
                    k.name.as_deref().unwrap_or("—"),
                    k.id,
                    if k.has_passphrase {
                        " | passphrase"
                    } else {
                        ""
                    },
                    if k.backed_up {
                        " | backed up"
                    } else {
                        " | NOT backed up"
                    }
                );
                for a in view
                    .accounts
                    .iter()
                    .filter(|a| a.key_id.as_deref() == Some(&k.id))
                {
                    println!(
                        "  {} | {} | index {} | {}",
                        a.display_name(),
                        a.kind_label(),
                        a.account_index.map(|i| i.to_string()).unwrap_or("—".into()),
                        a.id
                    );
                }
            }
            for a in view.accounts.iter().filter(|a| a.key_id.is_none()) {
                println!("{} | {} | {}", a.display_name(), a.kind_label(), a.id);
            }
            Ok(())
        }
        AccountCommand::Create { wallet, key, name } => {
            let (file, secret) = s.open(wallet.as_deref(), false).await?;
            let k = s.key(&file, key.as_deref()).await?;
            let pass = passphrase(k.has_passphrase)?;
            let id = s
                .reg
                .create_account(&file, secret, &k.id, pass, name)
                .await?;
            let view = s.view(&file).await?;
            if let Some(a) = view.account(&id) {
                println!(
                    "{} | index {} | {}",
                    a.display_name(),
                    a.account_index.unwrap_or(0),
                    a.receive_address.as_deref().unwrap_or("—")
                );
            }
            Ok(())
        }
        AccountCommand::Find { wallet, key } => {
            let (file, secret) = s.open(wallet.as_deref(), true).await?;
            let k = s.key(&file, key.as_deref()).await?;
            let pass = passphrase(k.has_passphrase)?;
            eprintln!("looking for used accounts…");
            let found = s
                .reg
                .find_accounts(
                    &file,
                    secret,
                    &k.id,
                    pass,
                    x4kas_core::wallet::DISCOVER_ADDRESSES,
                    x4kas_core::wallet::DISCOVER_ACCOUNTS,
                )
                .await?;
            eprintln!("searched {}", found.discovery.searched());
            eprintln!("{}", found.summary());
            let view = s.view(&file).await?;
            for a in view.accounts.iter().filter(|a| {
                a.key_id.as_deref() == Some(k.id.as_str())
                    && a.account_index.is_some_and(|i| found.created.contains(&i))
            }) {
                println!(
                    "{} | index {} | {}",
                    a.display_name(),
                    a.account_index.unwrap_or(0),
                    a.receive_address.as_deref().unwrap_or("—")
                );
            }
            Ok(())
        }
        AccountCommand::AddKey {
            wallet,
            name,
            passphrase: want,
            accounts,
        } => {
            let (file, secret) = s.open(wallet.as_deref(), false).await?;
            let phrase = rpassword::prompt_password("Mnemonic (hidden): ")?;
            validate_mnemonic(&phrase)?;
            let pass = passphrase(want)?;
            s.reg
                .add_key(&file, secret, Secret::from(phrase), pass, name, accounts)
                .await?;
            eprintln!("key added");
            Ok(())
        }
        AccountCommand::ImportXpub { xpub, wallet, name } => {
            let (file, secret) = s.open(wallet.as_deref(), false).await?;
            s.reg.import_xpub(&file, secret, name, xpub).await?;
            eprintln!("watch-only account added");
            Ok(())
        }
        AccountCommand::Rename { target, name } => {
            let (file, secret) = s.open(target.wallet.as_deref(), false).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            s.reg
                .rename_account(&file, &acc.id, Some(name), secret)
                .await
        }
        AccountCommand::Xpub { target } => {
            let (file, _) = s.open(target.wallet.as_deref(), false).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            if acc.xpub.is_empty() {
                bail!("this account has no extended public key");
            }
            for x in &acc.xpub {
                println!("{x}");
            }
            Ok(())
        }
    }
}

async fn address(s: &Session, cmd: AddressCommand) -> Result<()> {
    match cmd {
        AddressCommand::List {
            target,
            chain,
            funded,
            format,
        } => {
            let (file, _) = s.open(target.wallet.as_deref(), true).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            let rows: Vec<_> = acc
                .addresses
                .iter()
                .filter(|r| match chain {
                    Some(ChainArg::Receive) => r.chain == Chain::Receive,
                    Some(ChainArg::Change) => r.chain == Chain::Change,
                    None => true,
                })
                .filter(|r| !funded || r.balance > 0)
                .collect();
            if format == Format::Json {
                let rows: Vec<_> = rows
                    .iter()
                    .map(|r| json!({"chain": r.chain.label(), "index": r.index, "path": r.path, "address": r.address,
                                    "balance": r.balance, "utxos": r.utxos}))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for r in rows {
                    println!(
                        "{} | {} | {} | {} {U} | {} UTXOs",
                        r.chain.label(),
                        r.path,
                        r.address,
                        kas(r.balance),
                        r.utxos
                    );
                }
            }
            Ok(())
        }
        AddressCommand::New { target, change } => {
            let (file, _) = s.open(target.wallet.as_deref(), false).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            let chain = if change {
                Chain::Change
            } else {
                Chain::Receive
            };
            println!("{}", s.reg.new_address(&file, &acc.id, chain).await?);
            if chain == Chain::Receive {
                gap_note(&s.account(&file, Some(&acc.id)).await?);
            }
            Ok(())
        }
        AddressCommand::Rescan {
            target,
            depth,
            window,
        } => {
            let (file, _) = s.open(target.wallet.as_deref(), true).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            s.reg.rescan(&file, &acc.id, window, depth).await?;
            let acc = s.account(&file, Some(&acc.id)).await?;
            let b = acc.balance.unwrap_or_default();
            eprintln!(
                "{} receive and {} change addresses, {} {U}",
                acc.addresses
                    .iter()
                    .filter(|r| r.chain == Chain::Receive)
                    .count(),
                acc.addresses
                    .iter()
                    .filter(|r| r.chain == Chain::Change)
                    .count(),
                kas(b.mature + b.pending)
            );
            Ok(())
        }
    }
}

async fn utxo(s: &Session, cmd: UtxoCommand) -> Result<()> {
    match cmd {
        UtxoCommand::List {
            target,
            format,
            sort,
            address,
            usd,
        } => {
            let (file, _) = s.open(target.wallet.as_deref(), true).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            let daa = s.view(&file).await?.daa_score.unwrap_or(0);
            let price = if usd { Some(price_usd().await?) } else { None };
            let mut rows: Vec<&UtxoRow> = acc
                .utxos
                .iter()
                .filter(|u| address.as_deref().is_none_or(|a| u.address == a.trim()))
                .collect();
            match sort {
                UtxoSortArg::Newest => rows.sort_by_key(|a| std::cmp::Reverse(a.block_daa_score)),
                UtxoSortArg::Oldest => rows.sort_by_key(|a| a.block_daa_score),
                UtxoSortArg::Largest => rows.sort_by_key(|a| std::cmp::Reverse(a.amount)),
                UtxoSortArg::Smallest => rows.sort_by_key(|a| a.amount),
            }
            if format == Format::Json {
                let rows: Vec<_> = rows
                    .iter()
                    .map(|u| json!({"outpoint": u.outpoint.to_string(), "address": u.address,
                                    "chain": u.chain.map(|(c, i)| format!("{} {i}", c.label())),
                                    "amount": u.amount, "block_daa_score": u.block_daa_score,
                                    "confirmations": daa.saturating_sub(u.block_daa_score),
                                    "coinbase": u.is_coinbase, "state": u.state.label(), "frozen": u.frozen,
                                    "label": u.label, "usd": price.map(|p| sompi_to_usd(u.amount, p))}))
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else {
                for u in &rows {
                    println!(
                        "{} | {} {U}{} | {}{} | {} confirmations | {} | {}{}",
                        u.outpoint,
                        kas(u.amount),
                        price
                            .map(|p| format!(" ({})", format_usd_exact(sompi_to_usd(u.amount, p))))
                            .unwrap_or_default(),
                        u.state.label(),
                        if u.frozen { " | frozen" } else { "" },
                        daa.saturating_sub(u.block_daa_score),
                        u.chain
                            .map(|(c, i)| format!("{} {i}", c.label()))
                            .unwrap_or_default(),
                        u.address,
                        u.label
                            .as_deref()
                            .map(|l| format!(" | {l}"))
                            .unwrap_or_default()
                    );
                }
                eprintln!(
                    "{} of {} UTXOs{}",
                    rows.len(),
                    acc.utxos.len(),
                    if acc.utxos_truncated {
                        " (truncated)"
                    } else {
                        ""
                    }
                );
            }
            Ok(())
        }
        UtxoCommand::Freeze {
            target,
            outpoints,
            address,
        } => freeze(s, target, outpoints, address, true).await,
        UtxoCommand::Unfreeze {
            target,
            outpoints,
            address,
        } => freeze(s, target, outpoints, address, false).await,
    }
}

async fn freeze(
    s: &Session,
    target: Target,
    outpoints: Vec<String>,
    address: Option<String>,
    frozen: bool,
) -> Result<()> {
    let mut outpoints = parse_outpoints(&outpoints)?;
    // An address's UTXOs come from the node.
    let (file, _) = s.open(target.wallet.as_deref(), address.is_some()).await?;
    let acc = s.account(&file, target.account.as_deref()).await?;
    if let Some(a) = &address {
        outpoints.extend(
            acc.utxos
                .iter()
                .filter(|u| u.address == a.trim())
                .map(|u| u.outpoint.clone()),
        );
        if outpoints.is_empty() {
            bail!("{a} holds no UTXOs of this account");
        }
    }
    let n = outpoints.len();
    s.reg.set_frozen(&file, &acc.id, outpoints, frozen).await?;
    eprintln!(
        "{} {n} UTXO{}",
        if frozen { "froze" } else { "unfroze" },
        if n == 1 { "" } else { "s" }
    );
    Ok(())
}

async fn send(s: &Session, args: SendArgs) -> Result<()> {
    let (file, secret) = s.open(args.target.wallet.as_deref(), true).await?;
    let acc = s.account(&file, args.target.account.as_deref()).await?;
    if acc.watch_only {
        bail!("a watch-only account can't send: make a PSKB with `x4kas-cli wallet pskb create`");
    }
    let draft = draft(s, &acc, &args).await?;
    execute(s, &file, &acc, draft, secret, args.yes).await
}

/// An amount argument in KAS, or in USD with `--usd`.
fn amount_arg(text: &str, price: Option<f64>) -> Result<u64> {
    match price {
        None => parse_amount(text),
        Some(p) => {
            let sompi = parse_send_amount(text, AmountUnit::Usd(Some(p)))?;
            eprintln!(
                "{} USD is {} {U} at {} per {U}",
                text.trim().trim_start_matches('$'),
                kas(sompi),
                format_usd_exact(p)
            );
            Ok(sompi)
        }
    }
}

/// The CoinGecko price, or why not.
async fn price_usd() -> Result<f64> {
    x4kas_core::rpc::market::fetch_price_usd()
        .await
        .map_err(|e| anyhow!("no USD price from CoinGecko: {e:#}"))
}

/// The draft of a send's arguments.
async fn draft(s: &Session, acc: &AccountView, args: &SendArgs) -> Result<SendDraft> {
    let price = if args.usd {
        Some(price_usd().await?)
    } else {
        None
    };
    let link = PaymentUri::parse(&args.address)?;
    if let Some(m) = &link.message {
        eprintln!("payment link message: {m}");
    }
    let amount = match (&args.amount, link.amount) {
        // A link's amount is in KAS: a typed one is checked against it in KAS, and
        // `--usd` (or `max`) can't stand in for it.
        (Some(_), Some(_)) if args.usd => {
            bail!("the payment link names its amount in {U}: leave out --usd and the amount")
        }
        (Some(a), Some(l)) if a.eq_ignore_ascii_case("max") => {
            bail!("the payment link asks for {} {U}, not everything", kas(l))
        }
        (Some(a), Some(l)) if parse_amount(a)? != l => {
            bail!(
                "the amount differs from the payment link's ({} {U})",
                kas(l)
            )
        }
        (Some(a), _) => a.clone(),
        (None, Some(l)) => kas(l),
        (None, None) => bail!("an amount is needed (or a payment link with one)"),
    };
    let target = if amount.eq_ignore_ascii_case("max") {
        if !args.more.is_empty() {
            bail!("`max` sends to one address only");
        }
        SendTarget::Max(link.address.clone())
    } else {
        // A link's amount is in KAS; a typed one follows --usd.
        let first = if args.amount.is_none() {
            parse_amount(&amount)?
        } else {
            amount_arg(&amount, price)?
        };
        let mut outputs = vec![(link.address.clone(), first)];
        for pair in args.more.chunks(2) {
            outputs.push((pair[0].clone(), amount_arg(&pair[1], price)?));
        }
        SendTarget::Outputs(outputs)
    };
    let coins = match (args.utxos.is_empty(), args.prefer) {
        (true, _) => CoinControl::Auto,
        (false, false) => CoinControl::Exactly(parse_outpoints(&args.utxos)?),
        (false, true) => CoinControl::Prefer(parse_outpoints(&args.utxos)?),
    };
    let payload = match &args.payload {
        Some(hex) => Some(decode_hex(hex)?),
        None => None,
    };
    let rates = s.reg.fee_rates().await.ok();
    let (fee_rate, priority_fee) = fee_rate(&args.fees, rates)?;
    Ok(SendDraft {
        account: acc.id.clone(),
        target,
        fee_rate,
        priority_fee,
        payload,
        coins,
    })
}

fn decode_hex(s: &str) -> Result<Vec<u8>> {
    let s = s.trim().as_bytes();
    let nibble = |c: u8| (c as char).to_digit(16);
    if !s.len().is_multiple_of(2) {
        bail!("the payload isn't hex");
    }
    s.chunks(2)
        .map(|pair| match (nibble(pair[0]), nibble(pair[1])) {
            (Some(hi), Some(lo)) => Ok((hi * 16 + lo) as u8),
            _ => Err(anyhow!("the payload isn't hex")),
        })
        .collect()
}

/// Preview, confirm and send a draft.
async fn execute(
    s: &Session,
    file: &str,
    acc: &AccountView,
    draft: SendDraft,
    secret: Secret,
    yes: bool,
) -> Result<()> {
    let preview = s.reg.estimate(file, &draft).await?;
    print_preview(file, acc, &draft, &preview);
    if !yes && !confirm("Send?")? {
        bail!("cancelled");
    }
    let view = s.view(file).await?;
    let has_passphrase = acc
        .key_id
        .as_ref()
        .and_then(|k| view.keys.iter().find(|kv| &kv.id == k))
        .is_some_and(|k| k.has_passphrase);
    let pass = passphrase(has_passphrase)?;
    let sent = s.reg.send(file, &draft, &preview, secret, pass).await?;
    for t in &sent.txids {
        println!("{t}");
    }
    if let Some(e) = sent.error {
        bail!(
            "only {} of {} transactions went out: {e}",
            sent.txids.len(),
            preview.transactions
        );
    }
    eprintln!(
        "submitted {} transaction{}, fees {} {U}",
        sent.txids.len(),
        if sent.txids.len() == 1 { "" } else { "s" },
        kas(sent.fees)
    );
    Ok(())
}

/// What a send does, on stderr.
fn print_preview(file: &str, acc: &AccountView, draft: &SendDraft, preview: &SendPreview) {
    eprintln!("from      {} ({file})", acc.display_name());
    // The outputs as generated: what gets signed.
    let max = matches!(draft.target, SendTarget::Max(_));
    for (a, v) in &preview.payments {
        eprintln!(
            "to        {a} | {} {U}{}",
            kas(*v),
            if max { " (max)" } else { "" }
        );
        eprintln!("check     {}", address_groups(a, 4).join(" "));
    }
    if matches!(draft.target, SendTarget::Consolidate) {
        eprintln!("to        the account's change address (consolidate)");
    }
    eprintln!("fees      {} {U}", kas(preview.fees));
    eprintln!(
        "inputs    {} UTXOs in {} transaction{}",
        preview.utxos,
        preview.transactions,
        if preview.transactions == 1 {
            ""
        } else {
            "s (compounding first)"
        }
    );
    for w in &preview.warnings {
        eprintln!("warning   {}", w.text());
    }
    if let Some(r) = &preview.privacy {
        for (warn, line) in r.lines() {
            eprintln!("{}   {line}", if warn { "privacy" } else { "       " });
        }
    }
}

/// A note on stderr for keys whose recovery phrase isn't backed up.
fn backup_note(view: &OpenWalletView) {
    for (i, k) in view.keys.iter().enumerate().filter(|(_, k)| !k.backed_up) {
        eprintln!(
            "note: key {} ({})'s recovery phrase isn't backed up: run `x4kas-cli wallet backup --key {}`",
            i + 1,
            k.name.as_deref().unwrap_or("unnamed"),
            i + 1
        );
    }
}

/// A note on stderr when the account's unused receive addresses pass the gap limit.
fn gap_note(acc: &AccountView) {
    if acc.receive_gap > GAP_LIMIT {
        eprintln!(
            "note: the last {} receive addresses were never used; wallets that stop scanning \
             after {GAP_LIMIT} empty addresses won't find funds sent past them",
            acc.receive_gap
        );
    }
}

async fn label(s: &Session, cmd: LabelCommand) -> Result<()> {
    match cmd {
        LabelCommand::List { wallet } => {
            let (file, _) = s.open(wallet.as_deref(), false).await?;
            let labels = s.view(&file).await?.labels;
            for (kind, map) in [
                ("address", &labels.addresses),
                ("tx", &labels.transactions),
                ("output", &labels.outputs),
            ] {
                for (key, label) in map {
                    println!("{kind} | {key} | {label}");
                }
            }
            Ok(())
        }
        LabelCommand::Set {
            wallet,
            kind,
            key,
            label,
        } => {
            let (file, _) = s.open(wallet.as_deref(), false).await?;
            s.reg.set_label(&file, kind.into(), &key, &label).await
        }
        LabelCommand::Rm { wallet, kind, key } => {
            let (file, _) = s.open(wallet.as_deref(), false).await?;
            s.reg.set_label(&file, kind.into(), &key, "").await
        }
        LabelCommand::Import { wallet, path } => {
            // Freezes need the accounts' UTXOs, from the node.
            let (file, _) = s.open(wallet.as_deref(), true).await?;
            let text =
                std::fs::read_to_string(&path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
            eprintln!("{}", s.reg.import_bip329(&file, &text).await?);
            Ok(())
        }
        LabelCommand::Export { wallet } => {
            let (file, _) = s.open(wallet.as_deref(), false).await?;
            print!("{}", s.reg.export_bip329(&file).await?);
            Ok(())
        }
    }
}

async fn message(s: &Session, cmd: MessageCommand) -> Result<()> {
    match cmd {
        MessageCommand::Sign {
            target,
            address,
            message,
        } => {
            let (file, secret) = s.open(target.wallet.as_deref(), false).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            let address = match address.or(acc.receive_address.clone()) {
                Some(a) => a,
                None => bail!("this account has no address to sign with"),
            };
            let pass = passphrase(needs_passphrase(s, &file, &acc).await?)?;
            let sig = s
                .reg
                .sign_message(&file, &acc.id, &address, &message, secret, pass)
                .await?;
            eprintln!("signed with {address}");
            println!("{sig}");
            Ok(())
        }
        MessageCommand::Verify {
            address,
            signature,
            message,
        } => {
            if x4kas_core::wallet::message::verify(&address, &message, &signature)? {
                println!("valid");
                Ok(())
            } else {
                bail!("the signature isn't valid for this address and message")
            }
        }
    }
}

/// Whether an account's key needs its BIP39 passphrase.
async fn needs_passphrase(s: &Session, file: &str, acc: &AccountView) -> Result<bool> {
    let view = s.view(file).await?;
    Ok(acc
        .key_id
        .as_ref()
        .and_then(|k| view.keys.iter().find(|kv| &kv.id == k))
        .is_some_and(|k| k.has_passphrase))
}

/// A bundle's text from a file, or stdin for `-`.
fn read_bundle(path: &std::path::Path) -> Result<String> {
    if path.as_os_str() == "-" {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
        Ok(text)
    } else {
        std::fs::read_to_string(path).map_err(|e| anyhow!("{}: {e}", path.display()))
    }
}

/// What a bundle does, every transaction's outputs marked as the account's own
/// (change) or not, on stderr.
fn print_bundle_summary(s: &PskbSummary) {
    let n = s.transactions.len();
    eprintln!(
        "bundle    {n} transaction{} | {} inputs ({} signed) | {} {U} in",
        if n == 1 { "" } else { "s" },
        s.inputs,
        s.signed_inputs,
        kas(s.input_total)
    );
    for (i, t) in s.transactions.iter().enumerate() {
        if n > 1 {
            eprintln!(
                "tx {}/{n}    {} {U} in | fee {} {U}",
                i + 1,
                kas(t.input_total),
                kas(t.fee)
            );
        }
        for o in &t.outputs {
            if o.own {
                eprintln!(
                    "change    {} | {} {U} (this account)",
                    o.shown(),
                    kas(o.amount)
                );
            } else {
                eprintln!("PAYS      {} | {} {U}", o.shown(), kas(o.amount));
                if let Some(address) = &o.address {
                    eprintln!("check     {}", address_groups(address, 4).join(" "));
                }
            }
        }
    }
    eprintln!("fees      {} {U}", kas(s.fees));
    if s.foreign_inputs > 0 {
        eprintln!(
            "warning   {} inputs aren't this account's",
            s.foreign_inputs
        );
    }
}

fn bundle_of(done: PskbDone) -> Result<(String, PskbSummary)> {
    match done {
        PskbDone::Bundle { text, summary } => Ok((text, summary)),
        PskbDone::Broadcast { .. } => bail!("not a bundle"),
    }
}

async fn pskb(s: &Session, cmd: PskbCommand) -> Result<()> {
    match cmd {
        PskbCommand::Create(args) => {
            let (file, _) = s.open(args.target.wallet.as_deref(), true).await?;
            let acc = s.account(&file, args.target.account.as_deref()).await?;
            let draft = draft(s, &acc, &args).await?;
            let preview = s.reg.estimate(&file, &draft).await?;
            print_preview(&file, &acc, &draft, &preview);
            let (text, _) = bundle_of(s.reg.pskb_create(&file, &draft, &preview).await?)?;
            println!("{text}");
            eprintln!(
                "unsigned: sign it with `x4kas-cli wallet pskb sign <file>` where the key is"
            );
            Ok(())
        }
        PskbCommand::Show { target, file: path } => {
            let text = read_bundle(&path)?;
            let (file, _) = s.open(target.wallet.as_deref(), false).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            let (_, summary) = bundle_of(s.reg.pskb_read(&file, &acc.id, &text)?)?;
            print_bundle_summary(&summary);
            println!(
                "{}",
                if summary.is_signed() {
                    "signed"
                } else {
                    "unsigned"
                }
            );
            Ok(())
        }
        PskbCommand::Sign {
            target,
            file: path,
            yes,
        } => {
            let text = read_bundle(&path)?;
            let (file, secret) = s.open(target.wallet.as_deref(), false).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            let (_, summary) = bundle_of(s.reg.pskb_read(&file, &acc.id, &text)?)?;
            print_bundle_summary(&summary);
            if let Some(why) = summary.refusal() {
                bail!("refusing to sign: {why}");
            }
            // The bundle may come in on stdin: ask on the terminal.
            if !yes && !confirm_on_tty("Sign it?")? {
                bail!("cancelled");
            }
            let pass = passphrase(needs_passphrase(s, &file, &acc).await?)?;
            let (signed, summary) = bundle_of(
                s.reg
                    .pskb_sign(&file, &acc.id, &text, &summary, secret, pass)
                    .await?,
            )?;
            println!("{signed}");
            eprintln!(
                "signed {} of {} inputs",
                summary.signed_inputs, summary.inputs
            );
            Ok(())
        }
        PskbCommand::Broadcast {
            target,
            file: path,
            yes,
        } => {
            let text = read_bundle(&path)?;
            let (file, _) = s.open(target.wallet.as_deref(), true).await?;
            let acc = s.account(&file, target.account.as_deref()).await?;
            let (_, summary) = bundle_of(s.reg.pskb_read(&file, &acc.id, &text)?)?;
            print_bundle_summary(&summary);
            if !yes && !confirm_on_tty("Broadcast?")? {
                bail!("cancelled");
            }
            match s
                .reg
                .pskb_broadcast(&file, &acc.id, &text, &summary)
                .await?
            {
                PskbDone::Broadcast { txids, error } => {
                    for t in &txids {
                        println!("{t}");
                    }
                    match error {
                        Some(e) => bail!(
                            "only {} of {} transactions went out: {e}",
                            txids.len(),
                            summary.transactions.len()
                        ),
                        None => Ok(()),
                    }
                }
                PskbDone::Bundle { .. } => bail!("nothing was broadcast"),
            }
        }
    }
}

async fn speed_up(
    s: &Session,
    target: Target,
    txid: &str,
    fee_rate: Option<f64>,
    yes: bool,
) -> Result<()> {
    let (file, secret) = s.open(target.wallet.as_deref(), true).await?;
    let acc = s.account(&file, target.account.as_deref()).await?;
    let rate = match fee_rate {
        Some(r) => r,
        None => s.reg.fee_rates().await?.priority.max(1.0) * 2.0,
    };
    let (quote, _) = s
        .reg
        .speed_up(&file, &acc.id, txid, rate, None, None)
        .await?;
    // The payments as the wallet recorded them: what the replacement keeps and signs.
    for (a, v) in &quote.payments {
        eprintln!("to        {a} | {} {U}", kas(*v));
        eprintln!("check     {}", address_groups(a, 4).join(" "));
    }
    if quote.payments.is_empty() {
        eprintln!("to        the account's change address");
    }
    eprintln!("fee rate  {rate:.2} sompi/gram");
    eprintln!(
        "fees      {} {U} now, {} {U} after",
        kas(quote.old_fees),
        kas(quote.new_fees)
    );
    if !yes && !confirm("Replace it?")? {
        bail!("cancelled");
    }
    let pass = passphrase(needs_passphrase(s, &file, &acc).await?)?;
    let (_, replaced) = s
        .reg
        .speed_up(
            &file,
            &acc.id,
            txid,
            rate,
            Some((secret, pass)),
            Some(quote),
        )
        .await?;
    if let Some(t) = replaced {
        println!("{t}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_hex_refuses_what_isnt_hex_without_panicking() {
        assert_eq!(decode_hex(" 00ff7A ").unwrap(), vec![0, 255, 0x7a]);
        assert!(decode_hex("ab€c").is_err());
        assert!(decode_hex("+f").is_err());
        assert!(decode_hex("abc").is_err());
    }
}
