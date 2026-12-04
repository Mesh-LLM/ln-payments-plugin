//! Bitcoin bonds. A seller locks bitcoin in an output that only its bond key
//! can spend, and only after a CLTV lock, bound to this node. It
//! publishes a proof of that output as peer evidence, and Mesh routes a
//! buyer only to sellers whose proof this plugin accepts.
//!
//! Every bond the seller locks is kept, so a payment to any of their
//! addresses stays recoverable, however late it arrives. The newest bond a
//! confirmed payment of its amount proves is the one published, and a newer
//! one takes its place once proven. A proof stays accepted after its lock
//! passes, so nothing renews the bond.
//! `bond_exit` sweeps every bond whose lock has passed back in one
//! transaction, the published one too, as its proof stays accepted after
//! the sweep; repeating it replaces a sweep that has not confirmed at a
//! higher fee.
mod esplora;
pub mod evidence;
mod exit;
mod script;

use anyhow::{Context, Result, ensure};
use bitcoin::{
    Address, Network, OutPoint, ScriptBuf, Transaction,
    address::NetworkUnchecked,
    consensus,
    key::{Keypair, Secp256k1},
};
use esplora::{Chain, Esplora};
use evidence::{Evidence, Requirement};
use mesh_llm_payments::{
    service::PaymentService,
    wallet::{PayError, WalletProvider},
};
use mesh_llm_plugin::{
    PluginContext,
    peer_evidence::{PeerEvidenceVerificationRequest, PeerEvidenceVerificationResult},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const NAMESPACE: &str = "bitcoin.bond.v1";
pub const VERIFIER_HANDLER: &str = "verify_peer_evidence";

const STATE_FILE: &str = "bond.json";
const KEY_FILE: &str = "bond-key";

/// The confirmation target of a sweep, in blocks.
const TARGET_BLOCKS: u16 = 6;
/// A sweep may pay at most a tenth of what it spends in fees: a wrong
/// estimate or a mistyped rate must not spend the bond, which can wait for
/// fees to drop.
const MAX_FEE_DIVISOR: u64 = 10;
/// The least a bond holds: sweeping it back, about 130 vB, then costs at
/// most a tenth of it at 1 sat/vB.
const MIN_BOND_SAT: u64 = 1_500;
/// How long a verdict on a proof stands before Mesh asks again: the longest
/// a host keeps one. The verdict depends only on the proof and this
/// plugin's configuration, which cannot change before the plugin restarts,
/// and a restart discards every verdict; new evidence is checked at once.
const VERDICT_SECONDS: u64 = 365 * 24 * 60 * 60;
const MAX_LOCK_SECONDS: u64 = 5 * 365 * 24 * 60 * 60;
/// Added to the lock a seller asks for, so a bond that confirms late, or in
/// a block whose time runs ahead, still meets the same requirement.
const CONFIRMATION_BUFFER_SECONDS: u64 = 24 * 60 * 60;
/// Above these, a bond is locked only with `"confirm": true`, so a typo does
/// not lock a fortune, or lock it for years.
const CONFIRM_ABOVE_SAT: u64 = 1_000_000;
const CONFIRM_ABOVE_SECONDS: u64 = 365 * 24 * 60 * 60;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub network: Network,
    /// Esplora servers this seller's bond uses, tried in order; public ones
    /// when empty. Verifying other bonds never uses them.
    pub esplora: Vec<String>,
    /// What another provider's bond needs for this node to route to it.
    pub providers: Requirement,
    /// What `bond_lock` locks unless told otherwise: by default the default
    /// requirement plus a confirmation buffer on the lock, whatever
    /// `providers` is set to.
    pub amount_sat: u64,
    pub lock_seconds: u64,
}

impl Default for Config {
    fn default() -> Self {
        let providers = Requirement::default();
        Self {
            network: Network::Bitcoin,
            esplora: Vec::new(),
            amount_sat: providers.minimum_amount_sat,
            lock_seconds: providers.minimum_lock_seconds + CONFIRMATION_BUFFER_SECONDS,
            providers,
        }
    }
}

impl Config {
    /// Whether nothing is set, so the config file can leave it out and
    /// follow the code's defaults.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.providers.minimum_amount_sat > 0,
            "a provider bond requirement needs a positive amount"
        );
        // A shorter lock would cost no time; a longer one no seller could
        // lock for.
        ensure!(
            (86_400..=MAX_LOCK_SECONDS - CONFIRMATION_BUFFER_SECONDS)
                .contains(&self.providers.minimum_lock_seconds),
            "a provider bond requirement must lock for between a day and five years \
             less a day"
        );
        validate_lock(self.amount_sat, self.lock_seconds)
    }
}

fn validate_lock(amount_sat: u64, lock_seconds: u64) -> Result<()> {
    ensure!(
        amount_sat >= MIN_BOND_SAT,
        "amount_sat must be at least {MIN_BOND_SAT}"
    );
    ensure!(
        (86_400..=MAX_LOCK_SECONDS).contains(&lock_seconds),
        "lock_seconds must be between 86400 (a day) and {MAX_LOCK_SECONDS} (five years)"
    );
    Ok(())
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// `seconds` in whole days, rounded down.
fn days(seconds: u64) -> u64 {
    seconds / 86_400
}

/// When `lock` passes, as seen at `now`.
fn unlock_time(lock: u32, now: u64) -> String {
    let (amount, unit) = match u64::from(lock).saturating_sub(now) {
        left if left >= 2 * 86_400 => (left.div_ceil(86_400), "days"),
        left if left >= 2 * 3600 => (left.div_ceil(3600), "hours"),
        left if left > 60 => (left.div_ceil(60), "minutes"),
        _ => (1, "minute"),
    };
    format!(
        "in about {amount} {unit}, at {} (Unix time {lock})",
        utc(lock)
    )
}

/// `time`, Unix seconds, as a UTC date and time to the minute.
fn utc(time: u32) -> String {
    let time = u64::from(time);
    let (days, seconds) = (time / 86_400, time % 86_400);
    // Days since 1970 to a civil date (Howard Hinnant's algorithm).
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        seconds / 3600,
        seconds % 3600 / 60
    )
}

impl Config {
    /// Decides another provider's bond from configuration alone.
    pub fn verify_peer(
        &self,
        request: &PeerEvidenceVerificationRequest,
    ) -> PeerEvidenceVerificationResult {
        // A bond holds in any mesh, so the mesh ID does not matter.
        let verdict = match request.evidence.get("v") {
            // A later version may add fields, which the strict parse refuses.
            Some(v) if *v != evidence::VERSION => {
                Err(anyhow::anyhow!("unsupported bond proof version"))
            }
            _ => serde_json::from_value::<Evidence>(request.evidence.clone())
                .context("malformed bond proof")
                .and_then(|evidence| {
                    evidence::verify(&evidence, &request.node_id, self.network, &self.providers)
                }),
        };
        PeerEvidenceVerificationResult {
            accepted: verdict.is_ok(),
            valid_until: now() + VERDICT_SECONDS,
            reason: verdict.err().map(|error| format!("{error:#}")),
        }
    }
}

/// Bond operator commands, sent through the `control` operation. Bonds are
/// numbered from 1 in the order they were locked.
#[derive(Debug, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    BondStatus,
    /// Make sure the node has a bond, locking one if none is in use.
    BondLock(Lock),
    /// Sweep every output of every bond whose lock has passed to
    /// `address`, the wallet's own by default, in one transaction. Repeated
    /// while that sweep has not confirmed, it replaces it at a higher fee
    /// rate, to the same destination unless `address` names another.
    BondExit {
        #[serde(default)]
        address: Option<String>,
        /// The current estimate by default.
        #[serde(default)]
        fee_rate_sat_vb: Option<u64>,
    },
}

/// What `bond_lock` is asked for.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Lock {
    pub amount_sat: Option<u64>,
    pub lock_seconds: Option<u64>,
    /// Whether the wallet pays the bond's address; by default, when it can
    /// send on-chain. Otherwise the operator pays it.
    pub fund_from_wallet: Option<bool>,
    /// Needed to lock more than `CONFIRM_ABOVE_SAT`, or for longer than
    /// `CONFIRM_ABOVE_SECONDS`, and for a first bond beside a bond key.
    pub confirm: bool,
    /// Locks a new bond even while one is in use.
    pub new: bool,
}

impl Command {
    /// Whether `command` names a bond command rather than a payment one.
    pub fn is_bond(command: &Value) -> bool {
        command["command"]
            .as_str()
            .is_some_and(|name| name.starts_with("bond_"))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct State {
    /// Every bond locked, oldest first. None is dropped, so a payment to any
    /// of them stays recoverable.
    #[serde(default)]
    bonds: Vec<Bond>,
}

impl State {
    /// What `node_id` publishes: the newest proof of a bond bound to it,
    /// whatever it locks, as a bond is locked to take the place of those
    /// before it. A proof stays valid after its bond is swept, so it is
    /// kept.
    fn proof(&self, node_id: &str) -> Option<(usize, &Evidence)> {
        self.proofs()
            .find(|(_, bond, _)| bond.node_id.eq_ignore_ascii_case(node_id))
            .map(|(id, _, evidence)| (id, evidence))
    }

    /// The newest proof of any node's bond, locked with the bond key.
    fn newest_proof(&self) -> Option<(usize, &Evidence)> {
        self.proofs().next().map(|(id, _, evidence)| (id, evidence))
    }

    fn proofs(&self) -> impl Iterator<Item = (usize, &Bond, &Evidence)> {
        self.bonds
            .iter()
            .enumerate()
            .rev()
            .filter_map(|(index, bond)| Some((index + 1, bond, bond.evidence.as_ref()?)))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Bond {
    node_id: String,
    lock: u32,
    amount_sat: u64,
    /// Makes the wallet's payment of this bond safe to repeat.
    payment_id: String,
    /// Set once a payment proved it.
    evidence: Option<Evidence>,
    /// Who pays it.
    funding: Funding,
    /// When it was locked, Unix seconds.
    locked_at: u64,
}

/// Who pays a bond, and what the wallet answered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Funding {
    /// The operator pays it from any wallet.
    Operator,
    /// The wallet pays it, as its `payment_id`, which it pays only once
    /// however often it is asked; recorded before it is first asked. The
    /// plugin never decides on its own that the wallet did not pay: only the
    /// operator moves on, by paying the address or locking a new bond.
    Wallet,
}

/// The bond output a proof shows.
fn bonded(evidence: &Evidence) -> Result<script::Prevout> {
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD.decode(&evidence.tx)?;
    let tx: Transaction = consensus::deserialize(&bytes)?;
    let output = tx
        .output
        .get(evidence.vout as usize)
        .context("the proof lacks the bond's output")?;
    Ok(script::Prevout {
        outpoint: OutPoint::new(tx.compute_txid(), evidence.vout),
        value_sat: output.value.to_sat(),
    })
}

/// What decides where one bond stands.
struct BondView<'a> {
    id: usize,
    bond: &'a Bond,
    /// What its address holds, if a server listed it.
    listed: Option<&'a [esplora::Utxo]>,
    unlocked: bool,
    /// The published bond.
    published: Option<usize>,
    /// This node.
    node_id: Option<&'a str>,
    /// Whether a sweep waiting to confirm spends an output of it.
    sweeping: bool,
}

/// Where a bond stands; the README says what each state calls for.
fn bond_state(view: BondView<'_>) -> &'static str {
    let BondView {
        id,
        bond,
        listed,
        unlocked,
        published,
        node_id,
        sweeping,
    } = view;
    if unlocked {
        return unlocked_state(listed, sweeping);
    }
    if node_id.is_some_and(|node_id| !node_id.eq_ignore_ascii_case(&bond.node_id)) {
        return "other_node";
    }
    if published == Some(id) {
        return "published";
    }
    if published.is_some_and(|published| published > id) {
        return "superseded";
    }
    let Some(utxos) = listed else {
        return "unknown";
    };
    let full = |utxo: &&esplora::Utxo| utxo.value >= bond.amount_sat;
    if utxos.is_empty() {
        "awaiting_payment"
    } else if utxos.iter().filter(full).any(|utxo| utxo.status.confirmed) {
        "confirmed"
    } else if utxos.iter().any(|utxo| full(&utxo)) {
        "unconfirmed"
    } else {
        "underpaid"
    }
}

/// How long a bond command waits for the wallet to open. The host gives a
/// command 30 s, and an open waits up to 90 s for a wallet plugin to start,
/// as on a node that has none.
const WALLET_WAIT: std::time::Duration =
    std::time::Duration::from_millis(if cfg!(test) { 100 } else { 10_000 });

/// The wallet, if it opens within [`WALLET_WAIT`].
async fn wallet(service: &PaymentService) -> Result<&std::sync::Arc<dyn WalletProvider>> {
    tokio::time::timeout(WALLET_WAIT, service.wallet())
        .await
        .map_err(|_| anyhow::anyhow!("no wallet opened in time"))?
}

/// Asks the wallet to pay `bond`, as its payment ID, which it pays at most
/// once: the transaction it reported, or why it did not say it paid.
async fn pay(
    wallet: &dyn WalletProvider,
    bond: &Bond,
    address: &Address,
) -> (Option<String>, Option<String>) {
    match wallet
        .pay_onchain(&bond.payment_id, &address.to_string(), bond.amount_sat)
        .await
    {
        Ok(payment) => (payment.txid, None),
        Err(PayError::NotSubmitted(error) | PayError::Uncertain(error)) => {
            (None, Some(format!("{error:#}")))
        }
    }
}

/// The state of a bond whose lock has passed, from what its address
/// `listed`, and whether a sweep waiting to confirm takes funds from it:
/// `unlocked` while it holds what bond_exit can sweep, or a payment yet to
/// confirm, and `empty` once only dust, too little to sweep, or nothing is
/// left.
fn unlocked_state(listed: Option<&[esplora::Utxo]>, sweeping: bool) -> &'static str {
    if sweeping {
        return "sweeping";
    }
    let Some(utxos) = listed else {
        return "unknown";
    };
    if exit::sweepable_sat(utxos) > 0 || exit::unconfirmed(utxos) > 0 {
        "unlocked"
    } else {
        "empty"
    }
}

/// The newest bond in use: bound to `node_id`, and proven or still locked.
fn in_use(state: &State, node_id: &str, now: u64) -> Option<usize> {
    (1..=state.bonds.len()).rev().find(|id| {
        let bond = &state.bonds[id - 1];
        bond.node_id.eq_ignore_ascii_case(node_id)
            && (bond.evidence.is_some() || now < u64::from(bond.lock))
    })
}

/// This node's own bonds.
pub struct Bonds {
    config: Config,
    directory: PathBuf,
    /// Held only to read or change the state, never across a chain call,
    /// so a slow chain server makes no bond command wait.
    state: tokio::sync::Mutex<State>,
    node_id: std::sync::Mutex<Option<String>>,
    context: std::sync::OnceLock<PluginContext<'static>>,
    chain: std::sync::OnceLock<std::sync::Arc<dyn Chain>>,
    /// The evidence the host holds for this node; `None` until it is known.
    published: std::sync::Mutex<Option<Option<Evidence>>>,
    /// Why the last try to prove a bond newer than the published one failed.
    unproven: std::sync::Mutex<Option<String>>,
    /// Why the last try to publish the proof failed.
    unpublished: std::sync::Mutex<Option<String>>,
    wake: std::sync::Arc<tokio::sync::Notify>,
    /// Seconds added to the clock; tests step through a lock with it.
    #[cfg(test)]
    skew: std::sync::atomic::AtomicU64,
}

impl Bonds {
    pub fn new(config: Config, directory: &Path) -> Result<Self> {
        let path = directory.join(STATE_FILE);
        // A state file that does not parse stops the plugin: starting
        // without the bonds it records would let the next save erase them,
        // and with them the locks their addresses need.
        let state = if path.exists() {
            serde_json::from_slice(&std::fs::read(&path)?)
                .with_context(|| format!("read {}", path.display()))?
        } else {
            State::default()
        };
        Ok(Self {
            config,
            directory: directory.to_owned(),
            state: tokio::sync::Mutex::new(state),
            node_id: Default::default(),
            context: Default::default(),
            chain: Default::default(),
            published: Default::default(),
            unproven: Default::default(),
            unpublished: Default::default(),
            wake: Default::default(),
            #[cfg(test)]
            skew: Default::default(),
        })
    }

    /// Attach the host connection that shares this node's identity and
    /// publishes its evidence.
    pub fn attach(&self, context: PluginContext<'static>) {
        let _ = self.context.set(context);
        self.wake.notify_one();
    }

    /// Reads this node's identity from the host until it has it, so one
    /// failed read is tried again on the next tick.
    async fn identify(&self) -> Result<()> {
        let Some(context) = self.context.get() else {
            return Ok(());
        };
        if self.node_id.lock().unwrap().is_some() {
            return Ok(());
        }
        let bundle: Value = context
            .request_host("ReadIdentityBundle", json!({}))
            .await
            .context("read node identity for bonds")?;
        let node_id = bundle["node_endpoint_id"]
            .as_str()
            .context("the identity bundle has no node_endpoint_id")?;
        self.set_node_id(Some(node_id.to_owned()));
        Ok(())
    }

    fn set_node_id(&self, node_id: Option<String>) {
        *self.node_id.lock().unwrap() = node_id.map(|id| id.to_lowercase());
    }

    fn node_id(&self) -> Result<String> {
        self.node_id
            .lock()
            .unwrap()
            .clone()
            .context("the host has not shared this node's identity yet; try again in a few seconds")
    }

    /// Esplora, connected on first use so a node that never bonds never
    /// reaches it.
    fn chain(&self) -> Result<&dyn Chain> {
        if let Some(chain) = self.chain.get() {
            return Ok(&**chain);
        }
        let esplora: std::sync::Arc<dyn Chain> =
            std::sync::Arc::new(Esplora::new(if self.config.esplora.is_empty() {
                esplora::default_servers(self.config.network)
            } else {
                self.config.esplora.clone()
            })?);
        Ok(&**self.chain.get_or_init(|| esplora))
    }

    fn save(&self, state: &State) -> Result<()> {
        self.write(STATE_FILE, &serde_json::to_vec_pretty(state)?)
    }

    /// Replaces the file `name` in the state directory whole, so a crash
    /// leaves the old one or the new one.
    fn write(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let path = self.directory.join(name);
        let temporary = self.directory.join(format!("{name}.tmp"));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        // The key must stay private, and nobody else needs the state.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temporary)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, &path)?;
        // The rename lasts only once the directory is synced.
        #[cfg(unix)]
        std::fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    /// The bond key, created on first use. It alone can spend the bonds, so
    /// it must be backed up with the rest of the payment state.
    fn keypair(&self, create: bool) -> Result<Option<Keypair>> {
        let secp = Secp256k1::new();
        let path = self.directory.join(KEY_FILE);
        if path.exists() {
            let secret = hex::decode(std::fs::read_to_string(&path)?.trim())?;
            return Ok(Some(Keypair::from_seckey_slice(&secp, &secret)?));
        }
        if !create {
            return Ok(None);
        }
        let keypair = Keypair::new(&secp, &mut bitcoin::secp256k1::rand::thread_rng());
        self.write(KEY_FILE, hex::encode(keypair.secret_bytes()).as_bytes())?;
        Ok(Some(keypair))
    }

    fn required_keypair(&self) -> Result<Keypair> {
        self.keypair(false)?
            .context("bond-key is missing; restore it from the backup of bond.json")
    }

    fn now(&self) -> u64 {
        let now = now();
        #[cfg(test)]
        let now = now + self.skew.load(std::sync::atomic::Ordering::Relaxed);
        now
    }

    /// The output script `bond` is paid to.
    fn script_pubkey(&self, bond: &Bond) -> Result<ScriptBuf> {
        let key = self.required_keypair()?.x_only_public_key().0;
        script::bond_script_pubkey(key, bond.lock, &bond.node_id)
    }

    fn address(&self, bond: &Bond) -> Result<Address> {
        Ok(Address::from_script(
            &self.script_pubkey(bond)?,
            self.config.network,
        )?)
    }

    /// The output script of `address`, which must be on this network.
    fn script_of(&self, address: &str) -> Result<ScriptBuf> {
        Ok(address
            .parse::<Address<NetworkUnchecked>>()
            .with_context(|| format!("{address} is not a Bitcoin address"))?
            .require_network(self.config.network)
            .with_context(|| {
                format!(
                    "{address} is not an address on {}, this node's network",
                    self.config.network
                )
            })?
            .script_pubkey())
    }

    pub async fn control(&self, command: Command, service: &PaymentService) -> Result<Value> {
        let answer = match command {
            Command::BondStatus => self.status().await?,
            Command::BondLock(asked) => self.lock(service, asked).await?,
            Command::BondExit {
                address,
                fee_rate_sat_vb,
            } => self.exit(service, address, fee_rate_sat_vb).await?,
        };
        self.wake.notify_one();
        Ok(answer)
    }

    /// Makes sure the node has a bond: whether it locked one, the bond in
    /// use, the transaction a wallet reported paying it, and what to know.
    async fn lock(&self, service: &PaymentService, asked: Lock) -> Result<Value> {
        // A proof the host cannot carry backs nothing, so nothing is locked.
        if let Some(context) = self.context.get() {
            ensure!(
                context.host_supports(mesh_llm_plugin::peer_evidence::HOST_CAPABILITY),
                "the host does not carry peer evidence; update mesh-llm"
            );
        }
        let node_id = self.node_id()?;
        // Checked before the first key is made, so a node ID no bond can be
        // bound to leaves no key behind either.
        ensure!(
            hex::decode(&node_id).is_ok_and(|node| node.len() == 32),
            "node ID must be 32 bytes of hex"
        );
        // bond_lock makes sure this node has a bond: while one is in use, it
        // locks nothing unless asked for a new one, and says how that one
        // stands, before anything else can refuse. So repeating it, as after
        // a slow answer or a restart, neither pays twice nor adds a bond.
        if !asked.new {
            let snapshot = self.state.lock().await.clone();
            if let Some(id) = in_use(&snapshot, &node_id, self.now()) {
                return self
                    .report_in_use(service, &asked, id, &snapshot, &node_id)
                    .await;
            }
        }
        let amount_sat = asked.amount_sat.unwrap_or(self.config.amount_sat);
        let lock_seconds = asked.lock_seconds.unwrap_or(self.config.lock_seconds);
        validate_lock(amount_sat, lock_seconds)?;
        ensure!(
            asked.confirm
                || (amount_sat <= CONFIRM_ABOVE_SAT && lock_seconds <= CONFIRM_ABOVE_SECONDS),
            "a bond of {amount_sat} sat for {} days needs confirm: true",
            days(lock_seconds)
        );
        let wallet = match asked.fund_from_wallet {
            Some(false) => None,
            fund => {
                let wallet = wallet(service).await.map_err(|error| {
                    anyhow::anyhow!(
                        "the wallet is unavailable ({error:#}); pass fund_from_wallet: false to \
                         pay the bond yourself"
                    )
                })?;
                let onchain = wallet.features().onchain;
                ensure!(
                    onchain || fund.is_none(),
                    "the wallet cannot send on-chain; pass fund_from_wallet: false to pay the \
                     bond yourself"
                );
                onchain.then_some(wallet)
            }
        };
        let mut state = self.state.lock().await;
        // A key without bonds may be one whose bond.json was lost, whose
        // bonds a new first bond would hide.
        ensure!(
            asked.confirm || !state.bonds.is_empty() || self.keypair(false)?.is_none(),
            "bond-key exists but bond.json has no bonds; restore bond.json, or pass confirm: true"
        );
        // Another bond_lock may have locked one since the look above.
        if !asked.new
            && let Some(id) = in_use(&state, &node_id, self.now())
        {
            anyhow::bail!("bond {id} was just locked by another bond_lock; see bond_status");
        }
        // Bonds already locked need the key they were locked with, so a key
        // is created only for the first bond; a missing one stops the
        // address below.
        if state.bonds.is_empty() {
            self.keypair(true)?;
        }
        // The lock asked for, or the next second no other bond has, so each
        // bond has its own address.
        let now = self.now();
        let mut lock = now + lock_seconds;
        while state.bonds.iter().any(|bond| u64::from(bond.lock) == lock) {
            lock += 1;
        }
        let bond = Bond {
            node_id,
            lock: u32::try_from(lock).context("bond lock beyond 2106")?,
            amount_sat,
            payment_id: hex::encode(bitcoin::secp256k1::rand::random::<[u8; 32]>()),
            evidence: None,
            locked_at: now,
            // Recorded before the wallet is asked, so neither a restart nor a
            // slow answer leaves it looking unpaid.
            funding: if wallet.is_some() {
                Funding::Wallet
            } else {
                Funding::Operator
            },
        };
        // A bond is never dropped, so one without an address must not be kept.
        let address = self.address(&bond)?;
        let mut next = state.clone();
        next.bonds.push(bond.clone());
        self.save(&next)?;
        *state = next;
        let id = state.bonds.len();
        drop(state);
        // A new address holds nothing yet, so the wallet pays without asking
        // the chain.
        let Some(wallet) = wallet else {
            return self
                .lock_answer(true, id, "awaiting_payment", None, None)
                .await;
        };
        // The bond is locked whatever the wallet answers, so the answer says
        // so; asked again, the wallet never pays twice.
        let (txid, wallet_error) = pay(&**wallet, &bond, &address).await;
        self.lock_answer(true, id, "awaiting_payment", txid, wallet_error)
            .await
    }

    /// What `bond_lock` answers of bond `id`, in use, having locked
    /// nothing. An unpaid one the wallet pays is asked about again, under
    /// its payment ID, which the wallet pays at most once.
    async fn report_in_use(
        &self,
        service: &PaymentService,
        asked: &Lock,
        id: usize,
        state: &State,
        node_id: &str,
    ) -> Result<Value> {
        let bond = &state.bonds[id - 1];
        let address = self.address(bond)?;
        let listed = async { self.chain()?.utxos(&address.to_string()).await }
            .await
            .ok();
        let unlocked = self.now() >= u64::from(bond.lock);
        let (sweeping, _) = self
            .waiting_at(id, Some(&address.to_string()), unlocked, &mut Vec::new())
            .await;
        let kind = bond_state(BondView {
            id,
            bond,
            listed: listed.as_deref(),
            unlocked,
            published: state.proof(node_id).map(|(id, _)| id),
            node_id: Some(node_id),
            sweeping,
        });
        // The wallet is opened only to ask about a payment it may have made,
        // so one that is down does not hide the rest of the answer.
        let (mut txid, mut wallet_error) = (None, None);
        if bond.funding == Funding::Wallet
            && bond.evidence.is_none()
            && !matches!(kind, "unconfirmed" | "confirmed")
            // Its lock may pass while the chain is asked.
            && !unlocked
            && asked.fund_from_wallet != Some(false)
        {
            // Refused or not, an answer is about this ask alone: an earlier
            // one may have paid, so the bond stays the wallet's.
            (txid, wallet_error) = match wallet(service).await {
                Ok(wallet) => pay(&**wallet, bond, &address).await,
                Err(error) => (None, Some(format!("{error:#}"))),
            };
        }
        self.lock_answer(false, id, kind, txid, wallet_error).await
    }

    /// What bond_lock answers of bond `id`, in `kind` of state: whether it
    /// locked it, the transaction a wallet reported paying it, and why the
    /// wallet could not be asked.
    async fn lock_answer(
        &self,
        locked: bool,
        id: usize,
        kind: &str,
        txid: Option<String>,
        wallet_error: Option<String>,
    ) -> Result<Value> {
        let state = self.state.lock().await;
        let bond = &state.bonds[id - 1];
        // The default requirement is only a yardstick here: a bond below it
        // is locked and, once paid, published all the same. A payment
        // confirms some time after it is sent, so a day is left for that.
        let default = Requirement::default();
        let meets_default = bond.amount_sat >= default.minimum_amount_sat
            && u64::from(bond.lock).saturating_sub(bond.locked_at)
                >= default.minimum_lock_seconds + CONFIRMATION_BUFFER_SECONDS;
        // Earlier bonds whose lock has not passed lock their funds beside
        // this one, if paid.
        let now = self.now();
        let still_locked: Vec<_> = (1..id)
            .filter(|earlier| now < u64::from(state.bonds[earlier - 1].lock))
            .collect();
        Ok(json!({
            "locked": locked,
            "bond": {
                "id": id,
                "address": self.address(bond)?.to_string(),
                "amount_sat": bond.amount_sat,
                "unlock_at_ms": u64::from(bond.lock) * 1000,
                "state": kind,
                "funding": bond.funding,
                "meets_default_requirement": meets_default,
            },
            "txid": txid,
            "wallet_error": wallet_error,
            "still_locked_ids": still_locked,
            // Only a new bond changes the files.
            "back_up": locked.then(|| [self.directory.join(KEY_FILE), self.directory.join(STATE_FILE)]),
        }))
    }

    /// What is wrong with the bond key: `key_missing` or `key_unreadable`
    /// while bonds are recorded, `key_without_bonds`, or `key_mismatch`, not
    /// the published bond's.
    fn key_warnings(&self, state: &State, proof: Option<(usize, &Evidence)>) -> Vec<&'static str> {
        let warning = match self.keypair(false) {
            Err(_) if !state.bonds.is_empty() => Some("key_unreadable"),
            Ok(None) if !state.bonds.is_empty() => Some("key_missing"),
            Ok(Some(_)) if state.bonds.is_empty() => Some("key_without_bonds"),
            Ok(Some(key))
                if proof.is_some_and(|(_, proof)| proof.key != key.x_only_public_key().0) =>
            {
                Some("key_mismatch")
            }
            _ => None,
        };
        warning.into_iter().collect()
    }

    pub async fn status(&self) -> Result<Value> {
        let state = self.state.lock().await.clone();
        let published = self.published.lock().unwrap().clone();
        let node_id = self.node_id.lock().unwrap().clone();
        let proof = node_id.as_deref().and_then(|node_id| state.proof(node_id));
        let proven_id = proof.map(|(id, _)| id);
        let now = self.now();
        let (mut locked_sat, mut unlocked_sat) = (0u64, 0u64);
        let mut bonds = Vec::new();
        let mut waiting = Vec::new();
        for (index, bond) in state.bonds.iter().enumerate() {
            let id = index + 1;
            // Without the bond key there is no address, but the rest of the
            // bond still shows.
            let address = self.address(bond).map(|address| address.to_string());
            // What the chain shows at the address, if a server answers. One
            // listing per bond, in turn: a node locks few. A server may
            // refuse to list an address that dust has flooded; the outputs
            // are then on any block explorer.
            let listed = async {
                let address = address
                    .as_ref()
                    .map_err(|error| anyhow::anyhow!("{error:#}"))?;
                self.chain()?.utxos(address).await
            }
            .await;
            let received = listed.as_ref().ok().map(|utxos| {
                utxos
                    .iter()
                    .map(|utxo| utxo.value)
                    .fold(0, u64::saturating_add)
            });
            let unlocked = now >= u64::from(bond.lock);
            let (sweeping, unswept) = self
                .waiting_at(id, address.as_ref().ok(), unlocked, &mut waiting)
                .await;
            if unlocked {
                let sweepable = listed
                    .as_ref()
                    .map_or(0, |utxos| exit::sweepable_sat(utxos));
                unlocked_sat = unlocked_sat.saturating_add(sweepable);
            } else {
                locked_sat = locked_sat.saturating_add(received.unwrap_or(0));
            }
            let kind = bond_state(BondView {
                id,
                bond,
                listed: listed.as_ref().ok().map(Vec::as_slice),
                unlocked,
                published: proven_id,
                node_id: node_id.as_deref(),
                sweeping,
            });
            let outputs = listed.as_ref().ok().map(|utxos| {
                utxos
                    .iter()
                    .map(|utxo| {
                        json!({
                            "outpoint": format!("{}:{}", utxo.txid, utxo.vout),
                            "value_sat": utxo.value,
                            "confirmed": utxo.status.confirmed,
                        })
                    })
                    .collect::<Vec<_>>()
            });
            bonds.push(json!({
                "id": id,
                "state": kind,
                "node_id": bond.node_id,
                "funding": bond.funding,
                "address": address.as_ref().ok(),
                "amount_sat": bond.amount_sat,
                "received_sat": received,
                "unlock_at_ms": u64::from(bond.lock) * 1000,
                "locked_at_ms": bond.locked_at * 1000,
                "unlocked": unlocked,
                "proven": bond.evidence.is_some(),
                "outputs": outputs,
                "outputs_error": listed
                    .as_ref()
                    .err()
                    .map(|error| format!("{error:#}")),
                "sweeps_error": unswept,
            }));
        }
        let desired = proof.map(|(_, evidence)| evidence.clone());
        let unpublished = match self.context.get() {
            Some(context)
                if !context.host_supports(mesh_llm_plugin::peer_evidence::HOST_CAPABILITY) =>
            {
                Some("the host does not carry peer evidence".to_owned())
            }
            _ => self.unpublished.lock().unwrap().clone(),
        };
        let warnings = self.key_warnings(&state, state.newest_proof());
        // What a buyer would find: the proof the host carries, for this
        // node.
        let carried = unpublished.is_none() && published.as_ref() == Some(&desired);
        let unproven = self.unproven.lock().unwrap().clone();
        let proof = proof
            .map(|(id, proof)| -> Result<Value> {
                let output = bonded(proof)?;
                // What buyers check: the amount, and how long it stays
                // locked after the block that confirmed it.
                let locked_seconds = evidence::locked_seconds(proof)?;
                Ok(json!({
                    "bond_id": id,
                    "txid": output.outpoint.txid.to_string(),
                    "vout": output.outpoint.vout,
                    "amount_sat": output.value_sat,
                    "unlock_at_ms": u64::from(proof.lock) * 1000,
                    "locked_seconds": locked_seconds,
                    "carried": carried,
                    "carry_error": unpublished,
                }))
            })
            .transpose()?;
        Ok(json!({
            "network": self.config.network,
            "node_id": node_id,
            "bonds": bonds,
            "locked_sat": locked_sat,
            "unlocked_sat": unlocked_sat,
            "unproven": unproven,
            "proof": proof,
            "warnings": warnings,
            "state_directory": self.directory,
            // What this node asks of other sellers, not what is asked of it.
            "requirement_of_providers": self.config.providers,
            "sweeps": exit::waiting_status(&waiting),
        }))
    }

    /// Runs the bonds' next steps until the plugin stops.
    pub fn run(self: &std::sync::Arc<Self>) {
        let bonds = std::sync::Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let Some(this) = bonds.upgrade() else { break };
                if let Err(error) = this.tick().await {
                    crate::diagnostics::record_error(&error.context("bitcoin bond"));
                }
                // Republish quickly while the host has not taken the evidence.
                let pause = if this.published.lock().unwrap().is_none()
                    || this.unpublished.lock().unwrap().is_some()
                {
                    10
                } else {
                    60
                };
                let wake = this.wake.clone();
                drop(this);
                let _ =
                    tokio::time::timeout(std::time::Duration::from_secs(pause), wake.notified())
                        .await;
            }
        });
    }

    async fn tick(&self) -> Result<()> {
        let identified = self.identify().await;
        // Only this node's bonds are proven and published, so nothing is
        // until its identity is known.
        let Some(node_id) = self.node_id.lock().unwrap().clone() else {
            return identified;
        };
        // Proven from a copy, so the chain calls hold nothing up; bonds are
        // only added, and a proof only set, so the proof still fits.
        let snapshot = self.state.lock().await.clone();
        let proven = self.prove(&snapshot, &node_id).await;
        *self.unproven.lock().unwrap() = proven.as_ref().err().map(|error| format!("{error:#}"));
        let desired = self
            .state
            .lock()
            .await
            .proof(&node_id)
            .map(|(_, evidence)| evidence.clone());
        let published = self.publish(desired).await;
        *self.unpublished.lock().unwrap() =
            published.as_ref().err().map(|error| format!("{error:#}"));
        identified.and(proven).and(published)
    }

    /// Proves the newest bond a confirmed payment of its amount pays,
    /// among those newer than the published one, so a bond whose payment
    /// is stuck does not hold back a later one, nor a later one an earlier
    /// one that confirms after all.
    async fn prove(&self, state: &State, node_id: &str) -> Result<()> {
        let published = state.proof(node_id).map_or(0, |(id, _)| id);
        let mut failed = None;
        for id in (published + 1..=state.bonds.len()).rev() {
            // A payment that confirmed while the bond was locked proves it
            // even once the lock has passed, as buyers measure the lock from
            // the confirming block; one that confirmed later is refused below.
            // A bond of another node key backs nothing here.
            if !state.bonds[id - 1].node_id.eq_ignore_ascii_case(node_id) {
                continue;
            }
            match self.prove_bond(&state.bonds[id - 1]).await {
                Ok(Some(evidence)) => return self.record_proof(id, evidence).await,
                Ok(None) => {}
                Err(error) => {
                    failed.get_or_insert(error.context(format!("bond {id}")));
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Records `evidence` as bond `id`'s proof.
    async fn record_proof(&self, id: usize, evidence: Evidence) -> Result<()> {
        let mut state = self.state.lock().await;
        let mut next = state.clone();
        next.bonds[id - 1].evidence = Some(evidence);
        self.save(&next)?;
        *state = next;
        Ok(())
    }

    /// The proof of `bond` once a confirmed payment of its amount pays it.
    async fn prove_bond(&self, bond: &Bond) -> Result<Option<Evidence>> {
        let utxos = self
            .chain()?
            .utxos(&self.address(bond)?.to_string())
            .await?;
        ensure!(
            utxos.is_empty() || utxos.iter().any(|utxo| utxo.value >= bond.amount_sat),
            "no payment to the bond's address reaches its {} sat",
            bond.amount_sat
        );
        let mut paid: Vec<_> = utxos
            .into_iter()
            .filter(|utxo| utxo.value >= bond.amount_sat)
            .filter_map(|utxo| {
                let hash = utxo
                    .status
                    .block_hash
                    .clone()
                    .filter(|_| utxo.status.confirmed)?;
                Some((utxo, hash))
            })
            .collect();
        // The largest first, as the strongest proof; another payment may
        // prove the bond when one cannot.
        paid.sort_by_key(|(utxo, _)| std::cmp::Reverse(utxo.value));
        let mut failed = None;
        for (utxo, block_hash) in paid {
            match self.proof_of(bond, &utxo, &block_hash).await {
                Ok(evidence) => return Ok(Some(evidence)),
                // Any failure moves on to the next payment, a server's
                // passing one too, so another payment may prove the bond.
                Err(error) => failed = Some(error),
            }
        }
        failed.map_or(Ok(None), Err)
    }

    /// The proof that `utxo`, confirmed in `block_hash`, pays `bond`.
    async fn proof_of(
        &self,
        bond: &Bond,
        utxo: &esplora::Utxo,
        block_hash: &str,
    ) -> Result<Evidence> {
        let txid = utxo.txid.parse()?;
        let tx = self.chain()?.transaction(&txid).await?;
        let block = self.chain()?.merkle_block(&txid).await?;
        ensure!(
            block.header.block_hash().to_string() == block_hash,
            "the chain server sent another block's header"
        );
        let key = self.required_keypair()?.x_only_public_key().0;
        let evidence = Evidence::new(self.config.network, key, bond.lock, &tx, utxo.vout, &block)
            .context("the payment cannot be proven")?;
        // A wrong or lying server must not leave a proof that every node
        // rejects, or one of less than the bond's amount; the next tick asks
        // again.
        // A payment that confirmed only after the lock locked nothing.
        let paid = Requirement {
            minimum_amount_sat: bond.amount_sat,
            minimum_lock_seconds: 1,
        };
        evidence::verify(&evidence, &bond.node_id, self.config.network, &paid)
            .context("the chain server's proof does not hold")?;
        Ok(evidence)
    }

    /// Publishes `desired` unless the host already holds it.
    async fn publish(&self, desired: Option<Evidence>) -> Result<()> {
        if self.published.lock().unwrap().as_ref() == Some(&desired) {
            return Ok(());
        }
        // An older host neither carries nor checks evidence; without a
        // host, as in unit tests, the evidence stands in for what one would
        // carry.
        if let Some(context) = self.context.get()
            && context.host_supports(mesh_llm_plugin::peer_evidence::HOST_CAPABILITY)
        {
            let _: Value = context
                .request_host("PublishPeerEvidence", json!({ "evidence": desired }))
                .await
                .context("publish bond evidence")?;
        }
        *self.published.lock().unwrap() = Some(desired);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::address::NetworkUnchecked;
    use bitcoin::merkle_tree::MerkleBlock;
    use std::sync::{Arc, atomic::Ordering::Relaxed};

    fn request(evidence: Value, mesh_id: &str, node_id: String) -> PeerEvidenceVerificationRequest {
        PeerEvidenceVerificationRequest {
            mesh_id: mesh_id.into(),
            node_id,
            evidence,
        }
    }

    #[test]
    fn the_verifier_accepts_a_bond_past_its_lock_and_answers_with_a_deadline() {
        let verifier = Config {
            network: Network::Regtest,
            providers: Requirement {
                minimum_amount_sat: 1,
                minimum_lock_seconds: 0,
            },
            ..Config::default()
        };
        let lock = u32::try_from(now() - 86_400).unwrap();
        let (_, proof) = evidence::tests::confirmed(lock, lock - 7 * 86_400);
        let node = evidence::tests::node;
        let proof = serde_json::to_value(&proof).unwrap();
        // On the wire, the key is hex.
        assert_eq!(
            proof["key"],
            json!(evidence::tests::keypair().x_only_public_key().0.to_string())
        );
        let accepted = verifier.verify_peer(&request(proof.clone(), "mesh-a", node()));
        assert!(accepted.accepted, "{:?}", accepted.reason);
        assert!(accepted.valid_until >= now() + VERDICT_SECONDS - 60);
        // The bond holds in any mesh, so a change of mesh ID leaves it valid.
        assert!(
            verifier
                .verify_peer(&request(proof.clone(), "mesh-b", node()))
                .accepted
        );

        let elsewhere = verifier.verify_peer(&request(proof.clone(), "mesh-a", "cd".repeat(32)));
        assert!(!elsewhere.accepted);
        assert!(elsewhere.valid_until >= now() + VERDICT_SECONDS - 60);
        let malformed = verifier.verify_peer(&request(json!({"bond": 1}), "mesh-a", node()));
        assert!(malformed.reason.unwrap().contains("malformed"));
        let mut newer = proof.clone();
        newer["v"] = json!(2);
        newer["extension"] = json!(true);
        let newer = verifier.verify_peer(&request(newer, "mesh-a", node()));
        assert_eq!(
            newer.reason.as_deref(),
            Some("unsupported bond proof version")
        );
    }

    #[test]
    fn a_provider_requirement_locks_for_a_day_to_five_years_less_a_day() {
        let with = |minimum_lock_seconds| {
            Config {
                providers: Requirement {
                    minimum_lock_seconds,
                    ..Requirement::default()
                },
                ..Config::default()
            }
            .validate()
        };
        Config::default().validate().unwrap();
        let longest = MAX_LOCK_SECONDS - CONFIRMATION_BUFFER_SECONDS;
        with(86_400).unwrap();
        with(longest).unwrap();
        assert!(with(86_400 - 1).is_err());
        assert!(with(longest + 1).is_err());
    }

    #[test]
    fn bond_commands_are_told_apart_and_config_is_checked() {
        assert!(Command::is_bond(&json!({"command": "bond_lock"})));
        assert!(!Command::is_bond(&json!({"command": "balance"})));
        let command: Command =
            serde_json::from_value(json!({"command": "bond_lock", "amount_sat": 70000})).unwrap();
        assert!(matches!(
            command,
            Command::BondLock(Lock {
                amount_sat: Some(70_000),
                ..
            })
        ));
        let outpoint = format!("{}:1", "11".repeat(32));
        for unknown in [
            json!({"command": "bond_lock", "minimum_sat": 1}),
            json!({"command": "bond_pay", "bond": 1}),
            json!({"command": "bond_bump", "fee_rate_sat_vb": 80}),
            // Every unlocked bond is swept, so no output is named.
            json!({"command": "bond_exit", "outpoint": outpoint}),
        ] {
            assert!(serde_json::from_value::<Command>(unknown).is_err());
        }
        assert!(matches!(
            serde_json::from_value(json!({"command": "bond_exit", "fee_rate_sat_vb": 80})).unwrap(),
            Command::BondExit {
                address: None,
                fee_rate_sat_vb: Some(80)
            }
        ));
        // A seller's default bond meets the default requirement with a day
        // to spare.
        let config = Config::default();
        config.validate().unwrap();
        assert_eq!(config.amount_sat, 50_000);
        assert_eq!(config.providers.minimum_amount_sat, 50_000);
        assert_eq!(config.providers.minimum_lock_seconds, 30 * 86_400);
        assert_eq!(config.lock_seconds, 31 * 86_400);
        for (amount_sat, lock_seconds) in [(50_000, 86_400 - 1), (MIN_BOND_SAT - 1, 86_400)] {
            let config = Config {
                amount_sat,
                lock_seconds,
                ..Config::default()
            };
            assert!(config.validate().is_err());
        }
        let config: Config = serde_json::from_value(json!({"network": "signet"})).unwrap();
        assert_eq!(
            esplora::default_servers(config.network),
            vec!["https://mempool.space/signet/api"]
        );
    }

    #[test]
    fn unlock_times_carry_a_utc_date() {
        assert_eq!(utc(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00 UTC");
        assert_eq!(utc(1_900_000_000), "2030-03-17 17:46 UTC");
        let when = unlock_time(1_900_000_000, 1_900_000_000 - 3 * 86_400);
        assert_eq!(
            when,
            "in about 3 days, at 2030-03-17 17:46 UTC (Unix time 1900000000)"
        );
    }

    #[test]
    fn unlock_times_read_in_days_hours_or_minutes() {
        // A second short still reads as the whole day.
        assert!(unlock_time(1_000_000, 1_000_000 - 3 * 86_400 + 1).starts_with("in about 3 days"));
        assert!(unlock_time(1_000_000, 1_000_000 - 5 * 3600).starts_with("in about 5 hours"));
        assert!(unlock_time(1_000_000, 1_000_000 - 90).starts_with("in about 2 minutes"));
    }

    /// Locks a bond the operator pays, beside any in use.
    fn lock_command() -> Command {
        Command::BondLock(Lock {
            fund_from_wallet: Some(false),
            new: true,
            ..Default::default()
        })
    }

    fn exit_command(address: &Address, fee_rate_sat_vb: Option<u64>) -> Command {
        Command::BondExit {
            address: Some(address.to_string()),
            fee_rate_sat_vb,
        }
    }

    #[tokio::test]
    async fn locking_needs_this_nodes_identity_and_bonds_survive_a_restart() {
        let directory = tempfile::tempdir().unwrap();
        let bonds = Bonds::new(Config::default(), directory.path()).unwrap();
        let _ = bonds.chain.set(Arc::new(FakeChain::default()));
        let service = PaymentService::open(directory.path()).unwrap();
        let error = bonds.control(lock_command(), &service).await.unwrap_err();
        assert!(error.to_string().contains("identity"), "{error:#}");
        assert!(
            bonds.keypair(false).unwrap().is_none(),
            "no key before a lock"
        );

        // A node ID no bond can be bound to leaves no bond behind.
        bonds.set_node_id(Some("ab".into()));
        let error = bonds.control(lock_command(), &service).await.unwrap_err();
        assert!(error.to_string().contains("32 bytes"), "{error:#}");
        assert!(bonds.state.lock().await.bonds.is_empty());

        bonds.set_node_id(Some(evidence::tests::node()));
        bonds.control(lock_command(), &service).await.unwrap();
        // A shorter lock than the last bond's is kept as asked.
        let locked_for = |lock_seconds| {
            Command::BondLock(Lock {
                lock_seconds: Some(lock_seconds),
                fund_from_wallet: Some(false),
                new: true,
                ..Default::default()
            })
        };
        let answer = bonds.control(locked_for(86_400), &service).await.unwrap();
        assert_eq!(
            (&answer["locked"], &answer["bond"]["id"]),
            (&json!(true), &json!(2))
        );
        let lock = answer["bond"]["unlock_at_ms"].as_u64().unwrap() / 1000;
        assert!(lock.abs_diff(now() + 86_400) <= 2);
        let status = bonds.status().await.unwrap();
        assert_eq!(status["network"], "bitcoin");
        assert_ne!(status["bonds"][0]["address"], status["bonds"][1]["address"]);

        // A lock another bond has moves to the next free second, so each
        // bond has its own address.
        let taken = now() + 2 * 86_400;
        {
            let mut state = bonds.state.lock().await;
            let other = state.bonds[1].clone();
            state.bonds.extend((taken..taken + 3).map(|lock| Bond {
                lock: lock as u32,
                ..other.clone()
            }));
        }
        let answer = bonds
            .control(locked_for(2 * 86_400), &service)
            .await
            .unwrap();
        assert_eq!(answer["bond"]["id"], 6);
        assert_eq!(answer["bond"]["unlock_at_ms"], (taken + 3) * 1000);
        let restarted = Bonds::new(Config::default(), directory.path())
            .unwrap()
            .state
            .into_inner();
        assert_eq!(
            serde_json::to_value(&restarted).unwrap(),
            serde_json::to_value(&*bonds.state.lock().await).unwrap()
        );
        assert_eq!(restarted.bonds.len(), 6);

        // Without the key the bonds were locked with, no new key is made
        // and no bond is locked.
        std::fs::remove_file(directory.path().join(KEY_FILE)).unwrap();
        let error = bonds.control(lock_command(), &service).await.unwrap_err();
        assert!(
            error.to_string().contains("bond-key is missing"),
            "{error:#}"
        );
        assert!(bonds.keypair(false).unwrap().is_none());
        assert_eq!(bonds.state.lock().await.bonds.len(), 6);
        // bond_status still lists the bonds, without their addresses.
        let status = bonds.status().await.unwrap();
        assert_eq!(status["bonds"][0]["address"], Value::Null);
        let missing = status["bonds"][0]["outputs_error"].as_str().unwrap();
        assert!(missing.contains("bond-key is missing"), "{missing}");

        // Without a wallet, the default lock says how to do without one.
        let unfunded = Command::BondLock(Lock {
            new: true,
            ..Default::default()
        });
        let error = bonds.control(unfunded, &service).await.unwrap_err();
        assert!(error.to_string().contains("fund_from_wallet"), "{error:#}");
    }

    /// A chain of the transactions it was given.
    /// A mined one confirms, a later spend of an output replaces an earlier
    /// unconfirmed one, and a spend whose lock the median time past has not
    /// passed is refused.
    #[derive(Default)]
    struct FakeChain(std::sync::Mutex<FakeState>);
    #[derive(Default)]
    struct FakeState {
        txs: Vec<(Transaction, Option<(String, MerkleBlock)>)>,
        mtp: u64,
        /// 1.5 sat/vB unless set.
        fee: Option<f64>,
        payments: u8,
        /// Whether its server fails to answer.
        down: bool,
        /// How long its server takes to list an address.
        slow: Option<std::time::Duration>,
        /// Whether its server refuses to list unspent outputs, as for an
        /// address flooded with dust.
        flooded: bool,
    }
    impl FakeState {
        /// The output `outpoint` names, among the transactions it knows.
        fn output(&self, outpoint: &OutPoint) -> Option<bitcoin::TxOut> {
            self.txs
                .iter()
                .find(|(tx, _)| tx.compute_txid() == outpoint.txid)
                .and_then(|(tx, _)| tx.output.get(outpoint.vout as usize).cloned())
        }
        /// What `tx` pays in fees, if it knows every output it spends.
        fn fee_of(&self, tx: &Transaction) -> Option<u64> {
            let spent = tx
                .input
                .iter()
                .map(|input| Some(self.output(&input.previous_output)?.value.to_sat()))
                .sum::<Option<u64>>()?;
            let paid: u64 = tx.output.iter().map(|output| output.value.to_sat()).sum();
            Some(spent - paid)
        }
    }
    impl FakeChain {
        /// A wallet pays `value` to `address`, unconfirmed.
        fn fund(&self, address: &str, value: u64) -> Transaction {
            self.fund_from(address, value, 1)
        }
        /// A wallet pays `value` to `address` from `inputs` inputs.
        fn fund_from(&self, address: &str, value: u64, inputs: u8) -> Transaction {
            let to = address
                .parse::<Address<NetworkUnchecked>>()
                .unwrap()
                .assume_checked()
                .script_pubkey();
            let mut state = self.0.lock().unwrap();
            state.payments += 1;
            let tx = evidence::tests::payment(to, value, inputs, state.payments);
            state.txs.push((tx.clone(), None));
            tx
        }
        fn mine(&self, time: u64) {
            for tx in self.mempool() {
                self.mine_tx(&tx, time);
            }
        }
        /// Mines `tx`, dropping whatever unconfirmed spends one of its
        /// outputs.
        fn mine_tx(&self, tx: &Transaction, time: u64) {
            let mut state = self.0.lock().unwrap();
            state
                .txs
                .retain(|(other, block)| block.is_some() || other == tx || !conflicts(other, tx));
            if !state.txs.iter().any(|(other, _)| other == tx) {
                state.txs.push((tx.clone(), None));
            }
            let block = evidence::tests::mine(tx.compute_txid(), time as u32);
            let hash = block.header.block_hash().to_string();
            let entry = state.txs.iter_mut().find(|(other, _)| other == tx).unwrap();
            entry.1 = Some((hash, block));
        }
        fn mempool(&self) -> Vec<Transaction> {
            let state = self.0.lock().unwrap();
            state
                .txs
                .iter()
                .filter(|(_, block)| block.is_none())
                .map(|(tx, _)| tx.clone())
                .collect()
        }
        fn set_fee(&self, fee: f64) {
            self.0.lock().unwrap().fee = Some(fee);
        }
    }
    /// Whether `a` and `b` spend an output in common.
    fn conflicts(a: &Transaction, b: &Transaction) -> bool {
        a.input.iter().any(|input| {
            b.input
                .iter()
                .any(|other| other.previous_output == input.previous_output)
        })
    }
    #[async_trait::async_trait]
    impl esplora::Chain for FakeChain {
        async fn utxos(&self, address: &str) -> Result<Vec<esplora::Utxo>> {
            let script = address
                .parse::<Address<NetworkUnchecked>>()?
                .assume_checked()
                .script_pubkey();
            let slow = self.0.lock().unwrap().slow;
            if let Some(slow) = slow {
                tokio::time::sleep(slow).await;
            }
            let state = self.0.lock().unwrap();
            ensure!(!state.down, "server down");
            ensure!(!state.flooded, "too many unspent outputs");
            let spent = |outpoint: OutPoint| {
                state.txs.iter().any(|(tx, _)| {
                    tx.input
                        .iter()
                        .any(|input| input.previous_output == outpoint)
                })
            };
            let mut utxos = Vec::new();
            for (tx, block) in &state.txs {
                for (vout, output) in tx.output.iter().enumerate() {
                    let outpoint = OutPoint::new(tx.compute_txid(), vout as u32);
                    if output.script_pubkey == script && !spent(outpoint) {
                        utxos.push(esplora::Utxo {
                            txid: outpoint.txid.to_string(),
                            vout: outpoint.vout,
                            value: output.value.to_sat(),
                            status: esplora::Status {
                                confirmed: block.is_some(),
                                block_hash: block.as_ref().map(|(hash, _)| hash.clone()),
                            },
                        });
                    }
                }
            }
            Ok(utxos)
        }
        async fn transaction(&self, txid: &bitcoin::Txid) -> Result<Transaction> {
            let state = self.0.lock().unwrap();
            state
                .txs
                .iter()
                .find(|(tx, _)| tx.compute_txid() == *txid)
                .map(|(tx, _)| tx.clone())
                .context("unknown transaction")
        }
        async fn merkle_block(&self, txid: &bitcoin::Txid) -> Result<MerkleBlock> {
            let state = self.0.lock().unwrap();
            state
                .txs
                .iter()
                .find_map(|(tx, block)| match block {
                    Some((_, block)) if tx.compute_txid() == *txid => Some(block.clone()),
                    _ => None,
                })
                .context("not in a block")
        }
        async fn pending(&self, address: &str) -> Result<Vec<esplora::Pending>> {
            let script = address
                .parse::<Address<NetworkUnchecked>>()?
                .assume_checked()
                .script_pubkey();
            let state = self.0.lock().unwrap();
            ensure!(!state.down, "server down");
            let mut pending = Vec::new();
            for (tx, _) in state.txs.iter().filter(|(_, block)| block.is_none()) {
                let spends: Vec<_> = tx
                    .input
                    .iter()
                    .filter_map(|input| {
                        let output = state.output(&input.previous_output)?;
                        (output.script_pubkey == script).then(|| script::Prevout {
                            outpoint: input.previous_output,
                            value_sat: output.value.to_sat(),
                        })
                    })
                    .collect();
                if spends.is_empty() {
                    continue;
                }
                pending.push(esplora::Pending {
                    txid: tx.compute_txid(),
                    spends,
                    fee_sat: state.fee_of(tx).unwrap_or(0),
                    rate_sat_vb: state.fee_of(tx).unwrap_or(0).div_ceil(tx.vsize() as u64),
                    value_sat: tx.output[0].value.to_sat(),
                    destination: Address::from_script(
                        &tx.output[0].script_pubkey,
                        Network::Regtest,
                    )
                    .ok()
                    .map(|address| address.to_string()),
                });
            }
            Ok(pending)
        }
        async fn unspent(&self, outpoint: &OutPoint) -> Result<bool> {
            let state = self.0.lock().unwrap();
            ensure!(state.output(outpoint).is_some(), "unknown output");
            Ok(!state.txs.iter().any(|(tx, _)| {
                tx.input
                    .iter()
                    .any(|input| input.previous_output == *outpoint)
            }))
        }
        async fn median_time_past(&self) -> Result<u64> {
            Ok(self.0.lock().unwrap().mtp)
        }
        async fn fee_rate(&self, _: u16) -> Result<f64> {
            Ok(self.0.lock().unwrap().fee.unwrap_or(1.5))
        }
        async fn broadcast(&self, tx: &Transaction) -> Result<()> {
            let mut state = self.0.lock().unwrap();
            ensure!(
                u64::from(tx.lock_time.to_consensus_u32()) < state.mtp,
                "non-final"
            );
            if !state.txs.iter().any(|(other, _)| other == tx) {
                // As a node does, a replacement pays more than what it
                // replaces, by its own size, at a higher rate (BIP 125).
                let fee = state.fee_of(tx).context("unknown inputs")?;
                let vsize = tx.vsize() as u64;
                let mut replaced_fee = 0;
                for (other, _) in state
                    .txs
                    .iter()
                    .filter(|(other, block)| block.is_none() && conflicts(other, tx))
                {
                    let other_fee = state.fee_of(other).context("unknown inputs")?;
                    ensure!(
                        fee * other.vsize() as u64 > other_fee * vsize,
                        "insufficient fee rate"
                    );
                    replaced_fee += other_fee;
                }
                ensure!(fee >= replaced_fee + vsize, "insufficient fee");
                state
                    .txs
                    .retain(|(other, block)| block.is_some() || !conflicts(other, tx));
                state.txs.push((tx.clone(), None));
            }
            Ok(())
        }
    }

    fn accepts(evidence: &Evidence) -> Result<()> {
        evidence::verify(
            evidence,
            &evidence::tests::node(),
            Network::Regtest,
            &Config::default().providers,
        )
    }

    /// A regtest seller on a fake chain.
    struct Harness {
        directory: tempfile::TempDir,
        bonds: Bonds,
        chain: Arc<FakeChain>,
        service: PaymentService,
        /// Where its bonds are swept.
        home: Address,
    }

    fn harness() -> Harness {
        let directory = tempfile::tempdir().unwrap();
        let config = Config {
            network: Network::Regtest,
            ..Config::default()
        };
        let bonds = Bonds::new(config, directory.path()).unwrap();
        let chain = Arc::new(FakeChain::default());
        let _ = bonds.chain.set(chain.clone());
        bonds.set_node_id(Some(evidence::tests::node().to_uppercase()));
        let service = PaymentService::open(directory.path()).unwrap();
        let home = Address::p2tr(
            &Secp256k1::new(),
            Keypair::from_seckey_slice(&Secp256k1::new(), &[3; 32])
                .unwrap()
                .x_only_public_key()
                .0,
            None,
            Network::Regtest,
        );
        Harness {
            directory,
            bonds,
            chain,
            service,
            home,
        }
    }

    impl Harness {
        async fn control(&self, command: Command) -> Result<Value> {
            self.bonds.control(command, &self.service).await
        }
        /// The published proof, and the bond it proves.
        async fn proof(&self) -> Option<(usize, Evidence)> {
            let state = self.bonds.state.lock().await;
            state.newest_proof().map(|(id, proof)| (id, proof.clone()))
        }
        /// Locks a bond the operator pays, and returns its address.
        async fn lock(&self) -> String {
            let answer = self.control(lock_command()).await.unwrap();
            answer["bond"]["address"].as_str().unwrap().to_owned()
        }
        /// Sets the clock to `at`.
        fn clock(&self, at: u64) {
            self.bonds.skew.store(at - now(), Relaxed);
        }
        /// Moves past bond `id`'s lock, on the clock and on the chain.
        async fn unlock(&self, id: usize) {
            let lock = u64::from(self.bonds.state.lock().await.bonds[id - 1].lock);
            self.clock(lock + 60);
            self.chain.0.lock().unwrap().mtp = lock + 1;
        }
    }

    #[tokio::test]
    async fn the_newest_bond_is_proven_once_paid_and_replaces_the_published_proof() {
        let h = harness();
        let address = h.lock().await;
        let status = h.bonds.status().await.unwrap();
        let bond = &status["bonds"][0];
        assert_eq!(bond["id"], 1);
        assert_eq!(bond["amount_sat"], 50_000);
        assert_eq!(bond["proven"], false);
        assert_eq!(bond["outputs"], json!([]));
        let lock = u64::from(h.bonds.state.lock().await.bonds[0].lock);
        // The clock may tick between locking and reading it.
        assert!(lock.abs_diff(now() + 31 * 86_400) <= 2);

        // The operator pays the bond's address with another wallet.
        let payment = h.chain.fund(&address, 50_000);
        h.bonds.tick().await.unwrap();
        assert!(
            h.proof().await.is_none(),
            "an unconfirmed payment proves nothing"
        );
        let status = h.bonds.status().await.unwrap();
        let output = &status["bonds"][0]["outputs"][0];
        assert_eq!(output["outpoint"], format!("{}:1", payment.compute_txid()));
        assert_eq!(output["confirmed"], false);

        // Once it confirms, the payment's bond output is the proof.
        h.chain.mine(now());
        h.bonds.tick().await.unwrap();
        let (id, proof) = h.proof().await.expect("a confirmed bond is proven");
        assert_eq!(id, 1);
        assert_eq!(
            bonded(&proof).unwrap().outpoint,
            OutPoint::new(payment.compute_txid(), 1)
        );
        accepts(&proof).unwrap();
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["bonds"][0]["proven"], true);
        assert_eq!(status["proof"]["bond_id"], 1);
        assert_eq!(status["proof"]["amount_sat"], 50_000);
        let locked = status["proof"]["locked_seconds"].as_u64().unwrap();
        assert!(locked.abs_diff(31 * 86_400) <= 2, "{locked}");
        assert_eq!(status["proof"]["carried"], true);

        // A newer bond replaces that proof only once it is proven.
        let newer = h.lock().await;
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["bonds"][1]["state"], "awaiting_payment");
        assert_eq!(status["proof"]["bond_id"], 1);
        h.chain.fund(&newer, 50_000);
        h.bonds.tick().await.unwrap();
        assert_eq!(h.proof().await.unwrap().0, 1);
        h.chain.mine(now());
        h.bonds.tick().await.unwrap();
        let (id, renewed) = h.proof().await.unwrap();
        assert_eq!(id, 2);
        assert!(renewed.lock >= proof.lock);

        // A late payment to the first bond still shows there.
        h.chain.fund(&address, 20_000);
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["bonds"][0]["outputs"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn status_shows_the_lock_period_and_each_bond_s_state() {
        let h = harness();
        let address = h.lock().await;
        let state = |status: &Value, index: usize| status["bonds"][index]["state"].clone();
        let status = h.bonds.status().await.unwrap();
        assert_eq!(state(&status, 0), "awaiting_payment");
        assert_eq!(status["bonds"][0]["address"], address);
        assert_eq!(status["bonds"][0]["funding"], "operator");
        assert_eq!(status["proof"], Value::Null);
        let unlock_at = status["bonds"][0]["unlock_at_ms"].as_u64().unwrap() / 1000;
        assert!(unlock_at.abs_diff(now() + Config::default().lock_seconds) <= 2);
        assert_eq!(status["bonds"][0]["unlocked"], false);

        // Too little, then the whole amount, unconfirmed, then confirmed.
        h.chain.fund(&address, 30_000);
        let status = h.bonds.status().await.unwrap();
        assert_eq!(state(&status, 0), "underpaid");
        assert_eq!(status["bonds"][0]["received_sat"], 30_000);
        h.chain.fund(&address, 50_000);
        assert_eq!(state(&h.bonds.status().await.unwrap(), 0), "unconfirmed");
        // Confirmed two days late, the proof locks for two days less, which
        // the status shows rather than judges.
        h.chain.mine(now() + 2 * 86_400);
        assert_eq!(state(&h.bonds.status().await.unwrap(), 0), "confirmed");
        h.bonds.tick().await.unwrap();
        let status = h.bonds.status().await.unwrap();
        assert_eq!(state(&status, 0), "published");
        let locked = status["proof"]["locked_seconds"].as_u64().unwrap();
        assert!(locked.abs_diff(29 * 86_400) <= 2, "{locked}");
        assert_eq!(status["locked_sat"], 80_000);
        assert_eq!(status["proof"]["carried"], true);

        // Paid once a newer bond is published, it backs nothing.
        let second = h.lock().await;
        h.chain.fund(&second, 50_000);
        h.chain.mine(now());
        h.bonds.tick().await.unwrap();
        let status = h.bonds.status().await.unwrap();
        assert_eq!(state(&status, 0), "superseded");
        assert_eq!(state(&status, 1), "published");

        // Bound to a node key that is no longer this node's, it backs
        // nothing either.
        h.bonds.set_node_id(Some("cd".repeat(32)));
        let status = h.bonds.status().await.unwrap();
        assert_eq!(state(&status, 1), "other_node");
        // Nor is its proof this node's, to show or publish.
        assert_eq!(status["proof"], Value::Null);
        h.bonds.tick().await.unwrap();
        assert_eq!(*h.bonds.published.lock().unwrap(), Some(None));

        // Past its lock, what is left can be swept back.
        h.bonds.set_node_id(Some(evidence::tests::node()));
        let lock = u64::from(h.bonds.state.lock().await.bonds[1].lock);
        h.clock(lock + 60);
        let status = h.bonds.status().await.unwrap();
        assert_eq!(state(&status, 0), "unlocked");
        assert_eq!(status["bonds"][0]["unlocked"], true);
        assert_eq!(status["unlocked_sat"], 130_000);
    }

    #[tokio::test]
    async fn bond_lock_says_what_to_back_up_and_what_falls_short() {
        let h = harness();
        let answer = h.control(lock_command()).await.unwrap();
        let directory = h.directory.path();
        assert_eq!(
            answer["back_up"],
            json!([directory.join(KEY_FILE), directory.join(STATE_FILE)])
        );
        assert_eq!(answer["bond"]["state"], "awaiting_payment");
        assert_eq!(answer["bond"]["meets_default_requirement"], true);
        assert_eq!(answer["still_locked_ids"], json!([]));

        // A test lock of a day falls short of the default requirement, and
        // one locked over an unproven bond may lock both.
        let answer = h
            .control(Command::BondLock(Lock {
                lock_seconds: Some(86_400),
                fund_from_wallet: Some(false),
                new: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(answer["bond"]["meets_default_requirement"], false);
        assert_eq!(answer["still_locked_ids"], json!([1]));
    }

    #[tokio::test]
    async fn a_large_or_long_bond_needs_confirming() {
        let h = harness();
        let lock = |amount_sat, lock_seconds, confirm| {
            Command::BondLock(Lock {
                amount_sat: Some(amount_sat),
                lock_seconds: Some(lock_seconds),
                fund_from_wallet: Some(false),
                confirm,
                new: true,
            })
        };
        for (amount, seconds) in [(500_000_000, 31 * 86_400), (50_000, 400 * 86_400)] {
            let error = h.control(lock(amount, seconds, false)).await.unwrap_err();
            assert!(error.to_string().contains("confirm: true"), "{error:#}");
        }
        assert_eq!(h.bonds.status().await.unwrap()["bonds"], json!([]));
        h.control(lock(500_000_000, 31 * 86_400, true))
            .await
            .unwrap();
        // The units are in the refusal of a lock too short.
        let error = h.control(lock(50_000, 30, false)).await.unwrap_err();
        assert!(error.to_string().contains("86400 (a day)"), "{error:#}");
    }

    #[tokio::test]
    async fn status_warns_of_a_key_without_bonds_or_a_key_from_another_backup() {
        let h = harness();
        h.bonds.keypair(true).unwrap();
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["warnings"], json!(["key_without_bonds"]));

        // Nor does bond_lock go on without asking.
        let error = h.control(lock_command()).await.unwrap_err();
        assert!(error.to_string().contains("restore bond.json"), "{error:#}");
        let status = h
            .control(Command::BondLock(Lock {
                fund_from_wallet: Some(false),
                confirm: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        let address = status["bond"]["address"].as_str().unwrap().to_owned();
        h.chain.fund(&address, 50_000);
        h.chain.mine(now());
        h.bonds.tick().await.unwrap();
        assert_eq!(h.bonds.status().await.unwrap()["warnings"], json!([]));
        // Another backup's key: the proof shows it is not the bonds' key.
        let other = Keypair::from_seckey_slice(&Secp256k1::new(), &[9; 32]).unwrap();
        h.bonds
            .write(KEY_FILE, hex::encode(other.secret_bytes()).as_bytes())
            .unwrap();
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["warnings"], json!(["key_mismatch"]));
        // No key at all, with bonds recorded, is said too.
        std::fs::remove_file(h.bonds.directory.join(KEY_FILE)).unwrap();
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["warnings"], json!(["key_missing"]));
    }

    #[tokio::test]
    async fn bond_lock_locks_a_bond_only_while_none_is_in_use() {
        let h = harness();
        let ensure = Command::BondLock(Lock {
            fund_from_wallet: Some(false),
            ..Default::default()
        });
        let again = || {
            Command::BondLock(Lock {
                fund_from_wallet: Some(false),
                ..Default::default()
            })
        };
        let answer = h.control(ensure).await.unwrap();
        let address = answer["bond"]["address"].as_str().unwrap().to_owned();
        assert!(h.bonds.status().await.unwrap()["bonds"][0]["locked_at_ms"].is_u64());
        // Repeated, it locks nothing, says where the bond stands, and asks
        // for no backup, as nothing changed.
        let answer = h.control(again()).await.unwrap();
        let in_use = |answer: &Value| {
            (
                answer["locked"].clone(),
                answer["bond"]["id"].clone(),
                answer["bond"]["state"].clone(),
                answer["back_up"].clone(),
            )
        };
        assert_eq!(
            in_use(&answer),
            (
                json!(false),
                json!(1),
                json!("awaiting_payment"),
                Value::Null
            )
        );
        // Paid, it shows the payment.
        h.chain.fund(&address, 50_000);
        let answer = h.control(again()).await.unwrap();
        assert_eq!(answer["bond"]["state"], "unconfirmed");
        // Proven, it still locks nothing.
        h.chain.mine(now());
        h.bonds.tick().await.unwrap();
        let answer = h.control(again()).await.unwrap();
        assert_eq!(
            in_use(&answer),
            (json!(false), json!(1), json!("published"), Value::Null)
        );
        // A bond of another node key backs nothing here, so one is locked.
        h.bonds.set_node_id(Some("cd".repeat(32)));
        let answer = h.control(again()).await.unwrap();
        assert_eq!(
            (&answer["locked"], &answer["bond"]["id"]),
            (&json!(true), &json!(2))
        );
        assert_eq!(answer["still_locked_ids"], json!([1]));
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["bonds"][1]["node_id"], "cd".repeat(32));
        assert_eq!(status["bonds"][0]["state"], "other_node");
    }

    #[tokio::test]
    async fn a_slow_chain_server_holds_up_no_bond_lock() {
        let h = harness();
        h.lock().await;
        h.chain.0.lock().unwrap().slow = Some(std::time::Duration::from_secs(30));
        let tick = h.bonds.tick();
        tokio::pin!(tick);
        let asked = Lock {
            fund_from_wallet: Some(false),
            new: true,
            ..Default::default()
        };
        // The tick is waiting on the server while the bond is locked.
        let locked = tokio::select! {
            biased;
            _ = &mut tick => panic!("the tick finished first"),
            locked = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                h.bonds.lock(&h.service, asked),
            ) => locked,
        };
        locked.expect("bond_lock waited for the tick").unwrap();
        assert_eq!(h.bonds.state.lock().await.bonds.len(), 2);
    }

    #[tokio::test]
    async fn a_payment_confirmed_in_time_proves_the_bond_after_its_lock() {
        let h = harness();
        let address = h.lock().await;
        h.chain.fund(&address, 50_000);
        h.chain.mine(now());
        // The node first looks only once the lock has passed.
        let lock = u64::from(h.bonds.state.lock().await.bonds[0].lock);
        h.clock(lock + 60);
        h.bonds.tick().await.unwrap();
        let (id, proof) = h.proof().await.expect("proven after its lock");
        assert_eq!(id, 1);
        assert!(evidence::locked_seconds(&proof).unwrap() > 30 * 86_400);
    }

    #[tokio::test]
    async fn a_payment_below_the_bond_amount_is_not_proven() {
        let h = harness();
        let address = h.lock().await;
        h.chain.fund(&address, 30_000);
        assert!(h.bonds.tick().await.is_err());
        let status = h.bonds.status().await.unwrap();
        let unproven = status["unproven"].as_str().unwrap();
        assert!(unproven.contains("reaches its 50000 sat"), "{unproven}");

        // Paid in full, the bond is proven by that payment.
        let payment = h.chain.fund(&address, 50_000);
        h.chain.mine(now());
        h.bonds.tick().await.unwrap();
        let (_, proof) = h.proof().await.unwrap();
        assert_eq!(
            bonded(&proof).unwrap().outpoint.txid,
            payment.compute_txid()
        );
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["unproven"], Value::Null);
    }

    #[tokio::test]
    async fn a_payment_too_large_to_prove_leaves_the_bond_to_another() {
        let h = harness();
        let address = h.lock().await;
        // Its many inputs make the proof exceed Mesh's limit.
        h.chain.fund_from(&address, 60_000, 40);
        h.chain.mine(now());
        assert!(h.bonds.tick().await.is_err());
        let status = h.bonds.status().await.unwrap();
        let unproven = status["unproven"].as_str().unwrap();
        assert!(unproven.contains("too many inputs"), "{unproven}");

        // A second, smaller payment proves it.
        let payment = h.chain.fund(&address, 50_000);
        h.chain.mine(now());
        h.bonds.tick().await.unwrap();
        let (_, proof) = h.proof().await.unwrap();
        assert_eq!(
            bonded(&proof).unwrap().outpoint.txid,
            payment.compute_txid()
        );
    }

    #[tokio::test]
    async fn a_proof_is_stored_only_from_a_header_that_holds() {
        let h = harness();
        let address = h.lock().await;
        h.chain.fund(&address, 50_000);
        h.chain.mine(now());
        let (hash, block) = h.chain.0.lock().unwrap().txs[0].1.clone().unwrap();
        let serve = |hash: String, header: bitcoin::block::Header| {
            h.chain.0.lock().unwrap().txs[0].1 = Some((
                hash,
                MerkleBlock {
                    header,
                    ..block.clone()
                },
            ));
        };

        // Another block's header, then one without proof of work.
        let other = bitcoin::block::Header {
            time: block.header.time + 1,
            ..block.header
        };
        serve(hash.clone(), other);
        let error = h.bonds.tick().await.unwrap_err();
        assert!(format!("{error:#}").contains("another block"), "{error:#}");
        let unmined = bitcoin::block::Header {
            bits: bitcoin::CompactTarget::from_consensus(0x1d00_ffff),
            ..block.header
        };
        serve(unmined.block_hash().to_string(), unmined);
        let error = h.bonds.tick().await.unwrap_err();
        assert!(format!("{error:#}").contains("proof of work"), "{error:#}");
        assert!(h.proof().await.is_none());

        // The right answer proves the bond after all.
        serve(hash, block.header);
        h.bonds.tick().await.unwrap();
        assert!(h.proof().await.is_some());
    }

    #[tokio::test]
    async fn the_newest_proven_bond_is_published_whatever_it_locks() {
        let h = &harness();
        let lock = |amount_sat| {
            Command::BondLock(Lock {
                amount_sat: Some(amount_sat),
                fund_from_wallet: Some(false),
                new: true,
                ..Default::default()
            })
        };
        let prove = |address: String, amount_sat| async move {
            h.chain.fund(&address, amount_sat);
            h.chain.mine(now());
            h.bonds.tick().await.unwrap();
        };
        prove(h.lock().await, 50_000).await;
        assert_eq!(h.proof().await.unwrap().0, 1);

        // A smaller bond, below the default requirement, still takes over:
        // the operator locked it to.
        let answer = h.control(lock(20_000)).await.unwrap();
        prove(
            answer["bond"]["address"].as_str().unwrap().to_owned(),
            20_000,
        )
        .await;
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["proof"]["bond_id"], 2);
        assert_eq!(status["proof"]["amount_sat"], 20_000);
    }

    #[tokio::test]
    async fn a_retried_bond_and_the_one_it_retries_are_proven_in_turn() {
        let h = harness();
        // The first payment sits unconfirmed, so the operator locks again.
        let stuck = h.lock().await;
        h.chain.fund(&stuck, 50_000);
        let retry = h.lock().await;
        h.bonds.tick().await.unwrap();
        assert!(h.proof().await.is_none());

        // The first confirms after all: with the retry unpaid, it is proven.
        h.chain.mine(now());
        h.bonds.tick().await.unwrap();
        assert_eq!(h.proof().await.unwrap().0, 1);

        // Once the retry is paid and confirms too, it takes over.
        h.chain.fund(&retry, 50_000);
        h.chain.mine(now());
        h.bonds.tick().await.unwrap();
        assert_eq!(h.proof().await.unwrap().0, 2);
    }

    #[tokio::test]
    async fn a_bond_is_swept_once_unlocked_and_a_rerun_replaces_the_sweep() {
        let h = harness();
        let address = h.lock().await;
        let payment = h.chain.fund(&address, 50_000);
        let paid = OutPoint::new(payment.compute_txid(), 1);
        h.chain.mine(h.bonds.now());
        h.bonds.tick().await.unwrap();
        let (_, proof) = h.proof().await.unwrap();
        let exit = |rate| exit_command(&h.home, rate);

        // It cannot be swept before its lock passes, on the clock and then
        // on the chain.
        let error = h.control(exit(None)).await.unwrap_err();
        assert!(
            error.to_string().contains("unlocks in about 31 days"),
            "{error:#}"
        );
        h.unlock(1).await;
        let lock = u64::from(h.bonds.state.lock().await.bonds[0].lock);
        // The chain's median time past must be beyond the lock, not at it.
        h.chain.0.lock().unwrap().mtp = lock;
        let error = h.control(exit(None)).await.unwrap_err();
        assert!(
            error.to_string().contains("not yet past the lock"),
            "{error:#}"
        );
        h.chain.0.lock().unwrap().mtp = lock + 1;
        h.bonds.tick().await.unwrap();
        assert!(h.chain.mempool().is_empty(), "nothing sweeps on its own");

        // The sweep pays the estimate, and the status shows it waiting.
        h.chain.set_fee(4.4);
        let answer = h.control(exit(None)).await.unwrap();
        let [sweep] = h.chain.mempool().try_into().unwrap();
        let fee = 4 * sweep.vsize() as u64;
        assert_eq!(
            answer,
            json!({
                "txid": sweep.compute_txid().to_string(),
                "amount_sat": 50_000 - fee,
                "fee_sat": fee,
                "fee_rate_sat_vb": 4,
                "destination": h.home.to_string(),
                "bond_ids": [1],
                "replaced_txids": [],
                "incomplete": null,
            })
        );
        let status = h.bonds.status().await.unwrap();
        assert_eq!(
            status["sweeps"][0]["txid"],
            sweep.compute_txid().to_string()
        );
        assert_eq!(status["sweeps"][0]["bond_ids"], json!([1]));
        assert_eq!(status["sweeps"][0]["fee_rate_sat_vb"], 4);
        assert_eq!(status["sweeps"][0]["destination"], h.home.to_string());
        assert_eq!(status["bonds"][0]["state"], "sweeping");
        assert_eq!(sweep.input[0].previous_output, paid);
        assert_eq!(sweep.output[0].script_pubkey, h.home.script_pubkey());
        assert_eq!(
            sweep.output[0].value.to_sat(),
            50_000 - 4 * sweep.vsize() as u64
        );

        // Run again, it replaces the sweep, which needs a higher rate, and
        // takes what arrived meanwhile too.
        let error = h.control(exit(None)).await.unwrap_err();
        let error = error.to_string();
        assert!(error.contains("waits to confirm at 4"), "{error}");
        assert!(error.contains("from 5 to"), "{error}");
        let late = h.chain.fund(&address, 20_000);
        h.chain.mine_tx(&late, h.bonds.now());
        let answer = h.control(exit(Some(20))).await.unwrap();
        assert_eq!(
            answer["replaced_txids"],
            json!([sweep.compute_txid().to_string()])
        );
        let [bumped] = h.chain.mempool().try_into().unwrap();
        assert_eq!(bumped.input.len(), 2);
        assert_eq!(bumped.input[0].previous_output, paid);

        // The chain drops it: nothing is kept, so the next run sweeps the
        // same outputs again.
        h.chain
            .0
            .lock()
            .unwrap()
            .txs
            .retain(|(tx, _)| *tx != bumped);
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["sweeps"], json!([]));
        assert_eq!(status["bonds"][0]["state"], "unlocked");
        h.control(exit(Some(2))).await.unwrap();
        let [again] = h.chain.mempool().try_into().unwrap();
        assert_eq!(again.input.len(), 2);

        // Once it confirms, the bond is still listed, now empty, and its
        // proof still published.
        h.chain.mine_tx(&again, h.bonds.now());
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["sweeps"], json!([]));
        assert_eq!(status["bonds"][0]["state"], "empty");
        assert_eq!(status["bonds"][0]["outputs"], json!([]));
        assert_eq!(h.proof().await.unwrap().1, proof);
        assert!(accepts(&proof).is_ok());
        let error = h.control(exit(None)).await.unwrap_err();
        assert!(error.to_string().contains("nothing to sweep"), "{error:#}");
    }

    #[tokio::test]
    async fn a_key_from_another_backup_sweeps_nothing() {
        let h = harness();
        let address = h.lock().await;
        h.chain.fund(&address, 50_000);
        h.chain.mine(h.bonds.now());
        h.bonds.tick().await.unwrap();
        h.unlock(1).await;
        let other = Keypair::from_seckey_slice(&Secp256k1::new(), &[9; 32]).unwrap();
        h.bonds
            .write(KEY_FILE, hex::encode(other.secret_bytes()).as_bytes())
            .unwrap();
        let error = h.control(exit_command(&h.home, Some(2))).await.unwrap_err();
        assert!(error.to_string().contains("not bond 1's key"), "{error:#}");
        assert!(h.chain.mempool().is_empty());
    }

    #[tokio::test]
    async fn a_flooded_address_still_sweeps_its_proven_output() {
        let h = harness();
        let address = h.lock().await;
        let paid = OutPoint::new(h.chain.fund(&address, 50_000).compute_txid(), 1);
        h.chain.mine(h.bonds.now());
        h.bonds.tick().await.unwrap();
        h.unlock(1).await;
        // The server refuses to list the address, as one flooded with dust,
        // and the answer says so.
        h.chain.0.lock().unwrap().flooded = true;
        let answer = h.control(exit_command(&h.home, Some(2))).await.unwrap();
        let [sweep] = h.chain.mempool().try_into().unwrap();
        assert_eq!(sweep.input.len(), 1);
        assert_eq!(sweep.input[0].previous_output, paid);
        assert!(answer["incomplete"].is_string(), "{answer}");
        // Waiting to confirm, it is found and replaced, not swept twice.
        h.control(exit_command(&h.home, Some(3))).await.unwrap();
        let [bumped] = h.chain.mempool().try_into().unwrap();
        assert_ne!(bumped, sweep);
        assert_eq!(bumped.input[0].previous_output, paid);
        // Once it confirms, nothing is left.
        h.chain.mine_tx(&bumped, h.bonds.now());
        let error = h.control(exit_command(&h.home, Some(3))).await.unwrap_err();
        assert!(error.to_string().contains("nothing to sweep"), "{error:#}");
    }
    #[tokio::test]
    async fn one_sweep_takes_every_unlocked_bond_and_leaves_locked_ones_and_dust() {
        let h = harness();
        // Too small to prove, a payment still comes back after the lock;
        // dust beside it, worth less than its fee, is left where it is.
        let first = h.lock().await;
        let short = OutPoint::new(h.chain.fund(&first, 30_000).compute_txid(), 1);
        let dust = OutPoint::new(h.chain.fund(&first, 100).compute_txid(), 1);
        let second = h.lock().await;
        let proven = OutPoint::new(h.chain.fund(&second, 50_000).compute_txid(), 1);
        // A bond locked for longer stays locked.
        let answer = h
            .control(Command::BondLock(Lock {
                lock_seconds: Some(60 * 86_400),
                fund_from_wallet: Some(false),
                new: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        let third = answer["bond"]["address"].as_str().unwrap().to_owned();
        let locked = OutPoint::new(h.chain.fund(&third, 50_000).compute_txid(), 1);
        h.chain.mine(h.bonds.now());
        h.bonds.tick().await.unwrap();
        h.unlock(2).await;

        let answer = h.control(exit_command(&h.home, Some(2))).await.unwrap();
        // The largest first.
        assert_eq!(answer["bond_ids"], json!([1, 2]));
        let [sweep] = h.chain.mempool().try_into().unwrap();
        let inputs: Vec<_> = sweep
            .input
            .iter()
            .map(|input| input.previous_output)
            .collect();
        assert_eq!(inputs, vec![proven, short]);
        assert!(!inputs.contains(&dust) && !inputs.contains(&locked));
        assert_eq!(answer["fee_sat"], 80_000 - sweep.output[0].value.to_sat());
        assert_eq!(
            h.bonds.status().await.unwrap()["sweeps"][0]["fee_sat"],
            answer["fee_sat"]
        );

        // Replaced at a higher rate, the sweep of both bonds is found at
        // either address.
        let answer = h.control(exit_command(&h.home, Some(3))).await.unwrap();
        assert_eq!(
            answer["replaced_txids"],
            json!([sweep.compute_txid().to_string()])
        );
        let [sweep] = h.chain.mempool().try_into().unwrap();

        // Once that sweep confirms, a late payment to an unlocked bond is
        // swept on its own, and the locked bond once its lock passes.
        h.chain.mine_tx(&sweep, h.bonds.now());
        let late = OutPoint::new(h.chain.fund(&first, 20_000).compute_txid(), 1);
        h.chain.mine(h.bonds.now());
        h.control(exit_command(&h.home, Some(2))).await.unwrap();
        let [again] = h.chain.mempool().try_into().unwrap();
        assert_eq!(again.input[0].previous_output, late);
        assert_eq!(again.input.len(), 1);
        h.chain.mine_tx(&again, h.bonds.now());
        h.unlock(3).await;
        h.control(exit_command(&h.home, Some(2))).await.unwrap();
        let [last] = h.chain.mempool().try_into().unwrap();
        assert_eq!(last.input[0].previous_output, locked);
    }

    #[tokio::test]
    async fn dust_waits_rather_than_push_a_sweep_over_the_fee_cap() {
        let h = harness();
        let address = h.lock().await;
        let paid = OutPoint::new(h.chain.fund(&address, 50_000).compute_txid(), 1);
        // Anyone can send dust to a proven bond's address.
        for _ in 0..120 {
            h.chain.fund(&address, 100);
        }
        h.chain.mine(h.bonds.now());
        h.unlock(1).await;
        h.control(exit_command(&h.home, Some(1))).await.unwrap();
        let [sweep] = h.chain.mempool().try_into().unwrap();
        assert_eq!(sweep.input[0].previous_output, paid);
        let total: u64 = 50_000 + 100 * (sweep.input.len() as u64 - 1);
        let fee = total - sweep.output[0].value.to_sat();
        assert!(fee * MAX_FEE_DIVISOR <= total, "{fee} of {total}");
        assert_eq!(sweep.input.len(), 1, "the dust is left");
    }

    #[tokio::test]
    async fn one_sweep_takes_at_most_its_share_and_the_rest_wait() {
        let h = harness();
        let address = h.lock().await;
        for _ in 0..exit::MAX_SWEEP_INPUTS + 5 {
            h.chain.fund(&address, 2_000);
        }
        h.chain.mine(h.bonds.now());
        h.unlock(1).await;
        h.control(exit_command(&h.home, Some(1))).await.unwrap();
        let [sweep] = h.chain.mempool().try_into().unwrap();
        assert_eq!(sweep.input.len(), exit::MAX_SWEEP_INPUTS);
        h.chain.mine_tx(&sweep, h.bonds.now());
        h.control(exit_command(&h.home, Some(1))).await.unwrap();
        let [rest] = h.chain.mempool().try_into().unwrap();
        assert_eq!(rest.input.len(), 5);
    }

    #[tokio::test]
    async fn nothing_to_sweep_says_why() {
        let h = harness();
        // A bond locked briefly and never paid does not count as the next to
        // unlock; the funded one does.
        h.control(Command::BondLock(Lock {
            lock_seconds: Some(86_400),
            fund_from_wallet: Some(false),
            ..Default::default()
        }))
        .await
        .unwrap();
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["bonds"][0]["state"], "awaiting_payment");
        let funded = h.lock().await;
        h.chain.fund(&funded, 50_000);
        h.chain.mine(h.bonds.now());
        h.unlock(1).await;
        let error = h.control(exit_command(&h.home, Some(2))).await.unwrap_err();
        let error = error.to_string();
        assert!(
            error.contains("next bond that holds funds unlocks in about 30 days"),
            "{error}"
        );

        // A payment waiting to confirm is said to, not missed.
        let first = h.bonds.state.lock().await.bonds[0].clone();
        let first_address = h.bonds.address(&first).unwrap().to_string();
        let waiting = h.chain.fund(&first_address, 5_000);
        let error = h.control(exit_command(&h.home, Some(2))).await.unwrap_err();
        assert!(error.to_string().contains("wait to confirm"), "{error:#}");
        h.chain
            .0
            .lock()
            .unwrap()
            .txs
            .retain(|(tx, _)| *tx != waiting);

        // Only dust unlocked: too small at any rate.
        let first = h.bonds.state.lock().await.bonds[0].clone();
        let dust_address = h.bonds.address(&first).unwrap().to_string();
        h.chain.fund(&dust_address, 500);
        h.chain.mine(h.bonds.now());
        let error = h.control(exit_command(&h.home, Some(1))).await.unwrap_err();
        assert!(error.to_string().contains("even at 1 sat/vB"), "{error:#}");
        // The status does not ask to sweep it either.
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["bonds"][0]["state"], "empty");
        assert_eq!(status["unlocked_sat"], 0);
        // Too small at this rate, and the answer names one that works.
        h.chain.fund(&dust_address, 2_000);
        h.chain.mine(h.bonds.now());
        let error = h.control(exit_command(&h.home, Some(2))).await.unwrap_err();
        let error = error.to_string();
        assert!(error.contains("nothing to sweep at 2 sat/vB"), "{error}");
        assert!(error.contains("fee_rate_sat_vb of at most 1"), "{error}");
        // At 1 sat/vB it is worth sweeping, and the status says it waits.
        h.control(exit_command(&h.home, Some(1))).await.unwrap();
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["bonds"][0]["state"], "sweeping");
        assert_eq!(status["sweeps"][0]["fee_rate_sat_vb"], 1);
    }

    #[tokio::test]
    async fn a_sweep_fee_over_a_tenth_of_its_amount_is_refused() {
        let h = harness();
        let address = h.lock().await;
        h.chain.fund(&address, 50_000);
        h.chain.mine(h.bonds.now());
        h.unlock(1).await;
        // At 60 sat/vB the fee would exceed 5,000 of the 50,000 sat.
        h.chain.set_fee(60.0);
        let error = h.control(exit_command(&h.home, None)).await.unwrap_err();
        assert!(error.to_string().contains("a tenth"), "{error:#}");
        assert!(h.chain.mempool().is_empty());
        assert_eq!(h.bonds.status().await.unwrap()["sweeps"], json!([]));
        let error = h.control(exit_command(&h.home, Some(0))).await.unwrap_err();
        assert!(error.to_string().contains("at least 1"), "{error:#}");
        h.control(exit_command(&h.home, Some(30))).await.unwrap();
        // A replacement is held to the same cap.
        let error = h
            .control(exit_command(&h.home, Some(60)))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("a tenth"), "{error:#}");
        let status = h.bonds.status().await.unwrap();
        assert_eq!(status["sweeps"][0]["fee_rate_sat_vb"], 30);
        // The answer says which rate replaces it.
        let error = h
            .control(exit_command(&h.home, Some(30)))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("from 31 to"), "{error:#}");
    }

    #[test]
    fn the_smallest_bond_sweeps_at_1_sat_vb_within_the_fee_cap() {
        assert!(validate_lock(MIN_BOND_SAT - 1, 86_400).is_err());
        validate_lock(MIN_BOND_SAT, 86_400).unwrap();
        let keypair = Keypair::from_seckey_slice(&Secp256k1::new(), &[7; 32]).unwrap();
        let node_id = evidence::tests::node();
        let sweep = script::spend_bond_tx(script::BondSpend {
            keypair: &keypair,
            inputs: vec![script::BondInput {
                bond: script::Prevout {
                    outpoint: OutPoint::null(),
                    value_sat: MIN_BOND_SAT,
                },
                lock: 1_900_000_000,
                node_id: &node_id,
            }],
            destination: ScriptBuf::new_p2tr(
                &Secp256k1::new(),
                keypair.x_only_public_key().0,
                None,
            ),
            fee_rate_sat_vb: 1,
        })
        .unwrap();
        let fee = MIN_BOND_SAT - sweep.output[0].value.to_sat();
        assert!(fee * MAX_FEE_DIVISOR <= MIN_BOND_SAT);
    }

    /// A wallet that only sends on-chain, answering each send with the next
    /// scripted outcome, and hands out a fresh address each time.
    struct OnchainWallet {
        /// Whether it sends and receives on-chain.
        onchain: bool,
        addresses: std::sync::atomic::AtomicU8,
        outcomes: std::sync::Mutex<Vec<&'static str>>,
        sends: std::sync::Mutex<Vec<(String, String, u64)>>,
    }
    #[async_trait::async_trait]
    impl mesh_llm_payments::wallet::WalletProvider for OnchainWallet {
        async fn balance(&self) -> Result<mesh_llm_payments::wallet::Balance> {
            anyhow::bail!("unused")
        }
        async fn transactions(
            &self,
            _: usize,
        ) -> Result<Vec<mesh_llm_payments::wallet::Transaction>> {
            anyhow::bail!("unused")
        }
        async fn create_invoice(
            &self,
            _: Option<u64>,
            _: u32,
        ) -> Result<mesh_llm_wallet::invoice::Invoice> {
            anyhow::bail!("unused")
        }
        async fn pay(
            &self,
            _: &mesh_llm_wallet::invoice::Invoice,
            _: u64,
            _: u64,
        ) -> Result<mesh_llm_payments::wallet::Transaction, PayError> {
            Err(PayError::NotSubmitted(anyhow::anyhow!("unused")))
        }
        async fn lookup(&self, _: &str) -> Result<Option<mesh_llm_payments::wallet::Transaction>> {
            anyhow::bail!("unused")
        }
        async fn wait_for_payment(
            &self,
            _: &str,
        ) -> Result<mesh_llm_payments::wallet::Transaction> {
            anyhow::bail!("unused")
        }
        fn features(&self) -> mesh_llm_wallet::contract::WalletFeatures {
            mesh_llm_wallet::contract::WalletFeatures {
                onchain: self.onchain,
                ..Default::default()
            }
        }
        async fn onchain_address(&self) -> Result<String> {
            ensure!(
                self.onchain,
                "the wallet does not support on-chain payments"
            );
            Ok(wallet_address(self.addresses.fetch_add(1, Relaxed)))
        }
        async fn pay_onchain(
            &self,
            payment_id: &str,
            address: &str,
            amount_sat: u64,
        ) -> Result<mesh_llm_wallet::provider::OnchainPayment, PayError> {
            self.sends
                .lock()
                .unwrap()
                .push((payment_id.into(), address.into(), amount_sat));
            match self.outcomes.lock().unwrap().remove(0) {
                "sent" => Ok(mesh_llm_wallet::provider::OnchainPayment { txid: None }),
                "refused" => Err(PayError::NotSubmitted(anyhow::anyhow!("no funds"))),
                _ => Err(PayError::Uncertain(anyhow::anyhow!("connection lost"))),
            }
        }
    }

    /// The `n`th address the wallet fake hands out.
    fn wallet_address(n: u8) -> String {
        let key = Keypair::from_seckey_slice(&Secp256k1::new(), &[5 + n; 32])
            .unwrap()
            .x_only_public_key()
            .0;
        Address::p2tr(&Secp256k1::new(), key, None, Network::Regtest).to_string()
    }

    /// A regtest seller on a fake chain whose wallet answers on-chain sends
    /// with `outcomes`, and sends and receives on-chain only if `onchain`.
    fn with_wallet(
        outcomes: Vec<&'static str>,
        onchain: bool,
    ) -> (
        tempfile::TempDir,
        Bonds,
        Arc<FakeChain>,
        Arc<OnchainWallet>,
        PaymentService,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let config = Config {
            network: Network::Regtest,
            ..Config::default()
        };
        let bonds = Bonds::new(config, directory.path()).unwrap();
        let chain = Arc::new(FakeChain::default());
        let _ = bonds.chain.set(chain.clone());
        bonds.set_node_id(Some(evidence::tests::node()));
        let wallet = Arc::new(OnchainWallet {
            onchain,
            outcomes: std::sync::Mutex::new(outcomes),
            sends: Default::default(),
            addresses: Default::default(),
        });
        let service = PaymentService::with_provider(directory.path(), wallet.clone()).unwrap();
        (directory, bonds, chain, wallet, service)
    }

    /// A wallet plugin that never comes, as on a node without one.
    struct NeverOpens;

    #[async_trait::async_trait]
    impl mesh_llm_payments::provisioning::WalletFactory for NeverOpens {
        fn is_provisioned(&self, _: &Path) -> bool {
            false
        }
        async fn open(&self, _: &Path) -> Result<Arc<dyn WalletProvider>> {
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn bond_lock_gives_up_on_a_wallet_that_does_not_open() {
        let h = harness();
        let directory = tempfile::tempdir().unwrap();
        let service = PaymentService::with_factory(directory.path(), Arc::new(NeverOpens)).unwrap();
        let error = h
            .bonds
            .control(Command::BondLock(Lock::default()), &service)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the wallet is unavailable (no wallet opened in time); pass fund_from_wallet: false \
             to pay the bond yourself"
        );
        assert!(h.bonds.state.lock().await.bonds.is_empty());
    }

    #[tokio::test]
    async fn bond_lock_asks_the_wallet_again_rather_than_pay_twice() {
        let lock = |amount_sat, confirm, new| {
            Command::BondLock(Lock {
                amount_sat: Some(amount_sat),
                confirm,
                new,
                ..Default::default()
            })
        };

        // The answer is lost; the bond is recorded as the wallet's to pay,
        // and the status asks the wallet again rather than for a payment.
        let (_directory, bonds, _, wallet, service) =
            with_wallet(vec!["uncertain", "sent", "sent"], true);
        let answer = bonds
            .control(lock(2_000_000, true, false), &service)
            .await
            .unwrap();
        assert_eq!(answer["locked"], true);
        assert_eq!(answer["wallet_error"], "connection lost");
        let status = bonds.status().await.unwrap();
        assert_eq!(status["bonds"][0]["state"], "awaiting_payment");
        assert_eq!(status["bonds"][0]["funding"], "wallet");
        // Repeated, even with "confirm": true, it asks about the same bond:
        // the same payment ID, which the wallet pays only once.
        let answer = bonds
            .control(lock(2_000_000, true, false), &service)
            .await
            .unwrap();
        assert_eq!(
            (&answer["locked"], &answer["back_up"]),
            (&json!(false), &Value::Null)
        );
        assert_eq!(answer["wallet_error"], Value::Null);
        assert_eq!(
            bonds.status().await.unwrap()["bonds"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        // "new": true locks and pays another, as a payment of its own.
        bonds
            .control(lock(70_000, false, true), &service)
            .await
            .unwrap();
        let status = bonds.status().await.unwrap();
        let sends = wallet.sends.lock().unwrap().clone();
        assert_eq!(sends.len(), 3);
        assert_eq!(sends[0], sends[1], "the same payment, asked about again");
        assert_ne!(sends[0].0, sends[2].0, "each bond is its own payment");
        assert_eq!(sends[2].1, status["bonds"][1]["address"].as_str().unwrap());
        assert_eq!(sends[2].2, 70_000);

        // Refused, the bond stays in use: only the operator moves on, by
        // paying it or with "new": true.
        let (_directory, bonds, _, wallet, service) =
            with_wallet(vec!["refused", "refused", "sent"], true);
        let answer = bonds
            .control(lock(70_000, false, false), &service)
            .await
            .unwrap();
        assert_eq!(
            (&answer["locked"], &answer["wallet_error"]),
            (&json!(true), &json!("no funds"))
        );
        let answer = bonds
            .control(lock(70_000, false, false), &service)
            .await
            .unwrap();
        assert_eq!(
            (&answer["locked"], &answer["wallet_error"]),
            (&json!(false), &json!("no funds"))
        );
        assert_eq!(
            bonds.status().await.unwrap()["bonds"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        bonds
            .control(lock(70_000, false, true), &service)
            .await
            .unwrap();
        let sends = wallet.sends.lock().unwrap().clone();
        assert_eq!(sends[0], sends[1]);
        assert_ne!(sends[0].0, sends[2].0);

        // A refusal of the repeat says nothing of the first ask, which may
        // have paid: nothing else is locked or paid.
        let (_directory, bonds, _, wallet, service) =
            with_wallet(vec!["uncertain", "refused"], true);
        bonds
            .control(lock(70_000, false, false), &service)
            .await
            .unwrap();
        bonds
            .control(lock(70_000, false, false), &service)
            .await
            .unwrap();
        assert_eq!(
            bonds.status().await.unwrap()["bonds"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(wallet.sends.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_wallet_without_on_chain_leaves_paying_and_sweeping_to_the_operator() {
        let (_directory, bonds, chain, wallet, service) = with_wallet(vec![], false);
        let funded = |fund_from_wallet| {
            Command::BondLock(Lock {
                fund_from_wallet,
                ..Default::default()
            })
        };
        let error = bonds
            .control(funded(Some(true)), &service)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("cannot send on-chain"),
            "{error:#}"
        );
        assert_eq!(bonds.status().await.unwrap()["bonds"], json!([]));

        // By default the operator pays the address the plugin reports.
        let answer = bonds.control(funded(None), &service).await.unwrap();
        assert!(wallet.sends.lock().unwrap().is_empty());
        assert_eq!(answer["bond"]["state"], "awaiting_payment");
        let address = answer["bond"]["address"].as_str().unwrap();
        chain.fund(address, 50_000);
        chain.mine(bonds.now());
        let lock = u64::from(bonds.state.lock().await.bonds[0].lock);
        bonds.skew.store(lock + 60 - now(), Relaxed);
        chain.0.lock().unwrap().mtp = lock + 1;

        // The sweep needs an address of another wallet.
        let exit = |address: Option<String>| Command::BondExit {
            address,
            fee_rate_sat_vb: Some(2),
        };
        let error = bonds.control(exit(None), &service).await.unwrap_err();
        assert!(format!("{error:#}").contains("pass address"), "{error:#}");
        // Nor is a wallet that does not open waited for.
        let elsewhere_directory = tempfile::tempdir().unwrap();
        let never =
            PaymentService::with_factory(elsewhere_directory.path(), Arc::new(NeverOpens)).unwrap();
        let error = bonds.control(exit(None), &never).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "the wallet gave no on-chain address (no wallet opened in time); pass address"
        );
        let elsewhere = wallet_address(9);
        bonds
            .control(exit(Some(elsewhere.clone())), &service)
            .await
            .unwrap();
        let [sweep] = chain.mempool().try_into().unwrap();
        assert_eq!(
            sweep.output[0].script_pubkey,
            bonds.script_of(&elsewhere).unwrap()
        );
    }

    #[tokio::test]
    async fn an_exit_sweeps_to_the_wallet_and_a_replacement_never_moves_it_unasked() {
        let (_directory, bonds, chain, _, service) = with_wallet(vec![], true);
        let answer = bonds.control(lock_command(), &service).await.unwrap();
        let address = answer["bond"]["address"].as_str().unwrap();
        chain.fund(address, 50_000);
        chain.mine(bonds.now());
        let lock = u64::from(bonds.state.lock().await.bonds[0].lock);
        bonds.skew.store(lock + 60 - now(), Relaxed);
        chain.0.lock().unwrap().mtp = lock + 1;
        let exit = |address: Option<String>, rate| Command::BondExit {
            address,
            fee_rate_sat_vb: Some(rate),
        };
        bonds.control(exit(None, 2), &service).await.unwrap();
        let [sweep] = chain.mempool().try_into().unwrap();
        let home = bonds.script_of(&wallet_address(0)).unwrap();
        assert_eq!(sweep.output[0].script_pubkey, home);

        // The wallet now gives another address: a replacement does not
        // quietly move the funds there, nor take where the sweep it replaces
        // pays from the server, but refuses and names both.
        let error = bonds.control(exit(None, 3), &service).await.unwrap_err();
        let error = error.to_string();
        assert!(error.contains(&wallet_address(0)), "{error}");
        assert!(error.contains(&wallet_address(1)), "{error}");
        assert_eq!(chain.mempool(), vec![sweep]);
        bonds
            .control(exit(Some(wallet_address(0)), 3), &service)
            .await
            .unwrap();
        let [bumped] = chain.mempool().try_into().unwrap();
        assert_eq!(bumped.output[0].script_pubkey, home);
        let elsewhere = wallet_address(9);
        bonds
            .control(exit(Some(elsewhere.clone()), 4), &service)
            .await
            .unwrap();
        let [redirected] = chain.mempool().try_into().unwrap();
        assert_eq!(
            redirected.output[0].script_pubkey,
            bonds.script_of(&elsewhere).unwrap()
        );
    }

    #[test]
    fn the_bond_key_is_created_once_and_kept_private() {
        let directory = tempfile::tempdir().unwrap();
        let bonds = Bonds::new(Config::default(), directory.path()).unwrap();
        let created = bonds.keypair(true).unwrap().unwrap();
        assert_eq!(bonds.keypair(false).unwrap().unwrap(), created);
        assert_eq!(bonds.keypair(true).unwrap().unwrap(), created);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(directory.path().join(KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }
}
