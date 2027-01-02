// ─────────────────────────────────────────────────────────────────────────────
//  V2 atomic-swap trait impls for UtxoStandardCoin (chapter 15).
//
//  This module is intentionally `include!`d into `utxo_standard.rs` so the
//  trait impls live on the same type without bloating the parent file.
//  Maker/taker V2 swap ops delegate into the chapter-bound UTXO helpers.
//  Deferred variants must fail explicitly instead of panicking or falling back
//  to unrelated key material.
// ─────────────────────────────────────────────────────────────────────────────

use crate::hd_wallet::{HDAccountOps, HDAddress, HDWalletOps};
use crate::utxo::utxo_common;
use crate::utxo::utxo_standard::UtxoStandardCoin;
use crate::utxo::{UtxoCoinFields, UtxoHDAccount, UtxoHDWallet, UtxoTx};
use crate::{CommonSwapOpsV2, DerivationMethod, DexFee, FindPaymentSpendError, FundingSpendMinFeeError, FundingTxSpend,
            GenPreimageResult, GenTakerFundingSpendArgs, GenTakerPaymentSpendArgs, MakerCoinSwapOpsV2,
            ParseCoinAssocTypes, PrivKeyPolicy, RefundFundingSecretArgs, RefundMakerPaymentSecretArgs,
            RefundMakerPaymentTimelockArgs, RefundTakerPaymentArgs, SearchForFundingSpendErr, SendMakerPaymentArgs,
            SendTakerFundingArgs, SpendMakerPaymentArgs, TakerCoinSwapOpsV2, ToBytes, TradePreimageError,
            TransactionErr, TxPreimageWithSig, ValidateMakerPaymentArgs, ValidateSwapV2TxResult,
            ValidateTakerFundingArgs, ValidateTakerFundingSpendPreimageResult, ValidateTakerPaymentSpendPreimageResult};
use async_trait::async_trait;
use crypto::{Bip32DerPathOps, Bip44Chain, ChildNumber};
use keys::{Address, Error as KeysError, Public, Signature};
use mm2_err_handle::prelude::*;
use mm2_number::BigDecimal;
use primitives::hash::H264;
use script::TransactionInputSigner;
use serialization::{deserialize, serialize, Error as SerError};
use std::str::FromStr;

/// Local newtype around `TransactionInputSigner` used as the V2 swap `Preimage`
/// associated type. Needed because the blanket `impl<T: AsRef<[u8]>> ToBytes for T`
/// makes a direct `impl ToBytes for TransactionInputSigner` impossible due to
/// coherence — wrapping in a local type lets us provide a concrete `ToBytes` impl
/// that serialises the underlying transaction.
#[derive(Clone, Debug)]
pub struct UtxoTxPreimage(pub TransactionInputSigner);

impl From<TransactionInputSigner> for UtxoTxPreimage {
    fn from(signer: TransactionInputSigner) -> Self { UtxoTxPreimage(signer) }
}

impl ToBytes for UtxoTxPreimage {
    fn to_bytes(&self) -> Vec<u8> {
        let tx: UtxoTx = self.0.clone().into();
        serialize(&tx).into()
    }
}

pub(crate) fn trezor_v2_htlc_error() -> String { trezor_v2_unsupported_script_signing_error() }

pub(crate) fn trezor_v2_address_error() -> String {
    trezor_v2_missing_derivation_metadata_error("UTXO Standard Swap V2 local address selection")
}

pub(crate) fn trezor_v2_unsupported_script_signing_error() -> String {
    "hardware_wallet:unsupported_script_signing_mode: UTXO Standard Swap V2 P2SH HTLC input signing is not supported by the current Trezor UTXO signer".to_owned()
}

pub(crate) fn trezor_v2_missing_derivation_metadata_error(context: &str) -> String {
    format!(
        "hardware_wallet:missing_derivation_metadata: enabled hardware HD address metadata is unavailable for {}",
        context
    )
}

pub(crate) fn trezor_v2_unsupported_coin_mapping_error(ticker: &str) -> String {
    format!(
        "hardware_wallet:unsupported_coin_mapping: '{}' has no Trezor UTXO coin mapping",
        ticker
    )
}

pub(crate) fn trezor_v2_invalid_response_error(context: &str) -> String {
    format!("hardware_wallet:invalid_response: {}", context)
}

fn address_from_pubkey(fields: &UtxoCoinFields, public: &Public, addr_format: keys::AddressFormat) -> Address {
    utxo_common::address_from_pubkey(
        public,
        fields.conf.pub_addr_prefix,
        fields.conf.pub_t_addr_prefix,
        fields.conf.checksum_type,
        fields.conf.bech32_hrp.clone(),
        addr_format,
    )
}

pub(crate) fn enabled_hd_address_info_from_account(
    fields: &UtxoCoinFields,
    addr_format: &keys::AddressFormat,
    hd_account: &UtxoHDAccount,
    context: &str,
) -> Result<HDAddress<Address, Public>, String> {
    let is_enabled = hd_account
        .is_address_activated(Bip44Chain::External, 0)
        .map_err(|e| format!("Failed to inspect enabled HD address for {}: {}", context, e))?;
    if !is_enabled {
        return Err(format!("No enabled HD address found for {}", context));
    }

    let change_child = Bip44Chain::External.to_child_number();
    let address_id_child = ChildNumber::from(0);
    let derived_pubkey = hd_account
        .extended_pubkey
        .derive_child(change_child)
        .and_then(|account_pubkey| account_pubkey.derive_child(address_id_child))
        .map_err(|e| format!("Failed to derive enabled HD address for {}: {}", context, e))?;
    let public = Public::Compressed(H264::from(derived_pubkey.public_key().serialize()));
    let address = address_from_pubkey(fields, &public, addr_format.clone());

    let mut derivation_path = hd_account.account_derivation_path.to_derivation_path();
    derivation_path.push(change_child);
    derivation_path.push(address_id_child);

    Ok(HDAddress {
        address,
        pubkey: public,
        derivation_path,
    })
}

pub(crate) fn enabled_hd_address_from_account(
    fields: &UtxoCoinFields,
    addr_format: &keys::AddressFormat,
    hd_account: &UtxoHDAccount,
    context: &str,
) -> Result<Address, String> {
    enabled_hd_address_info_from_account(fields, addr_format, hd_account, context).map(|info| info.address)
}

/// CRD ch.05 R41 item 1 and R42: the address of the key an HD-activated coin signs its swap transactions with,
/// the key at the activation's `path_to_address`, with its full derivation path. `None` when the coin has no HD
/// key policy (a coin activated with the Trezor policy, or a single-key coin), which keeps the first address of
/// account `0` as its sender.
fn activated_hd_address_info(
    fields: &UtxoCoinFields,
    hd_wallet: &UtxoHDWallet,
    context: &str,
) -> Option<Result<HDAddress<Address, Public>, String>> {
    let PrivKeyPolicy::HDWallet {
        activated_key,
        path_to_address,
        ..
    } = &fields.priv_key_policy
    else {
        return None;
    };
    let derive = || -> Result<HDAddress<Address, Public>, String> {
        let public = *activated_key.public();
        let address = address_from_pubkey(fields, &public, hd_wallet.address_format.clone());
        let child = |id: u32, hardened: bool| {
            ChildNumber::new(id, hardened)
                .map_err(|e| format!("Failed to derive the activated HD address for {}: {}", context, e))
        };
        let mut derivation_path = hd_wallet.derivation_path.to_derivation_path();
        derivation_path.push(child(path_to_address.account_id, true)?);
        derivation_path.push(path_to_address.chain.to_child_number());
        derivation_path.push(child(path_to_address.address_id, false)?);
        Ok(HDAddress {
            address,
            pubkey: public,
            derivation_path,
        })
    };
    Some(derive())
}

/// The address a UTXO coin with an HD wallet funds a swap from, takes its change on, and is paid its spend and
/// refund on (CRD ch.05 R42): the address of the key at `path_to_address` when the coin has an HD key policy,
/// else the first external address of account `0`.
pub(crate) async fn enabled_hd_address_info(
    fields: &UtxoCoinFields,
    hd_wallet: &UtxoHDWallet,
    context: &str,
) -> Result<HDAddress<Address, Public>, String> {
    if let Some(info) = activated_hd_address_info(fields, hd_wallet, context) {
        return info;
    }
    let accounts = hd_wallet.accounts.lock().await;
    let default_account = accounts
        .get(&0)
        .ok_or_else(|| format!("No enabled HD account found for {}", context))?;
    enabled_hd_address_info_from_account(fields, &hd_wallet.address_format, default_account, context)
}

pub(crate) fn try_enabled_hd_address_info(
    fields: &UtxoCoinFields,
    hd_wallet: &UtxoHDWallet,
    context: &str,
) -> Result<HDAddress<Address, Public>, String> {
    if let Some(info) = activated_hd_address_info(fields, hd_wallet, context) {
        return info;
    }
    let accounts = hd_wallet
        .accounts
        .try_lock()
        .ok_or_else(|| format!("HD accounts lock is busy for {}", context))?;
    let default_account = accounts
        .get(&0)
        .ok_or_else(|| format!("No enabled HD account found for {}", context))?;
    enabled_hd_address_info_from_account(fields, &hd_wallet.address_format, default_account, context)
}

/// The fixed refusal text of [`TakerCoinSwapOpsV2::maker_payout_address_v2`] for a standard UTXO coin.
pub(crate) const MAKER_PAYOUT_ADDRESS_REFUSED: &str =
    "the maker's taker-coin address is not a P2PKH or P2WPKH address of this coin";

/// [`TakerCoinSwapOpsV2::maker_payout_address_v2`] of a standard UTXO coin with the fields `fields`, activated with
/// the address format `activated_format`. `negotiated` is parsed as the coin parses an address it is given (base58
/// with the coin's prefixes, Bech32 or a cash address), and only these kinds are taken, each paid by the P2PKH or
/// P2WPKH script that [`crate::utxo::output_script`] writes for it:
///
/// - a base58 P2PKH address with the coin's `pub_addr_prefix`, `pub_t_addr_prefix` and checksum;
/// - a P2WPKH address (witness version 0, a 20-byte program) under the coin's `bech32_hrp`;
/// - a cash-address P2PKH address under the coin's cash-address prefix, that of its coins-file entry or of its
///   activation.
///
/// Every other value is refused, a P2SH, P2WSH or Taproot address among them.
///
/// # Errors
///
/// [`MAKER_PAYOUT_ADDRESS_REFUSED`] for a refused value.
pub(crate) fn maker_payout_address(
    fields: &UtxoCoinFields,
    activated_format: &keys::AddressFormat,
    negotiated: &str,
) -> Result<Address, &'static str> {
    let conf = &fields.conf;
    let address =
        utxo_common::address_from_str_unchecked(fields, negotiated).map_err(|_| MAKER_PAYOUT_ADDRESS_REFUSED)?;
    if !address.hash.is_address_hash() {
        return Err(MAKER_PAYOUT_ADDRESS_REFUSED);
    }
    let taken = match &address.addr_format {
        keys::AddressFormat::Standard => {
            address.prefix == conf.pub_addr_prefix
                && address.t_addr_prefix == conf.pub_t_addr_prefix
                && address.checksum_type == conf.checksum_type
        },
        keys::AddressFormat::Segwit => conf.bech32_hrp.is_some() && address.hrp == conf.bech32_hrp,
        keys::AddressFormat::CashAddress { .. } => {
            address.prefix == conf.pub_addr_prefix
                && (address.addr_format == conf.default_address_format || address.addr_format == *activated_format)
        },
    };
    if taken {
        Ok(address)
    } else {
        Err(MAKER_PAYOUT_ADDRESS_REFUSED)
    }
}

#[async_trait]
impl ParseCoinAssocTypes for UtxoStandardCoin {
    type Address = Address;
    type AddressParseError = KeysError;
    type Pubkey = Public;
    type PubkeyParseError = KeysError;
    type Tx = UtxoTx;
    type TxParseError = SerError;
    type Preimage = UtxoTxPreimage;
    type PreimageParseError = SerError;
    type Sig = Signature;
    type SigParseError = KeysError;

    async fn my_addr(&self) -> Self::Address {
        self.try_my_addr()
            .await
            .expect("UtxoStandardCoin V2 address selection invariant failed")
    }

    async fn try_my_addr(&self) -> Result<Self::Address, String> {
        let fields: &UtxoCoinFields = self.as_ref();
        match (&fields.derivation_method, &fields.priv_key_policy) {
            (DerivationMethod::Iguana(addr), _) => Ok(addr.clone()),
            (DerivationMethod::HDWallet(utxo_hd_wallet), _) => {
                enabled_hd_address_info(fields, utxo_hd_wallet, "UTXO Standard Swap V2 address selection")
                    .await
                    .map(|info| info.address)
            },
        }
    }

    fn parse_address(&self, address: &str) -> Result<Self::Address, Self::AddressParseError> {
        Address::from_str(address).map_err(|_| KeysError::InvalidAddress)
    }

    fn parse_pubkey(&self, pubkey: &[u8]) -> Result<Self::Pubkey, Self::PubkeyParseError> { Public::from_slice(pubkey) }

    fn parse_tx(&self, tx: &[u8]) -> Result<Self::Tx, Self::TxParseError> { crate::utxo::utxo_common::read_utxo_tx(tx) }

    fn parse_preimage(&self, preimage: &[u8]) -> Result<Self::Preimage, Self::PreimageParseError> {
        let tx: UtxoTx = deserialize(preimage)?;
        // The suffix is this coin's own (CRD ch.61 R61.4.1), never a value from the peer's bytes.
        let fields: &UtxoCoinFields = self.as_ref();
        Ok(UtxoTxPreimage(TransactionInputSigner::from_transaction(
            tx,
            fields.conf.sighash_suffix,
        )))
    }

    fn parse_signature(&self, sig: &[u8]) -> Result<Self::Sig, Self::SigParseError> {
        Ok(Signature::from(sig.to_vec()))
    }
}

#[async_trait]
impl CommonSwapOpsV2 for UtxoStandardCoin {
    fn derive_htlc_pubkey_v2(&self, swap_unique_data: &[u8]) -> Public {
        self.try_derive_htlc_pubkey_v2(swap_unique_data)
            .expect("UtxoStandardCoin V2 HTLC public-key derivation invariant failed")
    }

    fn try_derive_htlc_pubkey_v2(&self, _swap_unique_data: &[u8]) -> Result<Public, String> {
        let fields: &UtxoCoinFields = self.as_ref();
        match (&fields.derivation_method, &fields.priv_key_policy) {
            (_, PrivKeyPolicy::KeyPair(kp)) => Ok(*kp.public()),
            (DerivationMethod::HDWallet(hd_wallet), PrivKeyPolicy::HDWallet { .. })
            | (DerivationMethod::HDWallet(hd_wallet), PrivKeyPolicy::Trezor) => {
                try_enabled_hd_address_info(fields, hd_wallet, "UTXO Standard Swap V2 HTLC public-key derivation")
                    .map(|info| info.pubkey)
            },
            (DerivationMethod::Iguana(_), PrivKeyPolicy::HDWallet { .. }) => {
                Err("UTXO Standard Swap V2 HD HTLC public-key derivation requires an HD derivation method".to_owned())
            },
            (DerivationMethod::Iguana(_), PrivKeyPolicy::Trezor) => Err(trezor_v2_missing_derivation_metadata_error(
                "UTXO Standard Swap V2 HTLC public-key derivation",
            )),
        }
    }

    fn derive_htlc_pubkey_v2_bytes(&self, swap_unique_data: &[u8]) -> Vec<u8> {
        self.derive_htlc_pubkey_v2(swap_unique_data).to_vec()
    }

    fn try_derive_htlc_pubkey_v2_bytes(&self, swap_unique_data: &[u8]) -> Result<Vec<u8>, String> {
        self.try_derive_htlc_pubkey_v2(swap_unique_data)
            .map(|pubkey| pubkey.to_vec())
    }
}

#[async_trait]
impl MakerCoinSwapOpsV2 for UtxoStandardCoin {
    async fn send_maker_payment_v2(&self, args: SendMakerPaymentArgs<'_, Self>) -> Result<UtxoTx, TransactionErr> {
        utxo_common::send_maker_payment_v2(self.clone(), args).await
    }

    async fn send_maker_payment_v2_saved_first(
        &self,
        args: SendMakerPaymentArgs<'_, Self>,
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<UtxoTx, TransactionErr>> {
        Some(utxo_common::send_maker_payment_v2_saved_first(self.clone(), args, save).await)
    }

    async fn broadcast_saved_maker_payment_v2(&self, tx_bytes: &[u8]) -> Option<Result<UtxoTx, TransactionErr>> {
        Some(utxo_common::broadcast_saved_v2_payment(self, tx_bytes).await)
    }

    async fn validate_maker_payment_v2(&self, args: ValidateMakerPaymentArgs<'_, Self>) -> ValidateSwapV2TxResult {
        utxo_common::validate_maker_payment_v2(self, args).await
    }

    async fn refund_maker_payment_v2_timelock(
        &self,
        args: RefundMakerPaymentTimelockArgs<'_>,
    ) -> Result<UtxoTx, TransactionErr> {
        utxo_common::refund_maker_payment_v2_timelock(self, args).await
    }

    async fn refund_maker_payment_v2_secret(
        &self,
        args: RefundMakerPaymentSecretArgs<'_, Self>,
    ) -> Result<UtxoTx, TransactionErr> {
        utxo_common::refund_maker_payment_v2_secret(self, args).await
    }

    async fn spend_maker_payment_v2(&self, args: SpendMakerPaymentArgs<'_, Self>) -> Result<UtxoTx, TransactionErr> {
        utxo_common::spend_maker_payment_v2(self, args).await
    }

    async fn find_maker_payment_spend_tx(
        &self,
        maker_payment: &UtxoTx,
        from_block: u64,
        wait_until: u64,
    ) -> MmResult<UtxoTx, FindPaymentSpendError> {
        let policy = crate::MmCoin::swap_evidence_policy(self);
        utxo_common::find_maker_payment_spend_tx(self, maker_payment, from_block, wait_until, &policy).await
    }

    fn is_maker_payment_refund_v2(&self, spend_tx: &UtxoTx) -> bool {
        utxo_common::is_maker_payment_refund_v2(spend_tx)
    }
}

#[async_trait]
impl TakerCoinSwapOpsV2 for UtxoStandardCoin {
    async fn send_taker_funding(&self, args: SendTakerFundingArgs<'_>) -> Result<UtxoTx, TransactionErr> {
        utxo_common::send_taker_funding(self.clone(), args).await
    }

    async fn send_taker_funding_saved_first(
        &self,
        args: SendTakerFundingArgs<'_>,
        save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<UtxoTx, TransactionErr>> {
        Some(utxo_common::send_taker_funding_saved_first(self.clone(), args, save).await)
    }

    async fn broadcast_saved_taker_funding(&self, tx_bytes: &[u8]) -> Option<Result<UtxoTx, TransactionErr>> {
        Some(utxo_common::broadcast_saved_v2_payment(self, tx_bytes).await)
    }

    async fn validate_taker_funding(&self, args: ValidateTakerFundingArgs<'_, Self>) -> ValidateSwapV2TxResult {
        utxo_common::validate_taker_funding(self, args).await
    }

    async fn taker_funding_spend_fee_v2(&self) -> MmResult<BigDecimal, TradePreimageError> {
        let fee = utxo_common::get_v2_funding_spend_fee(self)
            .await
            .mm_err(TradePreimageError::from)?;
        Ok(utxo_common::big_decimal_from_sat_unsigned(fee, self.as_ref().decimals))
    }

    async fn funding_spend_min_fee_v2(&self, skip: &[String]) -> Result<BigDecimal, FundingSpendMinFeeError> {
        let fee = utxo_common::v2_funding_spend_min_fee(self, skip).await?;
        Ok(utxo_common::big_decimal_from_sat_unsigned(fee, self.as_ref().decimals))
    }

    fn taker_funding_premium_v2(
        &self,
        funding_tx: &UtxoTx,
        dex_fee: &DexFee,
        trading_amount: &BigDecimal,
    ) -> Option<BigDecimal> {
        let decimals = self.as_ref().decimals;
        let premium = utxo_common::v2_taker_funding_premium(decimals, funding_tx, trading_amount, dex_fee)?;
        Some(utxo_common::big_decimal_from_sat_unsigned(premium, decimals))
    }

    async fn refund_taker_funding_timelock(&self, args: RefundTakerPaymentArgs<'_>) -> Result<UtxoTx, TransactionErr> {
        utxo_common::refund_taker_funding_timelock(self, args).await
    }

    async fn refund_taker_funding_secret(
        &self,
        args: RefundFundingSecretArgs<'_, Self>,
    ) -> Result<UtxoTx, TransactionErr> {
        utxo_common::refund_taker_funding_secret(self, args).await
    }

    async fn search_for_taker_funding_spend(
        &self,
        tx: &UtxoTx,
        from_block: u64,
        secret_hash: &[u8],
    ) -> Result<Option<FundingTxSpend<Self>>, SearchForFundingSpendErr> {
        let policy = crate::MmCoin::swap_evidence_policy(self);
        utxo_common::search_for_taker_funding_spend(self, tx, from_block, secret_hash, &policy).await
    }

    async fn gen_taker_funding_spend_preimage(
        &self,
        args: &GenTakerFundingSpendArgs<'_, Self>,
        swap_unique_data: &[u8],
    ) -> GenPreimageResult<Self> {
        utxo_common::gen_taker_funding_spend_preimage(self, args, swap_unique_data).await
    }

    async fn validate_taker_funding_spend_preimage(
        &self,
        gen_args: &GenTakerFundingSpendArgs<'_, Self>,
        preimage: &TxPreimageWithSig<Self>,
    ) -> ValidateTakerFundingSpendPreimageResult {
        utxo_common::validate_taker_funding_spend_preimage(self, gen_args, preimage).await
    }

    async fn sign_and_send_taker_funding_spend(
        &self,
        preimage: &TxPreimageWithSig<Self>,
        args: &GenTakerFundingSpendArgs<'_, Self>,
        swap_unique_data: &[u8],
    ) -> Result<UtxoTx, TransactionErr> {
        utxo_common::sign_and_send_taker_funding_spend(self, preimage, args, swap_unique_data).await
    }

    async fn refund_combined_taker_payment(&self, args: RefundTakerPaymentArgs<'_>) -> Result<UtxoTx, TransactionErr> {
        utxo_common::refund_combined_taker_payment(self, args).await
    }

    /// The maker's address is parsed from `negotiated` by [`maker_payout_address`]; the public key is not used.
    fn maker_payout_address_v2(&self, negotiated: &str, _maker_pub: &Public) -> Result<Address, &'static str> {
        maker_payout_address(self.as_ref(), utxo_common::addr_format(self), negotiated)
    }

    async fn gen_taker_payment_spend_preimage(
        &self,
        args: &GenTakerPaymentSpendArgs<'_, Self>,
        swap_unique_data: &[u8],
    ) -> GenPreimageResult<Self> {
        utxo_common::gen_taker_payment_spend_preimage(self, args, swap_unique_data).await
    }

    async fn validate_taker_payment_spend_preimage(
        &self,
        gen_args: &GenTakerPaymentSpendArgs<'_, Self>,
        preimage: &TxPreimageWithSig<Self>,
    ) -> ValidateTakerPaymentSpendPreimageResult {
        utxo_common::validate_taker_payment_spend_preimage(self, gen_args, preimage).await
    }

    async fn sign_and_broadcast_taker_payment_spend(
        &self,
        preimage: Option<&TxPreimageWithSig<Self>>,
        gen_args: &GenTakerPaymentSpendArgs<'_, Self>,
        secret: &[u8],
        swap_unique_data: &[u8],
    ) -> Result<UtxoTx, TransactionErr> {
        utxo_common::sign_and_broadcast_taker_payment_spend(self, preimage, gen_args, secret, swap_unique_data).await
    }

    async fn find_taker_payment_spend_tx(
        &self,
        taker_payment: &UtxoTx,
        from_block: u64,
        wait_until: u64,
    ) -> MmResult<UtxoTx, FindPaymentSpendError> {
        let policy = crate::MmCoin::swap_evidence_policy(self);
        utxo_common::find_taker_payment_spend_tx(self, taker_payment, from_block, wait_until, &policy).await
    }

    async fn extract_secret_v2(&self, secret_hash: &[u8], spend_tx: &UtxoTx) -> Result<[u8; 32], String> {
        utxo_common::extract_secret_v2(secret_hash, spend_tx)
    }

    fn is_taker_payment_refund_v2(&self, spend_tx: &UtxoTx) -> bool {
        utxo_common::is_taker_payment_refund_v2(spend_tx)
    }
}

// Silence "unused import" — `utxo_common` is imported for the ch15-phase-2
// helpers that this module will eventually call into.
#[allow(dead_code)]
fn _ch15_imports_anchor() { let _ = utxo_common::DEFAULT_SWAP_VOUT; }
