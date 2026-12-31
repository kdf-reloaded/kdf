use crate::rpc_command::init_withdraw::{WithdrawAwaitingStatus, WithdrawInProgressStatus, WithdrawTaskHandle};
use crate::utxo::rpc_clients::UnspentInfo;
use crate::utxo::utxo_common::{big_decimal_from_sat, UtxoTxBuilder};
use crate::utxo::{output_script, sat_from_big_decimal, ActualTxFee, Address, FeePolicy, GetUtxoListOps, PrivKeyPolicy,
                  UtxoAddressFormat, UtxoCoinFields, UtxoCommonOps, UtxoFeeDetails, UtxoTx, UTXO_LOCK};
use crate::{CoinWithDerivationMethod, GetWithdrawSenderAddress, MarketCoinOps, TransactionDetails, WithdrawError,
            WithdrawFee, WithdrawRequest, WithdrawResult};
use async_trait::async_trait;
use chain::{OutPoint, TransactionOutput};
use common::log::info;
use common::now_ms;
use crypto::hw_rpc_task::{HwConnectStatuses, TrezorRpcTaskConnectProcessor};
use crypto::privkey::key_pair_from_secret;
use crypto::trezor::client::TrezorClient;
use crypto::trezor::{TrezorError, TrezorProcessingError};
use crypto::{derive_secp256k1_secret, Bip32Error, CryptoCtx, CryptoCtxError, CryptoInitError, DerivationPath, HwError,
             HwProcessingError};
use keys::{KeyPair, Public as PublicKey, Type as ScriptType};
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use rpc::v1::types::ToTxHash;
use rpc_task::RpcTaskError;
use script::{Builder, Script, SignatureVersion, TransactionInputSigner};
use serialization::{serialize, serialize_with_flags, SERIALIZE_TRANSACTION_WITNESS};
use std::collections::HashSet;
use std::iter::once;
use std::time::Duration;
use utxo_signer::sign_params::{SendingOutputInfo, SpendingInputInfo, UtxoSignTxParamsBuilder};
use utxo_signer::{refuse_sighash_suffix_for_hardware_wallet, refuse_transaction_version_for_hardware_wallet,
                  with_key_pair, UtxoSignTxError};
use utxo_signer::{SignPolicy, UtxoSignerOps};

const TREZOR_CONNECT_TIMEOUT: Duration = Duration::from_secs(300);
const TREZOR_PIN_TIMEOUT: Duration = Duration::from_secs(300);

impl From<UtxoSignTxError> for WithdrawError {
    fn from(sign_err: UtxoSignTxError) -> Self {
        match sign_err {
            UtxoSignTxError::TrezorError(trezor) => WithdrawError::from(trezor),
            UtxoSignTxError::Transport(transport) => WithdrawError::Transport(transport),
            UtxoSignTxError::Internal(internal) => WithdrawError::InternalError(internal),
            sign_err @ (UtxoSignTxError::SighashSuffixNotSupportedByHardwareWallet { .. }
            | UtxoSignTxError::TransactionVersionNotSupportedByHardwareWallet { .. }) => {
                WithdrawError::UnsupportedError(sign_err.to_string())
            },
            sign_err => WithdrawError::InternalError(sign_err.to_string()),
        }
    }
}

impl From<HwProcessingError<RpcTaskError>> for WithdrawError {
    fn from(e: HwProcessingError<RpcTaskError>) -> Self {
        match e {
            HwProcessingError::HwError(hw) => WithdrawError::from(hw),
            HwProcessingError::ProcessorError(rpc_task) => WithdrawError::from(rpc_task),
        }
    }
}

impl From<TrezorProcessingError<RpcTaskError>> for WithdrawError {
    fn from(e: TrezorProcessingError<RpcTaskError>) -> Self {
        match e {
            TrezorProcessingError::TrezorError(trezor) => WithdrawError::from(trezor),
            TrezorProcessingError::ProcessorError(rpc_task) => WithdrawError::from(rpc_task),
        }
    }
}

/// CRD ch.43 R43.1D.2: a condition that has a name in the hardware RPC error vocabulary (the classification the
/// activation error sets use, [`HwError::hw_rpc_error`]) is the `HwError` token with that name; a connection timeout is
/// `Timeout`; any other failure of the device or of its transport is `InternalError` with its text.
impl From<HwError> for WithdrawError {
    fn from(e: HwError) -> Self {
        if let HwError::ConnectionTimedOut { timeout } = &e {
            return WithdrawError::Timeout(*timeout);
        }
        match e.hw_rpc_error() {
            Some(word) => WithdrawError::hardware_wallet(word),
            None => WithdrawError::InternalError(e.to_string()),
        }
    }
}

impl From<TrezorError> for WithdrawError {
    fn from(e: TrezorError) -> Self { WithdrawError::from(HwError::from(e)) }
}

impl From<CryptoInitError> for WithdrawError {
    fn from(e: CryptoInitError) -> Self { WithdrawError::InternalError(e.to_string()) }
}

impl From<CryptoCtxError> for WithdrawError {
    fn from(e: CryptoCtxError) -> Self { WithdrawError::InternalError(e.to_string()) }
}

impl From<RpcTaskError> for WithdrawError {
    fn from(e: RpcTaskError) -> Self {
        let error = e.to_string();
        match e {
            RpcTaskError::Canceled => WithdrawError::InternalError("Canceled".to_owned()),
            RpcTaskError::Timeout(timeout) => WithdrawError::Timeout(timeout),
            RpcTaskError::NoSuchTask(_)
            | RpcTaskError::UnexpectedTaskStatus { .. }
            | RpcTaskError::UnexpectedUserAction { .. } => WithdrawError::InternalError(error),
            RpcTaskError::Internal(internal) => WithdrawError::InternalError(internal),
        }
    }
}

impl From<Bip32Error> for WithdrawError {
    fn from(e: Bip32Error) -> Self {
        WithdrawError::InternalError(format!("Error parsing pubkey received from Hardware Wallet: {}", e))
    }
}

#[async_trait]
pub trait UtxoWithdraw<Coin>
where
    Self: Sized + Sync,
    Coin: UtxoCommonOps + GetUtxoListOps,
{
    fn coin(&self) -> &Coin;

    fn sender_address(&self) -> Address;

    fn sender_address_string(&self) -> String;

    fn request(&self) -> &WithdrawRequest;

    fn signature_version(&self) -> SignatureVersion {
        match self.sender_address().addr_format {
            UtxoAddressFormat::Segwit => SignatureVersion::WitnessV0,
            _ => self.coin().as_ref().conf.signature_version,
        }
    }

    fn prev_script(&self) -> Script { Builder::build_p2pkh(&self.sender_address().hash) }

    fn on_generating_transaction(&self) -> Result<(), MmError<WithdrawError>>;

    fn on_finishing(&self) -> Result<(), MmError<WithdrawError>>;

    async fn sign_tx(
        &self,
        unsigned_tx: TransactionInputSigner,
        p2pk_outpoints: &HashSet<OutPoint>,
    ) -> Result<UtxoTx, MmError<WithdrawError>>;

    async fn build(self) -> WithdrawResult {
        let coin = self.coin();
        let ticker = coin.as_ref().conf.ticker.clone();
        let decimals = coin.as_ref().decimals;
        let conf = &self.coin().as_ref().conf;
        let req = self.request();

        let to = coin
            .address_from_str(&req.to)
            .map_to_mm(WithdrawError::InvalidAddress)?;
        // CRD ch.38 R38.6.2a item 8: a hardware wallet does not pay to a Taproot address until its row with a device
        // emulator passes; refused before any unspent output is listed.
        if to.hash.is_witness_v1_program() && matches!(coin.as_ref().priv_key_policy, PrivKeyPolicy::Trezor) {
            return MmError::err(WithdrawError::UnsupportedError(
                "A withdraw from a hardware wallet to a Taproot address is not supported yet".to_owned(),
            ));
        }

        let is_p2pkh = to.prefix == conf.pub_addr_prefix && to.t_addr_prefix == conf.pub_t_addr_prefix;
        let is_p2sh = to.prefix == conf.p2sh_addr_prefix && to.t_addr_prefix == conf.p2sh_t_addr_prefix && conf.segwit;

        let script_type = if is_p2pkh {
            ScriptType::P2PKH
        } else if is_p2sh {
            ScriptType::P2SH
        } else {
            return MmError::err(WithdrawError::InvalidAddress("Expected either P2PKH or P2SH".into()));
        };

        // Generate unsigned transaction.
        self.on_generating_transaction()?;

        let script_pubkey = output_script(&to, script_type).to_bytes();

        // The coins of the QTUM family hold the guard of their shared recently-spent record from the listing through
        // signing and the pending entry, in place of the process-wide lock (CRD ch.38 D38.6.4Q.4 status note,
        // item 4). Every other coin keeps the process-wide lock and drops the guard after the listing.
        let record_is_lock = coin.as_ref().spent_record_is_shared;
        let _utxo_lock = if record_is_lock {
            None
        } else {
            Some(UTXO_LOCK.lock().await)
        };
        let (unspents, listing_guard) = coin
            .get_unspent_ordered_list(&self.sender_address())
            .await
            .mm_err(Into::into)?;
        let mut held_guard = if record_is_lock {
            Some(listing_guard)
        } else {
            drop(listing_guard);
            None
        };
        let p2pk_outpoints = crate::utxo::electrum_p2pk_outpoints_for_address(coin.as_ref(), &self.sender_address())
            .await
            .mm_err(Into::into)?;
        let (value, fee_policy) = if req.max {
            (
                unspents.iter().fold(0, |sum, unspent| sum + unspent.value),
                FeePolicy::DeductFromOutput(0),
            )
        } else {
            let value = sat_from_big_decimal(&req.amount, decimals).mm_err(Into::into)?;
            (value, FeePolicy::SendExact)
        };
        let outputs = vec![TransactionOutput { value, script_pubkey }];

        // Kept for the pending entry noted below: the inputs the signed transaction consumes, with their values.
        let candidate_unspents = unspents.clone();
        let mut tx_builder = UtxoTxBuilder::new(coin)
            .with_from_address(self.sender_address())
            .add_available_inputs(unspents)
            .add_outputs(outputs)
            .with_fee_policy(fee_policy);

        match req.fee {
            // CRD ch.38 R38.6.6l item 2 (maintainer decision 27): both explicit descriptors are a rate per 1,000
            // bytes, applied proportionally and truncated, `floor(a * s / 1000)`, independent of the coin's own
            // fee policy. `UtxoFixed` is therefore handled by the very arm of `UtxoPerKbyte`, which keeps the
            // fee charged, the change-output allowance, the relay floor and `fee_details.amount` identical.
            Some(WithdrawFee::UtxoFixed { ref amount } | WithdrawFee::UtxoPerKbyte { ref amount }) => {
                let dynamic = sat_from_big_decimal(amount, decimals).mm_err(Into::into)?;
                tx_builder = tx_builder.with_fee(ActualTxFee::Dynamic(dynamic));
            },
            Some(ref fee_policy) => {
                let error = format!(
                    "Expected 'UtxoFixed' or 'UtxoPerKbyte' fee types, found {:?}",
                    fee_policy
                );
                return MmError::err(WithdrawError::InvalidFeePolicy(error));
            },
            None => (),
        };
        let (unsigned, data) = tx_builder
            .build()
            .await
            .mm_err(|gen_tx_error| WithdrawError::from_generate_tx_error(gen_tx_error, ticker.clone(), decimals))?;

        // The wallet's chain of unconfirmed transactions must have room for this one, beside the places running swaps
        // have reserved (`crate::utxo::chain_room`). It is judged on the inputs the builder took, before signing.
        let spends: Vec<UnspentInfo> = candidate_unspents
            .iter()
            .filter(|unspent| {
                unsigned
                    .inputs
                    .iter()
                    .any(|input| input.previous_output == unspent.outpoint)
            })
            .cloned()
            .collect();
        let sender_address = self.sender_address();
        let scope = coin.chain_ledger_scope();
        match held_guard.as_mut() {
            Some(guard) => {
                crate::utxo::chain_room::withdraw_chain_room(coin.as_ref(), &scope, guard, &sender_address, &spends)
                    .await
                    .map_to_mm(WithdrawError::from)?
            },
            None => {
                let mut guard = coin.as_ref().recently_spent_outpoints.lock().await;
                crate::utxo::chain_room::withdraw_chain_room(
                    coin.as_ref(),
                    &scope,
                    &mut guard,
                    &sender_address,
                    &spends,
                )
                .await
                .map_to_mm(WithdrawError::from)?
            },
        }

        // Sign the `unsigned` transaction.
        let signed = self.sign_tx(unsigned, &p2pk_outpoints).await?;

        // Finish by generating `TransactionDetails` from the signed transaction.
        self.on_finishing()?;

        let fee_amount = data.fee_amount + data.unused_change.unwrap_or_default();
        let fee_details = UtxoFeeDetails {
            coin: Some(ticker.clone()),
            amount: big_decimal_from_sat(fee_amount as i64, decimals),
        };
        let tx_bytes = match coin.addr_format() {
            UtxoAddressFormat::Segwit => serialize_with_flags(&signed, SERIALIZE_TRANSACTION_WITNESS),
            _ => serialize(&signed),
        };

        // Note the signed transaction as a pending withdraw (CRD ch.38 R38.5B.9 item 1). The recently-spent record
        // is not written here: it is written only when the broadcast of exactly these bytes is accepted.
        // The lock is taken only now, after signing, and released at once.
        let spent_by_tx: Vec<_> = candidate_unspents
            .into_iter()
            .filter(|unspent| {
                signed
                    .inputs
                    .iter()
                    .any(|input| input.previous_output == unspent.outpoint)
            })
            .collect();
        match held_guard.take() {
            Some(mut guard) => {
                guard.note_pending_withdraw(&tx_bytes, spent_by_tx, signed.hash(), signed.outputs.clone())
            },
            None => coin
                .as_ref()
                .recently_spent_outpoints
                .lock()
                .await
                .note_pending_withdraw(&tx_bytes, spent_by_tx, signed.hash(), signed.outputs.clone()),
        }
        let tx_hex = tx_bytes.into();
        Ok(TransactionDetails {
            unsigned: None,
            tx_json: None,
            from: vec![self.sender_address_string()],
            to: vec![req.to.clone()],
            total_amount: big_decimal_from_sat(data.spent_by_me as i64, decimals),
            spent_by_me: big_decimal_from_sat(data.spent_by_me as i64, decimals),
            received_by_me: big_decimal_from_sat(data.received_by_me as i64, decimals),
            my_balance_change: big_decimal_from_sat(data.received_by_me as i64 - data.spent_by_me as i64, decimals),
            tx_hash: signed.hash().reversed().to_vec().to_tx_hash(),
            tx_hex,
            fee_details: Some(fee_details.into()),
            block_height: 0,
            coin: ticker,
            internal_id: vec![].into(),
            timestamp: now_ms() / 1000,
            kmd_rewards: data.kmd_rewards,
            transaction_type: Default::default(),
            memo: None,
        })
    }
}

/// CRD ch.49 R49.3 and R49.27b item 1: a coin with a single address (an Iguana derivation method) refuses any explicit
/// `from` with `UnexpectedFromAddress`, whatever the selector names -- the selector is not compared with the coin's
/// own address, so one that names it is refused like any other. The task route
/// (`get_withdraw_iguana_sender`) and the direct route (`StandardUtxoWithdraw::new`, which every single-key direct
/// UTXO withdraw passes, BCH included) share this check.
pub(crate) fn refuse_from_for_single_key(req: &WithdrawRequest) -> MmResult<(), WithdrawError> {
    if req.from.is_some() {
        let error = "'from' is not supported if the coin is initialized with an Iguana private key";
        return MmError::err(WithdrawError::UnexpectedFromAddress(error.to_owned()));
    }
    Ok(())
}

/// The sender of a withdrawal from an HD wallet, as `GetWithdrawSenderAddress` resolves it: the address, how it is
/// displayed, the derivation path of its key and its public key.
///
/// Both routes build their withdrawal from it: the task route (`InitUtxoWithdraw`) and the direct `withdraw` method
/// (`StandardUtxoWithdraw::new_with_hd_sender`). The default sender without `from` is decided in one place,
/// `get_withdraw_hd_sender` (CRD ch.49 R49.4).
pub(crate) struct ResolvedWithdrawSender {
    pub(crate) address: Address,
    pub(crate) address_string: String,
    pub(crate) derivation_path: DerivationPath,
    pub(crate) pubkey: PublicKey,
}

/// Resolves the sender of `req` through `GetWithdrawSenderAddress`, the step both withdraw routes share.
pub(crate) async fn resolve_withdraw_sender<Coin>(
    coin: &Coin,
    req: &WithdrawRequest,
) -> Result<ResolvedWithdrawSender, MmError<WithdrawError>>
where
    Coin: CoinWithDerivationMethod + GetWithdrawSenderAddress<Address = Address, Pubkey = PublicKey>,
{
    let from = coin.get_withdraw_sender_address(req).await?;
    let address_string = from.address.display_address().map_to_mm(WithdrawError::InternalError)?;

    let derivation_path = match from.derivation_path {
        Some(der_path) => der_path,
        // [`WithdrawSenderAddress::derivation_path`] is not set, but the coin is initialized with an HD wallet derivation method.
        None if coin.has_hd_wallet_derivation_method() => {
            let error = "Cannot determine 'from' address derivation path".to_owned();
            return MmError::err(WithdrawError::UnexpectedFromAddress(error));
        },
        // Temporary initialize the derivation path by default since this field is not used without Trezor.
        None => DerivationPath::default(),
    };

    Ok(ResolvedWithdrawSender {
        address: from.address,
        address_string,
        derivation_path,
        pubkey: from.pubkey,
    })
}

/// The key pair of the HD address at `derivation_path`, derived from the BIP-32 root that a software HD key policy
/// holds. The path is the full path of the sender address, so that the signing key matches the funded UTXO's
/// locking script. Both withdraw routes sign an HD sender with this key.
fn hd_sender_key_pair(
    priv_key_policy: &PrivKeyPolicy<KeyPair>,
    derivation_path: &DerivationPath,
) -> MmResult<KeyPair, WithdrawError> {
    let bip39_secp_priv_key = match priv_key_policy {
        PrivKeyPolicy::HDWallet {
            bip39_secp_priv_key, ..
        } => bip39_secp_priv_key.clone(),
        _ => {
            let error = "The HD sender key can only be derived under a software HD key policy".to_owned();
            return MmError::err(WithdrawError::InternalError(error));
        },
    };
    let secret = derive_secp256k1_secret(bip39_secp_priv_key, derivation_path)
        .mm_err(|e| WithdrawError::InternalError(e.to_string()))?;
    key_pair_from_secret(secret.as_slice()).mm_err(|e| WithdrawError::InternalError(e.to_string()))
}

pub struct InitUtxoWithdraw<'a, Coin> {
    ctx: MmArc,
    coin: Coin,
    task_handle: &'a WithdrawTaskHandle,
    req: WithdrawRequest,
    from_address: Address,
    /// Displayed [`InitUtxoWithdraw::from_address`].
    from_address_string: String,
    /// Derivation path from which [`InitUtxoWithdraw::from_address`] was derived.
    from_derivation_path: DerivationPath,
    /// Public key corresponding to [`InitUtxoWithdraw::from_address`].
    from_pubkey: PublicKey,
}

#[async_trait]
impl<'a, Coin> UtxoWithdraw<Coin> for InitUtxoWithdraw<'a, Coin>
where
    Coin: UtxoCommonOps + GetUtxoListOps + UtxoSignerOps,
{
    fn coin(&self) -> &Coin { &self.coin }

    fn sender_address(&self) -> Address { self.from_address.clone() }

    fn sender_address_string(&self) -> String { self.from_address_string.clone() }

    fn request(&self) -> &WithdrawRequest { &self.req }

    fn on_generating_transaction(&self) -> Result<(), MmError<WithdrawError>> {
        let amount_display = if self.req.max {
            "MAX".to_owned()
        } else {
            self.req.amount.to_string()
        };

        // Display the address from which we are trying to withdraw funds.
        info!(
            "Trying to withdraw {} {} from {} to {}",
            amount_display, self.req.coin, self.from_address_string, self.req.to,
        );

        Ok(self
            .task_handle
            .update_in_progress_status(WithdrawInProgressStatus::GeneratingTransaction)
            .mm_err(Into::into)?)
    }

    fn on_finishing(&self) -> Result<(), MmError<WithdrawError>> {
        Ok(self
            .task_handle
            .update_in_progress_status(WithdrawInProgressStatus::Finishing)
            .mm_err(Into::into)?)
    }

    async fn sign_tx(
        &self,
        unsigned_tx: TransactionInputSigner,
        _p2pk_outpoints: &HashSet<OutPoint>,
    ) -> Result<UtxoTx, MmError<WithdrawError>> {
        self.task_handle
            .update_in_progress_status(WithdrawInProgressStatus::SigningTransaction)
            .mm_err(Into::into)?;

        let sighash_suffix = unsigned_tx.sighash_suffix;
        let (overwintered, tx_version) = (unsigned_tx.overwintered, unsigned_tx.version);
        let mut sign_params = UtxoSignTxParamsBuilder::new();

        // TODO refactor [`UtxoTxBuilder::build`] to return `SpendingInputInfo` and `SendingOutputInfo` within `AdditionalTxData`.
        sign_params.add_inputs_infos(unsigned_tx.inputs.iter().map(|_input| SpendingInputInfo::P2PKH {
            address_derivation_path: self.from_derivation_path.clone(),
            address_pubkey: self.from_pubkey,
        }));
        sign_params.add_outputs_infos(once(SendingOutputInfo::external_address(self.req.to.clone())));
        match unsigned_tx.outputs.len() {
            // There is no change output.
            1 => (),
            // There is a change output.
            2 => {
                sign_params.add_outputs_infos(once(SendingOutputInfo::change_address(
                    self.from_address_string.clone(),
                    self.from_derivation_path.clone(),
                )));
            },
            unexpected => {
                let error = format!("Unexpected number of outputs: {}", unexpected);
                return MmError::err(WithdrawError::InternalError(error));
            },
        }

        sign_params
            .with_signature_version(self.signature_version())
            .with_unsigned_tx(unsigned_tx)
            .with_prev_script(Builder::build_p2pkh(&self.from_address.hash));
        let sign_params = sign_params.build().mm_err(Into::into)?;

        // For HD wallets derive the child key for the specific sender address so that the
        // signing key matches the funded UTXO's locking script.
        let hd_child_key_pair; // extend lifetime beyond the match arm
        let sign_policy = match self.coin.as_ref().priv_key_policy {
            PrivKeyPolicy::KeyPair(ref key_pair) => SignPolicy::WithKeyPair(key_pair),
            PrivKeyPolicy::HDWallet { .. } => {
                hd_child_key_pair =
                    hd_sender_key_pair(&self.coin.as_ref().priv_key_policy, &self.from_derivation_path)?;
                SignPolicy::WithKeyPair(&hd_child_key_pair)
            },
            PrivKeyPolicy::Trezor => {
                // CRD ch.61 R61.4.4: refuse before the device is contacted.
                refuse_sighash_suffix_for_hardware_wallet(sighash_suffix).mm_err(WithdrawError::from)?;
                refuse_transaction_version_for_hardware_wallet(overwintered, tx_version).mm_err(WithdrawError::from)?;
                let trezor_client = self.trezor_client(self.coin.as_ref().hw_ctx.as_ref()).await?;
                SignPolicy::WithTrezor(trezor_client)
            },
        };

        self.task_handle
            .update_in_progress_status(WithdrawInProgressStatus::WaitingForUserToConfirmSigning)
            .mm_err(Into::into)?;
        let signed = self.coin.sign_tx(sign_params, sign_policy).await.mm_err(Into::into)?;

        Ok(signed)
    }
}

impl<'a, Coin> InitUtxoWithdraw<'a, Coin> {
    pub async fn new(
        ctx: MmArc,
        coin: Coin,
        req: WithdrawRequest,
        task_handle: &'a WithdrawTaskHandle,
    ) -> Result<InitUtxoWithdraw<'a, Coin>, MmError<WithdrawError>>
    where
        Coin: CoinWithDerivationMethod + GetWithdrawSenderAddress<Address = Address, Pubkey = PublicKey>,
    {
        let from = resolve_withdraw_sender(&coin, &req).await?;

        Ok(InitUtxoWithdraw {
            ctx,
            coin,
            task_handle,
            req,
            from_address: from.address,
            from_address_string: from.address_string,
            from_derivation_path: from.derivation_path,
            from_pubkey: from.pubkey,
        })
    }

    /// `activated_with` is the hardware context the coin was activated with.
    ///
    /// # Fail
    ///
    /// The method fails if [`CryptoCtx::hw_ctx`] is not initialized yet, and with `FoundUnexpectedDevice`, before
    /// the device is contacted, if it holds another device than `activated_with` (CRD ch.05 R58a).
    async fn trezor_client(
        &self,
        activated_with: Option<&crypto::HardwareWalletArc>,
    ) -> MmResult<TrezorClient, WithdrawError> {
        let hw_ctx = crate::hd_pubkey::hardware_context_for_signing(&self.ctx, activated_with)?;

        let trezor_connect_processor = TrezorRpcTaskConnectProcessor::new(self.task_handle, HwConnectStatuses {
            on_connect: WithdrawInProgressStatus::WaitingForTrezorToConnect,
            on_connected: WithdrawInProgressStatus::Preparing,
            on_connection_failed: WithdrawInProgressStatus::Finishing,
            on_button_request: WithdrawInProgressStatus::WaitingForUserToConfirmPubkey,
            on_pin_request: WithdrawAwaitingStatus::EnterTrezorPin,
            on_passphrase_request: WithdrawAwaitingStatus::EnterTrezorPassphrase,
            on_ready: WithdrawInProgressStatus::Preparing,
        })
        .with_connect_timeout(TREZOR_CONNECT_TIMEOUT)
        .with_pin_timeout(TREZOR_PIN_TIMEOUT);

        hw_ctx
            .trezor(&trezor_connect_processor)
            .await
            .mm_err(WithdrawError::from)
    }
}

pub struct StandardUtxoWithdraw<Coin> {
    coin: Coin,
    req: WithdrawRequest,
    my_address: Address,
    my_address_string: String,
    /// The derivation path of the sender's key under a software HD key policy (CRD ch.49 R49.4); `None` for a
    /// coin that spends from its single key.
    hd_derivation_path: Option<DerivationPath>,
}

#[async_trait]
impl<Coin> UtxoWithdraw<Coin> for StandardUtxoWithdraw<Coin>
where
    Coin: UtxoCommonOps + GetUtxoListOps,
{
    fn coin(&self) -> &Coin { &self.coin }

    fn sender_address(&self) -> Address { self.my_address.clone() }

    fn sender_address_string(&self) -> String { self.my_address_string.clone() }

    fn request(&self) -> &WithdrawRequest { &self.req }

    fn on_generating_transaction(&self) -> Result<(), MmError<WithdrawError>> { Ok(()) }

    fn on_finishing(&self) -> Result<(), MmError<WithdrawError>> { Ok(()) }

    async fn sign_tx(
        &self,
        unsigned_tx: TransactionInputSigner,
        p2pk_outpoints: &HashSet<OutPoint>,
    ) -> Result<UtxoTx, MmError<WithdrawError>> {
        // An HD sender is signed with the key derived at its own path, like the task route does; the coin's
        // activated key is only the key of the single-key coin.
        let hd_key_pair; // extend lifetime beyond the match arm
        let key_pair = match self.hd_derivation_path {
            Some(ref derivation_path) => {
                hd_key_pair = hd_sender_key_pair(&self.coin.as_ref().priv_key_policy, derivation_path)?;
                &hd_key_pair
            },
            None => self
                .coin
                .as_ref()
                .priv_key_policy
                .key_pair_or_err()
                .mm_err(Into::into)?,
        };
        Ok(with_key_pair::sign_tx_with_p2pk(
            unsigned_tx,
            key_pair,
            self.prev_script(),
            self.signature_version(),
            self.coin.as_ref().conf.fork_id,
            p2pk_outpoints,
        )
        .mm_err(Into::into)?)
    }
}

impl<Coin> StandardUtxoWithdraw<Coin>
where
    Coin: AsRef<UtxoCoinFields> + MarketCoinOps,
{
    pub fn new(coin: Coin, req: WithdrawRequest) -> Result<Self, MmError<WithdrawError>> {
        let my_address = coin
            .as_ref()
            .derivation_method
            .iguana_or_err()
            .mm_err(Into::into)?
            .clone();
        // Checked after the derivation method, so a coin with an HD derivation method (the Trezor policy)
        // answers as before; before any unspent output is listed.
        refuse_from_for_single_key(&req)?;
        let my_address_string = coin.my_address().map_to_mm(WithdrawError::InternalError)?;
        Ok(StandardUtxoWithdraw {
            coin,
            req,
            my_address,
            my_address_string,
            hd_derivation_path: None,
        })
    }
}

impl<Coin> StandardUtxoWithdraw<Coin>
where
    Coin: AsRef<UtxoCoinFields>
        + CoinWithDerivationMethod
        + GetWithdrawSenderAddress<Address = Address, Pubkey = PublicKey>,
{
    /// The direct `withdraw` of a coin under a software HD key policy (CRD ch.49 R49.4). The sender is resolved by
    /// the step the task route uses (`GetWithdrawSenderAddress`), so that `from` and the default sender without it
    /// are decided in one place; the key that signs is the key derived at the sender's path, and the change returns
    /// to the sender.
    pub async fn new_with_hd_sender(coin: Coin, req: WithdrawRequest) -> Result<Self, MmError<WithdrawError>> {
        let from = resolve_withdraw_sender(&coin, &req).await?;
        Ok(StandardUtxoWithdraw {
            coin,
            req,
            my_address: from.address,
            my_address_string: from.address_string,
            hd_derivation_path: Some(from.derivation_path),
        })
    }
}
