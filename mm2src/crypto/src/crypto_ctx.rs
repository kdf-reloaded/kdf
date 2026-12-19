use crate::global_hd_ctx::{GlobalHDAccountArc, GlobalHDAccountCtx};
#[cfg(feature = "test-helpers")]
use crate::hw_client::{HwClient, HwWalletType};
use crate::hw_client::{HwError, HwProcessingError, TrezorConnectProcessor};
use crate::hw_ctx::{HardwareWalletArc, HardwareWalletCtx};
use crate::init_attempt::{InitAttempt, InitAttemptId, InitCell, InitializingAlready};
#[cfg(target_arch = "wasm32")]
use crate::metamask_ctx::{MetamaskArc, MetamaskCtx, MetamaskError};
use crate::privkey::{key_pair_from_seed, shared_db_id_from_seed, PrivKeyError};
use arrayref::array_ref;
use common::bits256;
use common::log::info;
use derive_more::Display;
#[cfg(feature = "test-helpers")]
use futures::lock::Mutex as AsyncMutex;
use hw_common::primitives::EcdsaCurve;
use keys::{KeyPair, Public as PublicKey, Secret as Secp256k1Secret};
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use primitives::hash::H160;
#[cfg(feature = "test-helpers")] use primitives::hash::H264;
use std::ops::Deref;
use std::sync::Arc;

/// The mm2 internal derivation path: `m/44'/141'/2147483647/0/0`
pub(crate) const MM2_INTERNAL_DERIVATION_PATH: &str = "m/44'/141'/2147483647/0/0";
/// The ECDSA curve used for the mm2 internal key pair.
pub(crate) const MM2_INTERNAL_ECDSA_CURVE: EcdsaCurve = EcdsaCurve::Secp256k1;

pub type CryptoInitResult<T> = Result<T, MmError<CryptoInitError>>;

#[derive(Debug, Display)]
pub enum CryptoInitError {
    NotInitialized,
    InitializedAlready,
    #[display(fmt = "Passphrase cannot be an empty string")]
    EmptyPassphrase,
    #[display(fmt = "Invalid passphrase: '{}'", _0)]
    InvalidPassphrase(PrivKeyError),
    Internal(String),
}

impl From<PrivKeyError> for CryptoInitError {
    fn from(e: PrivKeyError) -> Self { CryptoInitError::InvalidPassphrase(e) }
}

#[derive(Debug, Display)]
pub enum CryptoCtxError {
    #[display(fmt = "'CryptoCtx' is not initialized")]
    NotInitialized,
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
}

#[derive(Debug)]
pub enum HwCtxInitError<ProcessorError> {
    HwError(HwError),
    ProcessorError(ProcessorError),
}

impl<ProcessorError> From<HwProcessingError<ProcessorError>> for HwCtxInitError<ProcessorError> {
    fn from(e: HwProcessingError<ProcessorError>) -> Self {
        match e {
            HwProcessingError::HwError(hw_error) => HwCtxInitError::HwError(hw_error),
            HwProcessingError::ProcessorError(processor_error) => HwCtxInitError::ProcessorError(processor_error),
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug)]
pub enum MetamaskCtxInitError {
    MetamaskError(MetamaskError),
}

#[cfg(target_arch = "wasm32")]
impl From<MetamaskError> for MetamaskCtxInitError {
    fn from(e: MetamaskError) -> Self { MetamaskCtxInitError::MetamaskError(e) }
}

/// Determines whether the user initialized with a legacy Iguana passphrase
/// or a BIP39 mnemonic (HD wallet mode).
#[derive(Clone)]
pub enum KeyPairPolicy {
    /// Legacy mode: passphrase hashed to a single secp256k1 key pair.
    Iguana,
    /// HD wallet mode: BIP39 mnemonic with multi-coin derivation.
    GlobalHDAccount(GlobalHDAccountArc),
}

pub struct CryptoCtx {
    /// secp256k1 key pair derived from either:
    /// * Iguana passphrase (via `key_pair_from_seed`),
    /// * BIP39 passphrase at `mm2_internal_der_path` (via [`GlobalHDAccountCtx::new`]).
    secp256k1_key_pair: KeyPair,
    /// Whether we're in legacy Iguana mode or HD wallet mode.
    key_pair_policy: KeyPairPolicy,
    /// Initialised by an attempt that [`CryptoCtx::begin_hw_ctx_init`] begins.
    hw_ctx: InitCell<HardwareWalletArc>,
    /// MetaMask browser-wallet context (WASM only), initialised by an attempt that
    /// [`CryptoCtx::begin_metamask_ctx_init`] begins.
    #[cfg(target_arch = "wasm32")]
    metamask_ctx: InitCell<MetamaskArc>,
}

/// An initialisation attempt of the hardware-wallet context (CRD ch.55, status note of 2026-12-18 after R55.11.8).
pub type HwCtxInitAttempt<'a> = InitAttempt<'a, HardwareWalletArc>;

/// A connection attempt of the MetaMask session (CRD ch.47, status note of 2026-12-18 after R47.4.3).
#[cfg(target_arch = "wasm32")]
pub type MetamaskCtxInitAttempt<'a> = InitAttempt<'a, MetamaskArc>;

impl CryptoCtx {
    pub fn from_ctx(ctx: &MmArc) -> MmResult<Arc<CryptoCtx>, CryptoCtxError> {
        let ctx_field = ctx
            .crypto_ctx
            .lock()
            .map_to_mm(|poison| CryptoCtxError::Internal(poison.to_string()))?;
        let ctx = match ctx_field.deref() {
            Some(ctx) => ctx,
            None => return MmError::err(CryptoCtxError::NotInitialized),
        };
        ctx.clone()
            .downcast()
            .map_err(|_| MmError::new(CryptoCtxError::Internal("Error casting the context field".to_owned())))
    }

    /// Returns the key pair policy (Iguana or GlobalHDAccount).
    #[inline]
    pub fn key_pair_policy(&self) -> &KeyPairPolicy { &self.key_pair_policy }

    /// This is our public ID, allowing us to be different from other peers.
    /// Also used for P2P message verification.
    #[inline]
    pub fn mm2_internal_public_id(&self) -> bits256 {
        // Compressed public key is 33 bytes; first byte is the prefix.
        let public = self.mm2_internal_pubkey();
        bits256 {
            bytes: *array_ref!(public, 1, 32),
        }
    }

    /// Returns `secp256k1` key-pair for mm2 internal purposes (P2P signing, etc.).
    ///
    /// # Security
    /// If `key_pair_policy` is `Iguana`, this key-pair is also used for coin activation.
    /// Use carefully — prefer matching on `key_pair_policy()` for coin operations.
    #[inline]
    pub fn mm2_internal_key_pair(&self) -> &KeyPair { &self.secp256k1_key_pair }

    /// Returns `secp256k1` public key for mm2 internal purposes.
    #[inline]
    pub fn mm2_internal_pubkey(&self) -> PublicKey { *self.secp256k1_key_pair.public() }

    /// Returns `secp256k1` public key as hex string.
    #[inline]
    pub fn mm2_internal_pubkey_hex(&self) -> String { hex::encode(&*self.mm2_internal_pubkey()) }

    /// Returns `secp256k1` private key as `Secret` bytes.
    ///
    /// # Security
    /// If `key_pair_policy` is `Iguana`, this private key is used for coin activation.
    #[inline]
    pub fn mm2_internal_privkey_secret(&self) -> Secp256k1Secret { self.secp256k1_key_pair.private().secret }

    /// Returns `secp256k1` private key as a byte slice.
    #[inline]
    pub fn mm2_internal_privkey_slice(&self) -> &[u8] { self.secp256k1_key_pair.private().secret.as_slice() }

    #[inline]
    pub fn hw_ctx(&self) -> Option<HardwareWalletArc> { self.hw_ctx.ready() }

    /// Returns an `RIPEMD160(SHA256(x))` where x is secp256k1 pubkey that identifies
    /// a Hardware Wallet device or an HD master private key.
    #[inline]
    pub fn hw_wallet_rmd160(&self) -> Option<H160> { self.hw_ctx.ready().map(|hw_ctx| hw_ctx.rmd160()) }

    /// Returns the software global-HD wallet-identity digest (`RIPEMD160(SHA256(pubkey))`)
    /// for the active key-pair policy, or `None` in Iguana mode.
    ///
    /// In `GlobalHDAccount` mode this is the internal secp256k1 public-key hash, equal to the
    /// daemon-wide `mm2_rmd160` identity. It namespaces per-wallet HD-account storage without
    /// requiring a hardware device, and is stable across restarts for the same mnemonic.
    #[inline]
    pub fn global_hd_wallet_rmd160(&self) -> Option<H160> {
        match self.key_pair_policy {
            KeyPairPolicy::GlobalHDAccount(_) => Some(self.secp256k1_key_pair.public().address_hash()),
            KeyPairPolicy::Iguana => None,
        }
    }

    /// Initialize with a legacy Iguana passphrase (hashed to a single key pair).
    pub fn init_with_iguana_passphrase(ctx: MmArc, passphrase: &str) -> CryptoInitResult<Arc<CryptoCtx>> {
        Self::init_crypto_ctx_with_policy_builder(ctx, passphrase, KeyPairPolicyBuilder::Iguana)
    }

    /// Initialize with a BIP39 mnemonic for HD wallet multi-coin derivation.
    pub fn init_with_global_hd_account(ctx: MmArc, passphrase: &str) -> CryptoInitResult<Arc<CryptoCtx>> {
        Self::init_crypto_ctx_with_policy_builder(ctx, passphrase, KeyPairPolicyBuilder::GlobalHDAccount)
    }

    /// Begins the initialisation attempt `attempt` of the hardware-wallet context, named by the id of the RPC task
    /// that runs it (CRD ch.55, status note of 2026-12-18 after R55.11.8, item 2). The context is marked as
    /// initialising for the attempt; a ready context is replaced from then on (e.g. when the user reconnects a
    /// Trezor or switches devices). The attempt makes the context ready with [`InitAttempt::complete`]; dropped
    /// without it, it returns the context to not-initialised.
    ///
    /// # Errors
    ///
    /// [`InitializingAlready`] while another attempt is initialising the context.
    pub fn begin_hw_ctx_init(&self, attempt: InitAttemptId) -> Result<HwCtxInitAttempt<'_>, InitializingAlready> {
        self.hw_ctx.begin(attempt)
    }

    /// Returns the hardware-wallet context to not-initialised if the attempt `attempt` is initialising it or made it
    /// ready. A cancel handler calls it for the task it cancelled (item 5); a context of another attempt stays.
    pub fn abandon_hw_ctx_init(&self, attempt: InitAttemptId) { self.hw_ctx.abandon(attempt) }

    /// Test helper: returns the hardware-wallet context to not-initialised, whatever attempt holds it. Production
    /// code resets only the context of its own attempt, through [`Self::abandon_hw_ctx_init`] or the end of the
    /// attempt (CRD ch.55, status note of 2026-12-18 after R55.11.8, item 5).
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn reset_hw_ctx(&self) { self.hw_ctx.reset() }

    /// Test helper: installs a Trezor hardware-wallet context without probing a physical device.
    #[cfg(feature = "test-helpers")]
    pub fn init_trezor_ctx_for_tests(
        &self,
        hw_internal_pubkey: H264,
        hw_wallet: Option<HwClient>,
    ) -> HardwareWalletArc {
        let hw_ctx = HardwareWalletArc::new(HardwareWalletCtx {
            hw_internal_pubkey,
            hw_wallet_type: HwWalletType::Trezor,
            hw_wallet: AsyncMutex::new(hw_wallet),
            device_info: None,
        });
        self.hw_ctx.install_ready(hw_ctx.clone());
        hw_ctx
    }

    /// Returns the MetaMask context if initialized (WASM only).
    #[cfg(target_arch = "wasm32")]
    pub fn metamask_ctx(&self) -> Option<MetamaskArc> { self.metamask_ctx.ready() }

    /// Begins the connection attempt `attempt` of the MetaMask session, named by the id of the RPC task that runs it
    /// (CRD ch.47, status note of 2026-12-18 after R47.4.3, item 2). A ready session is replaced from then on. The
    /// attempt makes the session ready with [`InitAttempt::complete`]; dropped without it, it returns the session to
    /// not-initialised (WASM only).
    ///
    /// # Errors
    ///
    /// [`InitializingAlready`] while another attempt is connecting.
    #[cfg(target_arch = "wasm32")]
    pub fn begin_metamask_ctx_init(
        &self,
        attempt: InitAttemptId,
    ) -> Result<MetamaskCtxInitAttempt<'_>, InitializingAlready> {
        self.metamask_ctx.begin(attempt)
    }

    /// Returns the MetaMask session to not-initialised if the attempt `attempt` is connecting it or made it ready. A
    /// cancel handler calls it for the task it cancelled (item 5); a session of another attempt stays (WASM only).
    #[cfg(target_arch = "wasm32")]
    pub fn abandon_metamask_ctx_init(&self, attempt: InitAttemptId) { self.metamask_ctx.abandon(attempt) }

    /// Internal: builds the CryptoCtx using the chosen key pair policy.
    fn init_crypto_ctx_with_policy_builder(
        ctx: MmArc,
        passphrase: &str,
        policy_builder: KeyPairPolicyBuilder,
    ) -> CryptoInitResult<Arc<CryptoCtx>> {
        let mut ctx_field = ctx
            .crypto_ctx
            .lock()
            .map_to_mm(|poison| CryptoInitError::Internal(poison.to_string()))?;
        if ctx_field.is_some() {
            return MmError::err(CryptoInitError::InitializedAlready);
        }

        if passphrase.is_empty() {
            return MmError::err(CryptoInitError::EmptyPassphrase);
        }

        let (secp256k1_key_pair, key_pair_policy) = policy_builder.build(passphrase)?;
        let rmd160 = secp256k1_key_pair.public().address_hash();

        // The node key (CRD ch.05 R45): the context's `secp256k1_key_pair` is pinned to the key `CryptoCtx`
        // holds, so every consumer of the node key reads one key. Under a global-HD login that is the internal
        // key of R16 (the key `get_public_key` reports, the source of `rmd160` and of the database paths); under
        // an iguana login it is the hash of the passphrase. The hash of the passphrase text is kept as the
        // separate legacy passphrase key (R46, Decision CR), which equals the node key under an iguana login.
        let secp256k1_key_pair_for_legacy = key_pair_from_seed(passphrase).mm_err(Into::into)?;

        let crypto_ctx = CryptoCtx {
            secp256k1_key_pair,
            key_pair_policy,
            hw_ctx: InitCell::new(),
            #[cfg(target_arch = "wasm32")]
            metamask_ctx: InitCell::new(),
        };
        let result = Arc::new(crypto_ctx);
        *ctx_field = Some(result.clone());
        drop(ctx_field);

        // Initialize the MmCtx key fields: the node key and the legacy passphrase key.
        ctx.secp256k1_key_pair
            .pin(secp256k1_key_pair)
            .map_to_mm(CryptoInitError::Internal)?;
        ctx.legacy_passphrase_key_pair
            .pin(secp256k1_key_pair_for_legacy)
            .map_to_mm(CryptoInitError::Internal)?;
        ctx.rmd160.pin(rmd160).map_to_mm(CryptoInitError::Internal)?;

        // Pin the process-level shared-database identifier (R18), derived from the
        // active seed passphrase through a fixed salt transform (distinct from the
        // per-account `rmd160`). Set for both the iguana and HD login paths.
        let shared_db_id = shared_db_id_from_seed(passphrase).mm_err(Into::into)?;
        ctx.shared_db_id
            .pin(shared_db_id)
            .map_to_mm(CryptoInitError::Internal)?;

        info!("Public key hash: {rmd160}");
        Ok(result)
    }
}

/// Internal builder that constructs the appropriate KeyPairPolicy from a passphrase.
enum KeyPairPolicyBuilder {
    Iguana,
    GlobalHDAccount,
}

impl KeyPairPolicyBuilder {
    /// Builds a key pair and policy from the passphrase.
    /// For Iguana: hash the passphrase to a single secp256k1 key.
    /// For GlobalHDAccount: parse as BIP39 mnemonic, derive master keys.
    fn build(self, passphrase: &str) -> CryptoInitResult<(KeyPair, KeyPairPolicy)> {
        match self {
            KeyPairPolicyBuilder::Iguana => {
                let secp256k1_key_pair = key_pair_from_seed(passphrase).mm_err(Into::into)?;
                Ok((secp256k1_key_pair, KeyPairPolicy::Iguana))
            },
            KeyPairPolicyBuilder::GlobalHDAccount => {
                let (mm2_internal_key_pair, global_hd_ctx) = GlobalHDAccountCtx::new(passphrase).mm_err(Into::into)?;
                let key_pair_policy = KeyPairPolicy::GlobalHDAccount(global_hd_ctx.into_arc());
                Ok((mm2_internal_key_pair, key_pair_policy))
            },
        }
    }
}

impl HwCtxInitAttempt<'_> {
    /// Connects to a Trezor device and reads the key that identifies it, for this attempt. Nothing is published: the
    /// caller checks the device and then makes it the ready context with [`InitAttempt::complete`].
    pub async fn init_with_trezor<Processor>(
        &self,
        processor: &Processor,
    ) -> MmResult<HardwareWalletArc, HwCtxInitError<Processor::Error>>
    where
        Processor: TrezorConnectProcessor + Sync,
    {
        HardwareWalletCtx::init_with_trezor(processor)
            .await
            .mm_err(HwCtxInitError::from)
    }
}

#[cfg(target_arch = "wasm32")]
impl MetamaskCtxInitAttempt<'_> {
    /// Runs the MetaMask handshake for this attempt: detects the provider, requests the account, signs the login
    /// challenge and recovers the public key. Nothing is published: the caller makes the session ready with
    /// [`InitAttempt::complete`].
    pub async fn init_metamask(&self, project_name: String) -> MmResult<MetamaskArc, MetamaskCtxInitError> {
        let ctx = MetamaskCtx::init(project_name).await.map_mm_err()?;
        Ok(MetamaskArc::new(ctx))
    }
}
