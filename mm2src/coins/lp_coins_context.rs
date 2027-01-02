use super::*;
use crate::activation_locks::{ActivationGuard, ActivationLocks};
use crate::coin_work::{CoinWork, PendingCoinWork};
use crate::request_fee_scope::{explicit_fee_estimate_cache_secs, FeeEstimateCache};
use crate::rpc_command::get_my_address::PathToAddress;
use crate::utxo::rpc_clients::electrum_client_registry::ElectrumClientRegistry;
use crate::utxo::spent_record_registry::SpentRecordRegistry;
use std::collections::{BTreeSet, HashSet};

#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub enum MmCoinEnum {
    UtxoCoin(UtxoStandardCoin),
    QtumCoin(QtumCoin),
    Qrc20Coin(Qrc20Coin),
    EthCoin(EthCoin),
    ZCoin(ZCoin),
    Bch(BchCoin),
    SlpToken(SlpToken),
    SolanaCoin(SolanaCoin),
    SplToken(SplToken),
    #[cfg(not(target_arch = "wasm32"))]
    LightningCoin(LightningCoin),
    SiaCoin(siacoin::SiaCoin),
    TendermintCoin(tendermint::TendermintCoin),
    TendermintToken(tendermint::TendermintToken),
    Test(TestCoin),
}
impl From<UtxoStandardCoin> for MmCoinEnum {
    fn from(c: UtxoStandardCoin) -> MmCoinEnum { MmCoinEnum::UtxoCoin(c) }
}
impl From<EthCoin> for MmCoinEnum {
    fn from(c: EthCoin) -> MmCoinEnum { MmCoinEnum::EthCoin(c) }
}
impl From<TestCoin> for MmCoinEnum {
    fn from(c: TestCoin) -> MmCoinEnum { MmCoinEnum::Test(c) }
}
impl From<SolanaCoin> for MmCoinEnum {
    fn from(c: SolanaCoin) -> MmCoinEnum { MmCoinEnum::SolanaCoin(c) }
}
impl From<SplToken> for MmCoinEnum {
    fn from(c: SplToken) -> MmCoinEnum { MmCoinEnum::SplToken(c) }
}
impl From<QtumCoin> for MmCoinEnum {
    fn from(coin: QtumCoin) -> Self { MmCoinEnum::QtumCoin(coin) }
}
impl From<Qrc20Coin> for MmCoinEnum {
    fn from(c: Qrc20Coin) -> MmCoinEnum { MmCoinEnum::Qrc20Coin(c) }
}
impl From<BchCoin> for MmCoinEnum {
    fn from(c: BchCoin) -> MmCoinEnum { MmCoinEnum::Bch(c) }
}
impl From<SlpToken> for MmCoinEnum {
    fn from(c: SlpToken) -> MmCoinEnum { MmCoinEnum::SlpToken(c) }
}
#[cfg(not(target_arch = "wasm32"))]
impl From<LightningCoin> for MmCoinEnum {
    fn from(c: LightningCoin) -> MmCoinEnum { MmCoinEnum::LightningCoin(c) }
}
impl From<ZCoin> for MmCoinEnum {
    fn from(c: ZCoin) -> MmCoinEnum { MmCoinEnum::ZCoin(c) }
}
impl From<siacoin::SiaCoin> for MmCoinEnum {
    fn from(c: siacoin::SiaCoin) -> MmCoinEnum { MmCoinEnum::SiaCoin(c) }
}
impl From<tendermint::TendermintCoin> for MmCoinEnum {
    fn from(c: tendermint::TendermintCoin) -> MmCoinEnum { MmCoinEnum::TendermintCoin(c) }
}
impl From<tendermint::TendermintToken> for MmCoinEnum {
    fn from(c: tendermint::TendermintToken) -> MmCoinEnum { MmCoinEnum::TendermintToken(c) }
}
impl Deref for MmCoinEnum {
    type Target = dyn MmCoin;
    fn deref(&self) -> &dyn MmCoin {
        match self {
            MmCoinEnum::UtxoCoin(ref c) => c,
            MmCoinEnum::QtumCoin(ref c) => c,
            MmCoinEnum::Qrc20Coin(ref c) => c,
            MmCoinEnum::EthCoin(ref c) => c,
            MmCoinEnum::Bch(ref c) => c,
            MmCoinEnum::SlpToken(ref c) => c,
            #[cfg(not(target_arch = "wasm32"))]
            MmCoinEnum::LightningCoin(ref c) => c,
            MmCoinEnum::ZCoin(ref c) => c,
            MmCoinEnum::Test(ref c) => c,
            MmCoinEnum::SolanaCoin(ref c) => c,
            MmCoinEnum::SplToken(ref c) => c,
            MmCoinEnum::SiaCoin(ref c) => c,
            MmCoinEnum::TendermintCoin(ref c) => c,
            MmCoinEnum::TendermintToken(ref c) => c,
        }
    }
}
impl MmCoinEnum {
    /// Whether the coin's keys are held by a hardware wallet (the Trezor key policy). The host never exports the
    /// private key of such a coin.
    pub fn uses_trezor_policy(&self) -> bool {
        match self {
            MmCoinEnum::UtxoCoin(ref c) => matches!(c.as_ref().priv_key_policy, PrivKeyPolicy::Trezor),
            MmCoinEnum::QtumCoin(ref c) => matches!(c.as_ref().priv_key_policy, PrivKeyPolicy::Trezor),
            MmCoinEnum::Qrc20Coin(ref c) => matches!(c.as_ref().priv_key_policy, PrivKeyPolicy::Trezor),
            MmCoinEnum::Bch(ref c) => matches!(c.as_ref().priv_key_policy, PrivKeyPolicy::Trezor),
            MmCoinEnum::SlpToken(ref c) => matches!(c.as_ref().priv_key_policy, PrivKeyPolicy::Trezor),
            MmCoinEnum::EthCoin(ref c) => c.uses_hardware_signer(),
            _ => false,
        }
    }

    /// The hardware context a coin of the Trezor key policy was activated with: its device digest is the identity
    /// the coin keeps for the lifetime of its activation (CRD ch.05 R58a). `None` for a coin that holds no such
    /// record, which every coin of another policy does.
    pub(crate) fn activation_hardware_context(&self) -> Option<crypto::HardwareWalletArc> {
        match self {
            MmCoinEnum::UtxoCoin(ref c) => c.as_ref().hw_ctx.clone(),
            MmCoinEnum::QtumCoin(ref c) => c.as_ref().hw_ctx.clone(),
            MmCoinEnum::Qrc20Coin(ref c) => c.as_ref().hw_ctx.clone(),
            MmCoinEnum::Bch(ref c) => c.as_ref().hw_ctx.clone(),
            MmCoinEnum::SlpToken(ref c) => c.as_ref().hw_ctx.clone(),
            MmCoinEnum::EthCoin(ref c) => c.activation_hardware_context(),
            _ => None,
        }
    }

    pub fn is_utxo_in_native_mode(&self) -> bool {
        match self {
            MmCoinEnum::UtxoCoin(ref c) => c.as_ref().rpc_client.is_native(),
            MmCoinEnum::QtumCoin(ref c) => c.as_ref().rpc_client.is_native(),
            MmCoinEnum::Qrc20Coin(ref c) => c.as_ref().rpc_client.is_native(),
            MmCoinEnum::Bch(ref c) => c.as_ref().rpc_client.is_native(),
            MmCoinEnum::SlpToken(ref c) => c.as_ref().rpc_client.is_native(),
            #[cfg(all(not(target_arch = "wasm32"), feature = "zhtlc"))]
            MmCoinEnum::ZCoin(ref c) => c.as_ref().rpc_client.is_native(),
            _ => false,
        }
    }
}
/// The registry of the activated coins: the coins by ticker, the passive platform coins, and for each platform coin
/// the tickers of its dependent tokens and layer-two coins (CRD ch.43 R43.1E.5 and R43.1E.6).
///
/// A coin is *registered* when it is in the registry, and *active* when it is registered and not passive. The
/// registry has no `Deref` to its map: a reader asks for the [`active`](Self::active) view or the
/// [`registered`](Self::registered) view, so each site states which of the two it means. Every change goes through
/// the methods below, so the three parts stay consistent.
#[derive(Default)]
pub(crate) struct CoinRegistry {
    entries: HashMap<String, MmCoinEnum>,
    /// What the node does with each coin that joins the registry, on every activation route; the swap layer's watcher
    /// subscription (CRD ch.09 §9.10B B5). `None` until the node registers it.
    registered_hook: Option<CoinRegisteredHook>,
    /// The background work of each registered instance, by ticker; its id is the identity of the instance (CRD ch.43
    /// R43.1E.5 item 4, ch.55 R55.4.9). A ticker is a key here exactly when it is a key of `entries`.
    work: HashMap<String, Arc<CoinWork>>,
    /// The registered platform coins that are passive. A ticker in this set is a key of `entries`.
    passive: HashSet<String>,
    dependents: HashMap<String, BTreeSet<String>>,
}
/// What the node does with a coin that joins the registry (CRD ch.09 §9.10B B5). It runs while the registry is held,
/// so it must not wait and must not read the registry.
pub type CoinRegisteredHook = Arc<dyn Fn(&MmCoinEnum) + Send + Sync>;
/// The coins that are registered and not passive: what every method that needs an active coin sees (CRD ch.43
/// R43.1E.6 item 1).
pub(crate) struct ActiveCoins<'a>(&'a CoinRegistry);
impl<'a> ActiveCoins<'a> {
    pub(crate) fn get(&self, ticker: &str) -> Option<&'a MmCoinEnum> {
        if self.0.passive.contains(ticker) {
            return None;
        }
        self.0.entries.get(ticker)
    }
}
/// The coins that are registered, active or passive: what the checks that a passive coin still takes part in see
/// (CRD ch.43 R43.1E.6 items 2, 3 and 6).
pub(crate) struct RegisteredCoins<'a>(&'a CoinRegistry);
impl<'a> RegisteredCoins<'a> {
    pub(crate) fn get(&self, ticker: &str) -> Option<&'a MmCoinEnum> { self.0.entries.get(ticker) }
    pub(crate) fn contains(&self, ticker: &str) -> bool { self.0.entries.contains_key(ticker) }
    /// The background work of the registered instance of `ticker`.
    pub(crate) fn work(&self, ticker: &str) -> Option<&'a Arc<CoinWork>> { self.0.work.get(ticker) }
    /// The identity of the registered instance of `ticker` (CRD ch.55 R55.4.9). A passive platform is registered.
    pub(crate) fn instance_id(&self, ticker: &str) -> Option<u64> { self.0.work.get(ticker).map(|work| work.id()) }
    pub(crate) fn keys(&self) -> impl Iterator<Item = &'a String> { self.0.entries.keys() }
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'a String, &'a MmCoinEnum)> { self.0.entries.iter() }
    pub(crate) fn values(&self) -> impl Iterator<Item = &'a MmCoinEnum> { self.0.entries.values() }
    /// Whether `ticker` is a registered platform coin that is passive.
    pub(crate) fn is_passive(&self, ticker: &str) -> bool { self.0.passive.contains(ticker) }
}
impl CoinRegistry {
    /// The coins that are registered and not passive.
    pub(crate) fn active(&self) -> ActiveCoins<'_> { ActiveCoins(self) }
    /// The coins that are registered, active or passive.
    pub(crate) fn registered(&self) -> RegisteredCoins<'_> { RegisteredCoins(self) }
    /// Registers a coin that joins no platform's dependent set: a platform or standalone coin, or a token of
    /// the legacy `enable`/`electrum` (R43.1E.5 item 1).
    ///
    /// The entry gets a new, empty [`CoinWork`]; an activation that spawned work while it built the instance uses
    /// [`Self::insert_with_work`].
    pub(crate) fn insert(&mut self, ticker: String, coin: MmCoinEnum) -> Option<MmCoinEnum> {
        self.insert_with_work(ticker, coin, CoinWork::new())
    }
    /// Like [`Self::insert`], with the work of the activation that built the instance. A replaced entry loses its
    /// work.
    pub(crate) fn insert_with_work(
        &mut self,
        ticker: String,
        coin: MmCoinEnum,
        work: Arc<CoinWork>,
    ) -> Option<MmCoinEnum> {
        if let Some(replaced) = self.work.insert(ticker.clone(), work) {
            replaced.abort_all();
        }
        if let Some(hook) = &self.registered_hook {
            hook(&coin);
        }
        self.entries.insert(ticker, coin)
    }
    /// Registers a token or layer-two coin and records it as a dependent of `platform`.
    pub(crate) fn insert_dependent(&mut self, platform: &str, ticker: String, coin: MmCoinEnum) {
        self.insert_dependent_with_work(platform, ticker, coin, CoinWork::new());
    }
    /// Like [`Self::insert_dependent`], with the work of the activation that built the instance.
    pub(crate) fn insert_dependent_with_work(
        &mut self,
        platform: &str,
        ticker: String,
        coin: MmCoinEnum,
        work: Arc<CoinWork>,
    ) {
        self.dependents
            .entry(platform.to_owned())
            .or_default()
            .insert(ticker.clone());
        self.insert_with_work(ticker, coin, work);
    }
    /// Records `ticker` in the dependent set of `platform` without registering a coin. A ticker that is already a
    /// member stays one.
    pub(crate) fn add_dependent_ticker(&mut self, platform: &str, ticker: String) {
        self.dependents.entry(platform.to_owned()).or_default().insert(ticker);
    }
    /// Makes the passive platform coin `ticker` active again (CRD ch.43 R43.1F.3 item 5). Returns `false`, and
    /// changes nothing, when the ticker is not a registered passive coin.
    pub(crate) fn make_active(&mut self, ticker: &str) -> bool { self.passive.remove(ticker) }
    /// Removes a coin, passive or not. The coin leaves the dependent set of its platform and loses its passive
    /// flag, and a platform loses its own set: its tokens stay registered (CRD ch.43 §43.1E compatibility note
    /// item 2). A platform whose last dependent leaves stays registered, and passive if it was (R43.1E.6 item 5).
    ///
    /// Hands the instance's [`CoinWork`] back, not yet aborted, so that the caller ends it (CRD ch.43 R43.1E.5 item
    /// 4).
    pub(crate) fn remove(&mut self, ticker: &str) -> Option<(MmCoinEnum, Arc<CoinWork>)> {
        let removed = self.entries.remove(ticker)?;
        let work = self.work.remove(ticker).unwrap_or_else(CoinWork::new);
        self.passive.remove(ticker);
        self.dependents.remove(ticker);
        self.dependents.retain(|_, set| {
            set.remove(ticker);
            !set.is_empty()
        });
        Some((removed, work))
    }
    /// Makes a registered platform coin that has at least one dependent passive (R43.1E.5 item 3). Returns
    /// `false`, and changes nothing, for a ticker that is not registered or has no dependent: only a platform
    /// can be passive.
    pub(crate) fn make_passive(&mut self, ticker: &str) -> bool {
        if !self.entries.contains_key(ticker) || self.dependents_of(ticker).is_empty() {
            return false;
        }
        self.passive.insert(ticker.to_owned());
        true
    }
    /// The tickers of the dependents of `platform`.
    pub(crate) fn dependents_of(&self, platform: &str) -> BTreeSet<String> {
        self.dependents.get(platform).cloned().unwrap_or_default()
    }
}
pub struct CoinsContext {
    /// The activated coins by ticker, with the dependent set of each platform. Similar to `LP_coins`.
    pub(crate) coins: AsyncMutex<CoinRegistry>,
    /// The per-ticker activation locks that serialize activations of the same ticker (CRD ch.55 R55.1.12).
    activation_locks: ActivationLocks,
    /// The Electrum clients that QTUM and its QRC20 tokens share, by weak reference (CRD ch.38 D38.6.4Q.1 status note).
    pub(crate) electrum_clients: ElectrumClientRegistry,
    /// The recently-spent records that QTUM and its QRC20 tokens share, by weak reference (CRD ch.38 D38.6.4Q.4
    /// status note).
    pub(crate) spent_records: SpentRecordRegistry,
    /// The places in the chains of unconfirmed transactions that the swaps found unfinished at start-up keep until
    /// they resume, by coin; every UTXO coin's ledger of places takes its entries at its next check
    /// (`utxo::chain_room::PendingChainPlaces`).
    pub(crate) pending_chain_places: Arc<crate::utxo::chain_room::PendingChainPlaces>,
    pub(crate) balance_update_handlers: AsyncMutex<Vec<Box<dyn BalanceTradeFeeUpdatedHandler + Send + Sync>>>,
    /// The swap layer's reader of the saved swaps that are not finished, registered at start; a shielded
    /// coin's activation checks the key against it (CRD ch.39 R39.8.0bd).
    unfinished_swaps_view: parking_lot::Mutex<Option<Arc<dyn crate::z_coin::UnfinishedSwapsView>>>,
    pub(crate) withdraw_task_manager: WithdrawTaskManagerShared,
    pub(crate) create_account_manager: CreateAccountTaskManagerShared,
    pub(crate) get_new_address_manager: GetNewAddressTaskManagerShared,
    pub(crate) scan_addresses_manager: ScanAddressesTaskManagerShared,
    pub(crate) account_balance_task_manager: AccountBalanceTaskManagerShared,
    /// The fee estimates that order-posting requests obtained (CRD ch.38 R38.6.6j item 2).
    pub(crate) fee_estimate_cache: Arc<FeeEstimateCache>,
    /// The cached balance and allowance reads of the order-time checks, one map per EVM platform (CRD ch.35, status
    /// note of 2026-12-27 after T35.69, item 2).
    pub(crate) evm_read_cache: Arc<crate::eth::EvmReadCache>,
    /// The nonces of the last accepted EVM broadcasts, by chain and sending address (CRD ch.35 R35.1.12A item 1).
    pub(crate) evm_accepted_nonces: crate::eth::AcceptedNonces,
    /// The locks that order the EVM sites which read a nonce and sign with it, by chain and sending address (CRD
    /// ch.35, status note of 2026-12-14 after T35.41, item 3).
    pub(crate) evm_nonce_locks: crate::eth::NonceLocks,
    /// The tickers whose last activation relaxed their swap evidence to a single host (`swap_evidence_allow_single_host`).
    single_host_relaxed: parking_lot::Mutex<BTreeSet<String>>,
    /// The BCH tickers whose last activation relaxed their SLP token reads to a single bchd host. A set apart from
    /// `single_host_relaxed`, so that the bchd outcome never overwrites the Electrum-list outcome of the same ticker.
    single_bchd_host_relaxed: parking_lot::Mutex<BTreeSet<String>>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) tx_history_db: SharedDb<TxHistoryDb>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) hd_wallet_db: SharedDb<HDWalletDb>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) hd_wallet_set_aside_db: SharedDb<crate::hd_wallet_storage::HDWalletSetAsideDb>,
    #[cfg(target_arch = "wasm32")]
    pub(crate) block_headers_storage_db: SharedDb<BlockHeaderStorageDb>,
}
#[derive(Debug)]
pub struct CoinIsAlreadyActivatedErr {
    pub ticker: String,
}
#[derive(Debug)]
pub struct PlatformIsAlreadyActivatedErr {
    pub ticker: String,
}
/// The registered token that a platform-with-tokens request refused (CRD ch.43 R43.1F.4).
#[derive(Debug)]
pub struct RegisteredTokenRefused {
    pub ticker: String,
}
/// The passive platform entry that a re-activation started from is not registered and passive any more.
#[derive(Debug)]
pub struct PlatformNotPassiveErr {
    pub ticker: String,
}
/// What a platform-with-tokens request does with a requested token that is already registered (CRD ch.43
/// R43.1F.4, D43.1F.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegisteredTokenPolicy {
    /// A registered token that is a dependent of the platform, or whose instance belongs to it, is kept; a registered
    /// token of another platform is refused.
    Refuse,
    /// The registered instance is kept whatever it is (the reference behavior of R43.1F.4).
    Keep,
}
impl RegisteredTokenPolicy {
    /// The policy a node uses when `reactivation_registered_token` is absent or `null`.
    pub const DEFAULT: RegisteredTokenPolicy = RegisteredTokenPolicy::Refuse;

    /// Reads the top-level `reactivation_registered_token` member of the startup configuration (CRD ch.43
    /// D43.1F.1): `"refuse"` or `"keep"`; an absent or `null` member selects [`Self::DEFAULT`]. Any other value is an error
    /// that names the member and the two values.
    pub fn from_conf(conf: &Json) -> Result<RegisteredTokenPolicy, String> {
        match conf.get("reactivation_registered_token") {
            None | Some(Json::Null) => Ok(Self::DEFAULT),
            Some(Json::String(value)) if value == "refuse" => Ok(RegisteredTokenPolicy::Refuse),
            Some(Json::String(value)) if value == "keep" => Ok(RegisteredTokenPolicy::Keep),
            Some(other) => Err(format!(
                "Invalid `reactivation_registered_token` in the configuration: {other}; it must be \"refuse\" or \"keep\""
            )),
        }
    }
}
impl CoinsContext {
    /// The registered reader of the unfinished swaps, if the swap layer has registered one.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn unfinished_swaps_view(&self) -> Option<Arc<dyn crate::z_coin::UnfinishedSwapsView>> {
        self.unfinished_swaps_view.lock().clone()
    }

    /// Records whether the activation of `ticker` relaxed its swap evidence to a single host.
    pub(crate) fn set_single_host_relaxed(&self, ticker: &str, relaxed: bool) {
        let mut set = self.single_host_relaxed.lock();
        if relaxed {
            set.insert(ticker.to_owned());
        } else {
            set.remove(ticker);
        }
    }

    pub(crate) fn is_single_host_relaxed(&self, ticker: &str) -> bool {
        self.single_host_relaxed.lock().contains(ticker)
    }

    /// Records whether the activation of the BCH platform `ticker` relaxed its SLP token reads to a single bchd host.
    pub(crate) fn set_single_bchd_host_relaxed(&self, ticker: &str, relaxed: bool) {
        let mut set = self.single_bchd_host_relaxed.lock();
        if relaxed {
            set.insert(ticker.to_owned());
        } else {
            set.remove(ticker);
        }
    }

    pub(crate) fn is_single_bchd_host_relaxed(&self, ticker: &str) -> bool {
        self.single_bchd_host_relaxed.lock().contains(ticker)
    }

    /// Registers what the node does with each coin that joins the registry (CRD ch.09 §9.10B B5). A second
    /// registration replaces the first.
    pub(crate) async fn set_coin_registered_hook(&self, hook: CoinRegisteredHook) {
        self.coins.lock().await.registered_hook = Some(hook);
    }

    pub(crate) fn has_unfinished_swaps_view(&self) -> bool { self.unfinished_swaps_view.lock().is_some() }

    pub(crate) fn set_unfinished_swaps_view(&self, view: Arc<dyn crate::z_coin::UnfinishedSwapsView>) {
        *self.unfinished_swaps_view.lock() = Some(view);
    }

    /// Obtains a reference to this crate context, creating it if necessary.
    pub fn from_ctx(ctx: &MmArc) -> Result<Arc<CoinsContext>, String> {
        Ok(try_s!(from_ctx(&ctx.coins_ctx, move || {
            // A node whose top-level setting is invalid does not start; this only keeps the guard.
            explicit_fee_estimate_cache_secs(&ctx.conf)?;
            Ok(CoinsContext {
                coins: AsyncMutex::new(CoinRegistry::default()),
                activation_locks: ActivationLocks::default(),
                electrum_clients: ElectrumClientRegistry::default(),
                spent_records: SpentRecordRegistry::default(),
                pending_chain_places: Default::default(),
                balance_update_handlers: AsyncMutex::new(vec![]),
                unfinished_swaps_view: parking_lot::Mutex::new(None),
                withdraw_task_manager: WithdrawTaskManager::new_shared(),
                create_account_manager: CreateAccountTaskManager::new_shared(),
                get_new_address_manager: GetNewAddressTaskManager::new_shared(),
                scan_addresses_manager: ScanAddressesTaskManager::new_shared(),
                account_balance_task_manager: AccountBalanceTaskManager::new_shared(),
                fee_estimate_cache: Arc::new(FeeEstimateCache::for_node(ctx)),
                evm_read_cache: Default::default(),
                evm_accepted_nonces: Default::default(),
                evm_nonce_locks: Default::default(),
                single_host_relaxed: parking_lot::Mutex::new(BTreeSet::new()),
                single_bchd_host_relaxed: parking_lot::Mutex::new(BTreeSet::new()),
                #[cfg(target_arch = "wasm32")]
                tx_history_db: ConstructibleDb::new_shared(ctx),
                #[cfg(target_arch = "wasm32")]
                hd_wallet_db: ConstructibleDb::new_shared(ctx),
                #[cfg(target_arch = "wasm32")]
                hd_wallet_set_aside_db: ConstructibleDb::new_shared(ctx),
                #[cfg(target_arch = "wasm32")]
                block_headers_storage_db: ConstructibleDb::new_shared(ctx),
            })
        })))
    }

    /// Puts the node's fee-estimate cache (CRD ch.38 R38.6.6j) and its EVM read cache (CRD ch.35, status note of
    /// 2026-12-27 after T35.69) on the given clock, in milliseconds. Meant for tests that drive simulated time.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn use_test_clock(&self, clock: Arc<dyn Fn() -> u64 + Send + Sync>) {
        let fee_clock = clock.clone();
        self.fee_estimate_cache.use_test_clock(move || fee_clock());
        self.evm_read_cache.use_test_clock(move || clock());
    }

    /// Drops the EVM read cache's entries of `platform` and starts its settle time, as an own broadcast of the platform
    /// does (CRD ch.35, status note of 2026-12-27 after T35.69, item 3). Meant for tests.
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn drop_evm_reads_after_broadcast(&self, platform: &str) { self.evm_read_cache.drop_after_broadcast(platform) }

    /// The wakes of the maker balance watch of the EVM platform `platform` (CRD ch.35, status note of 2027-01-01 after
    /// T35.78, item 9): one message each time `my_balance` with `fresh: true` stored an amount of the platform that
    /// differs from the one stored before, or where none was stored (as after an own broadcast), at most one per 5
    /// seconds. A later call replaces the channel, so only the latest watch of the platform is woken.
    pub fn evm_balance_wakes(&self, platform: &str) -> futures::channel::mpsc::UnboundedReceiver<()> {
        self.evm_read_cache.balance_wakes(platform)
    }

    /// Waits until no other activation of any of `tickers` is running and returns the guard that holds their
    /// activation locks (CRD ch.55 R55.1.12).
    ///
    /// Every activation path takes this before it builds anything and keeps the guard until it has registered
    /// the coin and finished the steps that belong to the activation. After the wait it must check again
    /// whether the ticker is registered, because the activation it waited for may have registered it. A path
    /// that registers several tickers names all of them. The lock is not reentrant: a path holds one guard.
    pub async fn lock_activation(&self, tickers: &[&str]) -> Result<ActivationGuard, String> {
        self.activation_locks.lock(tickers).await
    }

    /// Like [`Self::lock_activation`], for the activation of a token or layer-two coin: the locks of `tickers` are
    /// taken exclusively and the lock of the `platform` shared, in one call (CRD ch.43 D43.1F.2 (b)). Several
    /// tokens of one platform activate in parallel, and a `disable_coin` or an activation of the platform, which
    /// take its lock exclusively, wait for them.
    pub async fn lock_activation_under(&self, platform: &str, tickers: &[&str]) -> Result<ActivationGuard, String> {
        self.activation_locks.lock_with_shared(&[platform], tickers).await
    }

    pub async fn add_coin(&self, coin: MmCoinEnum) -> Result<(), MmError<CoinIsAlreadyActivatedErr>> {
        self.add_coin_with_work(coin, PendingCoinWork::new()).await
    }

    /// Like [`Self::add_coin`], for an instance whose build spawned background work: the work registered with `work`
    /// is kept by the registry on success, and ended when the ticker is refused (CRD ch.43 §43.1E not-established
    /// item (1)).
    pub async fn add_coin_with_work(
        &self,
        coin: MmCoinEnum,
        work: PendingCoinWork,
    ) -> Result<(), MmError<CoinIsAlreadyActivatedErr>> {
        let mut coins = self.coins.lock().await;
        // A passive platform is registered: its ticker counts as already activated until the re-activation of a
        // passive platform is built (CRD ch.43 R43.1E.6 item 6).
        if coins.registered().contains(coin.ticker()) {
            return MmError::err(CoinIsAlreadyActivatedErr {
                ticker: coin.ticker().into(),
            });
        }

        self.fee_estimate_cache.forget_coin(coin.ticker());
        self.forget_cached_reads(&coin);
        coins.insert_with_work(coin.ticker().into(), coin, work.into_work());
        Ok(())
    }

    /// Registers a token or layer-two coin of `platform_ticker` and records it in that platform's dependent set
    /// (CRD ch.43 R43.1E.5 item 1). Refuses a registered ticker like [`Self::add_coin`].
    pub async fn add_token(
        &self,
        platform_ticker: &str,
        coin: MmCoinEnum,
    ) -> Result<(), MmError<CoinIsAlreadyActivatedErr>> {
        self.add_token_with_work(platform_ticker, coin, PendingCoinWork::new())
            .await
    }

    /// Like [`Self::add_token`], with the work of the activation that built the instance (see
    /// [`Self::add_coin_with_work`]).
    pub async fn add_token_with_work(
        &self,
        platform_ticker: &str,
        coin: MmCoinEnum,
        work: PendingCoinWork,
    ) -> Result<(), MmError<CoinIsAlreadyActivatedErr>> {
        let mut coins = self.coins.lock().await;
        if coins.registered().contains(coin.ticker()) {
            return MmError::err(CoinIsAlreadyActivatedErr {
                ticker: coin.ticker().into(),
            });
        }

        self.fee_estimate_cache.forget_coin(coin.ticker());
        self.forget_cached_reads(&coin);
        coins.insert_dependent_with_work(platform_ticker, coin.ticker().into(), coin, work.into_work());
        Ok(())
    }

    /// The background work of the registered instance of `ticker`, active or passive (CRD ch.43 R43.1E.5 item 4).
    pub async fn coin_work(&self, ticker: &str) -> Option<Arc<CoinWork>> {
        self.coins.lock().await.registered().work(ticker).cloned()
    }

    /// The identity of the registered instance of `ticker` (CRD ch.55 R55.4.9): the id of its [`CoinWork`].
    pub async fn instance_id(&self, ticker: &str) -> Option<u64> {
        self.coins.lock().await.registered().instance_id(ticker)
    }

    /// The tickers of the dependent tokens and layer-two coins of `platform_ticker`.
    pub async fn dependents_of(&self, platform_ticker: &str) -> BTreeSet<String> {
        self.coins.lock().await.dependents_of(platform_ticker)
    }

    /// Whether `ticker` is a registered platform coin that is passive (CRD ch.43 R43.1E.6).
    pub async fn is_passive(&self, ticker: &str) -> bool { self.coins.lock().await.registered().is_passive(ticker) }

    /// Makes the registered platform coin `ticker` passive (CRD ch.43 R43.1E.5 item 3). Returns `false`, and
    /// changes nothing, when the ticker is not registered or has no dependent token. A platform made passive was
    /// disabled by its request, so the cached reads of an EVM platform are dropped (CRD ch.35, status note of
    /// 2026-12-27 after T35.69, item 3).
    pub async fn make_passive(&self, ticker: &str) -> bool {
        let made = self.coins.lock().await.make_passive(ticker);
        if made {
            self.evm_read_cache.drop_platform(ticker);
        }
        made
    }

    /// Drops the cached reads that belong to `coin` (CRD ch.35, status note of 2026-12-27 after T35.69, item 3): all
    /// of its platform's for an EVM platform coin, the token's own for an ERC-20 token. Other coins keep none.
    pub(crate) fn forget_cached_reads(&self, coin: &MmCoinEnum) {
        if let MmCoinEnum::EthCoin(eth) = coin {
            match &eth.coin_type {
                crate::eth::EthCoinType::Eth => self.evm_read_cache.drop_platform(eth.ticker()),
                crate::eth::EthCoinType::Erc20 { platform, token_addr } => {
                    self.evm_read_cache.drop_token(platform, *token_addr)
                },
                // The TRON family keeps no cached read.
                crate::eth::EthCoinType::Tron | crate::eth::EthCoinType::Trc20 { .. } => (),
            }
        }
    }

    /// Refuses the first requested ticker that is registered and that `policy` does not keep, before anything
    /// is built (CRD ch.43 R43.1F.4). Under [`RegisteredTokenPolicy::Refuse`] a ticker is kept when it is already a
    /// dependent of `platform_ticker`, or when its registered instance belongs to `platform_ticker` (it joins the
    /// set again); a registered ticker whose instance belongs to another platform is refused. Nothing is changed.
    pub async fn check_requested_tokens(
        &self,
        platform_ticker: &str,
        tickers: &[String],
        policy: RegisteredTokenPolicy,
    ) -> Result<(), MmError<RegisteredTokenRefused>> {
        let coins = self.coins.lock().await;
        let dependents = coins.dependents_of(platform_ticker);
        for ticker in tickers {
            let kept = match policy {
                RegisteredTokenPolicy::Refuse => {
                    dependents.contains(ticker)
                        || coins
                            .registered()
                            .get(ticker)
                            .map_or(false, |coin| coin.platform_ticker() == platform_ticker)
                },
                RegisteredTokenPolicy::Keep => true,
            };
            if coins.registered().contains(ticker) && !kept {
                return MmError::err(RegisteredTokenRefused { ticker: ticker.clone() });
            }
        }
        Ok(())
    }

    /// Registers the tokens of a platform-with-tokens request under the registry lock, as dependents of
    /// `platform_ticker`. A token whose ticker is registered keeps its instance and only joins the set; the same
    /// ticker twice in `tokens` registers once (CRD ch.43 R43.1F.4).
    fn add_requested_tokens(&self, coins: &mut CoinRegistry, platform_ticker: &str, tokens: Vec<MmCoinEnum>) {
        for token in tokens {
            if coins.registered().contains(token.ticker()) {
                coins.add_dependent_ticker(platform_ticker, token.ticker().to_owned());
            } else {
                self.fee_estimate_cache.forget_coin(token.ticker());
                self.forget_cached_reads(&token);
                coins.insert_dependent(platform_ticker, token.ticker().into(), token);
            }
        }
    }

    pub async fn add_platform_with_tokens(
        &self,
        platform: MmCoinEnum,
        tokens: Vec<MmCoinEnum>,
    ) -> Result<(), MmError<PlatformIsAlreadyActivatedErr>> {
        self.add_platform_with_tokens_and_work(platform, PendingCoinWork::new(), tokens)
            .await
    }

    /// Like [`Self::add_platform_with_tokens`], with the work of the activation that built the platform (see
    /// [`Self::add_coin_with_work`]). The tokens get a `CoinWork` of their own each.
    pub async fn add_platform_with_tokens_and_work(
        &self,
        platform: MmCoinEnum,
        work: PendingCoinWork,
        tokens: Vec<MmCoinEnum>,
    ) -> Result<(), MmError<PlatformIsAlreadyActivatedErr>> {
        let mut coins = self.coins.lock().await;
        // A registered platform, passive or not, is refused: a passive one is re-activated through
        // [`Self::reactivate_platform_with_tokens`].
        if coins.registered().contains(platform.ticker()) {
            return MmError::err(PlatformIsAlreadyActivatedErr {
                ticker: platform.ticker().into(),
            });
        }

        let platform_ticker = platform.ticker().to_owned();
        self.fee_estimate_cache.forget_coin(&platform_ticker);
        self.forget_cached_reads(&platform);
        coins.insert_with_work(platform_ticker.clone(), platform, work.into_work());
        self.add_requested_tokens(&mut coins, &platform_ticker, tokens);
        Ok(())
    }

    /// The registration step of the re-activation of a passive platform (CRD ch.43 R43.1F.3 item 5), in one hold
    /// of the registry: the platform becomes active, every requested token that is not registered is registered,
    /// and every requested ticker joins the platform's dependent set.
    ///
    /// The activation locks keep `disable_coin` from removing the entry meanwhile, so a platform that is not
    /// registered and passive here cannot happen; the call then changes nothing and answers the error, which the
    /// caller reports as an internal failure.
    pub async fn reactivate_platform_with_tokens(
        &self,
        platform_ticker: &str,
        tokens: Vec<MmCoinEnum>,
    ) -> Result<(), MmError<PlatformNotPassiveErr>> {
        let mut coins = self.coins.lock().await;
        if !coins.make_active(platform_ticker) {
            return MmError::err(PlatformNotPassiveErr {
                ticker: platform_ticker.to_owned(),
            });
        }
        self.add_requested_tokens(&mut coins, platform_ticker, tokens);
        Ok(())
    }

    /// Records the NFT chain `nft_ticker` (for example `NFT_ETH`) in the dependent set of the registered
    /// platform coin `platform_ticker`, with no coin entry of its own (CRD ch.43 R43.1F.8 item 1). Returns `false`,
    /// and changes nothing, when the platform is not registered.
    pub async fn add_nft_dependent(&self, platform_ticker: &str, nft_ticker: &str) -> bool {
        let mut coins = self.coins.lock().await;
        if !coins.registered().contains(platform_ticker) {
            return false;
        }
        coins.add_dependent_ticker(platform_ticker, nft_ticker.to_owned());
        true
    }

    #[cfg(target_arch = "wasm32")]
    pub(crate) async fn tx_history_db(&self) -> TxHistoryResult<TxHistoryDbLocked<'_>> {
        Ok(self.tx_history_db.get_or_initialize().await.map_mm_err()?)
    }
}
/// This enum is used in coin activation requests.
///
/// It is accepted both as a bare string (`"Trezor"`) and as the object form `{"type": "Trezor"}` that the
/// public API reference documents (CRD ch. 55 R55.5.11). It serialises as the bare string.
///
/// The public docs show only the object form; the reference release accepts only the bare string and rejects the
/// documented object. Reloaded accepts both, so a client written against either source works (R55.5.11).
#[derive(Copy, Clone, Debug, Serialize)]
pub enum PrivKeyActivationPolicy {
    /// Use whatever key policy the CryptoCtx was initialized with (Iguana or GlobalHD).
    ContextPrivKey,
    /// Force legacy Iguana single-key mode.
    IguanaPrivKey,
    Trezor,
}
#[derive(Deserialize)]
enum PrivKeyActivationPolicyName {
    ContextPrivKey,
    IguanaPrivKey,
    Trezor,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PrivKeyActivationPolicyRepr {
    Name(PrivKeyActivationPolicyName),
    Tagged {
        #[serde(rename = "type")]
        policy: PrivKeyActivationPolicyName,
    },
}

impl<'de> Deserialize<'de> for PrivKeyActivationPolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let (PrivKeyActivationPolicyRepr::Name(name) | PrivKeyActivationPolicyRepr::Tagged { policy: name }) =
            PrivKeyActivationPolicyRepr::deserialize(deserializer)?;
        Ok(match name {
            PrivKeyActivationPolicyName::ContextPrivKey => PrivKeyActivationPolicy::ContextPrivKey,
            PrivKeyActivationPolicyName::IguanaPrivKey => PrivKeyActivationPolicy::IguanaPrivKey,
            PrivKeyActivationPolicyName::Trezor => PrivKeyActivationPolicy::Trezor,
        })
    }
}

impl PrivKeyActivationPolicy {
    /// The function can be used as a default deserialization constructor:
    /// `#[serde(default = "PrivKeyActivationPolicy::context_priv_key")]`
    pub fn context_priv_key() -> PrivKeyActivationPolicy { PrivKeyActivationPolicy::ContextPrivKey }

    /// The function can be used as a default deserialization constructor:
    /// `#[serde(default = "PrivKeyActivationPolicy::iguana_priv_key")]`
    pub fn iguana_priv_key() -> PrivKeyActivationPolicy { PrivKeyActivationPolicy::IguanaPrivKey }

    /// The function can be used as a default deserialization constructor:
    /// `#[serde(default = "PrivKeyActivationPolicy::trezor")]`
    pub fn trezor() -> PrivKeyActivationPolicy { PrivKeyActivationPolicy::Trezor }
}
#[derive(Debug)]
pub enum PrivKeyPolicy<T> {
    /// Legacy single-key (Iguana passphrase hashed to one key pair).
    KeyPair(T),
    /// HD wallet mode: derived key at a specific BIP44 path, with the root extended key
    /// available for deriving additional addresses.
    HDWallet {
        /// The key pair derived at the user's chosen address path.
        activated_key: T,
        /// The BIP32 root extended private key for deriving additional coin keys.
        bip39_secp_priv_key: crypto::Secp256k1ExtendedPrivateKey,
        /// The `path_to_address` the key was derived at (CRD ch.05 R36 compares it with the address the coin pays from).
        path_to_address: PathToAddress,
    },
    Trezor,
}
impl<T> PrivKeyPolicy<T> {
    pub fn key_pair(&self) -> Option<&T> {
        match self {
            PrivKeyPolicy::KeyPair(key_pair) => Some(key_pair),
            PrivKeyPolicy::HDWallet { activated_key, .. } => Some(activated_key),
            PrivKeyPolicy::Trezor => None,
        }
    }

    pub fn key_pair_or_err(&self) -> Result<&T, MmError<PrivKeyNotAllowed>> {
        self.key_pair()
            .or_mm_err(|| PrivKeyNotAllowed::HardwareWalletNotSupported)
    }

    /// Returns true if this is an HD wallet policy.
    pub fn is_hd_wallet(&self) -> bool { matches!(self, PrivKeyPolicy::HDWallet { .. }) }
}
#[derive(Clone)]
pub enum PrivKeyBuildPolicy {
    IguanaPrivKey(IguanaPrivKey),
    GlobalHDAccount(GlobalHDAccountArc),
    Trezor,
}
impl PrivKeyBuildPolicy {
    /// Detects the `PrivKeyBuildPolicy` from the `CryptoCtx` key pair policy.
    pub fn detect_priv_key_policy(ctx: &MmArc) -> MmResult<PrivKeyBuildPolicy, CryptoCtxError> {
        let crypto_ctx = CryptoCtx::from_ctx(ctx)?;
        match crypto_ctx.key_pair_policy() {
            KeyPairPolicy::Iguana => Ok(PrivKeyBuildPolicy::IguanaPrivKey(
                crypto_ctx.mm2_internal_privkey_secret(),
            )),
            KeyPairPolicy::GlobalHDAccount(global_hd) => Ok(PrivKeyBuildPolicy::GlobalHDAccount(global_hd.clone())),
        }
    }

    /// The build policy of an activation that carries a `priv_key_policy` request member.
    ///
    /// `IguanaPrivKey` is single-address on the daemon's internal key, `CryptoCtx::mm2_internal_privkey_secret()`,
    /// under either login: under a global-HD login that is the node key, not an HD-derived address (CRD ch.05 R46
    /// item 3, status note of 2026-11-17). `ContextPrivKey` follows the login (`detect_priv_key_policy`).
    /// `Trezor` is not a software policy: the caller decides what a hardware value means, and this function
    /// answers it as it answers `ContextPrivKey`.
    pub fn from_activation_policy(
        ctx: &MmArc,
        policy: PrivKeyActivationPolicy,
    ) -> MmResult<PrivKeyBuildPolicy, CryptoCtxError> {
        match policy {
            PrivKeyActivationPolicy::IguanaPrivKey => {
                let crypto_ctx = CryptoCtx::from_ctx(ctx)?;
                Ok(PrivKeyBuildPolicy::IguanaPrivKey(
                    crypto_ctx.mm2_internal_privkey_secret(),
                ))
            },
            PrivKeyActivationPolicy::ContextPrivKey | PrivKeyActivationPolicy::Trezor => {
                PrivKeyBuildPolicy::detect_priv_key_policy(ctx)
            },
        }
    }
}
#[derive(Debug)]
pub enum DerivationMethod<Address, HDWallet> {
    Iguana(Address),
    HDWallet(HDWallet),
}
impl<Address, HDWallet> DerivationMethod<Address, HDWallet> {
    pub fn iguana(&self) -> Option<&Address> {
        match self {
            DerivationMethod::Iguana(my_address) => Some(my_address),
            DerivationMethod::HDWallet(_) => None,
        }
    }

    pub fn iguana_or_err(&self) -> MmResult<&Address, UnexpectedDerivationMethod> {
        self.iguana()
            .or_mm_err(|| UnexpectedDerivationMethod::IguanaPrivKeyUnavailable)
    }

    pub fn hd_wallet(&self) -> Option<&HDWallet> {
        match self {
            DerivationMethod::Iguana(_) => None,
            DerivationMethod::HDWallet(hd_wallet) => Some(hd_wallet),
        }
    }

    pub fn hd_wallet_or_err(&self) -> MmResult<&HDWallet, UnexpectedDerivationMethod> {
        self.hd_wallet()
            .or_mm_err(|| UnexpectedDerivationMethod::HDWalletUnavailable)
    }

    /// # Panic
    ///
    /// Panic if the address mode is [`DerivationMethod::HDWallet`].
    pub fn unwrap_iguana(&self) -> &Address { self.iguana_or_err().unwrap() }
}
#[allow(clippy::upper_case_acronyms)]
// Adjacent tagging omits `protocol_data` for a protocol without parameters (`{"type": "UTXO"}`). That is the form the
// public docs show; the reference emits `"protocol_data": null` instead. Reloaded follows the docs, which are
// explicit here (CRD ch.36 R36.0.3). This is the form every `error_data.protocol` member takes.
//
// `remote = "Self"` turns the derived `serialize` / `deserialize` into inherent functions; the real trait impls
// below call them. `Serialize` forwards unchanged. `Deserialize` first drops the `protocol_data` of a `SOLANA`
// descriptor when it is `null` or an object (CRD ch.40 R40.1.2), because a unit variant would reject `{}`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(remote = "CoinProtocol", tag = "type", content = "protocol_data")]
pub enum CoinProtocol {
    UTXO,
    QTUM,
    QRC20 {
        platform: String,
        contract_address: String,
    },
    ETH {
        /// Optional EVM chain id carried under `protocol_data` in newer coins
        /// configs. The coin builder reads the authoritative `chain_id` from the
        /// top-level coin config, so this field is accepted for
        /// forward-compatibility and is otherwise unused.
        #[serde(default)]
        chain_id: Option<u64>,
    },
    ERC20 {
        platform: String,
        contract_address: String,
    },
    SLPTOKEN {
        platform: String,
        token_id: H256Json,
        decimals: u8,
        required_confirmations: Option<u64>,
    },
    BCH {
        slp_prefix: String,
    },
    #[cfg(not(target_arch = "wasm32"))]
    LIGHTNING {
        platform: String,
        network: BlockchainNetwork,
        confirmations: PlatformCoinConfirmations,
    },
    SOLANA,
    SPLTOKEN {
        platform: String,
        /// A base58 32-byte public key, checked when the protocol is parsed (like `SOLANATOKEN`'s `mint_address`).
        #[serde(with = "base58_pubkey")]
        token_contract_address: solana_pubkey::Pubkey,
        decimals: u8,
    },
    /// Solana token in the reference configuration form (CRD ch.40 R40.1.3). All four members are required.
    /// `mint_address` and `program_id` are base58 32-byte public keys, checked when the protocol is parsed, so an
    /// invalid key makes the protocol unparsable. `program_id` is the token program that owns the mint (SPL Token
    /// or Token-2022).
    SOLANATOKEN {
        platform: String,
        decimals: u8,
        #[serde(with = "base58_pubkey")]
        mint_address: solana_pubkey::Pubkey,
        #[serde(with = "base58_pubkey")]
        program_id: solana_pubkey::Pubkey,
    },
    /// ZHTLC (Zcash-HTLC) shielded coin, e.g. ARRR/PIRATE and the ZOMBIE test
    /// coin. The variant carries a **required** `protocol_data` payload
    /// (R39.1.2): the Zcash `consensus_params`, an optional `check_point_block`
    /// sync anchor and an optional `z_derivation_path`. The shielded-coin
    /// builder sources all of its network parameters from this payload
    /// (R39.6.4). Because `consensus_params` is required, a bare
    /// `{"type":"ZHTLC"}` with no `protocol_data` is non-conformant and fails
    /// deserialization by design.
    ZHTLC(ZcoinProtocolInfo),
    SIA,
    TENDERMINT {
        /// The platform chain's native base denomination (the smallest-unit bank
        /// denom, e.g. `uatom`, `uiris`, `uosmo`). It is the denom the platform
        /// coin queries for its own balance, denominates fees in, and signs
        /// bank/HTLC/IBC messages against (R36.3.1). Required.
        denom: String,
        /// The number of decimal places between the base denom and one whole
        /// coin, used to scale base-unit balances/amounts (R36.3.1). Required. The
        /// bound of 18 is enforced when the platform coin is built, not here, so
        /// a larger value fails activation as `PlatformCoinCreationError`
        /// (CRD R36.3.2).
        decimals: u8,
        /// The bech32 human-readable prefix (HRP) of the chain's account
        /// addresses (e.g. `cosmos`, `iaa`, `osmo`). Required.
        account_prefix: String,
        /// The Cosmos/Tendermint chain identifier (e.g. `cosmoshub-4`). Required.
        chain_id: String,
        /// Map whose keys are a target chain's bech32 account-prefix (HRP) and
        /// whose values are the integer ICS-20 channel number `N` on this chain's
        /// transfer port toward that target (the integer `N` denoting the channel
        /// identifier `channel-N`). Seeds the configured destination-prefix ->
        /// channel resolution used by the IBC/HTLC layer (R36.3.1). Optional;
        /// defaults to an empty map when absent.
        #[serde(default)]
        ibc_channels: HashMap<String, u64>,
        /// The chain's published gas prices in base denom per gas unit, in the fixed order low, average, high
        /// (positions 0, 1, 2; CRD ch.36 R36.3.5). Optional; `null` and an absent member are the same. An
        /// array of any other length, a non-array value or a non-numeric element fails parsing of the
        /// protocol descriptor (CRD ch.36 R36.3.5 item 1). The figures are checked when the platform coin is
        /// built (CRD ch.36 T36.17), not here.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        priority_gas_prices: Option<[f64; 3]>,
    },
    TENDERMINTTOKEN {
        platform: String,
        denom: String,
        decimals: u8,
    },
    /// Native TRON coin (TRX). Carries the network identity so the
    /// activation layer can pick the right set of full-node URLs and
    /// chain parameters.
    TRX {
        #[serde(default)]
        network: crate::eth::tron::Network,
    },
    /// TRC20 token deployed on TRON. `platform` is the parent TRX coin
    /// ticker; `contract_address` is the on-chain TRC20 contract in
    /// hex (with `0x41` prefix) or Base58Check.
    TRC20 {
        platform: String,
        contract_address: String,
    },
    /// NFT entry in the coins config (e.g. `NFT_ETH`). NFT support is
    /// activated through the dedicated `enable_nft` RPC method, not
    /// through `electrum`/`enable`. This variant exists so that startup
    /// config parsing does not fail with a confusing serde error when an
    /// NFT entry is present; `lp_coininit` rejects it with a helpful
    /// message directing callers to `enable_nft`.
    NFT {
        /// The parent EVM platform coin ticker (e.g. `"ETH"`).
        platform: String,
    },
}

/// A Solana public key as a base58 string in JSON (the crate's own serde form is a byte array).
mod base58_pubkey {
    use solana_pubkey::Pubkey;

    pub fn serialize<S: serde::Serializer>(key: &Pubkey, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(key)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Pubkey, D::Error> {
        let text = <String as serde::Deserialize>::deserialize(deserializer)?;
        text.parse::<Pubkey>()
            .map_err(|e| <D::Error as serde::de::Error>::custom(format!("invalid base58 public key: {e}")))
    }
}

impl serde::Serialize for CoinProtocol {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        CoinProtocol::serialize(self, serializer)
    }
}

impl<'de> serde::Deserialize<'de> for CoinProtocol {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = <serde_json::Value as serde::Deserialize>::deserialize(deserializer)?;
        if value.get("type").and_then(serde_json::Value::as_str) == Some("SOLANA") {
            let ignorable = matches!(
                value.get("protocol_data"),
                Some(serde_json::Value::Null) | Some(serde_json::Value::Object(_))
            );
            if let (true, Some(obj)) = (ignorable, value.as_object_mut()) {
                obj.remove("protocol_data");
            }
        }
        CoinProtocol::deserialize(value).map_err(<D::Error as serde::de::Error>::custom)
    }
}

impl CoinProtocol {
    /// Deserialize a coin's `protocol` config value, tolerating the standard
    /// `{"type": "ETH"}` form that omits `protocol_data`.
    ///
    /// `CoinProtocol` uses adjacent tagging (`content = "protocol_data"`), and the
    /// `ETH` variant is a struct variant (`chain_id`), so serde otherwise rejects a
    /// bare `{"type": "ETH"}` with `missing field protocol_data` even though its only
    /// field is optional. Backfill an empty `protocol_data` for exactly that case and
    /// defer to the derived deserialization (all other variants are untouched), so
    /// both `{"type": "ETH"}` and `{"type": "ETH", "protocol_data": {"chain_id": N}}`
    /// parse. This is the canonical way to parse a coin `protocol` from config.
    pub fn from_conf_json(mut protocol: serde_json::Value) -> serde_json::Result<CoinProtocol> {
        let is_eth = protocol.get("type").and_then(serde_json::Value::as_str) == Some("ETH");
        if is_eth && protocol.get("protocol_data").is_none() {
            if let Some(obj) = protocol.as_object_mut() {
                obj.insert(
                    "protocol_data".to_owned(),
                    serde_json::Value::Object(serde_json::Map::new()),
                );
            }
        }
        serde_json::from_value(protocol)
    }
}

pub enum RpcClientType {
    Native,
    Electrum,
    Ethereum,
}
impl ToString for RpcClientType {
    fn to_string(&self) -> String {
        match self {
            RpcClientType::Native => "native".into(),
            RpcClientType::Electrum => "electrum".into(),
            RpcClientType::Ethereum => "ethereum".into(),
        }
    }
}
#[derive(Clone)]
pub struct CoinTransportMetrics {
    /// Using a weak reference by default in order to avoid circular references and leaks.
    pub(crate) metrics: MetricsWeak,
    /// Name of coin the rpc client is intended to work with.
    pub(crate) ticker: String,
    /// RPC client type.
    pub(crate) client: String,
}
impl CoinTransportMetrics {
    pub(crate) fn new(metrics: MetricsWeak, ticker: String, client: RpcClientType) -> CoinTransportMetrics {
        CoinTransportMetrics {
            metrics,
            ticker,
            client: client.to_string(),
        }
    }

    pub(crate) fn into_shared(self) -> RpcTransportEventHandlerShared { Arc::new(self) }
}
impl RpcTransportEventHandler for CoinTransportMetrics {
    fn debug_info(&self) -> String { "CoinTransportMetrics".into() }

    fn on_outgoing_request(&self, data: &[u8]) {
        mm_counter!(self.metrics, "rpc_client.traffic.out", data.len() as u64,
            "coin" => self.ticker.clone(), "client" => self.client.clone());
        mm_counter!(self.metrics, "rpc_client.request.count", 1,
            "coin" => self.ticker.clone(), "client" => self.client.clone());
    }

    fn on_incoming_response(&self, data: &[u8]) {
        mm_counter!(self.metrics, "rpc_client.traffic.in", data.len() as u64,
            "coin" => self.ticker.clone(), "client" => self.client.clone());
        mm_counter!(self.metrics, "rpc_client.response.count", 1,
            "coin" => self.ticker.clone(), "client" => self.client.clone());
    }

    fn on_connected(&self, _address: String) -> Result<(), String> {
        // Handle a new connected endpoint if necessary.
        // Now just return the Ok
        Ok(())
    }
}
#[async_trait]
impl BalanceTradeFeeUpdatedHandler for CoinsContext {
    async fn balance_updated(&self, coin: &MmCoinEnum, new_balance: &BigDecimal) {
        for sub in self.balance_update_handlers.lock().await.iter() {
            sub.balance_updated(coin, new_balance).await
        }
    }
}

#[cfg(test)]
mod coin_protocol_tests {
    use super::CoinProtocol;
    use serde_json::json;

    #[test]
    fn eth_protocol_accepts_bare_and_explicit_protocol_data() {
        // The standard `{"type":"ETH"}` form (no protocol_data) must parse.
        match CoinProtocol::from_conf_json(json!({"type": "ETH"})).unwrap() {
            CoinProtocol::ETH { chain_id } => assert_eq!(chain_id, None),
            other => panic!("expected ETH, got {:?}", other),
        }
        // Explicit empty protocol_data.
        match CoinProtocol::from_conf_json(json!({"type": "ETH", "protocol_data": {}})).unwrap() {
            CoinProtocol::ETH { chain_id } => assert_eq!(chain_id, None),
            other => panic!("expected ETH, got {:?}", other),
        }
        // protocol_data carrying chain_id is preserved.
        match CoinProtocol::from_conf_json(json!({"type": "ETH", "protocol_data": {"chain_id": 137}})).unwrap() {
            CoinProtocol::ETH { chain_id } => assert_eq!(chain_id, Some(137)),
            other => panic!("expected ETH, got {:?}", other),
        }
    }

    #[test]
    fn other_variants_are_unaffected() {
        // A struct variant with required fields still needs its protocol_data.
        assert!(CoinProtocol::from_conf_json(json!({"type": "ERC20"})).is_err());
        CoinProtocol::from_conf_json(json!({
            "type": "ERC20",
            "protocol_data": {"platform": "ETH", "contract_address": "0x0"}
        }))
        .unwrap();
        // A unit variant still parses.
        assert!(matches!(
            CoinProtocol::from_conf_json(json!({"type": "UTXO"})).unwrap(),
            CoinProtocol::UTXO
        ));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn zhtlc_requires_full_protocol_data() {
        // Bare ZHTLC (no protocol_data) is non-conformant now that the arm carries
        // a required payload whose required member is `consensus_params` (R39.1.2).
        assert!(CoinProtocol::from_conf_json(json!({"type": "ZHTLC"})).is_err());
        // A ZHTLC whose protocol_data omits the required consensus_params also fails.
        assert!(CoinProtocol::from_conf_json(json!({"type": "ZHTLC", "protocol_data": {}})).is_err());
        // Production ZHTLC (ARRR/PIRATE) ships consensus params, a checkpoint block
        // and the z-derivation path under protocol_data; all of it must be accepted.
        let arrr = json!({
            "type": "ZHTLC",
            "protocol_data": {
                "consensus_params": {
                    "overwinter_activation_height": 152855,
                    "sapling_activation_height": 152855,
                    "blossom_activation_height": null,
                    "heartwood_activation_height": null,
                    "canopy_activation_height": null,
                    "coin_type": 133,
                    "hrp_sapling_extended_spending_key": "secret-extended-key-main",
                    "hrp_sapling_extended_full_viewing_key": "zxviews",
                    "hrp_sapling_payment_address": "zs",
                    "b58_pubkey_address_prefix": [28, 184],
                    "b58_script_address_prefix": [28, 189]
                },
                "check_point_block": {
                    "height": 1900000,
                    "time": 1652512363,
                    "hash": "44797f3bb78323a7717007f1e289a3689e0b5b3433385dbd8e6f6a1700000000",
                    "sapling_tree": "01e40c26f4"
                },
                "z_derivation_path": "m/32'/141'"
            }
        });
        match CoinProtocol::from_conf_json(arrr).unwrap() {
            CoinProtocol::ZHTLC(info) => {
                use zcash_protocol::consensus::NetworkConstants;
                assert!(info.check_point_block.is_some());
                assert!(info.z_derivation_path.is_some());
                // The test is of this crate's own implementation of the (deprecated) trait method.
                #[allow(deprecated)]
                let hrp = info.consensus_params.hrp_sapling_payment_address();
                assert_eq!(hrp, "zs");
                assert_eq!(info.consensus_params.coin_type(), 133);
            },
            other => panic!("expected ZHTLC, got {:?}", other),
        }
    }

    #[test]
    fn tendermint_protocol_data_parses_full_config() {
        // A full TENDERMINT protocol_data with denom/decimals/account_prefix/
        // chain_id and a configured ibc_channels map parses, and surplus benign
        // keys (gas_price, chain_registry_name, and forward-compat tuning hints)
        // are accepted and ignored -- no deny_unknown_fields (R36.3.1/R36.3.3).
        let conf = json!({
            "type": "TENDERMINT",
            "protocol_data": {
                "denom": "uatom",
                "decimals": 6,
                "account_prefix": "cosmos",
                "chain_id": "cosmoshub-4",
                "gas_price": 0.025,
                "chain_registry_name": "cosmoshub",
                "ibc_channels": {"osmo": 141, "iaa": 0},
                "min_balance_for_ibc_routing": 1000
            }
        });
        match CoinProtocol::from_conf_json(conf).unwrap() {
            CoinProtocol::TENDERMINT {
                denom,
                decimals,
                account_prefix,
                chain_id,
                ibc_channels,
                priority_gas_prices,
            } => {
                // `priority_gas_prices` is absent from this entry (CRD ch.36 R36.3.5 item 3).
                assert_eq!(priority_gas_prices, None);
                assert_eq!(denom, "uatom");
                assert_eq!(decimals, 6);
                assert_eq!(account_prefix, "cosmos");
                assert_eq!(chain_id, "cosmoshub-4");
                assert_eq!(ibc_channels.get("osmo"), Some(&141));
                assert_eq!(ibc_channels.get("iaa"), Some(&0));
            },
            other => panic!("expected TENDERMINT, got {:?}", other),
        }
    }

    #[test]
    fn tendermint_protocol_data_defaults_ibc_channels_empty() {
        // ibc_channels is optional and defaults to an empty map (R36.3.1).
        match CoinProtocol::from_conf_json(json!({
            "type": "TENDERMINT",
            "protocol_data": {
                "denom": "uiris",
                "decimals": 6,
                "account_prefix": "iaa",
                "chain_id": "irishub-1"
            }
        }))
        .unwrap()
        {
            CoinProtocol::TENDERMINT { ibc_channels, .. } => assert!(ibc_channels.is_empty()),
            other => panic!("expected TENDERMINT, got {:?}", other),
        }
    }

    /// The `protocol_data` of a `TENDERMINT` entry with the given extra member.
    fn tendermint_with_priority_gas_prices(member: Option<serde_json::Value>) -> serde_json::Value {
        let mut protocol_data = json!({
            "denom": "uatom",
            "decimals": 6,
            "account_prefix": "cosmos",
            "chain_id": "cosmoshub-4"
        });
        if let Some(member) = member {
            protocol_data["priority_gas_prices"] = member;
        }
        json!({ "type": "TENDERMINT", "protocol_data": protocol_data })
    }

    #[test]
    fn tendermint_priority_gas_prices_parses_three_numbers_in_any_order() {
        // T36.16 / T36.17 (R36.3.5): exactly three numbers, integers included; neither the sign nor the order is
        // checked while parsing (a non-positive figure is refused when the platform coin is built).
        for (member, expected) in [
            (json!([0.015, 0.025, 0.04]), [0.015, 0.025, 0.04]),
            (json!([0.04, 0.025, 0.015]), [0.04, 0.025, 0.015]),
            (json!([1, 2, 3]), [1.0, 2.0, 3.0]),
            (json!([0, 0.025, 0.04]), [0.0, 0.025, 0.04]),
        ] {
            match CoinProtocol::from_conf_json(tendermint_with_priority_gas_prices(Some(member.clone()))).unwrap() {
                CoinProtocol::TENDERMINT {
                    priority_gas_prices, ..
                } => assert_eq!(priority_gas_prices, Some(expected), "{member}"),
                other => panic!("expected TENDERMINT, got {:?}", other),
            }
        }
    }

    #[test]
    fn tendermint_priority_gas_prices_null_and_absent_are_the_same() {
        // T36.16: `null` and an absent member both mean "no array" (R36.3.5 item 1 and 3).
        for member in [None, Some(serde_json::Value::Null)] {
            match CoinProtocol::from_conf_json(tendermint_with_priority_gas_prices(member.clone())).unwrap() {
                CoinProtocol::TENDERMINT {
                    priority_gas_prices, ..
                } => assert_eq!(priority_gas_prices, None, "{member:?}"),
                other => panic!("expected TENDERMINT, got {:?}", other),
            }
        }
    }

    #[test]
    fn tendermint_priority_gas_prices_of_another_shape_fails_parsing() {
        // T36.16: two or four elements, a string element, an object and a scalar in place of the array each fail
        // parsing of the protocol descriptor.
        for member in [
            json!([0.015, 0.025]),
            json!([0.015, 0.025, 0.04, 0.05]),
            json!([]),
            json!([0.015, "0.025", 0.04]),
            json!([0.015, null, 0.04]),
            json!({ "low": 0.015, "average": 0.025, "high": 0.04 }),
            json!("0.015"),
            json!(0.015),
        ] {
            assert!(
                CoinProtocol::from_conf_json(tendermint_with_priority_gas_prices(Some(member.clone()))).is_err(),
                "{member}"
            );
        }
    }

    #[test]
    fn tendermint_priority_gas_prices_is_not_serialized_when_absent() {
        // The protocol shown in an error carries the member only when the entry has it.
        let absent = CoinProtocol::from_conf_json(tendermint_with_priority_gas_prices(None)).unwrap();
        assert!(serde_json::to_value(&absent).unwrap()["protocol_data"]
            .get("priority_gas_prices")
            .is_none());
        let present =
            CoinProtocol::from_conf_json(tendermint_with_priority_gas_prices(Some(json!([0.015, 0.025, 0.04]))))
                .unwrap();
        assert_eq!(
            serde_json::to_value(&present).unwrap()["protocol_data"]["priority_gas_prices"],
            json!([0.015, 0.025, 0.04])
        );
    }

    #[test]
    fn tendermint_token_protocol_ignores_a_priority_gas_prices_member() {
        // T36.16 (R36.3.6): a token entry carrying the member activates with the member ignored.
        match CoinProtocol::from_conf_json(json!({
            "type": "TENDERMINTTOKEN",
            "protocol_data": {
                "platform": "IRIS",
                "denom": "unyan",
                "decimals": 6,
                "priority_gas_prices": [0, "not", "checked"]
            }
        }))
        .unwrap()
        {
            CoinProtocol::TENDERMINTTOKEN {
                platform,
                denom,
                decimals,
            } => {
                assert_eq!((platform.as_str(), denom.as_str(), decimals), ("IRIS", "unyan", 6));
            },
            other => panic!("expected TENDERMINTTOKEN, got {:?}", other),
        }
    }

    #[test]
    fn tendermint_protocol_data_requires_denom_and_decimals() {
        // denom and decimals are required members of TENDERMINT protocol_data.
        assert!(CoinProtocol::from_conf_json(json!({
            "type": "TENDERMINT",
            "protocol_data": {"decimals": 6, "account_prefix": "cosmos", "chain_id": "cosmoshub-4"}
        }))
        .is_err());
        assert!(CoinProtocol::from_conf_json(json!({
            "type": "TENDERMINT",
            "protocol_data": {"denom": "uatom", "account_prefix": "cosmos", "chain_id": "cosmoshub-4"}
        }))
        .is_err());
    }

    #[test]
    fn tendermint_protocol_data_leaves_the_decimals_bound_to_construction() {
        // The bound of 18 is checked at platform-coin construction (R36.3.2), so
        // protocol parsing accepts any value that fits the integer type.
        assert!(CoinProtocol::from_conf_json(json!({
            "type": "TENDERMINT",
            "protocol_data": {
                "denom": "uatom",
                "decimals": 19,
                "account_prefix": "cosmos",
                "chain_id": "cosmoshub-4"
            }
        }))
        .is_ok());
        // A value that does not fit the integer type is still a parse failure.
        assert!(CoinProtocol::from_conf_json(json!({
            "type": "TENDERMINT",
            "protocol_data": {
                "denom": "uatom",
                "decimals": 256,
                "account_prefix": "cosmos",
                "chain_id": "cosmoshub-4"
            }
        }))
        .is_err());
        // The boundary value 18 is accepted.
        assert!(CoinProtocol::from_conf_json(json!({
            "type": "TENDERMINT",
            "protocol_data": {
                "denom": "aevmos",
                "decimals": 18,
                "account_prefix": "evmos",
                "chain_id": "evmos_9001-2"
            }
        }))
        .is_ok());
    }

    #[test]
    fn nft_protocol_parses_and_carries_platform() {
        // A GLEEC-style NFT config entry {"type":"NFT","protocol_data":{"platform":"ETH"}}
        // must deserialize without error so that startup config loading and
        // from_conf_json callers don't see a confusing serde error (ch.19 §19.11).
        match CoinProtocol::from_conf_json(json!({
            "type": "NFT",
            "protocol_data": {"platform": "ETH"}
        }))
        .unwrap()
        {
            CoinProtocol::NFT { platform } => assert_eq!(platform, "ETH"),
            other => panic!("expected NFT, got {:?}", other),
        }
    }

    const MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
    const SPL_TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";

    fn solanatoken_json() -> serde_json::Value {
        json!({
            "type": "SOLANATOKEN",
            "protocol_data": {
                "platform": "SOL",
                "decimals": 6,
                "mint_address": MINT,
                "program_id": SPL_TOKEN_PROGRAM,
            }
        })
    }

    /// T40.2: the platform descriptor in the bare form, with an empty `protocol_data` and with a null one.
    #[test]
    fn t40_2_solana_protocol_accepts_three_forms() {
        for protocol in [
            json!({"type": "SOLANA"}),
            json!({"type": "SOLANA", "protocol_data": {}}),
            json!({"type": "SOLANA", "protocol_data": null}),
            json!({"type": "SOLANA", "protocol_data": {"ignored": 1}}),
        ] {
            assert!(
                matches!(CoinProtocol::from_conf_json(protocol.clone()), Ok(CoinProtocol::SOLANA)),
                "{protocol}"
            );
            // The plain serde entry point behaves the same as `from_conf_json`.
            assert!(matches!(
                serde_json::from_value::<CoinProtocol>(protocol),
                Ok(CoinProtocol::SOLANA)
            ));
        }
        // A `protocol_data` that is neither null nor an object is still refused.
        assert!(CoinProtocol::from_conf_json(json!({"type": "SOLANA", "protocol_data": 5})).is_err());
    }

    #[test]
    fn solana_protocol_serializes_without_protocol_data() {
        assert_eq!(
            serde_json::to_value(CoinProtocol::SOLANA).unwrap(),
            json!({"type": "SOLANA"})
        );
        // Other variants keep their serialized form.
        assert_eq!(
            serde_json::to_value(CoinProtocol::UTXO).unwrap(),
            json!({"type": "UTXO"})
        );
        assert_eq!(
            serde_json::to_value(CoinProtocol::ERC20 {
                platform: "ETH".to_owned(),
                contract_address: "0x0".to_owned(),
            })
            .unwrap(),
            json!({"type": "ERC20", "protocol_data": {"platform": "ETH", "contract_address": "0x0"}})
        );
    }

    #[test]
    fn t40_2_solanatoken_protocol_parses_and_round_trips() {
        let parsed = CoinProtocol::from_conf_json(solanatoken_json()).unwrap();
        match &parsed {
            CoinProtocol::SOLANATOKEN {
                platform,
                decimals,
                mint_address,
                program_id,
            } => {
                assert_eq!(platform, "SOL");
                assert_eq!(*decimals, 6);
                assert_eq!(mint_address.to_string(), MINT);
                assert_eq!(program_id.to_string(), SPL_TOKEN_PROGRAM);
            },
            other => panic!("expected SOLANATOKEN, got {:?}", other),
        }
        assert_eq!(serde_json::to_value(&parsed).unwrap(), solanatoken_json());

        // Unknown extra members are ignored.
        let mut with_extra = solanatoken_json();
        with_extra["protocol_data"]["extra"] = json!("x");
        assert!(matches!(
            CoinProtocol::from_conf_json(with_extra),
            Ok(CoinProtocol::SOLANATOKEN { .. })
        ));
    }

    #[test]
    fn t40_2_solanatoken_protocol_requires_every_key() {
        for key in ["platform", "decimals", "mint_address", "program_id"] {
            let mut protocol = solanatoken_json();
            protocol["protocol_data"].as_object_mut().unwrap().remove(key);
            assert!(CoinProtocol::from_conf_json(protocol).is_err(), "missing {key}");
        }
        // No `protocol_data` at all.
        assert!(CoinProtocol::from_conf_json(json!({"type": "SOLANATOKEN"})).is_err());
    }

    #[test]
    fn t40_2_solanatoken_protocol_rejects_invalid_keys() {
        // Not base58, and base58 of a wrong length (31 and 33 bytes).
        for bad in [
            "not base58 0OIl",
            "",
            "1111111111111111111111111111111",
            "111111111111111111111111111111111",
        ] {
            for key in ["mint_address", "program_id"] {
                let mut protocol = solanatoken_json();
                protocol["protocol_data"][key] = json!(bad);
                assert!(CoinProtocol::from_conf_json(protocol).is_err(), "{key} = {bad:?}");
            }
        }
        // A number is not a key.
        let mut protocol = solanatoken_json();
        protocol["protocol_data"]["mint_address"] = json!(5);
        assert!(CoinProtocol::from_conf_json(protocol).is_err());
    }

    #[test]
    fn spltoken_protocol_still_parses() {
        match CoinProtocol::from_conf_json(json!({
            "type": "SPLTOKEN",
            "protocol_data": {"platform": "SOL", "token_contract_address": MINT, "decimals": 6}
        }))
        .unwrap()
        {
            CoinProtocol::SPLTOKEN {
                platform,
                token_contract_address,
                decimals,
            } => {
                assert_eq!(platform, "SOL");
                assert_eq!(token_contract_address.to_string(), MINT);
                assert_eq!(decimals, 6);
            },
            other => panic!("expected SPLTOKEN, got {:?}", other),
        }
    }
}
