// utxo_common_swap — HTLC/swap operations, payment scripts, validation

use super::*;
use crate::broadcast_watch::{hand_over_built, hand_over_outcome, is_electrum_refusal, outcome_of};
use crate::claim_fee_limit::{ClaimFeeLimit, ClaimFeeLimitSource};
use crate::request_fee_scope;
use crate::saved_fee::{broadcast_then_look, SaveFirst, SaveSignedFee, SavedTx};
use crate::saved_payment::SwapPaymentArgs;
use crate::swap_evidence::SwapEvidencePolicy;
use crate::utxo::claim_fee_raise::{legacy_claim_sequence_and_lock_time, SpendLockTime};
use crate::utxo::min_fee_retry::{raise_to_kept_rate, read_fee_estimate, send_with_min_fee_retry, BuildFailure,
                                 BuiltSend, FeeEstimate, InputCheck, SendRate};
use crate::utxo::rpc_clients::SpentOutputInfo;
use crate::utxo::utxo_tx_shown;
use crate::utxo::zip317::{self, Zip317Bytes};
use crate::{FundingSpendMinFeeError, SpendSafeAmountError, SwapKeyDisagreement};
use chain::TxHashAlgo;
use kdf_crypto::ripemd160;
use primitives::hash::H160;
use script::Instruction;

/// CRD ch.38 R38.6.6c / ch.15 R40: the reference size of an HTLC spend or refund transaction, in bytes.
pub const DEFAULT_SWAP_TX_SPEND_SIZE: u64 = 496;

pub const DEFAULT_SWAP_VOUT: usize = 0;

/// CRD ch.15 R40 / ch.16 R14A: the reference spend size for the version-two funding-spend and
/// taker-payment-spend fee estimate. It is the same figure as the legacy spend size.
pub const V2_SWAP_SPEND_TX_SIZE: u64 = DEFAULT_SWAP_TX_SPEND_SIZE;

/// CRD ch.38 R38.6.6b-c: the fee required to be paid for an HTLC spend transaction of `tx_size` bytes.
/// Plain fixed and dynamic rates are proportional and truncated, the whole-kilobyte fixed policy is its
/// rate per started kilobyte. A dynamic rate carries no volatility increase on a spend the node builds
/// itself. If the coin forces the node's minimum relay fee, the estimate is at least
/// `floor(relay_rate * tx_size / 1000)`.
///
/// A coin that follows the ZIP 317 rule has no fee for a size alone: this function fails for it, and the
/// caller uses [`get_htlc_spend_fee_for_shape`] with the shape of the spend.
pub async fn get_htlc_spend_fee<T: UtxoCommonOps>(coin: &T, tx_size: u64) -> UtxoRpcResult<u64> {
    let coin_fee = coin.get_tx_fee().await?;
    let fee = match coin_fee.fee_for_size(tx_size) {
        Some(fee) => fee,
        None => {
            return MmError::err(crate::utxo::rpc_clients::UtxoRpcError::Internal(
                "the ZIP 317 fee of an HTLC spend depends on the shape of the spend, not on a size".to_owned(),
            ))
        },
    };
    apply_min_relay_fee_to_htlc_spend(coin, tx_size, fee).await
}

/// The fee of an HTLC spend or refund of `tx_size` bytes whose transparent bytes are `bytes`: the per-kilobyte
/// rule over `tx_size` as [`get_htlc_spend_fee`] has it, or the ZIP 317 conventional fee of `bytes` for a coin
/// that follows that rule. A forced minimum relay fee stays a floor over `tx_size` under both.
pub async fn get_htlc_spend_fee_for_shape<T: UtxoCommonOps>(
    coin: &T,
    tx_size: u64,
    bytes: Zip317Bytes,
) -> UtxoRpcResult<u64> {
    let coin_fee = coin.get_tx_fee().await?;
    htlc_spend_fee_for_shape_at(coin, &coin_fee, tx_size, bytes).await
}

/// [`get_htlc_spend_fee_for_shape`] under the given `coin_fee` instead of the coin's own: the four legacy spends
/// use it with the kept or the retry rate of CRD ch.38 R38.6.6o.
pub(crate) async fn htlc_spend_fee_for_shape_at<T: UtxoCommonOps>(
    coin: &T,
    coin_fee: &ActualTxFee,
    tx_size: u64,
    bytes: Zip317Bytes,
) -> UtxoRpcResult<u64> {
    let fee = coin_fee.fee_for_shape(tx_size, bytes);
    apply_min_relay_fee_to_htlc_spend(coin, tx_size, fee).await
}

async fn apply_min_relay_fee_to_htlc_spend<T: UtxoCommonOps>(
    coin: &T,
    tx_size: u64,
    mut fee: u64,
) -> UtxoRpcResult<u64> {
    if coin.as_ref().conf.force_min_relay_fee {
        let relay_component = min_relay_fee_floor(coin, tx_size).await?;
        if fee < relay_component {
            fee = relay_component;
        }
    }
    Ok(fee)
}

/// The node's minimum relay fee for a transaction of `tx_size` bytes: `floor(relay_rate * tx_size / 1000)`.
pub(crate) async fn min_relay_fee_floor<T: UtxoCommonOps>(coin: &T, tx_size: u64) -> UtxoRpcResult<u64> {
    let relay_fee = get_min_relay_fee(coin.as_ref()).await?;
    let relay_rate = sat_from_big_decimal(&relay_fee, coin.as_ref().decimals).mm_err(Into::into)?;
    Ok(ActualTxFee::Dynamic(relay_rate).fee_for_shape(tx_size, Zip317Bytes::default()))
}

/// The length of the redeem script of a version-one HTLC payment ([`payment_script`]).
const V1_HTLC_REDEEM_SCRIPT_LEN: usize = 107;
/// The `script_data` of a version-one claim: a push of the 32-byte secret (33 bytes) and `OP_0`.
pub(crate) const V1_CLAIM_SCRIPT_DATA_LEN: usize = 34;

/// The transparent bytes ZIP 317 counts for an HTLC spend or refund of one P2SH input and outputs of
/// `output_bytes` bytes. The input is the signed spend as `p2sh_spend_with_signature` assembles it: a signature
/// push of the maximal size ([`zip317::SIGNATURE_PUSH_LEN`]), the `script_data` of `script_data_len` bytes and a
/// push of the redeem script.
pub(crate) fn p2sh_spend_bytes(script_data_len: usize, redeem_script: &Script, output_bytes: u64) -> Zip317Bytes {
    let redeem_push_len = Builder::default().push_data(redeem_script).into_bytes().len();
    let script_sig_len = zip317::SIGNATURE_PUSH_LEN as usize + script_data_len + redeem_push_len;
    Zip317Bytes {
        input: zip317::input_len_with_script_sig(script_sig_len),
        output: output_bytes,
    }
}

/// [`p2sh_spend_bytes`] of a version-one claim or refund or a version-two maker spend or refund: one P2SH
/// input and one P2PKH output.
pub(crate) fn p2sh_spend_to_p2pkh_bytes(script_data_len: usize, redeem_script: &Script) -> Zip317Bytes {
    p2sh_spend_bytes(script_data_len, redeem_script, P2PKH_OUTPUT_LEN)
}

/// The shape of the standard version-one claim (the spend the node estimates before it has a payment): the
/// 107-byte payment redeem script, a 33-byte secret push and `OP_0`, and one P2PKH output.
pub(crate) fn v1_claim_spend_bytes() -> Zip317Bytes {
    let redeem_push_len = Builder::default()
        .push_data(&[0u8; V1_HTLC_REDEEM_SCRIPT_LEN])
        .into_bytes()
        .len();
    let script_sig_len = zip317::SIGNATURE_PUSH_LEN as usize + V1_CLAIM_SCRIPT_DATA_LEN + redeem_push_len;
    Zip317Bytes {
        input: zip317::input_len_with_script_sig(script_sig_len),
        output: P2PKH_OUTPUT_LEN,
    }
}

/// The fee of the standard version-one HTLC spend for the estimates that run before a payment exists (the
/// receiver trade fee and the safe amount): the 496-byte reference size per kilobyte, or the ZIP 317 fee of the
/// version-one claim shape ([`v1_claim_spend_bytes`]).
pub(crate) async fn get_v1_htlc_spend_fee_estimate<T: UtxoCommonOps>(coin: &T) -> UtxoRpcResult<u64> {
    get_htlc_spend_fee_for_shape(coin, DEFAULT_SWAP_TX_SPEND_SIZE, v1_claim_spend_bytes()).await
}

/// CRD ch.60 R60.6.4, ch.38 R38.6.6c: the value of the single output of an HTLC spend or refund, that is
/// the HTLC value minus the spend `fee`. A spend whose fee is not smaller than the HTLC value is refused
/// with an orderly error, before anything is built or broadcast.
fn htlc_spend_output_value(htlc_value: u64, fee: u64) -> Result<u64, TransactionErr> {
    if fee >= htlc_value {
        return TX_PLAIN_ERR!(
            "HTLC spend fee {} is not smaller than the HTLC value {}, refusing to spend",
            fee,
            htlc_value
        );
    }
    Ok(htlc_value - fee)
}

/// CRD ch.60 R60.6.7 item 2: the safe amount of a UTXO-family coin, that is the R38.6.6c HTLC spend-fee estimate
/// under the coin's fee policy at the moment of the call plus the coin's dust (R38.6.6d).
pub async fn spend_safe_amount<T: UtxoCommonOps>(coin: &T) -> MmResult<Option<MmNumber>, SpendSafeAmountError> {
    let fee = get_v1_htlc_spend_fee_estimate(coin)
        .await
        .mm_err(|e| SpendSafeAmountError::EstimateUnavailable(e.to_string()))?;
    let safe_amount = fee
        .checked_add(coin.as_ref().dust_amount)
        .or_mm_err(|| SpendSafeAmountError::EstimateUnavailable(format!("spend fee {fee} plus dust overflows")))?;
    Ok(Some(
        big_decimal_from_sat_unsigned(safe_amount, coin.as_ref().decimals).into(),
    ))
}

/// The multiple of the claim fee that is the least amount of the coin in an own maker order (plan
/// `swap-minimum-for-claim-fee`): the coin's own `min_volume_claim_fee_multiple`, or `node_multiple` for a coin whose
/// fee is read from the network. `None` means the coin has no limit (a multiple of 0 included).
pub(crate) fn claim_fee_multiple(coin: &UtxoCoinFields, node_multiple: u64) -> Option<u64> {
    let multiple = match (coin.conf.min_volume_claim_fee_multiple, &coin.tx_fee) {
        (Some(own), _) => own,
        (None, TxFee::Dynamic(_)) => node_multiple,
        (None, _) => 0,
    };
    (multiple > 0).then_some(multiple)
}

/// The rate per kilobyte that the coin's dynamic fee takes when the server has no estimate, and the least one the limit
/// of [`claim_fee_limit`] is computed from.
const DEFAULT_DYNAMIC_RATE_PER_KB: u64 = 1_000;

/// The coin's limit of [`crate::MmCoin::claim_fee_limit`]: [`claim_fee_multiple`] times the fee the version-one claim
/// pays, whose dynamic rate is at least [`DEFAULT_DYNAMIC_RATE_PER_KB`]. Inside the fee scope of a request the rate is
/// the request's own, so that no further request is sent; outside it is read afresh.
pub(crate) async fn claim_fee_limit<T: UtxoCommonOps>(
    coin: &T,
    node_multiple: u64,
) -> MmResult<Option<ClaimFeeLimit>, SpendSafeAmountError> {
    let unavailable = SpendSafeAmountError::EstimateUnavailable;
    let fields = coin.as_ref();
    let Some(multiple) = claim_fee_multiple(fields, node_multiple) else {
        return Ok(None);
    };
    let (coin_fee, source) = match &fields.tx_fee {
        TxFee::Dynamic(_) if !request_fee_scope::is_active() => {
            match read_fee_estimate(fields).await.map_to_mm(unavailable)? {
                FeeEstimate::Rate(rate) => (ActualTxFee::Dynamic(rate), ClaimFeeLimitSource::Estimate),
                FeeEstimate::Unknown => (ActualTxFee::Dynamic(0), ClaimFeeLimitSource::NoEstimate),
            }
        },
        _ => {
            let coin_fee = coin.get_tx_fee().await.mm_err(|e| unavailable(e.to_string()))?;
            let source = match coin_fee {
                ActualTxFee::Dynamic(DEFAULT_DYNAMIC_RATE_PER_KB) => ClaimFeeLimitSource::DefaultOrEstimate,
                _ => ClaimFeeLimitSource::Estimate,
            };
            (coin_fee, source)
        },
    };
    let coin_fee = match coin_fee {
        ActualTxFee::Dynamic(rate) => ActualTxFee::Dynamic(rate.max(DEFAULT_DYNAMIC_RATE_PER_KB)),
        fixed => fixed,
    };
    let fee = htlc_spend_fee_for_shape_at(coin, &coin_fee, DEFAULT_SWAP_TX_SPEND_SIZE, v1_claim_spend_bytes())
        .await
        .mm_err(|e| unavailable(e.to_string()))?;
    let limit = fee
        .checked_mul(multiple)
        .or_mm_err(|| unavailable(format!("{multiple} times the claim fee {fee} overflows")))?;
    Ok(Some(ClaimFeeLimit {
        limit: big_decimal_from_sat_unsigned(limit, fields.decimals).into(),
        source,
    }))
}

/// CRD ch.16 R14A: the version-two funding-spend / taker-payment-spend spend-fee estimate `S`.
/// It is the R38.6.6c estimate over [`V2_SWAP_SPEND_TX_SIZE`] bytes, exactly as the legacy spends use it.
///
/// This estimate is explicitly size-based for every coin: a coin that follows the ZIP 317 rule pays the plain
/// proportional fee at the rate of its entry's `txfee` over `tx_size` bytes, as before that rule existed.
pub async fn get_v2_swap_spend_fee<T: UtxoCommonOps>(coin: &T, tx_size: u64) -> UtxoRpcResult<u64> {
    let fee = coin.get_tx_fee().await?.legacy_fee_for_size(tx_size);
    apply_min_relay_fee_to_htlc_spend(coin, tx_size, fee).await
}

/// The length of the redeem script of a version-two taker funding ([`taker_funding_script`]) with compressed keys: the
/// embedded hash is always 20 bytes, so the length does not depend on the keys, the hash or the lock time.
pub(crate) const V2_FUNDING_REDEEM_SCRIPT_LEN: usize = 180;

/// The length of a P2SH scriptPubKey: `OP_HASH160`, a 20-byte push and `OP_EQUAL`.
const P2SH_SCRIPT_PUBKEY_LEN: usize = 23;

/// The transparent bytes ZIP 317 counts for the spend of a version-two taker funding into the taker payment, from the
/// shape alone: one P2SH input that takes the cooperative branch (a signature of each side, the branch items `OP_1`
/// and `OP_0` and the funding redeem script), and one P2SH output, the taker payment.
pub(crate) fn v2_funding_spend_bytes() -> Zip317Bytes {
    // The script data above the first signature push: the second signature push and the two branch items.
    let script_data_len = zip317::SIGNATURE_PUSH_LEN as usize + 2;
    let redeem_script = Script::from(vec![0u8; V2_FUNDING_REDEEM_SCRIPT_LEN]);
    p2sh_spend_bytes(
        script_data_len,
        &redeem_script,
        zip317::output_len(P2SH_SCRIPT_PUBKEY_LEN),
    )
}

/// The taker's fee `S` of the spend of its version-two funding into the taker payment, under its own fee policy: the
/// premium the funding holds on top of the volume and the dex fee. For a coin whose fee is per size it is the larger
/// of the coin's own fee over [`V2_SWAP_SPEND_TX_SIZE`] bytes, as [`get_v2_swap_spend_fee`] reckons it, and the node's
/// minimum relay fee over those bytes, rounded down ([`min_relay_fee_floor`], the formula of the maker's minimum
/// [`v2_funding_spend_min_fee_at`]), whether or not the coin forces the minimum relay fee. Where the coin forces it,
/// this is the value of [`get_v2_swap_spend_fee`]; either way it takes one read of the relay fee. For a coin that
/// follows the ZIP 317 rule it is the conventional fee of [`v2_funding_spend_bytes`], which the maker's minimum
/// ([`v2_funding_spend_min_fee`]) equals, with no read.
///
/// # Errors
///
/// For a coin whose fee is per size, when the coin's fee rate or the node's minimum relay fee cannot be read.
pub async fn get_v2_funding_spend_fee<T: UtxoCommonOps>(coin: &T) -> UtxoRpcResult<u64> {
    if matches!(coin.as_ref().tx_fee, TxFee::Zip317 { .. }) {
        return Ok(v2_funding_spend_bytes().fee());
    }
    // The coin's own fee, which `get_v2_swap_spend_fee` raises to the same floor only when the coin forces it: the
    // floor is applied here in every case, with its one read.
    let own_fee = coin.get_tx_fee().await?.legacy_fee_for_size(V2_SWAP_SPEND_TX_SIZE);
    let relay_floor = min_relay_fee_floor(coin, V2_SWAP_SPEND_TX_SIZE).await?;
    Ok(own_fee.max(relay_floor))
}

/// The maker's least fee of the funding spend for a node whose minimum relay fee is `relay_rate_per_kb` base units
/// per kilobyte: that rate over [`V2_SWAP_SPEND_TX_SIZE`] bytes, rounded down. A rate of zero gives zero.
pub(crate) fn v2_funding_spend_min_fee_at(relay_rate_per_kb: u64) -> u64 {
    ActualTxFee::Dynamic(relay_rate_per_kb).fee_for_shape(V2_SWAP_SPEND_TX_SIZE, Zip317Bytes::default())
}

/// How a failed read of the node's minimum relay fee counts for the maker's funding check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayFeeReadFailure {
    /// The read could not be made: no connected server, a transport or connection error, a timeout.
    NotReady,
    /// The node or the server answered, with an error or with an answer that does not parse.
    BadAnswer,
}

/// The one classification of a failed relay-fee read. An error answer (a JSON-RPC error object), a result that does
/// not parse, an invalid request, and a native daemon's answer that the client could not take (an HTTP error status,
/// a body that is not UTF-8 or not a JSON-RPC response, which reach the coin as transport texts) are answers. Every
/// other transport error (no connected server, a refused or broken connection, a timeout, an Electrum server that
/// could not be reached) is a read that was not made.
pub(crate) fn relay_fee_read_failure(error: &common::jsonrpc_client::JsonRpcError) -> RelayFeeReadFailure {
    if crate::utxo::rpc_clients::is_daemon_answer_error(error) {
        RelayFeeReadFailure::BadAnswer
    } else {
        RelayFeeReadFailure::NotReady
    }
}

/// The one read of the node's minimum relay fee for the maker's funding check ([`v2_funding_spend_min_fee`]). A native
/// daemon is asked through its client: an answer refuses at once, a read that was not made can be made again. An
/// Electrum coin asks one server by name: the first connected server that is not in `skip`, else the first other
/// server of the pool that is not. A server's error or unreadable answer names that server, so that the next read asks
/// another; it refuses when the coin has no other server that has not given such an answer.
async fn read_relay_fee_for_funding_check(
    fields: &UtxoCoinFields,
    skip: &[String],
) -> Result<BigDecimal, FundingSpendMinFeeError> {
    match &fields.rpc_client {
        UtxoRpcClientEnum::Native(_) => get_min_relay_fee(fields)
            .await
            .map_err(|e| match relay_fee_read_failure(&e) {
                RelayFeeReadFailure::NotReady => FundingSpendMinFeeError::NotReady(e.to_string()),
                RelayFeeReadFailure::BadAnswer => FundingSpendMinFeeError::Refused(e.to_string()),
            }),
        UtxoRpcClientEnum::Electrum(client) => {
            let servers = client.server_addrs();
            let next = client
                .connected_server_addrs()
                .into_iter()
                .chain(servers.iter().cloned())
                .find(|server| !skip.contains(server));
            let Some(server) = next else {
                return Err(FundingSpendMinFeeError::Refused(
                    "no Electrum server of the coin gave a usable answer".to_owned(),
                ));
            };
            client
                .relay_fee_from(&server)
                .compat()
                .await
                .map_err(|e| match relay_fee_read_failure(&e) {
                    RelayFeeReadFailure::NotReady => FundingSpendMinFeeError::NotReady(e.to_string()),
                    RelayFeeReadFailure::BadAnswer => {
                        let another = servers.iter().any(|other| *other != server && !skip.contains(other));
                        if another {
                            FundingSpendMinFeeError::BadAnswer {
                                server: server.clone(),
                                reason: e.to_string(),
                            }
                        } else {
                            FundingSpendMinFeeError::Refused(e.to_string())
                        }
                    },
                })
        },
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => Err(FundingSpendMinFeeError::Refused(
            "a light-wallet backend has no relay fee for a version-two swap".to_owned(),
        )),
    }
}

/// One read of the maker's least fee of the spend of a version-two taker funding, in base units. For a coin whose fee
/// is per size it is the node's minimum relay fee over [`V2_SWAP_SPEND_TX_SIZE`] bytes, rounded down
/// ([`v2_funding_spend_min_fee_at`]), read by [`read_relay_fee_for_funding_check`]; for a coin that follows the ZIP
/// 317 rule it is the conventional fee of [`v2_funding_spend_bytes`], with no read.
///
/// # Errors
///
/// [`FundingSpendMinFeeError`]: the read was not made, a server gave an error or an unreadable answer and another one
/// can be asked, or no read can give the minimum.
pub async fn v2_funding_spend_min_fee<T: UtxoCommonOps>(
    coin: &T,
    skip: &[String],
) -> Result<u64, FundingSpendMinFeeError> {
    let fields = coin.as_ref();
    if matches!(fields.tx_fee, TxFee::Zip317 { .. }) {
        return Ok(v2_funding_spend_bytes().fee());
    }
    let relay_fee = read_relay_fee_for_funding_check(fields, skip).await?;
    let rate = sat_from_big_decimal(&relay_fee, fields.decimals)
        .map_err(|e| FundingSpendMinFeeError::Refused(e.to_string()))?;
    Ok(v2_funding_spend_min_fee_at(rate))
}

/// The value of the taker payment of a version-two swap, in base units: the trading amount and the dex fee's total
/// spend, converted once by truncation, as the funding formula of [`taker_funding_outputs`] converts its sum.
pub(crate) fn v2_taker_payment_value(
    decimals: u8,
    trading_amount: &BigDecimal,
    dex_fee: &DexFee,
) -> NumConversResult<u64> {
    let total = trading_amount + &dex_fee.total_spend_amount().to_decimal();
    sat_from_big_decimal(&total, decimals)
}

/// The premium a version-two taker funding holds, in base units: the value of its funding output less the taker
/// payment of [`v2_taker_payment_value`]. `None` when the funding has no funding output, the taker payment cannot be
/// converted, or the output holds less than the taker payment.
pub(crate) fn v2_taker_funding_premium(
    decimals: u8,
    funding_tx: &UtxoTx,
    trading_amount: &BigDecimal,
    dex_fee: &DexFee,
) -> Option<u64> {
    let funding_value = funding_tx.outputs.get(DEFAULT_SWAP_VOUT)?.value;
    let taker_payment = v2_taker_payment_value(decimals, trading_amount, dex_fee).ok()?;
    funding_value.checked_sub(taker_payment)
}

/// Constructs and broadcasts the taker DEX fee transaction.
///
/// For `DexFee::Standard`: a single P2PKH output to the fee-collection address.
/// For `DexFee::WithBurn`: two outputs — fee to the DEX address, burn via
/// OP_RETURN (KMD) or P2PKH to a burn address (other coins).
pub fn send_taker_fee<T>(coin: T, dex_fee: &DexFee, fee_pub_key: &[u8]) -> TransactionFut
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let fee_address = try_tx_fus!(address_from_raw_pubkey(
        fee_pub_key,
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    ));

    let outputs = try_tx_fus!(generate_taker_fee_tx_outputs(&coin, dex_fee, &fee_address));
    send_outputs_from_my_address(coin, outputs)
}

/// The taker DEX fee of [`send_taker_fee`], signed once and saved before it is broadcast (CRD ch.51 R27): the signed
/// transaction is handed to `save`, and broadcast only once the swap has saved it. A save that fails broadcasts
/// nothing. The standard UTXO coins, BCH and QTUM send their fee through it.
pub async fn send_taker_fee_saved_first<T>(
    coin: T,
    dex_fee: &DexFee,
    fee_pub_key: &[u8],
    save: SaveSignedFee,
) -> Result<TransactionEnum, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let fee_address = try_tx_s!(address_from_raw_pubkey(
        fee_pub_key,
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    ));
    let outputs = try_tx_s!(generate_taker_fee_tx_outputs(&coin, dex_fee, &fee_address));
    crate::utxo::send_outputs_from_my_address_saving(coin, outputs, Some(save))
        .await
        .map(TransactionEnum::from)
}

/// Broadcasts the taker fee a swap saved, again, and signs nothing (CRD ch.51 R27); see
/// [`crate::utxo::broadcast_saved_utxo_fee`].
pub async fn broadcast_saved_taker_fee<T>(coin: &T, tx_bytes: &[u8]) -> Result<TransactionEnum, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    crate::utxo::broadcast_saved_utxo_fee(coin, tx_bytes)
        .await
        .map(TransactionEnum::from)
}

/// The maker or the taker payment of a legacy swap (the two are built the same way), signed and saved before it is
/// broadcast: every signed version is handed to `save`, and broadcast only once the swap has saved it. In native mode
/// the address of the payment's script is imported before the send, as in [`send_maker_payment`]. The standard UTXO
/// coins, BCH and QTUM send their payments through it.
pub async fn send_payment_saved_first<T>(
    coin: T,
    payment: &SwapPaymentArgs,
    save: SaveSignedFee,
) -> Result<TransactionEnum, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let SwapPaymentOutputsResult {
        payment_address,
        outputs,
    } = try_tx_s!(generate_swap_payment_outputs(
        &coin,
        payment.time_lock,
        &payment.my_pub,
        &payment.other_pub,
        &payment.secret_hash,
        payment.amount.clone()
    ));
    if let UtxoRpcClientEnum::Native(client) = &coin.as_ref().rpc_client {
        let address = try_tx_s!(payment_address.display_address());
        client
            .import_address(&address, &address, false)
            .compat()
            .await
            .map_err(|e| TransactionErr::Plain(ERRL!("{}", e)))?;
    }
    crate::utxo::send_outputs_from_my_address_saved_first(coin, outputs, Some(SaveFirst::payment(save)))
        .await
        .map(TransactionEnum::from)
}

/// Broadcasts the payment a swap saved, again, and signs nothing; see [`crate::utxo::broadcast_saved_utxo_tx`].
pub async fn broadcast_saved_payment<T>(coin: &T, tx_bytes: &[u8]) -> Result<TransactionEnum, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    crate::utxo::broadcast_saved_utxo_tx(coin, tx_bytes, SavedTx::Payment)
        .await
        .map(TransactionEnum::from)
}

/// Whether the saved payment `tx_bytes` can no longer be mined, for a coin whose payment pays a payment script: the
/// standard UTXO coins, QTUM, BCH and the SLP tokens (with their platform coin). A transaction that pays the payment
/// script of this swap is a version of the payment, whatever else it holds.
pub async fn is_saved_payment_dead(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    tx_bytes: &[u8],
    payment: &SwapPaymentArgs,
) -> Result<bool, String> {
    let redeem_script = payment_script(
        payment.time_lock,
        &payment.secret_hash,
        &try_s!(Public::from_slice(&payment.my_pub)),
        &try_s!(Public::from_slice(&payment.other_pub)),
    );
    let payment_output = Builder::build_p2sh(&dhash160(&redeem_script).into()).to_bytes();
    crate::utxo::payment_dead::is_payment_dead(coin, policy, tx_bytes, payment.search_from_block, |spender| {
        Ok(spender
            .outputs
            .iter()
            .any(|output| output.script_pubkey == payment_output))
    })
    .await
}

/// Builds the transaction outputs for a taker fee payment.
///
/// Returns 0 outputs for `NoFee`, 1 for `Standard`, or 2 for `WithBurn`.
pub(crate) fn generate_taker_fee_tx_outputs(
    coin: &impl UtxoCommonOps,
    dex_fee: &DexFee,
    fee_address: &Address,
) -> Result<Vec<TransactionOutput>, String> {
    match dex_fee {
        DexFee::NoFee => Ok(vec![]),
        DexFee::Standard(amount) => {
            let sat = sat_from_big_decimal(&amount.to_decimal(), coin.as_ref().decimals).map_err(|e| e.to_string())?;
            Ok(vec![TransactionOutput {
                value: sat,
                script_pubkey: Builder::build_p2pkh(&fee_address.hash).to_bytes(),
            }])
        },
        DexFee::WithBurn {
            fee_amount,
            burn_amount,
            burn_destination,
        } => {
            let fee_sat =
                sat_from_big_decimal(&fee_amount.to_decimal(), coin.as_ref().decimals).map_err(|e| e.to_string())?;
            let burn_sat =
                sat_from_big_decimal(&burn_amount.to_decimal(), coin.as_ref().decimals).map_err(|e| e.to_string())?;

            // Output 0: fee portion → DEX address (P2PKH)
            let fee_output = TransactionOutput {
                value: fee_sat,
                script_pubkey: Builder::build_p2pkh(&fee_address.hash).to_bytes(),
            };

            // Output 1: burn portion → OP_RETURN (KMD) or burn address (others)
            let burn_output = match burn_destination {
                DexFeeBurnDestination::KmdOpReturn => TransactionOutput {
                    value: burn_sat,
                    script_pubkey: Builder::default().push_opcode(Opcode::OP_RETURN).into_bytes(),
                },
                DexFeeBurnDestination::PreBurnAccount { burn_pubkey } => {
                    let burn_address = address_from_raw_pubkey(
                        burn_pubkey,
                        coin.as_ref().conf.pub_addr_prefix,
                        coin.as_ref().conf.pub_t_addr_prefix,
                        coin.as_ref().conf.checksum_type,
                        coin.as_ref().conf.bech32_hrp.clone(),
                        coin.addr_format().clone(),
                    )
                    .map_err(|e| format!("Failed to derive burn address: {}", e))?;
                    TransactionOutput {
                        value: burn_sat,
                        script_pubkey: Builder::build_p2pkh(&burn_address.hash).to_bytes(),
                    }
                },
            };

            Ok(vec![fee_output, burn_output])
        },
    }
}

pub fn send_maker_payment<T>(
    coin: T,
    time_lock: u32,
    maker_pub: &[u8],
    taker_pub: &[u8],
    secret_hash: &[u8],
    amount: BigDecimal,
) -> TransactionFut
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let SwapPaymentOutputsResult {
        payment_address,
        outputs,
    } = try_tx_fus!(generate_swap_payment_outputs(
        &coin,
        time_lock,
        maker_pub,
        taker_pub,
        secret_hash,
        amount
    ));
    let send_fut = match &coin.as_ref().rpc_client {
        UtxoRpcClientEnum::Electrum(_) => Either::A(send_outputs_from_my_address(coin, outputs)),
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => Either::A(send_outputs_from_my_address(coin, outputs)),
        UtxoRpcClientEnum::Native(client) => {
            let addr_string = try_tx_fus!(payment_address.display_address());
            Either::B(
                client
                    .import_address(&addr_string, &addr_string, false)
                    .map_err(|e| TransactionErr::Plain(ERRL!("{}", e)))
                    .and_then(move |_| send_outputs_from_my_address(coin, outputs)),
            )
        },
    };
    Box::new(send_fut)
}

pub fn send_taker_payment<T>(
    coin: T,
    time_lock: u32,
    taker_pub: &[u8],
    maker_pub: &[u8],
    secret_hash: &[u8],
    amount: BigDecimal,
) -> TransactionFut
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let SwapPaymentOutputsResult {
        payment_address,
        outputs,
    } = try_tx_fus!(generate_swap_payment_outputs(
        &coin,
        time_lock,
        taker_pub,
        maker_pub,
        secret_hash,
        amount
    ));

    let send_fut = match &coin.as_ref().rpc_client {
        UtxoRpcClientEnum::Electrum(_) => Either::A(send_outputs_from_my_address(coin, outputs)),
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => Either::A(send_outputs_from_my_address(coin, outputs)),
        UtxoRpcClientEnum::Native(client) => {
            let addr_string = try_tx_fus!(payment_address.display_address());
            Either::B(
                client
                    .import_address(&addr_string, &addr_string, false)
                    .map_err(|e| TransactionErr::Plain(ERRL!("{}", e)))
                    .and_then(move |_| send_outputs_from_my_address(coin, outputs)),
            )
        },
    };
    Box::new(send_fut)
}

/// `try_tx_s!` for the build step of a send (CRD ch.38 R38.6.6o): the same text, as a failed build.
macro_rules! try_build {
    ($e: expr) => {
        match $e {
            Ok(ok) => ok,
            Err(err) => {
                return Err(BuildFailure::Failed(TransactionErr::Plain(format!(
                    "{}:{}] {:?}",
                    file!(),
                    line!(),
                    err
                ))))
            },
        }
    };
}

/// The legacy HTLC spend shared by the four sends below: the output pays the HTLC value minus the R38.6.6c fee to
/// `my_address`, and a broadcast the backend refuses for a fee below the node's minimum is repeated at a raised
/// rate (CRD ch.38 R38.6.6o). The kept rate and the retry rate replace the coin's rate in the R38.6.6c arithmetic of
/// this send only; the retry also needs an output that stays at or above the coin's dust amount. `check` is that of
/// the payment for the two refunds and none for the two claims. `lock_time` is the HTLC's lock time, which
/// [`UtxoCommonOps::p2sh_tx_locktime`] turns into the transaction's, or for a replaceable claim the exact lock time
/// (plan `legacy-claim-finality-and-fee-raise`, part 4).
#[allow(clippy::too_many_arguments)]
async fn send_legacy_htlc_spend<T: UtxoCommonOps>(
    coin: &T,
    prev_tx: UtxoTx,
    redeem_script: Script,
    script_data: Script,
    sequence: u32,
    lock_time: SpendLockTime,
    key_pair: &KeyPair,
    my_address: &Address,
    check: InputCheck<'_>,
) -> Result<UtxoTx, TransactionErr> {
    let spend_bytes = p2sh_spend_to_p2pkh_bytes(script_data.len(), &redeem_script);
    let (transaction, _) = send_with_min_fee_retry(
        coin.as_ref(),
        true,
        check,
        |rate| {
            let (prev_tx, redeem_script, script_data) = (prev_tx.clone(), redeem_script.clone(), script_data.clone());
            async move {
                let normal_fee = try_build!(coin.get_tx_fee().await);
                let fee_used = match rate {
                    SendRate::First { kept_rate } => raise_to_kept_rate(normal_fee, kept_rate),
                    SendRate::Retry(fee) => fee,
                };
                let fee = try_build!(
                    htlc_spend_fee_for_shape_at(coin, &fee_used, DEFAULT_SWAP_TX_SPEND_SIZE, spend_bytes).await
                );
                let htlc_value = prev_tx.outputs[0].value;
                let value = match rate {
                    SendRate::First { .. } => htlc_spend_output_value(htlc_value, fee)?,
                    SendRate::Retry(_) => match htlc_value.checked_sub(fee) {
                        Some(value) if fee < htlc_value && value >= coin.as_ref().dust_amount => value,
                        _ => return Err(BuildFailure::Dust),
                    },
                };
                let script_pubkey = output_script(my_address, ScriptType::P2PKH).to_bytes();
                let output = TransactionOutput { value, script_pubkey };

                let transaction = match lock_time {
                    SpendLockTime::FromHtlc(time_lock) => try_build!(
                        coin.p2sh_spending_tx(
                            prev_tx,
                            redeem_script.into(),
                            vec![output],
                            script_data,
                            sequence,
                            time_lock,
                            key_pair,
                        )
                        .await
                    ),
                    SpendLockTime::Exact(lock_time) => try_build!(p2sh_spending_tx_at_lock_time(
                        coin,
                        prev_tx,
                        redeem_script.into(),
                        vec![output],
                        script_data,
                        sequence,
                        lock_time,
                        key_pair,
                    )),
                };
                Ok(BuiltSend {
                    tx: transaction,
                    spent: Vec::new(),
                    normal_fee,
                })
            }
        },
        // CRD ch.51 R114: each built transaction and the outcome of its broadcast are handed to a recovery attempt
        // that is scoped around this send; with none scoped nothing else happens.
        |tx| async move {
            hand_over_built(|| TransactionEnum::from(tx.clone())).await;
            let client = &coin.as_ref().rpc_client;
            let result = client.send_transaction(&tx).compat().await;
            let refused = is_electrum_refusal(client, &result);
            let sent = result
                .map(|_| ())
                .map_err(|e| format!("{}:{}] {:?}", file!(), line!(), e));
            hand_over_outcome(|| outcome_of(&sent, refused));
            sent
        },
    )
    .await?;
    Ok(transaction)
}

pub fn send_maker_spends_taker_payment<T: UtxoCommonOps>(
    coin: T,
    taker_payment_tx: &[u8],
    time_lock: u32,
    taker_pub: &[u8],
    secret: &[u8],
    htlc_privkey: &[u8],
) -> TransactionFut {
    let key_pair = try_tx_fus!(key_pair_from_secret(htlc_privkey));
    // `derivation_method.iguana_or_err()` only ever succeeds for a
    // single-address (Iguana) account -- it fails outright with
    // IguanaPrivKeyUnavailable for an HD-wallet-activated one, since there
    // is no single "the" address to hand back for those (ch.51 R63: ask
    // for what's actually needed instead of assuming one shared shape).
    // What this spend/refund actually needs is the output address for
    // *this* key -- and `key_pair` above, from `htlc_privkey`, already is
    // the correct per-swap signing key for either derivation mode (R63's
    // selection already resolved that at negotiation time, in
    // get_htlc_key_pair). Deriving the address from it directly is both
    // more correct (guaranteed to match what's actually signing) and
    // works for both derivation modes, so there is no need to separately
    // consult `derivation_method` at all.
    let my_address = address_from_pubkey(
        key_pair.public(),
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    );

    let mut prev_tx: UtxoTx = try_tx_fus!(read_utxo_tx(taker_payment_tx).map_err(|e| ERRL!("{:?}", e)));
    prev_tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
    let script_data = Builder::default()
        .push_data(secret)
        .push_opcode(Opcode::OP_0)
        .into_script();
    let redeem_script = payment_script(
        time_lock,
        &*dhash160(secret),
        &try_tx_fus!(Public::from_slice(taker_pub)),
        key_pair.public(),
    );
    // Plan `legacy-claim-finality-and-fee-raise`, part 4, with the maintainer's decision of 2026-12-31: on a coin whose
    // claims are replaceable (every coin but KMD and the BCH protocol type) the claim signals BIP 125 replaceability
    // and carries the lock time 0.
    let (sequence, lock_time) = legacy_claim_sequence_and_lock_time(&coin.as_ref().conf, time_lock);
    let fut = async move {
        let transaction = send_legacy_htlc_spend(
            &coin,
            prev_tx,
            redeem_script,
            script_data,
            sequence,
            lock_time,
            &key_pair,
            &my_address,
            InputCheck::NotNeeded,
        )
        .await?;
        Ok(transaction.into())
    };
    Box::new(fut.boxed().compat())
}

pub fn send_taker_spends_maker_payment<T: UtxoCommonOps>(
    coin: T,
    maker_payment_tx: &[u8],
    time_lock: u32,
    maker_pub: &[u8],
    secret: &[u8],
    htlc_privkey: &[u8],
) -> TransactionFut {
    let key_pair = try_tx_fus!(key_pair_from_secret(htlc_privkey));
    // `derivation_method.iguana_or_err()` only ever succeeds for a
    // single-address (Iguana) account -- it fails outright with
    // IguanaPrivKeyUnavailable for an HD-wallet-activated one, since there
    // is no single "the" address to hand back for those (ch.51 R63: ask
    // for what's actually needed instead of assuming one shared shape).
    // What this spend/refund actually needs is the output address for
    // *this* key -- and `key_pair` above, from `htlc_privkey`, already is
    // the correct per-swap signing key for either derivation mode (R63's
    // selection already resolved that at negotiation time, in
    // get_htlc_key_pair). Deriving the address from it directly is both
    // more correct (guaranteed to match what's actually signing) and
    // works for both derivation modes, so there is no need to separately
    // consult `derivation_method` at all.
    let my_address = address_from_pubkey(
        key_pair.public(),
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    );

    let mut prev_tx: UtxoTx = try_tx_fus!(read_utxo_tx(maker_payment_tx).map_err(|e| ERRL!("{:?}", e)));
    prev_tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
    let script_data = Builder::default()
        .push_data(secret)
        .push_opcode(Opcode::OP_0)
        .into_script();
    let redeem_script = payment_script(
        time_lock,
        &*dhash160(secret),
        &try_tx_fus!(Public::from_slice(maker_pub)),
        key_pair.public(),
    );
    // Plan `legacy-claim-finality-and-fee-raise`, part 4, with the maintainer's decision of 2026-12-31: on a coin whose
    // claims are replaceable (every coin but KMD and the BCH protocol type) the claim signals BIP 125 replaceability
    // and carries the lock time 0.
    let (sequence, lock_time) = legacy_claim_sequence_and_lock_time(&coin.as_ref().conf, time_lock);
    let fut = async move {
        let transaction = send_legacy_htlc_spend(
            &coin,
            prev_tx,
            redeem_script,
            script_data,
            sequence,
            lock_time,
            &key_pair,
            &my_address,
            InputCheck::NotNeeded,
        )
        .await?;
        Ok(transaction.into())
    };
    Box::new(fut.boxed().compat())
}

pub fn send_taker_refunds_payment<T: UtxoCommonOps>(
    coin: T,
    taker_payment_tx: &[u8],
    time_lock: u32,
    maker_pub: &[u8],
    secret_hash: &[u8],
    htlc_privkey: &[u8],
) -> TransactionFut {
    let key_pair = try_tx_fus!(key_pair_from_secret(htlc_privkey));
    // `derivation_method.iguana_or_err()` only ever succeeds for a
    // single-address (Iguana) account -- it fails outright with
    // IguanaPrivKeyUnavailable for an HD-wallet-activated one, since there
    // is no single "the" address to hand back for those (ch.51 R63: ask
    // for what's actually needed instead of assuming one shared shape).
    // What this spend/refund actually needs is the output address for
    // *this* key -- and `key_pair` above, from `htlc_privkey`, already is
    // the correct per-swap signing key for either derivation mode (R63's
    // selection already resolved that at negotiation time, in
    // get_htlc_key_pair). Deriving the address from it directly is both
    // more correct (guaranteed to match what's actually signing) and
    // works for both derivation modes, so there is no need to separately
    // consult `derivation_method` at all.
    let my_address = address_from_pubkey(
        key_pair.public(),
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    );

    let mut prev_tx: UtxoTx =
        try_tx_fus!(read_utxo_tx(taker_payment_tx).map_err(|e| TransactionErr::Plain(format!("{:?}", e))));
    prev_tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
    let script_data = Builder::default().push_opcode(Opcode::OP_1).into_script();
    let redeem_script = payment_script(
        time_lock,
        secret_hash,
        key_pair.public(),
        &try_tx_fus!(Public::from_slice(maker_pub)),
    );
    let fut = async move {
        let check = InputCheck::htlc_payment(coin.as_ref(), &redeem_script);
        let transaction = send_legacy_htlc_spend(
            &coin,
            prev_tx,
            redeem_script,
            script_data,
            SEQUENCE_FINAL - 1,
            SpendLockTime::FromHtlc(time_lock),
            &key_pair,
            &my_address,
            check,
        )
        .await?;
        Ok(transaction.into())
    };
    Box::new(fut.boxed().compat())
}

pub fn send_maker_refunds_payment<T: UtxoCommonOps>(
    coin: T,
    maker_payment_tx: &[u8],
    time_lock: u32,
    taker_pub: &[u8],
    secret_hash: &[u8],
    htlc_privkey: &[u8],
) -> TransactionFut {
    let key_pair = try_tx_fus!(key_pair_from_secret(htlc_privkey));
    // `derivation_method.iguana_or_err()` only ever succeeds for a
    // single-address (Iguana) account -- it fails outright with
    // IguanaPrivKeyUnavailable for an HD-wallet-activated one, since there
    // is no single "the" address to hand back for those (ch.51 R63: ask
    // for what's actually needed instead of assuming one shared shape).
    // What this spend/refund actually needs is the output address for
    // *this* key -- and `key_pair` above, from `htlc_privkey`, already is
    // the correct per-swap signing key for either derivation mode (R63's
    // selection already resolved that at negotiation time, in
    // get_htlc_key_pair). Deriving the address from it directly is both
    // more correct (guaranteed to match what's actually signing) and
    // works for both derivation modes, so there is no need to separately
    // consult `derivation_method` at all.
    let my_address = address_from_pubkey(
        key_pair.public(),
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    );

    let mut prev_tx: UtxoTx = try_tx_fus!(read_utxo_tx(maker_payment_tx).map_err(|e| ERRL!("{:?}", e)));
    prev_tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
    let script_data = Builder::default().push_opcode(Opcode::OP_1).into_script();
    let redeem_script = payment_script(
        time_lock,
        secret_hash,
        key_pair.public(),
        &try_tx_fus!(Public::from_slice(taker_pub)),
    );
    let fut = async move {
        let check = InputCheck::htlc_payment(coin.as_ref(), &redeem_script);
        let transaction = send_legacy_htlc_spend(
            &coin,
            prev_tx,
            redeem_script,
            script_data,
            SEQUENCE_FINAL - 1,
            SpendLockTime::FromHtlc(time_lock),
            &key_pair,
            &my_address,
            check,
        )
        .await?;
        Ok(transaction.into())
    };
    Box::new(fut.boxed().compat())
}

/// Extracts pubkey from script sig
fn pubkey_from_script_sig(script: &Script) -> Result<H264, String> {
    match script.get_instruction(0) {
        Some(Ok(instruction)) => match instruction.opcode {
            Opcode::OP_PUSHBYTES_70 | Opcode::OP_PUSHBYTES_71 | Opcode::OP_PUSHBYTES_72 => match instruction.data {
                Some(bytes) => try_s!(Signature::from_der(&bytes[..bytes.len() - 1])),
                None => return ERR!("No data at instruction 0 of script {:?}", script),
            },
            _ => return ERR!("Unexpected opcode {:?}", instruction.opcode),
        },
        Some(Err(e)) => return ERR!("Error {} on getting instruction 0 of script {:?}", e, script),
        None => return ERR!("None instruction 0 of script {:?}", script),
    };

    let pubkey = match script.get_instruction(1) {
        Some(Ok(instruction)) => match instruction.opcode {
            Opcode::OP_PUSHBYTES_33 => match instruction.data {
                Some(bytes) => try_s!(PublicKey::from_slice(bytes)),
                None => return ERR!("No data at instruction 1 of script {:?}", script),
            },
            _ => return ERR!("Unexpected opcode {:?}", instruction.opcode),
        },
        Some(Err(e)) => return ERR!("Error {} on getting instruction 1 of script {:?}", e, script),
        None => return ERR!("None instruction 1 of script {:?}", script),
    };

    if script.get_instruction(2).is_some() {
        return ERR!("Unexpected instruction at position 2 of script {:?}", script);
    }
    Ok(pubkey.serialize().into())
}

/// Extracts pubkey from witness script
fn pubkey_from_witness_script(witness_script: &[Bytes]) -> Result<H264, String> {
    if witness_script.len() != 2 {
        return ERR!("Invalid witness length {}", witness_script.len());
    }

    let signature = witness_script[0].clone().take();
    if signature.is_empty() {
        return ERR!("Empty signature data in witness script");
    }
    try_s!(Signature::from_der(&signature[..signature.len() - 1]));

    let pubkey = try_s!(PublicKey::from_slice(&witness_script[1]));

    Ok(pubkey.serialize().into())
}

pub async fn is_tx_confirmed_before_block<T>(coin: &T, tx: &RpcTransaction, block_number: u64) -> Result<bool, String>
where
    T: UtxoCommonOps,
{
    match tx.height {
        Some(confirmed_at) => Ok(confirmed_at <= block_number),
        // fallback to a number of confirmations
        None => {
            if tx.confirmations > 0 {
                let current_block = try_s!(coin.as_ref().rpc_client.get_block_count().compat().await);
                let confirmed_at = current_block + 1 - tx.confirmations as u64;
                Ok(confirmed_at <= block_number)
            } else {
                Ok(false)
            }
        },
    }
}

pub fn check_all_inputs_signed_by_pub(tx: &UtxoTx, expected_pub: &[u8]) -> Result<bool, String> {
    for input in &tx.inputs {
        let pubkey = if input.has_witness() {
            try_s!(pubkey_from_witness_script(&input.script_witness))
        } else {
            let script: Script = input.script_sig.clone().into();
            try_s!(pubkey_from_script_sig(&script))
        };
        if *pubkey != expected_pub {
            return Ok(false);
        }
    }

    Ok(true)
}

/// Validates a taker DEX fee transaction against expected parameters.
///
/// For `DexFee::Standard`: checks output 0 pays the fee address the expected amount.
/// For `DexFee::WithBurn`: additionally validates the burn output (OP_RETURN or P2PKH).
pub fn validate_fee<T: UtxoCommonOps>(
    coin: T,
    tx: UtxoTx,
    output_index: usize,
    sender_pubkey: &[u8],
    dex_fee: &DexFee,
    min_block_number: u64,
    fee_addr: &[u8],
) -> Box<dyn Future<Item = (), Error = String> + Send> {
    let dex_fee = dex_fee.clone();
    let address = try_fus!(address_from_raw_pubkey(
        fee_addr,
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    ));

    if !try_fus!(check_all_inputs_signed_by_pub(&tx, sender_pubkey)) {
        return Box::new(futures01::future::err(ERRL!("The dex fee was sent from wrong address")));
    }
    let fut = async move {
        let tx_from_rpc = try_s!(
            coin.as_ref()
                .rpc_client
                .get_verbose_transaction(&tx.hash().reversed().into())
                .compat()
                .await
        );

        if try_s!(is_tx_confirmed_before_block(&coin, &tx_from_rpc, min_block_number).await) {
            return ERR!(
                "Fee tx {:?} confirmed before min_block {}",
                tx_from_rpc,
                min_block_number,
            );
        }
        if tx_from_rpc.hex.0 != serialize(&tx).take()
            && tx_from_rpc.hex.0 != serialize_with_flags(&tx, SERIALIZE_TRANSACTION_WITNESS).take()
        {
            return ERR!(
                "Provided dex fee tx {:?} doesn't match tx data from rpc {:?}",
                tx,
                tx_from_rpc
            );
        }

        // Validate fee output(s) based on DexFee variant
        match &dex_fee {
            DexFee::NoFee => {},
            DexFee::Standard(amount) => {
                let expected_sat = try_s!(sat_from_big_decimal(&amount.to_decimal(), coin.as_ref().decimals));
                try_s!(validate_dex_output(&tx, output_index, &address, expected_sat));
            },
            DexFee::WithBurn {
                fee_amount,
                burn_amount,
                burn_destination,
            } => {
                // Validate fee output (output_index)
                let fee_sat = try_s!(sat_from_big_decimal(&fee_amount.to_decimal(), coin.as_ref().decimals));
                try_s!(validate_dex_output(&tx, output_index, &address, fee_sat));

                // Validate burn output (output_index + 1)
                let burn_sat = try_s!(sat_from_big_decimal(&burn_amount.to_decimal(), coin.as_ref().decimals));
                let expected_burn_script = match burn_destination {
                    DexFeeBurnDestination::KmdOpReturn => {
                        Builder::default().push_opcode(Opcode::OP_RETURN).into_bytes()
                    },
                    DexFeeBurnDestination::PreBurnAccount { burn_pubkey } => {
                        let burn_address = try_s!(address_from_raw_pubkey(
                            burn_pubkey,
                            coin.as_ref().conf.pub_addr_prefix,
                            coin.as_ref().conf.pub_t_addr_prefix,
                            coin.as_ref().conf.checksum_type,
                            coin.as_ref().conf.bech32_hrp.clone(),
                            coin.addr_format().clone(),
                        ));
                        Builder::build_p2pkh(&burn_address.hash).to_bytes()
                    },
                };
                try_s!(validate_burn_output(
                    &tx,
                    output_index + 1,
                    &expected_burn_script,
                    burn_sat
                ));
            },
        }
        Ok(())
    };
    Box::new(fut.boxed().compat())
}

/// Validates that a specific output pays the expected address the expected amount.
fn validate_dex_output(tx: &UtxoTx, index: usize, expected_addr: &Address, expected_sat: u64) -> Result<(), String> {
    match tx.outputs.get(index) {
        Some(out) => {
            let expected_script = Builder::build_p2pkh(&expected_addr.hash).to_bytes();
            if out.script_pubkey != expected_script {
                return ERR!(
                    "Dex fee tx output {} script_pubkey mismatch: got {:?}, expected {:?}",
                    index,
                    out.script_pubkey,
                    expected_script
                );
            }
            if out.value < expected_sat {
                return ERR!(
                    "Dex fee tx output {} value {} is less than expected {}",
                    index,
                    out.value,
                    expected_sat
                );
            }
            Ok(())
        },
        None => ERR!("Dex fee tx does not have output index {}", index),
    }
}

/// Validates that a specific output matches the expected burn script and amount.
fn validate_burn_output(tx: &UtxoTx, index: usize, expected_script: &[u8], expected_sat: u64) -> Result<(), String> {
    match tx.outputs.get(index) {
        Some(out) => {
            if out.script_pubkey.as_ref() != expected_script {
                return ERR!(
                    "Burn output {} script mismatch: got {:?}, expected {:?}",
                    index,
                    out.script_pubkey,
                    expected_script
                );
            }
            if out.value < expected_sat {
                return ERR!(
                    "Burn output {} value {} is less than expected {}",
                    index,
                    out.value,
                    expected_sat
                );
            }
            Ok(())
        },
        None => ERR!("Dex fee tx does not have burn output at index {}", index),
    }
}

pub fn validate_maker_payment<T: UtxoCommonOps>(
    coin: &T,
    input: ValidatePaymentInput,
    policy: &SwapEvidencePolicy,
) -> Box<dyn Future<Item = (), Error = String> + Send> {
    let my_public = try_fus!(Public::from_slice(&input.taker_pub));
    let mut tx: UtxoTx = try_fus!(read_utxo_tx(input.payment_tx.as_slice()).map_err(|e| ERRL!("{:?}", e)));
    tx.tx_hash_algo = coin.as_ref().tx_hash_algo;

    validate_payment(
        coin.clone(),
        tx,
        DEFAULT_SWAP_VOUT,
        &try_fus!(Public::from_slice(&input.maker_pub)),
        &my_public,
        &input.secret_hash,
        input.amount,
        input.time_lock,
        input.try_spv_proof_until,
        input.confirmations,
        policy.clone(),
    )
}

pub fn validate_taker_payment<T: UtxoCommonOps>(
    coin: &T,
    input: ValidatePaymentInput,
    policy: &SwapEvidencePolicy,
) -> Box<dyn Future<Item = (), Error = String> + Send> {
    let my_public = try_fus!(Public::from_slice(&input.maker_pub));
    let mut tx: UtxoTx = try_fus!(read_utxo_tx(input.payment_tx.as_slice()).map_err(|e| ERRL!("{:?}", e)));
    tx.tx_hash_algo = coin.as_ref().tx_hash_algo;

    validate_payment(
        coin.clone(),
        tx,
        DEFAULT_SWAP_VOUT,
        &try_fus!(Public::from_slice(&input.taker_pub)),
        &my_public,
        &input.secret_hash,
        input.amount,
        input.time_lock,
        input.try_spv_proof_until,
        input.confirmations,
        policy.clone(),
    )
}

pub fn check_if_my_payment_sent<T: UtxoCommonOps>(
    coin: T,
    time_lock: u32,
    my_pub: &[u8],
    other_pub: &[u8],
    secret_hash: &[u8],
    policy: &SwapEvidencePolicy,
) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
    let policy = policy.clone();
    let my_public = try_fus!(Public::from_slice(my_pub));
    let script = payment_script(
        time_lock,
        secret_hash,
        &my_public,
        &try_fus!(Public::from_slice(other_pub)),
    );
    let hash = dhash160(&script);
    let p2sh = Builder::build_p2sh(&hash.into());
    let script_hash = electrum_script_hash(&p2sh);
    let fut = async move {
        // CRD ch.51 R100: the already-sent read is agreed on two servers, on the id of the payment found or on none.
        if let Some(servers) = evidence_nodes(coin.as_ref(), &policy) {
            return match agreed_payment_sent(&policy, &servers, &hex::encode(script_hash)).await? {
                Some((_, tx_bytes)) => {
                    let mut tx: UtxoTx = try_s!(read_utxo_tx(tx_bytes.0.as_slice()).map_err(|e| ERRL!("{:?}", e)));
                    tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
                    Ok(Some(tx.into()))
                },
                None => Ok(None),
            };
        }
        match &coin.as_ref().rpc_client {
            UtxoRpcClientEnum::Electrum(client) => {
                let history = try_s!(client.scripthash_get_history(&hex::encode(script_hash)).compat().await);
                match history.first() {
                    Some(item) => {
                        let tx_bytes = try_s!(client.get_transaction_bytes(&item.tx_hash).compat().await);
                        let mut tx: UtxoTx = try_s!(read_utxo_tx(tx_bytes.0.as_slice()).map_err(|e| ERRL!("{:?}", e)));
                        tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
                        Ok(Some(tx.into()))
                    },
                    None => Ok(None),
                }
            },
            // Already-sent detection over lightwalletd rests on the address-index workaround that is
            // not yet proved on a funded HTLC (CRD ch.39 R39.11.4d): fail loudly, because an empty
            // answer here would read as "not sent" and double-fund the payment.
            #[cfg(not(target_arch = "wasm32"))]
            UtxoRpcClientEnum::LightWalletD(_) => ERR!(
                "check_if_my_payment_sent is not implemented over lightwalletd: the address-index workaround it \
                 needs (R39.11.4d) has not been proved on a funded HTLC"
            ),
            UtxoRpcClientEnum::Native(client) => {
                let target_addr = Address {
                    t_addr_prefix: coin.as_ref().conf.p2sh_t_addr_prefix,
                    prefix: coin.as_ref().conf.p2sh_addr_prefix,
                    hash: hash.into(),
                    checksum_type: coin.as_ref().conf.checksum_type,
                    hrp: coin.as_ref().conf.bech32_hrp.clone(),
                    addr_format: coin.addr_format().clone(),
                };
                let target_addr = target_addr.to_string();
                let is_imported = try_s!(client.is_address_imported(&target_addr).await);
                if !is_imported {
                    return Ok(None);
                }
                let received_by_addr = try_s!(client.list_received_by_address(0, true, true).compat().await);
                for item in received_by_addr {
                    if item.address == target_addr && !item.txids.is_empty() {
                        let tx_bytes = try_s!(client.get_transaction_bytes(&item.txids[0]).compat().await);
                        let mut tx: UtxoTx = try_s!(read_utxo_tx(tx_bytes.0.as_slice()).map_err(|e| ERRL!("{:?}", e)));
                        tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
                        return Ok(Some(tx.into()));
                    }
                }
                Ok(None)
            },
        }
    };
    Box::new(fut.boxed().compat())
}

pub async fn search_for_swap_tx_spend_my(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    time_lock: u32,
    my_pub: &[u8],
    other_pub: &[u8],
    secret_hash: &[u8],
    tx: &[u8],
    output_index: usize,
    search_from_block: u64,
) -> Result<Option<FoundSwapTxSpend>, String> {
    search_for_swap_output_spend(
        coin,
        policy,
        time_lock,
        &try_s!(Public::from_slice(my_pub)),
        &try_s!(Public::from_slice(other_pub)),
        secret_hash,
        tx,
        output_index,
        search_from_block,
        true,
    )
    .await
}

/// The WARN line of a failed look for a spend on the servers: an undetermined error is named by its kind only, any
/// other error keeps its text.
fn spend_look_failed_text(ticker: &str, err: &str) -> String {
    match crate::swap_evidence::undetermined_reason_kind(err) {
        Some(kind) => format!("{ticker}: the look for a spend on the servers is undetermined: {kind}"),
        None => format!("{ticker}: the look for a spend on the servers: {err}"),
    }
}

/// CRD ch.51 R31a, status note of 2026-11-21: [`search_for_swap_tx_spend_my`] on every usable server of an
/// Electrum client at the same time, with the classification of [`search_for_swap_output_spend_of`]. `None` for a
/// coin without an Electrum client, for a payment that does not pay the HTLC, and when no server finds a spend or
/// a refund.
pub async fn search_for_swap_tx_spend_my_on_every_server(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    time_lock: u32,
    my_pub: &[u8],
    other_pub: &[u8],
    secret_hash: &[u8],
    tx: &[u8],
    output_index: usize,
) -> Option<FoundSwapTxSpend> {
    let UtxoRpcClientEnum::Electrum(client) = &coin.rpc_client else {
        return None;
    };
    let search = || -> Result<_, String> {
        let first_pub = Public::from_slice(my_pub).map_err(|e| ERRL!("{:?}", e))?;
        let second_pub = Public::from_slice(other_pub).map_err(|e| ERRL!("{:?}", e))?;
        let mut tx: UtxoTx = read_utxo_tx(tx).map_err(|e| ERRL!("{:?}", e))?;
        tx.tx_hash_algo = coin.tx_hash_algo;
        let payment = PaymentOutputs {
            tx_hash: tx.hash(),
            spent_script_pubkey: tx
                .outputs
                .get(output_index)
                .ok_or_else(|| ERRL!("the payment has no output {}", output_index))?
                .script_pubkey
                .clone(),
        };
        ensure_payment_pays_htlc(time_lock, &first_pub, &second_pub, secret_hash, &payment, output_index)?;
        Ok(payment)
    };
    let payment = match search() {
        Ok(payment) => payment,
        Err(e) => {
            warn!("{}: no search for a spend on every server: {}", coin.conf.ticker, e);
            return None;
        },
    };
    // CRD ch.51 R100: under an adopted policy the look is the agreed pair search of the single search, and then every
    // usable server is asked for a proof only (a claim whose secret hashes to the swap's secret hash), so a claim
    // on a third server is not missed. An undetermined look without a proof is no finding.
    if let Some(servers) = evidence_nodes(coin, policy) {
        let spend = match agreed_spend_with_proof_sweep(
            coin.tx_hash_algo,
            policy,
            &servers,
            &payment,
            output_index,
            secret_hash,
        )
        .await
        {
            Ok(spend) => spend?,
            Err(e) => {
                warn!("{}", spend_look_failed_text(&coin.conf.ticker, &e));
                debug!("{}: the look for a spend on the servers: {}", coin.conf.ticker, e);
                return None;
            },
        };
        return found_swap_spend(spend, coin.tx_hash_algo, Some(secret_hash))
            .map_err(|e| debug!("{}: spend not read: {}", coin.conf.ticker, e))
            .ok();
    }
    let tx_hash_algo = coin.tx_hash_algo;
    let ticker = coin.conf.ticker.clone();
    client
        .find_output_spend_on_every_server(
            payment.tx_hash,
            &payment.spent_script_pubkey,
            output_index,
            move |spent_output_info| {
                // Every spend is a claim or a refund (CRD ch.51, status note of 2026-12-30 at the end of §51.6E).
                // Only a spend whose input index lies outside its transaction's inputs counts as "not found at this
                // server".
                found_swap_spend(spent_output_info, tx_hash_algo, Some(secret_hash))
                    .map_err(|e| debug!("{}: spend at one server not read: {}", ticker, e))
                    .ok()
            },
        )
        .await
}

pub async fn search_for_swap_tx_spend_other(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    time_lock: u32,
    my_pub: &[u8],
    other_pub: &[u8],
    secret_hash: &[u8],
    tx: &[u8],
    output_index: usize,
    search_from_block: u64,
) -> Result<Option<FoundSwapTxSpend>, String> {
    search_for_swap_output_spend(
        coin,
        policy,
        time_lock,
        &try_s!(Public::from_slice(other_pub)),
        &try_s!(Public::from_slice(my_pub)),
        secret_hash,
        tx,
        output_index,
        search_from_block,
        false,
    )
    .await
}

/// Extract a secret from the `spend_tx`.
/// Note spender could generate the spend with several inputs where the only one input is the p2sh script.
pub fn extract_secret(secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
    let spend_tx: UtxoTx = try_s!(read_utxo_tx(spend_tx).map_err(|e| ERRL!("{:?}", e)));
    extract_secret_from_script_sigs(
        secret_hash,
        spend_tx.inputs.into_iter().map(|input| input.script_sig.into()),
    )
}

/// The secret-extraction rule of [`extract_secret`], over the input scripts alone, so a coin that reads
/// its transactions with a different parser (ZHTLC, CRD ch.39 R39.11.16a) applies the identical rule.
///
/// CRD ch.51, status note of 2026-12-30 at the end of §51.6E: the secret is the first push, in any input, at any
/// position and in any push form, that is 32 bytes long and whose hash160 is the value the HTLC compares against
/// (ch.51 R72A, see [`htlc_hash160_comparator`]).
///
/// # Errors
///
/// A `secret_hash` of another width than 20 or 32 bytes, and input scripts without such a push.
pub(crate) fn extract_secret_from_script_sigs(
    secret_hash: &[u8],
    script_sigs: impl IntoIterator<Item = Script>,
) -> Result<Vec<u8>, String> {
    let expected_secret_hash =
        htlc_hash160_comparator(secret_hash).map_err(|e| ERRL!("Couldn't extract secret: {}", e))?;
    script_sigs
        .into_iter()
        .find_map(|script| {
            readable_pushes(&script)
                .into_iter()
                .find(|push| is_secret_of(push, &expected_secret_hash))
        })
        .ok_or_else(|| ERRL!("Couldn't extract secret"))
}

/// Whether `bytes` are the serialization of `tx`, with or without witness data.
fn payment_bytes_match(tx: &UtxoTx, bytes: &[u8]) -> bool {
    serialize(tx).take() == bytes || serialize_with_flags(tx, SERIALIZE_TRANSACTION_WITNESS).take() == bytes
}

#[allow(clippy::too_many_arguments)]
pub fn validate_payment<T: UtxoCommonOps>(
    coin: T,
    tx: UtxoTx,
    output_index: usize,
    first_pub0: &Public,
    second_pub0: &Public,
    priv_bn_hash: &[u8],
    amount: BigDecimal,
    time_lock: u32,
    try_spv_proof_until: u64,
    confirmations: u64,
    policy: SwapEvidencePolicy,
) -> Box<dyn Future<Item = (), Error = String> + Send> {
    let amount = try_fus!(sat_from_big_decimal(&amount, coin.as_ref().decimals));

    let expected_redeem = payment_script(time_lock, priv_bn_hash, first_pub0, second_pub0);
    let fut = async move {
        let mut attempts = 0;
        loop {
            let fetched = match evidence_nodes(coin.as_ref(), &policy) {
                // CRD ch.51 R100: the payment is fetched from two servers, which must agree on whether its bytes
                // are the provided ones.
                Some(servers) => {
                    let provided = tx.clone();
                    agreed_payment_bytes(&policy, &servers, &tx.hash().reversed().into(), move |bytes| {
                        payment_bytes_match(&provided, bytes)
                    })
                    .await
                },
                None => coin
                    .as_ref()
                    .rpc_client
                    .get_transaction_bytes(&tx.hash().reversed().into())
                    .compat()
                    .await
                    .map_err(|e| format!("{:?}", e)),
            };
            let tx_from_rpc = match fetched {
                Ok(t) => t,
                Err(e) => {
                    if attempts > 2 {
                        // An undetermined read is surfaced as it is, for the engine to wait on.
                        if crate::swap_evidence::is_undetermined(&e) {
                            return Err(e);
                        }
                        return ERR!(
                            "Got error {} after 3 attempts of getting tx {:?} from RPC",
                            e,
                            tx.tx_hash()
                        );
                    };
                    attempts += 1;
                    log!("Error " [e] " getting the tx " [tx.tx_hash()] " from rpc");
                    Timer::sleep(10.).await;
                    continue;
                },
            };
            if !payment_bytes_match(&tx, &tx_from_rpc.0) {
                return ERR!(
                    "Provided payment tx {:?} doesn't match tx data from rpc {:?}",
                    tx,
                    tx_from_rpc
                );
            }

            let expected_output = TransactionOutput {
                value: amount,
                script_pubkey: Builder::build_p2sh(&dhash160(&expected_redeem).into()).into(),
            };

            let actual_output = tx.outputs.get(output_index);
            if actual_output != Some(&expected_output) {
                // Distinguish amount mismatch from script mismatch so failed swaps
                // and `validate_*_payment` callers get an actionable diagnostic
                // instead of a raw struct dump.
                let kind = match actual_output {
                    Some(actual)
                        if actual.value != expected_output.value
                            && actual.script_pubkey == expected_output.script_pubkey =>
                    {
                        "amount mismatch"
                    },
                    Some(actual) if actual.script_pubkey != expected_output.script_pubkey => "script mismatch",
                    Some(_) => "output mismatch",
                    None => "missing output",
                };
                return ERR!(
                    "Provided payment tx output {}: actual {:?}, expected {:?}",
                    kind,
                    actual_output,
                    expected_output
                );
            }

            if !coin.as_ref().conf.enable_spv_proof {
                return Ok(());
            }

            return match confirmations {
                0 => Ok(()),
                _ => validate_spv_proof(coin, tx, try_spv_proof_until)
                    .await
                    .map_err(|e| format!("{:?}", e)),
            };
        }
    };
    Box::new(fut.boxed().compat())
}

#[allow(clippy::too_many_arguments)]
async fn search_for_swap_output_spend(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    time_lock: u32,
    first_pub: &Public,
    second_pub: &Public,
    secret_hash: &[u8],
    tx: &[u8],
    output_index: usize,
    search_from_block: u64,
    own_payment: bool,
) -> Result<Option<FoundSwapTxSpend>, String> {
    let mut tx: UtxoTx = try_s!(read_utxo_tx(tx).map_err(|e| ERRL!("{:?}", e)));
    tx.tx_hash_algo = coin.tx_hash_algo;
    let tx_hash = tx.hash();
    let spent_script_pubkey = tx
        .outputs
        .get(output_index)
        .ok_or_else(|| ERRL!("the payment has no output {}", output_index))?
        .script_pubkey
        .clone();
    search_for_swap_output_spend_of(
        coin,
        policy,
        time_lock,
        first_pub,
        second_pub,
        secret_hash,
        PaymentOutputs {
            tx_hash,
            spent_script_pubkey,
        },
        output_index,
        search_from_block,
        own_payment,
    )
    .await
}

/// What the spend search needs to know about the payment transaction, independent of which parser
/// read it.
pub(crate) struct PaymentOutputs {
    /// Internal-order transaction hash, as `find_output_spend` takes it.
    pub(crate) tx_hash: H256,
    /// The script of the output the search looks at: the HTLC output (0 for a plain UTXO payment, 1 for an SLP one).
    pub(crate) spent_script_pubkey: Bytes,
}

/// How an HTLC output was spent, read from the spend's input script.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SwapSpendKind {
    Spent,
    Refunded,
}

/// The value an instruction of an input script pushes, read by value whatever its form: `OP_0`, a direct push and
/// `OP_PUSHDATA1/2/4` push their data, `OP_1NEGATE` pushes `0x81` and `OP_1`..`OP_16` push the number. `None` for
/// an instruction that pushes no value.
fn pushed_value(instruction: &Instruction<'_>) -> Option<Vec<u8>> {
    match instruction.opcode {
        op if op <= Opcode::OP_PUSHDATA4 => instruction.data.map(<[u8]>::to_vec),
        Opcode::OP_1NEGATE => Some(vec![0x81]),
        op if (Opcode::OP_1..=Opcode::OP_16).contains(&op) => Some(vec![op as u8 - Opcode::OP_1 as u8 + 1]),
        _ => None,
    }
}

/// The pushes of an input script, when the whole script reads as a sequence of pushes; `None` for a script with an
/// instruction that pushes no value or that cannot be decoded.
pub(crate) fn script_pushes(script: &Script) -> Option<Vec<Vec<u8>>> {
    script
        .iter()
        .map(|instruction| instruction.ok().as_ref().and_then(pushed_value))
        .collect()
}

/// The pushes of an input script that can be read: every push up to the first instruction that cannot be decoded,
/// past any instruction that pushes no value.
fn readable_pushes(script: &Script) -> Vec<Vec<u8>> {
    script
        .iter()
        .map_while(Result::ok)
        .filter_map(|instruction| pushed_value(&instruction))
        .collect()
}

/// The script engine's reading of a stack item as a condition: false when it is empty or every byte is zero, the
/// last byte also allowed to be the sign byte `0x80`; true otherwise.
pub(crate) fn reads_true(item: &[u8]) -> bool {
    let last = item.len().saturating_sub(1);
    item.iter()
        .enumerate()
        .any(|(index, byte)| *byte != 0 && !(index == last && *byte == 0x80))
}

/// Whether `push` is the secret of a swap whose HTLC compares against `expected` (see [`htlc_hash160_comparator`]):
/// 32 bytes, as the claim branch requires, whose hash160 is `expected`.
pub(crate) fn is_secret_of(push: &[u8], expected: &H160) -> bool { push.len() == 32 && dhash160(push) == *expected }

/// The hash a redeem script commits to: the 20-byte push between `OP_HASH160` and `OP_EQUALVERIFY`, as
/// [`payment_script`] builds it. `None` for a script that cannot be read or holds no such sequence.
pub(crate) fn redeem_script_committed_hash(redeem_script: &[u8]) -> Option<H160> {
    let script = Script::from(redeem_script.to_vec());
    let instructions = script.iter().collect::<Result<Vec<_>, _>>().ok()?;
    instructions.windows(3).find_map(|window| match window {
        [hash160, push, equal_verify]
            if hash160.opcode == Opcode::OP_HASH160
                && push.opcode == Opcode::OP_PUSHBYTES_20
                && equal_verify.opcode == Opcode::OP_EQUALVERIFY =>
        {
            push.data.map(H160::from)
        },
        _ => None,
    })
}

/// Classifies a spend of the swap output by the input script that spends it (CRD ch.51, status note of 2026-12-30
/// at the end of §51.6E), with one answer for every input script. The script read as pushes ends with the redeem
/// script, and the push just below it is the item the redeem script's first `OP_IF` reads: false (see
/// [`reads_true`]) is the claim branch, true the refund branch, in any push form. Only a script that does not read
/// as at least two pushes is classified by its content: a claim when one of its readable pushes is the secret of
/// `secret_hash` (see [`is_secret_of`]), otherwise a refund. Without `secret_hash`, the hash that the last readable
/// push commits to as a redeem script is taken (see [`redeem_script_committed_hash`]). Shared so that every family,
/// whichever parser reads its transactions, makes the same decision.
pub(crate) fn classify_swap_spend(script: &Script, secret_hash: Option<&[u8]>) -> SwapSpendKind {
    if let Some(pushes) = script_pushes(script) {
        if let [.., branch_item, _redeem_script] = pushes.as_slice() {
            return if reads_true(branch_item) {
                SwapSpendKind::Refunded
            } else {
                SwapSpendKind::Spent
            };
        }
    }
    let pushes = readable_pushes(script);
    let expected = match secret_hash {
        Some(secret_hash) => htlc_hash160_comparator(secret_hash).ok(),
        None => pushes
            .last()
            .and_then(|redeem_script| redeem_script_committed_hash(redeem_script)),
    };
    match expected {
        Some(expected) if pushes.iter().any(|push| is_secret_of(push, &expected)) => SwapSpendKind::Spent,
        _ => SwapSpendKind::Refunded,
    }
}

/// The check that the payment output the search looks at (`output_index`, whose script is
/// `payment.spent_script_pubkey`) pays the HTLC script this swap negotiated. A mismatch is a hard stop, not
/// something to retry: see the message.
pub(crate) fn ensure_payment_pays_htlc(
    time_lock: u32,
    first_pub: &Public,
    second_pub: &Public,
    secret_hash: &[u8],
    payment: &PaymentOutputs,
    output_index: usize,
) -> Result<(), String> {
    let script = payment_script(time_lock, secret_hash, first_pub, second_pub);
    let expected_script_pubkey = Builder::build_p2sh(&dhash160(&script).into()).to_bytes();
    if payment.spent_script_pubkey != expected_script_pubkey {
        // Reached from `recover_funds`: the pubkeys/secret_hash/locktime this
        // recovery attempt reconstructed from the swap's own saved record
        // don't reproduce the HTLC script that's actually on chain in this
        // payment, so it's not safe to search for or act on its spend --
        // could mean the on-chain tx isn't really this swap's payment, or
        // the saved record's negotiated data is itself inconsistent with it
        // (seen in practice on swaps predating later fixes to how that data
        // gets derived/persisted). Either way this is a hard stop, not
        // something to retry -- report the two script hashes and this
        // transaction's own hash rather than a full Debug-formatted dump of
        // the deserialized transaction, which said nothing a caller could
        // act on.
        return ERR!(
            "Payment tx {:?} output {} does not pay the HTLC script this swap negotiated \
             (found script_pubkey {:?}, expected {:?} from the swap's saved pubkeys/secret_hash/locktime) \
             -- this payment cannot be recovered automatically",
            // `payment.tx_hash` is in internal byte order; the transaction id is shown reversed.
            payment.tx_hash.reversed(),
            output_index,
            payment.spent_script_pubkey,
            expected_script_pubkey
        );
    }
    Ok(())
}

/// Classifies a found spend of a swap payment output as a claim or a refund by the script of the input that
/// spends that output (`input_index`), with [`classify_swap_spend`] (CRD ch.51, status note of 2026-12-30 at the
/// end of §51.6E): every input script is a claim or a refund. The only error is an index outside the inputs, which
/// the server that named the spend answered.
pub(crate) fn found_swap_spend(
    spent_output_info: SpentOutputInfo,
    tx_hash_algo: TxHashAlgo,
    secret_hash: Option<&[u8]>,
) -> Result<FoundSwapTxSpend, String> {
    let input_index = spent_output_info.input_index;
    let mut tx = spent_output_info.spending_tx;
    tx.tx_hash_algo = tx_hash_algo;
    let input = tx.inputs.get(input_index).ok_or_else(|| {
        ERRL!(
            "The spending tx {:?} has no input {} (it has {} inputs)",
            tx.hash(),
            input_index,
            tx.inputs.len()
        )
    })?;
    let script: Script = input.script_sig.clone().into();
    Ok(match classify_swap_spend(&script, secret_hash) {
        SwapSpendKind::Spent => FoundSwapTxSpend::Spent(tx.into()),
        SwapSpendKind::Refunded => FoundSwapTxSpend::Refunded(tx.into()),
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn search_for_swap_output_spend_of(
    coin: &UtxoCoinFields,
    policy: &SwapEvidencePolicy,
    time_lock: u32,
    first_pub: &Public,
    second_pub: &Public,
    secret_hash: &[u8],
    payment: PaymentOutputs,
    output_index: usize,
    search_from_block: u64,
    own_payment: bool,
) -> Result<Option<FoundSwapTxSpend>, String> {
    try_s!(ensure_payment_pays_htlc(
        time_lock,
        first_pub,
        second_pub,
        secret_hash,
        &payment,
        output_index
    ));

    // CRD ch.51 R100: the spend is agreed on two servers (None, claimed by a txid, refunded by a txid); a claim whose
    // secret hashes to the secret hash proves itself.
    let spend = match evidence_nodes(coin, policy) {
        Some(servers) => {
            agreed_spend(
                coin.tx_hash_algo,
                policy,
                &servers,
                &payment,
                output_index,
                Some(secret_hash),
                own_payment,
            )
            .await?
        },
        None => try_s!(
            coin.rpc_client
                .find_output_spend(
                    payment.tx_hash,
                    &payment.spent_script_pubkey,
                    output_index,
                    BlockHashOrHeight::Height(search_from_block as i64)
                )
                .compat()
                .await
        ),
    };
    match spend {
        Some(spent_output_info) => found_swap_spend(spent_output_info, coin.tx_hash_algo, Some(secret_hash)).map(Some),
        None => Ok(None),
    }
}

pub(crate) struct SwapPaymentOutputsResult {
    pub(crate) payment_address: Address,
    pub(crate) outputs: Vec<TransactionOutput>,
}

pub(crate) fn generate_swap_payment_outputs<T>(
    coin: T,
    time_lock: u32,
    my_pub: &[u8],
    other_pub: &[u8],
    secret_hash: &[u8],
    amount: BigDecimal,
) -> Result<SwapPaymentOutputsResult, String>
where
    T: AsRef<UtxoCoinFields>,
{
    let my_public = try_s!(Public::from_slice(my_pub));
    let redeem_script = payment_script(
        time_lock,
        secret_hash,
        &my_public,
        &try_s!(Public::from_slice(other_pub)),
    );
    let redeem_script_hash = dhash160(&redeem_script);
    let amount = try_s!(sat_from_big_decimal(&amount, coin.as_ref().decimals));
    let htlc_out = TransactionOutput {
        value: amount,
        script_pubkey: Builder::build_p2sh(&redeem_script_hash.into()).into(),
    };
    // record secret hash to blockchain too making it impossible to lose
    // lock time may be easily brute forced so it is not mandatory to record it
    let mut op_return_builder = Builder::default().push_opcode(Opcode::OP_RETURN);

    // add the full redeem script to the OP_RETURN for ARRR to simplify the validation for the daemon
    op_return_builder = if coin.as_ref().conf.ticker == "ARRR" {
        op_return_builder.push_data(&redeem_script)
    } else {
        op_return_builder.push_bytes(secret_hash)
    };

    let op_return_script = op_return_builder.into_bytes();

    let op_return_out = TransactionOutput {
        value: 0,
        script_pubkey: op_return_script,
    };

    let payment_address = Address {
        checksum_type: coin.as_ref().conf.checksum_type,
        hash: redeem_script_hash.into(),
        prefix: coin.as_ref().conf.p2sh_addr_prefix,
        t_addr_prefix: coin.as_ref().conf.p2sh_t_addr_prefix,
        hrp: coin.as_ref().conf.bech32_hrp.clone(),
        addr_format: UtxoAddressFormat::Standard,
    };
    let result = SwapPaymentOutputsResult {
        payment_address,
        outputs: vec![htlc_out, op_return_out],
    };
    Ok(result)
}

/// Derives the 20-byte value UTXO's `OP_HASH160`-based HTLC satisfaction
/// opcode must be compared against, from the swap's single shared
/// `secret_hash` (ch.51 R72A): UTXO's native hash-lock can only ever verify
/// a fixed-width `RIPEMD160(SHA-256(secret))` digest -- that is what
/// `OP_HASH160 <secret>` computes on-chain when the real secret is pushed,
/// unconditionally, regardless of which algorithm ch.51 R71/R72 selected at
/// the swap level.
///
/// - 20 bytes (R71's default): already that exact digest -- used unchanged.
/// - 32 bytes (R72's alternate, forced whenever a native-32-byte-hash-lock
///   coin -- Sia, Tendermint/IBC-HTLC, Lightning, TRX or TRC20 -- is on
///   either side): this
///   value *is* `SHA-256(secret)`, the inner half of the same
///   `RIPEMD160(SHA-256(secret))` composite (R72A), so applying `RIPEMD160`
///   alone -- the remaining, outer half -- reproduces exactly what
///   `OP_HASH160(secret)` computes on-chain. Applying the *whole* `dhash160`
///   composite here instead (i.e. re-hashing with SHA-256 first) would
///   derive `RIPEMD160(SHA-256(SHA-256(secret)))`, which nothing on-chain
///   ever produces -- a payment built or checked against a wrong-by-that-
///   difference constant is unspendable by anyone, including the legitimate
///   secret holder, invisible until an actual spend is attempted (this is
///   the third gap ch.51 §51.9.1's Code-quality finding describes, and what
///   a live testnet swap pairing SC against a UTXO coin was observed to
///   fail on).
///
/// Errors on any other width: R65's wire contract admits only these two.
///
/// The version-two script builders of `swap_proto_v2_scripts` derive their
/// embedded value with this same rule (CRD ch.15, the status note after R6).
pub(crate) fn htlc_hash160_comparator(secret_hash: &[u8]) -> Result<H160, String> {
    match secret_hash.len() {
        20 => Ok(H160::from(secret_hash)),
        32 => Ok(ripemd160(secret_hash)),
        other => ERR!("secret_hash must be 20 or 32 bytes (ch.51 R65/R71/R72), got {}", other),
    }
}

pub fn payment_script(time_lock: u32, secret_hash: &[u8], pub_0: &Public, pub_1: &Public) -> Script {
    // A malformed width here would otherwise silently build a script nobody
    // can ever satisfy (see htlc_hash160_comparator's doc comment) -- fail
    // loudly and immediately instead. Every caller already validates
    // secret_hash's width against R65 before reaching this point in the
    // ordinary case, so this is a last-resort guard, not the primary check.
    let secret_hash_hash160 = match htlc_hash160_comparator(secret_hash) {
        Ok(h) => h,
        Err(e) => {
            error!(
                "payment_script: {} -- building an unsatisfiable placeholder script rather than panicking",
                e
            );
            H160::default()
        },
    };
    let builder = Builder::default();
    builder
        .push_opcode(Opcode::OP_IF)
        .push_bytes(&time_lock.to_le_bytes())
        .push_opcode(Opcode::OP_CHECKLOCKTIMEVERIFY)
        .push_opcode(Opcode::OP_DROP)
        .push_bytes(pub_0)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ELSE)
        .push_opcode(Opcode::OP_SIZE)
        .push_bytes(&[32])
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_opcode(Opcode::OP_HASH160)
        .push_bytes(&*secret_hash_hash160)
        .push_opcode(Opcode::OP_EQUALVERIFY)
        .push_bytes(pub_1)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ENDIF)
        .into_script()
}

pub fn dex_fee_script(uuid: [u8; 16], time_lock: u32, watcher_pub: &Public, sender_pub: &Public) -> Script {
    let builder = Builder::default();
    builder
        .push_bytes(&uuid)
        .push_opcode(Opcode::OP_DROP)
        .push_opcode(Opcode::OP_IF)
        .push_bytes(&time_lock.to_le_bytes())
        .push_opcode(Opcode::OP_CHECKLOCKTIMEVERIFY)
        .push_opcode(Opcode::OP_DROP)
        .push_bytes(sender_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ELSE)
        .push_bytes(watcher_pub)
        .push_opcode(Opcode::OP_CHECKSIG)
        .push_opcode(Opcode::OP_ENDIF)
        .into_script()
}

/// Upper bound, in seconds, on the wait returned by [`can_refund_htlc`]: a caller sleeps at most this
/// long before it re-checks, never longer than the real remaining wait.
pub(crate) const MAX_REFUND_WAIT_SECS: u64 = 3600;

/// Caps the remaining wait at [`MAX_REFUND_WAIT_SECS`].
pub(crate) fn capped_refund_wait(remaining_secs: u64) -> CanRefundHtlc {
    CanRefundHtlc::HaveToWait(remaining_secs.min(MAX_REFUND_WAIT_SECS))
}

/// The marker a node's text carries when it rejects a transaction as not yet final.
const NON_FINAL_MARKER: &str = "non-final";

/// The characters of context kept before and after the marker when a rejection is quoted in a log line.
const NON_FINAL_QUOTE_BEFORE: usize = 120;
const NON_FINAL_QUOTE_AFTER: usize = 80;

/// CRD ch.39 R39.5.13, applied to the UTXO family of ch.51 R88 item 3: the node's own text when
/// `rejection`, the plain text of a refund broadcast failure, says the node rejected the transaction as
/// non-final (the reject reason of a bitcoind-family node, zcashd included, whether the node answers
/// directly or an Electrum or lightwalletd server relays it; matched case-insensitively); `None` for any
/// other failure. The refund stages retry such a rejection through the refund gate until the leg's refund
/// deadline. A rejection text can also carry the built transaction, so only the neighborhood of the
/// marker is returned.
pub fn non_final_rejection(rejection: &str) -> Option<String> {
    let chars: Vec<char> = rejection.chars().collect();
    let lower: Vec<char> = rejection.to_lowercase().chars().collect();
    // Lower-casing can change the length of a text; position the marker in the lower-cased text only
    // when the two are the same length, otherwise quote from the start.
    let marker: Vec<char> = NON_FINAL_MARKER.chars().collect();
    let at = lower.windows(marker.len()).position(|w| w == marker.as_slice())?;
    let at = if lower.len() == chars.len() { at } else { 0 };
    let from = at.saturating_sub(NON_FINAL_QUOTE_BEFORE);
    let to = (at + marker.len() + NON_FINAL_QUOTE_AFTER).min(chars.len());
    Some(chars[from..to].iter().collect())
}

/// The reason a node gives when it refuses a transaction signed for the rules before its change of the signature hash
/// at a height.
const OLD_STYLE_SIG_FORK_ID: &str = "old-style-sig-fork-id";
/// The reason a node gives when it refuses a transaction signed for the rules after its change of the signature hash at
/// a height.
const NEW_STYLE_SIG_FORK_ID: &str = "new-style-sig-fork-id";
/// The reasons of [`SignatureRefusal::SignatureType`].
const SIGNATURE_TYPE_REASONS: [&str; 2] = [OLD_STYLE_SIG_FORK_ID, NEW_STYLE_SIG_FORK_ID];

/// The start of a node's refusal for a script check that every block applies, up to the opening parenthesis that the
/// script error follows.
const MANDATORY_SCRIPT_FLAG_PREFIX: &str = "mandatory-script-verify-flag-failed (";
/// The start of a node's refusal for a script check of its own relay policy, up to the opening parenthesis that the
/// script error follows.
const NON_MANDATORY_SCRIPT_FLAG_PREFIX: &str = "non-mandatory-script-verify-flag (";
/// The prefixes of [`SignatureRefusal::Signature`].
const SCRIPT_FLAG_PREFIXES: [&str; 2] = [MANDATORY_SCRIPT_FLAG_PREFIX, NON_MANDATORY_SCRIPT_FLAG_PREFIX];

/// The script error of a signature check whose result left the script false.
const SCRIPT_EVAL_FALSE: &str = "Script evaluated without error but finished with a false/empty top stack element";
/// The script error of a failed `OP_CHECKSIGVERIFY`.
const SCRIPT_CHECKSIGVERIFY: &str = "Script failed an OP_CHECKSIGVERIFY operation";
/// The script error of a failed `OP_CHECKMULTISIGVERIFY`.
const SCRIPT_CHECKMULTISIGVERIFY: &str = "Script failed an OP_CHECKMULTISIGVERIFY operation";
/// The script error of a failed signature check whose signature is not empty.
const SCRIPT_SIG_NULLFAIL: &str = "Signature must be zero for failed CHECK(MULTI)SIG operation";
/// The script error of a signature whose hash type the node does not accept.
const SCRIPT_SIG_HASHTYPE: &str = "Signature hash type missing or not understood";
/// The script error of a node that requires a fork identifier in the signature hash, for a signature without one.
const SCRIPT_MUST_USE_FORKID: &str = "Signature must use SIGHASH_FORKID";
/// The script error of a node that does not accept a fork identifier in the signature hash, for a signature with one.
const SCRIPT_ILLEGAL_FORKID: &str = "Illegal use of SIGHASH_FORKID";
/// The script errors of a failed signature check, one of which follows a prefix of [`SCRIPT_FLAG_PREFIXES`] at once.
const SIGNATURE_SCRIPT_ERRORS: [&str; 7] = [
    SCRIPT_EVAL_FALSE,
    SCRIPT_CHECKSIGVERIFY,
    SCRIPT_CHECKMULTISIGVERIFY,
    SCRIPT_SIG_NULLFAIL,
    SCRIPT_SIG_HASHTYPE,
    SCRIPT_MUST_USE_FORKID,
    SCRIPT_ILLEGAL_FORKID,
];

/// The group of a node's refusal of a transaction for its signatures (CRD ch.51 §51.6M, status note of 2026-12-29,
/// item 1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignatureRefusal {
    /// The node refused the signature type: the transaction is signed for the other side of the node's change of the
    /// signature hash at a height.
    SignatureType,
    /// The node refused a signature: a script check of a signature failed.
    Signature,
}

impl SignatureRefusal {
    /// The phrase of the group for a transaction that `ticker` sent (item 2). It holds no other part of the refusal.
    pub fn phrase(self, ticker: &str) -> String {
        match self {
            SignatureRefusal::SignatureType => format!(
                "the node refused the signature type of the transaction; check fork_id and signature_version of \
                 {ticker} in the coins file"
            ),
            SignatureRefusal::Signature => format!(
                "the node refused a signature of the transaction; if {ticker} needs another signature type, check \
                 fork_id and signature_version of {ticker} in the coins file"
            ),
        }
    }
}

/// The group of item 1 that `rejection`, the text of a node's or a server's refusal of a broadcast, matches, case
/// ignored; `None` for any other refusal. A server that relays a node's refusal keeps the node's text inside its own,
/// so the reason is looked for anywhere in the text. A script error counts only right after one of the prefixes.
pub fn signature_refusal(rejection: &str) -> Option<SignatureRefusal> {
    // ASCII lowercasing keeps every byte offset.
    let lowered = rejection.to_ascii_lowercase();
    if SIGNATURE_TYPE_REASONS.iter().any(|reason| lowered.contains(reason)) {
        return Some(SignatureRefusal::SignatureType);
    }
    let script_error_follows = |prefix: &str| {
        lowered.match_indices(prefix).any(|(at, _)| {
            let rest = &lowered[at + prefix.len()..];
            SIGNATURE_SCRIPT_ERRORS
                .iter()
                .any(|error| rest.starts_with(&error.to_ascii_lowercase()))
        })
    };
    SCRIPT_FLAG_PREFIXES
        .iter()
        .any(|prefix| script_error_follows(prefix))
        .then_some(SignatureRefusal::Signature)
}

/// Decides refund eligibility from the wall clock `now` (seconds), the HTLC `locktime`, and a lazily
/// obtained `(p2sh_locktime, mtp)` pair consulted only once the wall-clock lock-time has passed.
fn refund_eligibility(now: u64, locktime: u64, p2sh_locktime_and_mtp: Option<(u32, u32)>) -> CanRefundHtlc {
    if now < locktime {
        return capped_refund_wait(locktime - now + 1);
    }
    match p2sh_locktime_and_mtp {
        Some((p2sh_locktime, mtp)) if p2sh_locktime >= mtp => capped_refund_wait((p2sh_locktime - mtp + 1) as u64),
        _ => CanRefundHtlc::CanRefundNow,
    }
}

/// The lock time of the transaction that spends an HTLC with the lock time `htlc_locktime`, from the median time
/// past `mtp` (see [`p2sh_tx_locktime`]).
fn p2sh_locktime_at(ticker: &str, mtp: u32, htlc_locktime: u32) -> u32 {
    let lock_time = if ticker == "KMD" {
        (now_ms() / 1000) as u32 - 3600 + 2 * 777
    } else {
        mtp - 1
    };
    lock_time.max(htlc_locktime)
}

pub async fn can_refund_htlc<T>(
    coin: &T,
    locktime: u64,
    policy: &SwapEvidencePolicy,
) -> Result<CanRefundHtlc, MmError<UtxoRpcError>>
where
    T: UtxoCommonOps,
{
    let now = now_ms() / 1000;
    if now < locktime {
        return Ok(refund_eligibility(now, locktime, None));
    }

    // CRD ch.51 R100: the median time past is read from two servers, each at its own tip, and the servers agree on
    // whether it is past the lock time. Tips more than the gap apart are undetermined.
    if let Some(servers) = evidence_nodes(coin.as_ref(), policy) {
        let ticker = coin.as_ref().conf.ticker.clone();
        let htlc_locktime = locktime as u32;
        let mtp = agreed_mtp(coin.as_ref(), policy, &servers, |mtp| {
            p2sh_locktime_at(&ticker, mtp, htlc_locktime) < mtp
        })
        .await
        .map_err(|e| MmError::new(UtxoRpcError::Internal(e)))?;
        let p2sh_locktime = p2sh_locktime_at(&ticker, mtp, htlc_locktime);
        return Ok(refund_eligibility(now, locktime, Some((p2sh_locktime, mtp))));
    }

    let mtp = coin.get_current_mtp().await?;
    let p2sh_locktime = coin.p2sh_tx_locktime(locktime as u32).await?;
    Ok(refund_eligibility(now, locktime, Some((p2sh_locktime, mtp))))
}

pub async fn p2sh_tx_locktime<T>(coin: &T, ticker: &str, htlc_locktime: u32) -> Result<u32, MmError<UtxoRpcError>>
where
    T: UtxoCommonOps,
{
    let lock_time = if ticker == "KMD" {
        (now_ms() / 1000) as u32 - 3600 + 2 * 777
    } else {
        coin.get_current_mtp().await? - 1
    };
    Ok(lock_time.max(htlc_locktime))
}

/// Returns `Some(keypair)` when this coin's negotiated V1 HTLC key is a key of
/// an HD key policy, `None` otherwise (ch.51 R63).
///
/// `PrivKeyPolicy::KeyPair` answers `None` here: a coin with a single key
/// announces it through [`own_signing_key_pair`], which the swap start takes
/// only when that key is not the node's persistent key (CRD ch.05 R41 item 2).
/// `PrivKeyPolicy::HDWallet` answers its activated key: its
/// `activated_key` is a distinct, path-derived key that both the wallet's
/// address display and its normal UTXO-selection/signing path already use
/// for this coin -- returning `None` here used to negotiate the *node's* key
/// while `send_taker_fee`/`send_maker_payment` went on signing with
/// `activated_key`, so the counterparty's `check_all_inputs_signed_by_pub`
/// validation (comparing against the negotiated key) failed every time an
/// HD-activated coin was used, with "The dex fee was sent from wrong
/// address" surfacing on the maker side. Mirrors `get_htlc_pubkey_v2` below,
/// which already reads the enabled HD address for the V2 path.
pub fn get_htlc_key_pair<T>(coin: &T) -> Option<KeyPair>
where
    T: AsRef<UtxoCoinFields>,
{
    match &coin.as_ref().priv_key_policy {
        PrivKeyPolicy::KeyPair(_) => None,
        PrivKeyPolicy::HDWallet { activated_key, .. } => Some(*activated_key),
        PrivKeyPolicy::Trezor => Some(KeyPair::random_compressed()),
    }
}

/// The key pair a UTXO-family coin with a single key signs its swap transactions with (CRD ch.05 R41 item 2):
/// its own key, whatever login the node has. The swap announces and saves it only when it is not the node's
/// persistent key (`lp_swap::start_htlc_key_pair`), so under an iguana login, where the coin's key is the
/// persistent key, nothing changes. A coin with an HD key policy answers through [`get_htlc_key_pair`], and a
/// coin activated with the Trezor policy keeps its present behavior.
pub fn own_signing_key_pair<T>(coin: &T) -> Option<KeyPair>
where
    T: AsRef<UtxoCoinFields>,
{
    match &coin.as_ref().priv_key_policy {
        PrivKeyPolicy::KeyPair(key_pair) => Some(*key_pair),
        PrivKeyPolicy::HDWallet { .. } | PrivKeyPolicy::Trezor => None,
    }
}

/// [`crate::MmCoin::no_local_swap_key`] for a UTXO-family coin: `true` under the Trezor policy, whose key stays on
/// the device; `false` under a single key and under an HD key policy.
pub fn no_local_swap_key<T>(coin: &T) -> bool
where
    T: AsRef<UtxoCoinFields>,
{
    coin.as_ref().priv_key_policy.key_pair().is_none()
}

/// CRD ch.05 R36 and R44 for a UTXO-family coin: whether the key a legacy swap announces differs from the key
/// of the address the coin funds its swap payments from.
///
/// The swap key is the coin's own key (R41: [`get_htlc_key_pair`] for an HD key policy, else
/// [`own_signing_key_pair`]) and the paying key is the key of the address `active_utxo_sender_address` funds
/// from (R42): for an HD key policy the address at `path_to_address`, so the two agree by construction. They
/// can differ only when the funding address is not the coin's own, which this answers as a disagreement. A
/// coin with a single address funds from the address of its own key, and a coin activated with the Trezor
/// policy is out of the rule's scope. A funding address that cannot be established is a disagreement too: the
/// guard fails closed.
pub fn swap_key_disagreement<T>(coin: &T) -> Option<SwapKeyDisagreement>
where
    T: AsRef<UtxoCoinFields>,
{
    let fields = coin.as_ref();
    let swap_key = *fields.priv_key_policy.key_pair()?.public();
    // A single address funds from the address of the coin's own key.
    let DerivationMethod::HDWallet(hd_wallet) = &fields.derivation_method else {
        return None;
    };
    let activated_path = match &fields.priv_key_policy {
        PrivKeyPolicy::HDWallet { path_to_address, .. } => {
            Some(path_to_address.full_path_text(&hd_wallet.derivation_path))
        },
        _ => None,
    };
    let disagreement = |paying_path: String| match activated_path.clone() {
        Some(activated_path) => SwapKeyDisagreement::HdAddress {
            activated_path,
            paying_path,
        },
        None => SwapKeyDisagreement::SingleKey,
    };
    // Fail closed: a guard that cannot establish the funding address must not answer "agree", or a swap that
    // would pay from another key than it announces would start. An error is answered as a disagreement.
    let paying = match crate::utxo::utxo_standard_swap_v2::try_enabled_hd_address_info(
        fields,
        hd_wallet,
        "UTXO swap key agreement check",
    ) {
        Ok(paying) => paying,
        Err(_) => return Some(disagreement("an address that could not be established".to_owned())),
    };
    if *paying.pubkey == *swap_key {
        return None;
    }
    Some(disagreement(paying.derivation_path.to_string()))
}

// ─── V2 swap helpers (chapter 15 §15.4) ─────────────────────────────────────
//
// These mirror the V1 `send_*`/`refund_*`/`validate_*`/`spend_*` helpers
// above but use the V2 maker-payment script (`swap_proto_v2_scripts`) and the
// V2 trait argument structs from `lp_coins_types`.

use crate::utxo::swap_proto_v2_scripts::{maker_payment_script, taker_funding_script, taker_payment_script};
use crate::utxo::utxo_standard_swap_v2::UtxoTxPreimage;
use crate::{FindPaymentSpendError, FundingTxSpend, GenPreimageResult, GenTakerFundingSpendArgs,
            GenTakerPaymentSpendArgs, RefundFundingSecretArgs, RefundMakerPaymentSecretArgs,
            RefundMakerPaymentTimelockArgs, RefundTakerPaymentArgs, SearchForFundingSpendErr, SendMakerPaymentArgs,
            SendTakerFundingArgs, SpendMakerPaymentArgs, SwapTxTypeWithSecretHash, TxGenError, TxPreimageWithSig,
            ValidateMakerPaymentArgs, ValidateSwapV2TxError, ValidateSwapV2TxResult, ValidateTakerFundingArgs,
            ValidateTakerFundingSpendPreimageError, ValidateTakerFundingSpendPreimageResult,
            ValidateTakerPaymentSpendPreimageError, ValidateTakerPaymentSpendPreimageResult};
use crypto::derive_secp256k1_secret;

/// Derives the maker/taker per-swap HTLC public key for V2 swaps.
///
/// For single-key activation this is the activated public key. For HD and
/// hardware activation this is the enabled external address public key cached
/// in the HD account metadata. The `_swap_unique_data` argument is accepted to
/// match the future per-swap derivation surface, but is not consulted yet.
pub fn get_htlc_pubkey_v2<T>(coin: &T, _swap_unique_data: &[u8]) -> Result<Public, String>
where
    T: AsRef<UtxoCoinFields>,
{
    let fields = coin.as_ref();
    match (&fields.derivation_method, &fields.priv_key_policy) {
        (_, PrivKeyPolicy::KeyPair(kp)) => Ok(*kp.public()),
        (DerivationMethod::HDWallet(hd_wallet), PrivKeyPolicy::HDWallet { .. })
        | (DerivationMethod::HDWallet(hd_wallet), PrivKeyPolicy::Trezor) => {
            crate::utxo::utxo_standard_swap_v2::try_enabled_hd_address_info(
                fields,
                hd_wallet,
                "UTXO Standard Swap V2 HTLC public-key derivation",
            )
            .map(|info| info.pubkey)
        },
        (DerivationMethod::Iguana(_), PrivKeyPolicy::HDWallet { .. }) => {
            Err("UTXO Standard Swap V2 HD HTLC public-key derivation requires an HD derivation method".to_owned())
        },
        (DerivationMethod::Iguana(_), PrivKeyPolicy::Trezor) => Err(
            crate::utxo::utxo_standard_swap_v2::trezor_v2_missing_derivation_metadata_error(
                "UTXO Standard Swap V2 HTLC public-key derivation",
            ),
        ),
    }
}

/// Derives the maker/taker per-swap HTLC software keypair for V2 local spends.
///
/// Hardware-backed swaps intentionally do not expose or synthesize host private
/// keys. Until the Trezor signer supports arbitrary P2SH HTLC script inputs,
/// the first local HTLC signing step fails with a structured unsupported mode.
pub fn get_htlc_key_pair_v2<T>(coin: &T, _swap_unique_data: &[u8]) -> Result<KeyPair, String>
where
    T: AsRef<UtxoCoinFields>,
{
    let fields = coin.as_ref();
    match (&fields.derivation_method, &fields.priv_key_policy) {
        (_, PrivKeyPolicy::KeyPair(kp)) => Ok(*kp),
        (
            DerivationMethod::HDWallet(hd_wallet),
            PrivKeyPolicy::HDWallet {
                bip39_secp_priv_key, ..
            },
        ) => {
            let active = crate::utxo::utxo_standard_swap_v2::try_enabled_hd_address_info(
                fields,
                hd_wallet,
                "UTXO Standard Swap V2 HTLC software key derivation",
            )?;
            let secret = derive_secp256k1_secret(bip39_secp_priv_key.clone(), &active.derivation_path)
                .map_err(|e| e.to_string())?;
            key_pair_from_secret(secret.as_slice()).map_err(|e| e.to_string())
        },
        (DerivationMethod::Iguana(_), PrivKeyPolicy::HDWallet { .. }) => {
            Err("UTXO Standard Swap V2 HD HTLC key derivation requires an HD derivation method".to_owned())
        },
        (_, PrivKeyPolicy::Trezor) => {
            Err(crate::utxo::utxo_standard_swap_v2::trezor_v2_unsupported_script_signing_error())
        },
    }
}

/// §15.4.1 — Build and broadcast the maker-payment V2 transaction.
pub async fn send_maker_payment_v2<T>(
    coin: T,
    args: SendMakerPaymentArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let outputs = maker_payment_v2_send_outputs(&coin, &args)?;
    send_outputs_from_my_address_impl(coin, outputs).await
}

/// The maker payment of [`send_maker_payment_v2`], signed and saved before it is broadcast (CRD ch.52 R4, on the
/// model of ch.51 R27a): every signed version is handed to `save`, and broadcast only once the swap has saved it. A
/// save that fails broadcasts nothing.
pub async fn send_maker_payment_v2_saved_first<T>(
    coin: T,
    args: SendMakerPaymentArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
    save: SaveSignedFee,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let outputs = maker_payment_v2_send_outputs(&coin, &args)?;
    crate::utxo::send_outputs_from_my_address_saved_first(coin, outputs, Some(SaveFirst::payment(save))).await
}

/// Broadcasts again the version-two payment (the taker funding or the maker payment) a swap saved, and signs
/// nothing; see [`crate::utxo::broadcast_saved_utxo_tx`].
pub async fn broadcast_saved_v2_payment<T>(coin: &T, tx_bytes: &[u8]) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    crate::utxo::broadcast_saved_utxo_tx(coin, tx_bytes, SavedTx::Payment).await
}

/// The outputs of the version-two maker payment of `args`.
fn maker_payment_v2_send_outputs<T: UtxoCommonOps>(
    coin: &T,
    args: &SendMakerPaymentArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
) -> Result<Vec<TransactionOutput>, TransactionErr> {
    let htlc_pub = try_tx_s!(get_htlc_pubkey_v2(coin, args.swap_unique_data));
    let redeem = try_tx_s!(maker_payment_script(
        args.time_lock as u32,
        args.maker_secret_hash,
        args.taker_secret_hash,
        &htlc_pub,
        args.taker_pub,
    ));
    let amount_sat = try_tx_s!(sat_from_big_decimal(&args.amount, coin.as_ref().decimals));
    Ok(maker_payment_v2_outputs(
        &redeem,
        amount_sat,
        args.maker_secret_hash,
        args.taker_secret_hash,
    ))
}

/// The outputs of the version-two maker payment, in order: the P2SH output of `redeem` carrying `amount_sat`, then
/// a zero-value `OP_RETURN` output with one data push of the maker's secret hash directly followed by the taker's,
/// both in the negotiated form and not reduced: 40 bytes for two 20-byte hashes, 64 for two 32-byte ones (CRD ch.15,
/// the status note after R6, item 8, and maintainer decision 3 after the note after R30). The two widths are not
/// compared with each other, so a mixed pair gives a 52-byte push (the note after R6, item 7). No validator reads
/// the data output.
pub(crate) fn maker_payment_v2_outputs(
    redeem: &Script,
    amount_sat: u64,
    maker_secret_hash: &[u8],
    taker_secret_hash: &[u8],
) -> Vec<TransactionOutput> {
    let htlc_out = TransactionOutput {
        value: amount_sat,
        script_pubkey: Builder::build_p2sh(&dhash160(redeem).into()).into(),
    };
    let both_hashes = [maker_secret_hash, taker_secret_hash].concat();
    let op_return = TransactionOutput {
        value: 0,
        script_pubkey: Builder::default()
            .push_opcode(Opcode::OP_RETURN)
            .push_data(&both_hashes)
            .into_bytes(),
    };
    vec![htlc_out, op_return]
}

/// §15.4.2 — Validate a received maker-payment V2 transaction.
pub async fn validate_maker_payment_v2<T>(
    coin: &T,
    args: ValidateMakerPaymentArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
) -> ValidateSwapV2TxResult
where
    T: UtxoCommonOps,
{
    let expected_amount_sat = sat_from_big_decimal(&args.amount, coin.as_ref().decimals)
        .mm_err(|e| ValidateSwapV2TxError::InternalError(e.to_string()))?;
    // Spec layout: first_pub = maker_pub, second_pub = taker_pub (per
    // `SwapTxTypeWithSecretHash::redeem_script` dispatch table).
    // The taker pub is recovered from args.maker_pub on the validator side?
    // No — validators know both pubs from the swap context. Per §15.4.2 the
    // verifier passes maker_pub and reconstructs the taker pub from
    // its own HTLC keypair (the validator is the taker).
    let taker_htlc_pub =
        get_htlc_pubkey_v2(coin, args.swap_unique_data).map_to_mm(ValidateSwapV2TxError::InternalError)?;
    let tx_type = SwapTxTypeWithSecretHash::MakerPaymentV2 {
        maker_secret_hash: args.maker_secret_hash,
        taker_secret_hash: args.taker_secret_hash,
    };
    let expected_redeem = tx_type
        .redeem_script(args.time_lock as u32, args.maker_pub, &taker_htlc_pub)
        .map_to_mm(ValidateSwapV2TxError::WrongSecretHash)?;
    let expected_script_pubkey: Bytes = Builder::build_p2sh(&dhash160(&expected_redeem).into()).into();

    let actual = args
        .maker_payment_tx
        .outputs
        .get(DEFAULT_SWAP_VOUT)
        .ok_or_else(|| MmError::new(ValidateSwapV2TxError::WrongPaymentTx("missing output 0".to_string())))?;
    if actual.script_pubkey != expected_script_pubkey {
        return MmError::err(ValidateSwapV2TxError::WrongPaymentTx(format!(
            "script mismatch: expected {:?}, got {:?}",
            expected_script_pubkey, actual.script_pubkey
        )));
    }
    if actual.value != expected_amount_sat {
        return MmError::err(ValidateSwapV2TxError::WrongPaymentTx(format!(
            "amount mismatch: expected {}, got {}",
            expected_amount_sat, actual.value
        )));
    }
    Ok(())
}

/// Common spend-path machinery shared by §15.4.3 / §15.4.4 / §15.4.5: build a
/// P2SH spending tx with the supplied `script_data` selector and broadcast it.
pub(crate) async fn build_and_broadcast_maker_v2_spend<T>(
    coin: &T,
    prev_tx_bytes: &[u8],
    redeem: Script,
    script_data: Script,
    sequence: u32,
    lock_time: u32,
    keypair: &KeyPair,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let mut prev_tx: UtxoTx = try_tx_s!(read_utxo_tx(prev_tx_bytes).map_err(|e| ERRL!("{:?}", e)));
    prev_tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
    let my_address = match &coin.as_ref().derivation_method {
        DerivationMethod::Iguana(address) => address.clone(),
        DerivationMethod::HDWallet(hd_wallet) => {
            try_tx_s!(
                crate::utxo::utxo_standard_swap_v2::enabled_hd_address_info(
                    coin.as_ref(),
                    hd_wallet,
                    "UTXO Standard Swap V2 HTLC spend output address selection",
                )
                .await
            )
            .address
        },
    };

    let fee = try_tx_s!(get_v2_swap_spend_fee(coin, V2_SWAP_SPEND_TX_SIZE).await);
    let script_pubkey = output_script(&my_address, ScriptType::P2PKH).to_bytes();
    let output = TransactionOutput {
        value: htlc_spend_output_value(prev_tx.outputs[DEFAULT_SWAP_VOUT].value, fee)?,
        script_pubkey,
    };

    let transaction = try_tx_s!(
        coin.p2sh_spending_tx(
            prev_tx,
            redeem.into(),
            vec![output],
            script_data,
            sequence,
            lock_time,
            keypair,
        )
        .await
    );

    broadcast_v2_swap_spend(coin, transaction).await
}

/// Broadcasts `tx`, a version-two swap transaction that spends a swap output, and returns it once it counts as sent
/// (CRD ch.51 R27a item 3). An answer that means the backend already has the transaction, waiting or in a block,
/// counts as sent; after any other error the backend is asked once more for the transaction by its id, and a
/// transaction it shows counts as sent too. `tx` spends a fixed outpoint, so a transaction the backend shows under
/// the same id is this one.
///
/// # Errors
///
/// The error of the broadcast, when the backend does not show the transaction after it; the error keeps `tx`.
pub(crate) async fn broadcast_v2_swap_spend<T>(coin: &T, tx: UtxoTx) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let sent = broadcast_then_look(
        || async {
            coin.as_ref()
                .rpc_client
                .send_transaction(&tx)
                .compat()
                .await
                .map(|_| ())
                .map_err(|e| format!("{}:{}] {:?}", file!(), line!(), e))
        },
        || utxo_tx_shown(coin.as_ref(), &tx),
    )
    .await;
    match sent {
        Ok(()) => Ok(tx),
        Err(text) => Err(TransactionErr::TxRecoverable(TransactionEnum::from(tx), text)),
    }
}

/// The script data of the maker's refund of its version-two payment by lock time (CRD ch.15 R13): `[OP_1]`, read by
/// the outer `OP_IF` of the maker payment script, whose true arm is the refund by lock time.
pub(crate) fn maker_payment_v2_timelock_refund_script_data() -> Script {
    Builder::default().push_opcode(Opcode::OP_1).into_script()
}

/// §15.4.3 — Maker timelock-refund of the maker payment.
pub async fn refund_maker_payment_v2_timelock<T>(
    coin: &T,
    args: RefundMakerPaymentTimelockArgs<'_>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let htlc_kp = try_tx_s!(get_htlc_key_pair_v2(coin, args.swap_unique_data));
    let taker_pub = try_tx_s!(Public::from_slice(args.taker_pub));
    // Use the dispatch table — both branches of the V2 redeem script live in
    // `SwapTxTypeWithSecretHash::redeem_script` so refund paths share the
    // script construction with `validate_*`.
    let redeem =
        try_tx_s!(args
            .tx_type_with_secret_hash
            .redeem_script(args.time_lock as u32, htlc_kp.public(), &taker_pub));
    let script_data = maker_payment_v2_timelock_refund_script_data();
    build_and_broadcast_maker_v2_spend(
        coin,
        args.payment_tx,
        redeem,
        script_data,
        SEQUENCE_FINAL - 1,
        args.time_lock as u32,
        &htlc_kp,
    )
    .await
}

/// The script data of the maker's refund of its version-two payment with the taker's secret (CRD ch.15 R14):
/// `[taker_secret, OP_0, OP_0]`. The outer `OP_IF` reads the last `OP_0` (its false arm), the nested `OP_IF` the one
/// below it (its false arm, the maker's refund with the taker's secret).
pub(crate) fn maker_payment_v2_secret_refund_script_data(taker_secret: &[u8]) -> Script {
    Builder::default()
        .push_data(taker_secret)
        .push_opcode(Opcode::OP_0)
        .push_opcode(Opcode::OP_0)
        .into_script()
}

/// §15.4.4 — Maker immediate refund by revealing the taker's secret.
pub async fn refund_maker_payment_v2_secret<T>(
    coin: &T,
    args: RefundMakerPaymentSecretArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let htlc_kp = try_tx_s!(get_htlc_key_pair_v2(coin, args.swap_unique_data));
    let tx_type = SwapTxTypeWithSecretHash::MakerPaymentV2 {
        maker_secret_hash: args.maker_secret_hash,
        taker_secret_hash: args.taker_secret_hash,
    };
    let redeem = try_tx_s!(tx_type.redeem_script(args.time_lock as u32, htlc_kp.public(), args.taker_pub));
    // Selects the maker-refund-with-taker-secret branch (outer ELSE → inner ELSE).
    let script_data = maker_payment_v2_secret_refund_script_data(args.taker_secret.as_slice());
    let prev_bytes = serialize(args.maker_payment_tx).take();
    build_and_broadcast_maker_v2_spend(coin, &prev_bytes, redeem, script_data, SEQUENCE_FINAL, 0, &htlc_kp).await
}

/// The script data of the taker's claim of the version-two maker payment with the maker's secret (CRD ch.15 R15):
/// `[maker_secret, OP_1, OP_0]`. The outer `OP_IF` reads the `OP_0` (its false arm), the nested `OP_IF` the `OP_1`
/// below it (its true arm, the taker's claim with the maker's secret).
pub(crate) fn maker_payment_v2_claim_script_data(maker_secret: &[u8]) -> Script {
    Builder::default()
        .push_data(maker_secret)
        .push_opcode(Opcode::OP_1)
        .push_opcode(Opcode::OP_0)
        .into_script()
}

/// §15.4.5 — Taker spends the maker payment by revealing the maker secret.
pub async fn spend_maker_payment_v2<T>(
    coin: &T,
    args: SpendMakerPaymentArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let htlc_kp = try_tx_s!(get_htlc_key_pair_v2(coin, args.swap_unique_data));
    // Note: in this branch the taker is the spender, the maker provided the
    // payment. The script's `(first_pub, second_pub)` for `MakerPaymentV2` is
    // `(maker_pub, taker_pub)`, so:
    let redeem = try_tx_s!(maker_payment_script(
        args.time_lock as u32,
        args.maker_secret_hash,
        args.taker_secret_hash,
        args.maker_pub,
        htlc_kp.public(),
    ));
    // Selects the taker-spends-with-maker-secret branch (outer ELSE → inner IF).
    let script_data = maker_payment_v2_claim_script_data(&args.maker_secret);
    let prev_bytes = serialize(args.maker_payment_tx).take();
    build_and_broadcast_maker_v2_spend(coin, &prev_bytes, redeem, script_data, SEQUENCE_FINAL, 0, &htlc_kp).await
}

// ─── V2 taker-funding helpers (chapter 15 §15.5.1 — §15.5.5, §15.5.15) ─────

/// §15.5.5 classification tags. Public(crate) to enable unit tests that
/// fabricate a script_sig without going through RPC.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FundingSpendBranchTag {
    Timelock,
    /// The refund with the secret, with the secret when a push of the spend matches the funding's secret hash.
    Secret(Option<[u8; 32]>),
    Cooperative,
}

/// Tells which branch of the version-two funding redeem script the input script `script_sig` of `spend_tx` takes
/// (CRD ch.15, the status note of 2026-12-30 at the end of §15.5). The script read as pushes ends with the redeem
/// script; the outer `OP_IF` reads the push just below it and the nested `OP_IF` the push below that, as the script
/// engine reads a condition (see [`reads_true`]). Outer true is the refund by lock time, outer false and inner true
/// the move into the taker payment, both false the refund with the secret. The secret is the push of
/// [`extract_secret_v2`] for `secret_hash`, in any input of `spend_tx`; a refund with the secret without such a push
/// is that branch without a secret. A script that does not read as pushes, or has fewer pushes than the branch
/// items it needs plus the redeem script, is read by the secret: the refund with the secret when a push matches,
/// otherwise the move into the taker payment.
pub(crate) fn classify_funding_spend_script_sig(
    script_sig: &Bytes,
    spend_tx: &UtxoTx,
    secret_hash: &[u8],
) -> FundingSpendBranchTag {
    let secret = extract_secret_v2(secret_hash, spend_tx).ok();
    let script: Script = script_sig.clone().into();
    if let Some(pushes) = script_pushes(&script) {
        match pushes.as_slice() {
            [.., outer, _redeem_script] if reads_true(outer) => return FundingSpendBranchTag::Timelock,
            [.., inner, _outer, _redeem_script] if reads_true(inner) => return FundingSpendBranchTag::Cooperative,
            [.., _inner, _outer, _redeem_script] => return FundingSpendBranchTag::Secret(secret),
            _ => (),
        }
    }
    match secret {
        Some(secret) => FundingSpendBranchTag::Secret(Some(secret)),
        None => FundingSpendBranchTag::Cooperative,
    }
}

/// §15.5.1 — Build and broadcast the taker funding V2 transaction.
pub async fn send_taker_funding<T>(coin: T, args: SendTakerFundingArgs<'_>) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let outputs = taker_funding_outputs(&coin, &args)?;
    send_outputs_from_my_address_impl(coin, outputs).await
}

/// The funding of [`send_taker_funding`], signed and saved before it is broadcast (CRD ch.52 R4, on the model of
/// ch.51 R27a): every signed version is handed to `save`, and broadcast only once the swap has saved it. A save that
/// fails broadcasts nothing.
pub async fn send_taker_funding_saved_first<T>(
    coin: T,
    args: SendTakerFundingArgs<'_>,
    save: SaveSignedFee,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let outputs = taker_funding_outputs(&coin, &args)?;
    crate::utxo::send_outputs_from_my_address_saved_first(coin, outputs, Some(SaveFirst::payment(save))).await
}

/// The outputs of the version-two taker funding of `args`: the P2SH output of the funding script, then a zero-value
/// `OP_RETURN` output with the taker's secret hash.
fn taker_funding_outputs<T: UtxoCommonOps>(
    coin: &T,
    args: &SendTakerFundingArgs<'_>,
) -> Result<Vec<TransactionOutput>, TransactionErr> {
    let htlc_pub = try_tx_s!(get_htlc_pubkey_v2(coin, args.swap_unique_data));
    let maker_pub = try_tx_s!(Public::from_slice(args.maker_pub));
    let redeem = try_tx_s!(taker_funding_script(
        args.funding_time_lock as u32,
        args.taker_secret_hash,
        &htlc_pub,
        &maker_pub,
    ));
    // CRD ch.15 R16: funding value is trading amount + premium + the dex-fee
    // *total spend amount* (fee plus burn for `WithBurn`, zero for `NoFee`) --
    // not `fee_amount()` alone, which would silently omit the burn leg.
    let total = &args.trading_amount + &args.premium_amount + &args.dex_fee.total_spend_amount().to_decimal();
    let amount_sat = try_tx_s!(sat_from_big_decimal(&total, coin.as_ref().decimals));
    let htlc_out = TransactionOutput {
        value: amount_sat,
        script_pubkey: Builder::build_p2sh(&dhash160(&redeem).into()).into(),
    };
    // Mirror V1/V2 OP_RETURN convention: record taker_secret_hash on-chain for
    // wallet-recovery discoverability.
    let op_return = TransactionOutput {
        value: 0,
        script_pubkey: Builder::default()
            .push_opcode(Opcode::OP_RETURN)
            .push_bytes(args.taker_secret_hash)
            .into_bytes(),
    };
    Ok(vec![htlc_out, op_return])
}

/// §15.5.2 — Validate a received taker funding V2 transaction.
pub async fn validate_taker_funding<T>(
    coin: &T,
    args: ValidateTakerFundingArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
) -> ValidateSwapV2TxResult
where
    T: UtxoCommonOps,
{
    let maker_htlc_pub =
        get_htlc_pubkey_v2(coin, args.swap_unique_data).map_to_mm(ValidateSwapV2TxError::InternalError)?;
    let expected_redeem = taker_funding_script(
        args.funding_time_lock as u32,
        args.taker_secret_hash,
        args.taker_pub,
        &maker_htlc_pub,
    )
    .map_to_mm(ValidateSwapV2TxError::WrongSecretHash)?;
    let expected_script_pubkey: Bytes = Builder::build_p2sh(&dhash160(&expected_redeem).into()).into();

    // The taker pays the fee of the funding spend: the funding holds the taker payment (the volume and the dex fee's
    // total spend, converted as the funding formula converts) and a premium above it. The premium is at least the
    // maker's minimum fee of the spend and more than zero; an overpaid premium is the taker's own money.
    let decimals = coin.as_ref().decimals;
    let taker_payment_sat = v2_taker_payment_value(decimals, &args.trading_amount, args.dex_fee)
        .mm_err(|e| ValidateSwapV2TxError::InternalError(e.to_string()))?;
    let min_fee_sat = sat_from_big_decimal(&args.funding_spend_min_fee, decimals)
        .mm_err(|e| ValidateSwapV2TxError::InternalError(e.to_string()))?;
    let least_funding_sat = taker_payment_sat.checked_add(min_fee_sat.max(1)).ok_or_else(|| {
        MmError::new(ValidateSwapV2TxError::Overflow(
            "the least funding value overflows".to_owned(),
        ))
    })?;

    let actual = args
        .funding_tx
        .outputs
        .get(DEFAULT_SWAP_VOUT)
        .ok_or_else(|| MmError::new(ValidateSwapV2TxError::WrongPaymentTx("missing output 0".to_string())))?;
    if actual.script_pubkey != expected_script_pubkey {
        return MmError::err(ValidateSwapV2TxError::WrongPaymentTx(format!(
            "script mismatch: expected {:?}, got {:?}",
            expected_script_pubkey, actual.script_pubkey
        )));
    }
    if actual.value < least_funding_sat {
        return MmError::err(ValidateSwapV2TxError::WrongPaymentTx(format!(
            "amount too low: expected at least {} (the taker payment {} and a premium of at least {}), got {}",
            least_funding_sat,
            taker_payment_sat,
            min_fee_sat.max(1),
            actual.value
        )));
    }

    // §15.5.2 step 5: on native mode, import the P2SH address so the node
    // tracks spends. Best-effort — log and continue on failure.
    if let UtxoRpcClientEnum::Native(client) = &coin.as_ref().rpc_client {
        let p2sh_addr = Address {
            checksum_type: coin.as_ref().conf.checksum_type,
            hash: dhash160(&expected_redeem).into(),
            prefix: coin.as_ref().conf.p2sh_addr_prefix,
            t_addr_prefix: coin.as_ref().conf.p2sh_t_addr_prefix,
            hrp: coin.as_ref().conf.bech32_hrp.clone(),
            addr_format: UtxoAddressFormat::Standard,
        };
        if let Ok(addr_string) = p2sh_addr.display_address() {
            if let Err(e) = client.import_address(&addr_string, &addr_string, false).compat().await {
                log!("validate_taker_funding: import_address failed: "[e]);
            }
        }
    }

    Ok(())
}

/// The script data of the taker's refund of its funding by lock time (CRD ch.15 R18, the status note of 2026-12-30
/// after it): `[OP_1]`, read by the outer `OP_IF` of the funding script, whose true arm is the refund by lock time.
pub(crate) fn taker_funding_timelock_refund_script_data() -> Script {
    Builder::default().push_opcode(Opcode::OP_1).into_script()
}

/// §15.5.3 — Taker timelock-refund of the funding payment.
pub async fn refund_taker_funding_timelock<T>(
    coin: &T,
    args: RefundTakerPaymentArgs<'_>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let htlc_kp = try_tx_s!(get_htlc_key_pair_v2(coin, args.swap_unique_data));
    let maker_pub = try_tx_s!(Public::from_slice(args.maker_pub));
    // `TakerFunding` redeem-script dispatch uses (taker_pub, maker_pub).
    let redeem =
        try_tx_s!(args
            .tx_type_with_secret_hash
            .redeem_script(args.time_lock as u32, htlc_kp.public(), &maker_pub));
    // Outer-IF true arm selects the timelock branch.
    let script_data = taker_funding_timelock_refund_script_data();
    build_and_broadcast_maker_v2_spend(
        coin,
        args.payment_tx,
        redeem,
        script_data,
        SEQUENCE_FINAL - 1,
        args.time_lock as u32,
        &htlc_kp,
    )
    .await
}

/// The script data of the taker's refund of its funding with its own secret (CRD ch.15 R19):
/// `[taker_secret, OP_0, OP_0]`. The outer `OP_IF` reads the last `OP_0` (its false arm), the nested `OP_IF` the one
/// below it (its false arm, the refund with the secret).
pub(crate) fn taker_funding_secret_refund_script_data(taker_secret: &[u8]) -> Script {
    Builder::default()
        .push_data(taker_secret)
        .push_opcode(Opcode::OP_0)
        .push_opcode(Opcode::OP_0)
        .into_script()
}

/// §15.5.4 — Taker immediate refund of the funding payment by revealing the taker's own secret.
pub async fn refund_taker_funding_secret<T>(
    coin: &T,
    args: RefundFundingSecretArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let htlc_kp = try_tx_s!(get_htlc_key_pair_v2(coin, args.swap_unique_data));
    let redeem = try_tx_s!(taker_funding_script(
        args.funding_time_lock as u32,
        args.taker_secret_hash,
        htlc_kp.public(),
        args.maker_pubkey,
    ));
    // Outer-ELSE / inner-ELSE branch: reveal taker secret then prove ownership.
    let script_data = taker_funding_secret_refund_script_data(args.taker_secret.as_slice());
    let prev_bytes = serialize(args.funding_tx).take();
    build_and_broadcast_maker_v2_spend(coin, &prev_bytes, redeem, script_data, SEQUENCE_FINAL, 0, &htlc_kp).await
}

/// The fixed reason of a search for the funding spend whose read failed.
const FUNDING_SPEND_READ_FAILED: &str = "the read for the spend of the funding failed";

/// Whether a spend of the taker funding output proves itself (CRD ch.51 R100; CRD ch.15, the status note of
/// 2026-12-30 at the end of §15.5): its branches read as the refund with the secret and a push of the spend hashes to
/// the funding's secret hash.
fn funding_spend_proves_itself(spend: &Option<SpentOutputInfo>, secret_hash: &[u8]) -> bool {
    let Some(info) = spend.as_ref() else {
        return false;
    };
    let Some(input) = info.spending_tx.inputs.get(info.input_index) else {
        return false;
    };
    matches!(
        classify_funding_spend_script_sig(&input.script_sig, &info.spending_tx, secret_hash),
        FundingSpendBranchTag::Secret(Some(_))
    )
}

/// §15.5.5 — Locate and classify the spend of a taker funding output.
///
/// Under an adopted swap-evidence `policy` the spend is agreed on two servers, or taken from the trusted node (CRD
/// ch.51 R100); an undetermined read is an `Rpc` error whose text carries the marker of
/// [`crate::swap_evidence::undetermined`], never "not spent". A secret refund whose secret hashes to `secret_hash`
/// proves itself and is taken from any one server. Without such a policy one node is asked, and a failed read is an
/// `Rpc` error whose text carries the marker, with the text of the node in the debug log only.
pub async fn search_for_taker_funding_spend<T>(
    coin: &T,
    tx: &UtxoTx,
    from_block: u64,
    secret_hash: &[u8],
    policy: &SwapEvidencePolicy,
) -> Result<Option<FundingTxSpend<crate::utxo::utxo_standard::UtxoStandardCoin>>, SearchForFundingSpendErr>
where
    T: UtxoCommonOps,
{
    let output = tx
        .outputs
        .get(DEFAULT_SWAP_VOUT)
        .ok_or_else(|| SearchForFundingSpendErr::InvalidInputTx("missing funding output 0".to_string()))?;
    let spent = match evidence_nodes(coin.as_ref(), policy) {
        Some(servers) => {
            let funding = PaymentOutputs {
                tx_hash: tx.hash(),
                spent_script_pubkey: output.script_pubkey.clone(),
            };
            agreed_output_spend(
                coin.as_ref().tx_hash_algo,
                policy,
                &servers,
                &funding,
                DEFAULT_SWAP_VOUT,
                |spend| funding_spend_proves_itself(spend, secret_hash),
            )
            .await
            .map_err(SearchForFundingSpendErr::Rpc)?
        },
        None => coin
            .as_ref()
            .rpc_client
            .find_output_spend(
                tx.hash(),
                &output.script_pubkey,
                DEFAULT_SWAP_VOUT,
                BlockHashOrHeight::Height(from_block as i64),
            )
            .compat()
            .await
            .map_err(|e| {
                // The text of the node goes to the debug log only; the error is undetermined, never "not spent".
                debug!("find_output_spend of the funding failed: {}", e);
                SearchForFundingSpendErr::Rpc(crate::swap_evidence::undetermined(FUNDING_SPEND_READ_FAILED, &[]))
            })?,
    };
    let spent = match spent {
        Some(s) => s,
        None => return Ok(None),
    };
    let mut spend_tx = spent.spending_tx;
    spend_tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
    let input = spend_tx.inputs.get(spent.input_index).ok_or_else(|| {
        SearchForFundingSpendErr::FailedToProcessSpendTx(format!(
            "The spending tx {:?} has no input {} (it has {} inputs)",
            spend_tx.hash(),
            spent.input_index,
            spend_tx.inputs.len()
        ))
    })?;
    let branch = classify_funding_spend_script_sig(&input.script_sig, &spend_tx, secret_hash);
    let res = match branch {
        FundingSpendBranchTag::Timelock => FundingTxSpend::RefundedTimelock(spend_tx),
        FundingSpendBranchTag::Secret(secret) => FundingTxSpend::RefundedSecret { tx: spend_tx, secret },
        FundingSpendBranchTag::Cooperative => FundingTxSpend::TransferredToTakerPayment(spend_tx),
    };
    Ok(Some(res))
}

/// §15.5.15 — Recover the 32-byte protocol secret from a spend transaction: the first 32-byte push, in any input's
/// script_sig and in any push form (CRD ch.15, the status note of 2026-12-30 at the end of §15.5), that is the
/// secret of `secret_hash` (CRD ch.15, the status note after R6): `dhash160(push)` equals a 20-byte hash, or
/// `sha256(push)` equals a 32-byte hash. A hash of any other width is refused with an error before the transaction
/// is read (CRD ch.15, the status note after R30, item 1).
pub fn extract_secret_v2(secret_hash: &[u8], spend_tx: &UtxoTx) -> Result<[u8; 32], String> {
    if !matches!(secret_hash.len(), 20 | 32) {
        return Err(format!(
            "extract_secret_v2: a secret hash of {} bytes is neither 20 nor 32 bytes",
            secret_hash.len()
        ));
    }
    if spend_tx.inputs.is_empty() {
        return Err("Spend tx has no inputs".to_string());
    }
    spend_tx
        .inputs
        .iter()
        .find_map(|input| {
            let script: Script = input.script_sig.clone().into();
            readable_pushes(&script).into_iter().find_map(|push| {
                let secret = <[u8; 32]>::try_from(push.as_slice()).ok()?;
                (crypto::secret_hash_algo::secret_matches_hash(&secret, secret_hash) == Ok(true)).then_some(secret)
            })
        })
        .ok_or_else(|| "Secret not found in spend transaction".to_string())
}

/// Whether a spend of the taker payment is the taker's refund by lock time (CRD ch.15, the status note of 2026-12-30
/// at the end of §15.5). The script read as pushes ends with the redeem script, and the push just below it is the
/// item the redeem script's `OP_IF` reads: true (see [`reads_true`]) is the taker's refund by lock time, false the
/// maker's claim, in any push form. A script that does not read as at least two pushes is not the refund, whether a
/// push of it is the secret (the claim) or not.
pub(crate) fn is_taker_payment_refund_script_sig(script_sig: &Bytes) -> bool {
    let script: Script = script_sig.clone().into();
    match script_pushes(&script).as_deref() {
        Some([.., branch_item, _redeem_script]) => reads_true(branch_item),
        _ => false,
    }
}

/// Whether `spend_tx` is the taker's refund of the taker payment it spends (its input 0), read by the branch its
/// input script takes (see [`is_taker_payment_refund_script_sig`]).
pub fn is_taker_payment_refund_v2(spend_tx: &UtxoTx) -> bool {
    spend_tx
        .inputs
        .first()
        .is_some_and(|input| is_taker_payment_refund_script_sig(&input.script_sig))
}

/// Whether a spend of the version-two maker payment is the maker's own refund of it (claim care by chain time, step
/// A2), read by the branch flags of the maker payment script ([`crate::utxo::swap_proto_v2_scripts::maker_payment_script`]).
/// The script read as pushes ends with the redeem script; the outer `OP_IF` reads the push just below it and the
/// inner `OP_IF` the push below that, as the script engine reads a condition (see [`reads_true`]). Outer true is the
/// refund by lock time; outer false and inner false the refund with the taker's secret; outer false and inner true
/// the taker's claim with the maker's secret. A script that does not read as pushes, or has too few of them for the
/// branch it takes, is not the refund.
pub(crate) fn is_maker_payment_refund_script_sig(script_sig: &Bytes) -> bool {
    let script: Script = script_sig.clone().into();
    match script_pushes(&script).as_deref() {
        Some([.., outer, _redeem_script]) if reads_true(outer) => true,
        Some([.., inner, _outer, _redeem_script]) => !reads_true(inner),
        _ => false,
    }
}

/// Whether `spend_tx` is the maker's refund of the version-two maker payment it spends (its input 0), read by the
/// branch its input script takes (see [`is_maker_payment_refund_script_sig`]).
pub fn is_maker_payment_refund_v2(spend_tx: &UtxoTx) -> bool {
    spend_tx
        .inputs
        .first()
        .is_some_and(|input| is_maker_payment_refund_script_sig(&input.script_sig))
}

// ─── V2 cooperative funding-spend helpers (chapter 15 §15.5.6 — §15.5.9) ───
//
// The funding-spend converts the taker-funding UTXO into a taker-payment
// P2SH output. The funding script's cooperative branch requires both
// maker_sig and taker_sig (no OP_CHECKMULTISIG — sequential
// CHECKSIGVERIFY/CHECKSIG), so this is a two-party exchange:
//
//   1. Party A (`gen_taker_funding_spend_preimage`) builds the unsigned
//      spend tx and signs the input with its own HTLC keypair, returning
//      `TxPreimageWithSig { preimage, signature: a_sig }`.
//   2. Party B (`validate_taker_funding_spend_preimage`) re-derives the
//      same skeleton (the taker-payment output exact) and verifies
//      `a_sig` against the cooperative-branch sighash for the funding
//      redeem script.
//   3. Party B (`sign_and_send_taker_funding_spend`) signs with its own
//      HTLC keypair, splices both sigs + branch-flags + redeem into a
//      script_sig (maker_sig at the bottom of the stack), and broadcasts.
//
// "A" / "B" labels: the `MakerCoinSwapOpsV2` / `TakerCoinSwapOpsV2` trait
// doc-comments specify A = maker, B = taker, but the underlying mechanics
// are symmetric — `get_htlc_key_pair_v2` always returns the calling
// instance's keypair, and the counterpart pub is read from `args`.

/// Build the unsigned funding-spend preimage with a single P2SH output bound
/// to the taker-payment redeem script (§15.5.6 step 3), of exactly
/// `taker_payment_value`; the fee is the rest of the funding, the premium the
/// taker paid. Pure / sync so that unit tests can drive it without RPC.
pub(crate) fn build_funding_spend_preimage_tx(
    fields: &UtxoCoinFields,
    funding_tx: &UtxoTx,
    taker_payment_redeem: &Script,
    taker_payment_value: u64,
) -> Result<TransactionInputSigner, TxGenError> {
    let funding_output = funding_tx
        .outputs
        .get(DEFAULT_SWAP_VOUT)
        .ok_or_else(|| TxGenError::PrevTxIsNotValid("funding tx has no output 0".to_string()))?;
    // CRD ch.60 R60.6.4: the taker payment is at least the coin's dust; the funding holds more than it, the fee.
    if taker_payment_value < fields.dust_amount || funding_output.value <= taker_payment_value {
        return Err(TxGenError::PrevOutputTooLow);
    }
    let output = TransactionOutput {
        value: taker_payment_value,
        script_pubkey: Builder::build_p2sh(&dhash160(taker_payment_redeem).into()).into(),
    };
    let n_time = if fields.conf.is_pos {
        Some((now_ms() / 1000) as u32)
    } else {
        None
    };
    Ok(TransactionInputSigner {
        version: fields.conf.tx_version,
        n_time,
        posv_time: fields.conf.posv_time_now(),
        overwintered: fields.conf.overwintered,
        inputs: vec![UnsignedTransactionInput {
            sequence: SEQUENCE_FINAL,
            previous_output: OutPoint {
                hash: funding_tx.hash(),
                index: DEFAULT_SWAP_VOUT as u32,
            },
            amount: funding_output.value,
            witness: Vec::new(),
            // The spent output is the funding output; ZIP 244 commits to its scriptPubKey.
            script_pubkey: Some(funding_output.script_pubkey.clone().into()),
        }],
        outputs: vec![output],
        lock_time: 0,
        expiry_height: 0,
        join_splits: vec![],
        shielded_spends: vec![],
        shielded_outputs: vec![],
        sapling_v5: Default::default(),
        orchard: Default::default(),
        value_balance: 0,
        version_group_id: fields.conf.version_group_id,
        consensus_branch_id: fields.conf.consensus_branch_id,
        zcash: fields.conf.zcash,
        str_d_zeel: None,
        hash_algo: fields.tx_hash_algo.into(),
        sighash_suffix: fields.conf.sighash_suffix,
        read_by_library: false,
    })
}

/// A preimage received from the counterparty is parsed from transaction bytes, which carry neither the amount
/// nor the scriptPubKey of the output an input spends, and a parsed transaction of a version below 5 has no
/// consensus branch id. The signature digest commits to that amount for an overwintered transaction and, for a
/// coin that is not overwintered, under the signature versions `fork_id` (with the fork-id bit on the sighash
/// type), `fork_id_rxd` and `witness_v0`; only the legacy digest of `base` does not read it. The digest of an
/// overwintered transaction commits to the branch id as well and, from version 5 on (ZIP 244), to that
/// scriptPubKey. So the receiving side records them before it signs or verifies: the amount and the scriptPubKey,
/// for every coin, from the output it knows the input spends (the funding output or the taker payment output of
/// the swap); the branch id, for an overwintered signer only, from its own coin configuration. The branch id of a
/// signer that is not overwintered stays as it was parsed.
pub(crate) fn with_spent_output_recorded(
    signer: &TransactionInputSigner,
    spent_output: &TransactionOutput,
    consensus_branch_id: u32,
) -> TransactionInputSigner {
    let mut signer = signer.clone();
    if let Some(input) = signer.inputs.get_mut(DEFAULT_SWAP_VOUT) {
        input.amount = spent_output.value;
        input.script_pubkey = Some(spent_output.script_pubkey.clone().into());
    }
    if signer.overwintered {
        signer.consensus_branch_id = consensus_branch_id;
    }
    signer
}

/// Sign input 0 of `signer` over the cooperative branch of the funding redeem
/// script with SIGHASH_ALL (§15.5.6 step 5). Returns the raw DER signature
/// — the trailing sighash byte is added at script_sig assembly time.
pub(crate) fn sign_funding_spend_input(
    signer: &TransactionInputSigner,
    funding_redeem: &Script,
    keypair: &KeyPair,
    fields: &UtxoCoinFields,
) -> Result<keys::Signature, String> {
    let sighash_type = 1u32 | fields.conf.fork_id;
    let digest = signer
        .signature_hash(
            DEFAULT_SWAP_VOUT,
            signer.inputs[DEFAULT_SWAP_VOUT].amount,
            funding_redeem,
            fields.conf.signature_version,
            sighash_type,
        )
        .map_err(|e| e.to_string())?;
    keypair.private().sign(&digest).map_err(|e| e.to_string())
}

/// Build the cooperative-branch script_sig of a funding-spend. The script's
/// inner-IF body runs `<taker_pub> CHECKSIGVERIFY <maker_pub> CHECKSIG`,
/// which consumes the stack `[..., maker_sig, taker_sig]`. With branch flags
/// `OP_1`/`OP_0` on top, the spender's stack contributions become (bottom→top):
/// `maker_sig, taker_sig, OP_1 (inner-IF), OP_0 (outer-ELSE)`. The script is
/// not OP_CHECKMULTISIG, so the leading OP_0 stuffer is omitted.
pub(crate) fn build_funding_spend_cooperative_script_sig(
    maker_sig_der: &[u8],
    taker_sig_der: &[u8],
    fork_id: u32,
    funding_redeem: &Script,
) -> Bytes {
    let sighash_byte = (1u32 | fork_id) as u8;
    let mut maker_sig = maker_sig_der.to_vec();
    maker_sig.push(sighash_byte);
    let mut taker_sig = taker_sig_der.to_vec();
    taker_sig.push(sighash_byte);
    Builder::default()
        .push_data(&maker_sig)
        .push_data(&taker_sig)
        .push_opcode(Opcode::OP_1)
        .push_opcode(Opcode::OP_0)
        .push_data(funding_redeem)
        .into_script()
        .to_bytes()
}

/// §15.5.6 — Generate the funding-spend preimage and the caller's
/// partial signature over the cooperative branch.
pub async fn gen_taker_funding_spend_preimage<T>(
    coin: &T,
    args: &GenTakerFundingSpendArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
    swap_unique_data: &[u8],
) -> GenPreimageResult<crate::utxo::utxo_standard::UtxoStandardCoin>
where
    T: UtxoCommonOps,
{
    let htlc_kp = get_htlc_key_pair_v2(coin, swap_unique_data).map_to_mm(TxGenError::Signing)?;
    let taker_payment_redeem = taker_payment_script(
        args.taker_payment_time_lock as u32,
        args.maker_secret_hash,
        args.taker_pub,
        args.maker_pub,
    )
    .map_to_mm(TxGenError::Other)?;
    let funding_redeem = taker_funding_script(
        args.funding_time_lock as u32,
        args.taker_secret_hash,
        args.taker_pub,
        args.maker_pub,
    )
    .map_to_mm(TxGenError::Other)?;
    // The taker payment holds the volume and the dex fee's total spend exactly; the fee of the spend is the premium
    // of the funding, paid by the taker.
    let taker_payment_value = v2_taker_payment_value(coin.as_ref().decimals, &args.trading_amount, args.dex_fee)
        .mm_err(|e| TxGenError::Other(e.to_string()))?;
    let signer = build_funding_spend_preimage_tx(
        coin.as_ref(),
        args.funding_tx,
        &taker_payment_redeem,
        taker_payment_value,
    )
    .map_to_mm(|e| e)?;
    let sig =
        sign_funding_spend_input(&signer, &funding_redeem, &htlc_kp, coin.as_ref()).map_to_mm(TxGenError::Signing)?;
    Ok(TxPreimageWithSig {
        preimage: UtxoTxPreimage(signer),
        signature: sig,
    })
}

/// §15.5.7 — Validate a received funding-spend preimage and the
/// counterparty's partial signature.
pub async fn validate_taker_funding_spend_preimage<T>(
    coin: &T,
    gen_args: &GenTakerFundingSpendArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
    preimage: &TxPreimageWithSig<crate::utxo::utxo_standard::UtxoStandardCoin>,
) -> ValidateTakerFundingSpendPreimageResult
where
    T: UtxoCommonOps,
{
    let funding_output = gen_args.funding_tx.outputs.get(DEFAULT_SWAP_VOUT).ok_or_else(|| {
        MmError::new(ValidateTakerFundingSpendPreimageError::InvalidPreimage(
            "funding tx has no output 0".to_string(),
        ))
    })?;
    // The taker payment holds the volume and the dex fee's total spend exactly, converted as the funding formula
    // converts; the fee of the spend is the rest of the funding, the premium the taker put in.
    let expected_value = v2_taker_payment_value(coin.as_ref().decimals, &gen_args.trading_amount, gen_args.dex_fee)
        .mm_err(|e| ValidateTakerFundingSpendPreimageError::InternalError(e.to_string()))?;

    let signer = &with_spent_output_recorded(
        &preimage.preimage.0,
        funding_output,
        coin.as_ref().conf.consensus_branch_id,
    );
    if signer.inputs.len() != 1
        || signer.inputs[0].previous_output.hash != gen_args.funding_tx.hash()
        || signer.inputs[0].previous_output.index != DEFAULT_SWAP_VOUT as u32
    {
        return MmError::err(ValidateTakerFundingSpendPreimageError::InvalidPreimage(
            "preimage input does not spend the funding outpoint".to_string(),
        ));
    }
    if signer.outputs.len() != 1 {
        return MmError::err(ValidateTakerFundingSpendPreimageError::InvalidPreimage(format!(
            "expected 1 output in preimage, got {}",
            signer.outputs.len()
        )));
    }
    let taker_payment_redeem = taker_payment_script(
        gen_args.taker_payment_time_lock as u32,
        gen_args.maker_secret_hash,
        gen_args.taker_pub,
        gen_args.maker_pub,
    )
    .map_to_mm(ValidateTakerFundingSpendPreimageError::InternalError)?;
    let expected_script_pubkey: Bytes = Builder::build_p2sh(&dhash160(&taker_payment_redeem).into()).into();
    if signer.outputs[0].script_pubkey != expected_script_pubkey {
        return MmError::err(ValidateTakerFundingSpendPreimageError::InvalidPreimage(
            "preimage output script does not match taker-payment P2SH".to_string(),
        ));
    }
    // The output value is exact: no tolerance.
    let actual_value = signer.outputs[0].value;
    if actual_value != expected_value {
        return MmError::err(ValidateTakerFundingSpendPreimageError::InvalidPreimage(format!(
            "preimage output value {} is not the taker payment value {}",
            actual_value, expected_value
        )));
    }

    // Verify the supplied signature against the counterparty's pub. The
    // caller's own keypair tells us which side they are.
    let htlc_pub = get_htlc_pubkey_v2(coin, b"").map_to_mm(ValidateTakerFundingSpendPreimageError::InternalError)?;
    let counterparty_pub = if &htlc_pub == gen_args.taker_pub {
        gen_args.maker_pub
    } else {
        gen_args.taker_pub
    };
    let funding_redeem = taker_funding_script(
        gen_args.funding_time_lock as u32,
        gen_args.taker_secret_hash,
        gen_args.taker_pub,
        gen_args.maker_pub,
    )
    .map_to_mm(ValidateTakerFundingSpendPreimageError::InternalError)?;
    let sighash_type = 1u32 | coin.as_ref().conf.fork_id;
    let digest = signer
        .signature_hash(
            DEFAULT_SWAP_VOUT,
            signer.inputs[DEFAULT_SWAP_VOUT].amount,
            &funding_redeem,
            coin.as_ref().conf.signature_version,
            sighash_type,
        )
        .map_to_mm(|e| ValidateTakerFundingSpendPreimageError::InvalidPreimage(e.to_string()))?;
    let ok = counterparty_pub
        .verify(&digest, &preimage.signature)
        .map_to_mm(|e| ValidateTakerFundingSpendPreimageError::InternalError(e.to_string()))?;
    if !ok {
        return MmError::err(ValidateTakerFundingSpendPreimageError::InvalidPreimage(
            "counterparty signature does not verify against cooperative branch".to_string(),
        ));
    }
    Ok(())
}

/// §15.5.8 — Add the caller's signature on top of the validated preimage and
/// broadcast the finalised funding-spend transaction.
pub async fn sign_and_send_taker_funding_spend<T>(
    coin: &T,
    preimage: &TxPreimageWithSig<crate::utxo::utxo_standard::UtxoStandardCoin>,
    args: &GenTakerFundingSpendArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
    swap_unique_data: &[u8],
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let htlc_kp = try_tx_s!(get_htlc_key_pair_v2(coin, swap_unique_data));
    let funding_redeem = try_tx_s!(taker_funding_script(
        args.funding_time_lock as u32,
        args.taker_secret_hash,
        args.taker_pub,
        args.maker_pub,
    ));
    let funding_output = match args.funding_tx.outputs.get(DEFAULT_SWAP_VOUT) {
        Some(output) => output,
        None => return TX_PLAIN_ERR!("funding tx has no output 0"),
    };
    let signer = &with_spent_output_recorded(
        &preimage.preimage.0,
        funding_output,
        coin.as_ref().conf.consensus_branch_id,
    );
    let my_sig = try_tx_s!(sign_funding_spend_input(
        signer,
        &funding_redeem,
        &htlc_kp,
        coin.as_ref()
    ));

    // Determine which side `my_sig` belongs to so the cooperative-branch
    // script_sig keeps `maker_sig` at the bottom of the stack.
    let (maker_sig_der, taker_sig_der): (&[u8], &[u8]) = if htlc_kp.public() == args.maker_pub {
        (my_sig.as_ref(), preimage.signature.as_ref())
    } else {
        (preimage.signature.as_ref(), my_sig.as_ref())
    };
    let script_sig = build_funding_spend_cooperative_script_sig(
        maker_sig_der,
        taker_sig_der,
        coin.as_ref().conf.fork_id,
        &funding_redeem,
    );

    let signed_input = chain::TransactionInput {
        previous_output: signer.inputs[DEFAULT_SWAP_VOUT].previous_output,
        sequence: signer.inputs[DEFAULT_SWAP_VOUT].sequence,
        script_sig,
        script_witness: vec![],
    };
    let mut tx: UtxoTx = signer.clone().into();
    tx.inputs = vec![signed_input];
    tx.tx_hash_algo = coin.as_ref().tx_hash_algo;

    broadcast_v2_swap_spend(coin, tx).await
}

/// The script data of the taker's refund of the taker payment by lock time (CRD ch.15 R24): `[OP_1]`, read by the
/// one `OP_IF` of the taker payment script, whose true arm is the refund by lock time.
pub(crate) fn taker_payment_v2_timelock_refund_script_data() -> Script {
    Builder::default().push_opcode(Opcode::OP_1).into_script()
}

/// §15.5.9 — Timelock-refund of a taker-payment (post cooperative funding spend).
pub async fn refund_combined_taker_payment<T>(
    coin: &T,
    args: RefundTakerPaymentArgs<'_>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let htlc_kp = try_tx_s!(get_htlc_key_pair_v2(coin, args.swap_unique_data));
    let maker_pub = try_tx_s!(Public::from_slice(args.maker_pub));
    // Dispatch table for `TakerPaymentV2` produces the same script as
    // `taker_payment_script(time_lock, maker_secret_hash, first_pub=taker, second_pub=maker)`.
    let redeem =
        try_tx_s!(args
            .tx_type_with_secret_hash
            .redeem_script(args.time_lock as u32, htlc_kp.public(), &maker_pub));
    // The taker-payment script has only one OP_IF — `OP_1` selects the
    // timelock-refund branch.
    let script_data = taker_payment_v2_timelock_refund_script_data();
    build_and_broadcast_maker_v2_spend(
        coin,
        args.payment_tx,
        redeem,
        script_data,
        SEQUENCE_FINAL - 1,
        args.time_lock as u32,
        &htlc_kp,
    )
    .await
}

// ─── V2 taker-payment-spend helpers (chapter 15 §15.5.10 — §15.5.14) ───
//
// The taker-payment output (a P2SH-wrapped `taker_payment_script`) is the
// post-cooperative-funding-spend UTXO held by the taker. Its cooperative
// branch (`OP_0`) requires both sigs plus the maker's secret. The
// preimage-exchange flow mirrors the funding-spend coop flow (§15.5.6 —
// §15.5.8) but operates on this taker-payment output:
//
//   1. Taker (`gen_taker_payment_spend_preimage`) builds the unsigned spend
//      tx paying the maker, partial-signs and returns the bundle.
//   2. Maker (`validate_taker_payment_spend_preimage`) re-derives the
//      skeleton and verifies the taker sig.
//   3. Maker (`sign_and_broadcast_taker_payment_spend`) appends the dex-fee
//      output (Standard only), signs, assembles a cooperative-branch
//      script_sig that also pushes the maker secret, and broadcasts.
//
// For `DexFee::Standard` the taker signs with `SIGHASH_SINGLE` so the maker
// can append outputs without invalidating the taker sig. `DexFee::WithBurn`
// fixes every output up-front and uses `SIGHASH_ALL` — that variant is
// deferred to the pre-burn chapter (ch16) and currently returns a
// `TxGenError::Other` describing the deferral.

const SIGHASH_ALL_BASE: u32 = 1;
const SIGHASH_SINGLE_BASE: u32 = 3;

/// Build the unsigned taker-payment-spend preimage with the supplied output
/// list (single maker-bound output for `DexFee::Standard`, or all fixed
/// outputs for fully-locked variants).
pub(crate) fn build_taker_payment_spend_preimage_tx(
    fields: &UtxoCoinFields,
    taker_payment_tx: &UtxoTx,
    outputs: Vec<TransactionOutput>,
) -> Result<TransactionInputSigner, TxGenError> {
    let taker_output = taker_payment_tx
        .outputs
        .get(DEFAULT_SWAP_VOUT)
        .ok_or_else(|| TxGenError::PrevTxIsNotValid("taker-payment tx has no output 0".to_string()))?;
    let n_time = if fields.conf.is_pos {
        Some((now_ms() / 1000) as u32)
    } else {
        None
    };
    Ok(TransactionInputSigner {
        version: fields.conf.tx_version,
        n_time,
        posv_time: fields.conf.posv_time_now(),
        overwintered: fields.conf.overwintered,
        inputs: vec![UnsignedTransactionInput {
            sequence: SEQUENCE_FINAL,
            previous_output: OutPoint {
                hash: taker_payment_tx.hash(),
                index: DEFAULT_SWAP_VOUT as u32,
            },
            amount: taker_output.value,
            witness: Vec::new(),
            // The spent output is the taker payment's output; ZIP 244 commits to its scriptPubKey.
            script_pubkey: Some(taker_output.script_pubkey.clone().into()),
        }],
        outputs,
        lock_time: 0,
        expiry_height: 0,
        join_splits: vec![],
        shielded_spends: vec![],
        shielded_outputs: vec![],
        sapling_v5: Default::default(),
        orchard: Default::default(),
        value_balance: 0,
        version_group_id: fields.conf.version_group_id,
        consensus_branch_id: fields.conf.consensus_branch_id,
        zcash: fields.conf.zcash,
        str_d_zeel: None,
        hash_algo: fields.tx_hash_algo.into(),
        sighash_suffix: fields.conf.sighash_suffix,
        read_by_library: false,
    })
}

/// Sign input 0 of `signer` over the cooperative branch of the taker-payment
/// redeem script with the supplied `sighash_type` (raw 32-bit value already
/// or'd with the fork id). Returns the raw DER signature; the trailing
/// sighash byte is added at script_sig assembly time.
pub(crate) fn sign_taker_payment_spend_input(
    signer: &TransactionInputSigner,
    taker_payment_redeem: &Script,
    keypair: &KeyPair,
    fields: &UtxoCoinFields,
    sighash_type: u32,
) -> Result<keys::Signature, String> {
    let digest = signer
        .signature_hash(
            DEFAULT_SWAP_VOUT,
            signer.inputs[DEFAULT_SWAP_VOUT].amount,
            taker_payment_redeem,
            fields.conf.signature_version,
            sighash_type,
        )
        .map_err(|e| e.to_string())?;
    keypair.private().sign(&digest).map_err(|e| e.to_string())
}

/// Build the cooperative-branch script_sig of a taker-payment spend. The
/// taker-payment script's inner cooperative body is
/// `OP_SIZE <32> OP_EQUALVERIFY OP_HASH160 <h(secret_hash)> OP_EQUALVERIFY
///  <taker_pub> OP_CHECKSIGVERIFY <maker_pub> OP_CHECKSIG`, fed by an outer
/// OP_IF whose ELSE arm runs cooperative spending. Stack contributions
/// (bottom→top): `maker_sig, taker_sig, maker_secret, OP_0 (selects ELSE)`.
/// The script is not OP_CHECKMULTISIG so no leading OP_0 stuffer.
/// CRD ch.16 R15/R18: each signature in the script-sig carries its own flag
/// byte. The maker always signs `ALL`; the taker's byte is `SINGLE` for
/// `Standard` and `ALL` for `WithBurn`/`NoFee` -- the two bytes differ for
/// `Standard`, so they MUST be supplied separately (a single shared byte,
/// the withdrawn pre-correction contract, cannot represent that case).
pub(crate) fn build_taker_payment_spend_cooperative_script_sig(
    maker_sig_der: &[u8],
    taker_sig_der: &[u8],
    maker_secret: &[u8],
    maker_sighash_byte: u8,
    taker_sighash_byte: u8,
    taker_payment_redeem: &Script,
) -> Bytes {
    let mut maker_sig = maker_sig_der.to_vec();
    maker_sig.push(maker_sighash_byte);
    let mut taker_sig = taker_sig_der.to_vec();
    taker_sig.push(taker_sighash_byte);
    Builder::default()
        .push_data(&maker_sig)
        .push_data(&taker_sig)
        .push_data(maker_secret)
        .push_opcode(Opcode::OP_0)
        .push_data(taker_payment_redeem)
        .into_script()
        .to_bytes()
}

/// Resolve the dex-fee P2PKH output for a given `DexFee::Standard`/`WithBurn`
/// fee-leg amount. CRD ch.16 R14 / chapter 08 R16 finding: the
/// fee-collection address MUST be derived from the active network's
/// `NetConfig::dex_fee_addr_raw_pubkey()`, passed in by the caller -- not
/// from the deprecated, netid-8762-fixed `common::DEX_FEE_ADDR_RAW_PUBKEY`
/// (chapter 29 §29.1.4's code-quality finding).
fn dex_fee_standard_output<T: UtxoCommonOps>(
    coin: &T,
    fee_sat: u64,
    dex_fee_addr_raw_pubkey: &[u8],
) -> Result<TransactionOutput, TxGenError> {
    let fee_address = address_from_raw_pubkey(
        dex_fee_addr_raw_pubkey,
        coin.as_ref().conf.pub_addr_prefix,
        coin.as_ref().conf.pub_t_addr_prefix,
        coin.as_ref().conf.checksum_type,
        coin.as_ref().conf.bech32_hrp.clone(),
        coin.addr_format().clone(),
    )
    .map_err(TxGenError::Other)?;
    Ok(TransactionOutput {
        value: fee_sat,
        script_pubkey: Builder::build_p2pkh(&fee_address.hash).to_bytes(),
    })
}

/// CRD ch.16 R20 — Build the burn-leg output of a `DexFee::WithBurn`
/// taker-payment-spend. `KmdOpReturn` carries the burned value in the
/// output's own value with a bare `OP_RETURN` script (no data push) -- the
/// same form as the legacy taker-fee burn output of chapter 08 R15B/R20.
/// `PreBurnAccount` produces a P2PKH paying the burn address.
fn build_burn_output<T: UtxoCommonOps>(
    coin: &T,
    burn_amount_sat: u64,
    destination: &DexFeeBurnDestination,
) -> Result<TransactionOutput, TxGenError> {
    match destination {
        DexFeeBurnDestination::KmdOpReturn => Ok(TransactionOutput {
            value: burn_amount_sat,
            script_pubkey: Builder::default().push_opcode(Opcode::OP_RETURN).into_bytes(),
        }),
        DexFeeBurnDestination::PreBurnAccount { burn_pubkey } => {
            let burn_address = address_from_raw_pubkey(
                burn_pubkey,
                coin.as_ref().conf.pub_addr_prefix,
                coin.as_ref().conf.pub_t_addr_prefix,
                coin.as_ref().conf.checksum_type,
                coin.as_ref().conf.bech32_hrp.clone(),
                coin.addr_format().clone(),
            )
            .map_err(TxGenError::Other)?;
            Ok(TransactionOutput {
                value: burn_amount_sat,
                script_pubkey: Builder::build_p2pkh(&burn_address.hash).to_bytes(),
            })
        },
    }
}

/// CRD ch.16 R14/R20 — the taker-payment-spend preimage's expected output
/// list and signature-hash type (R15) for a given `DexFee` variant. Shared
/// by the builder and the validator so the two sides can never independently
/// drift: R17 requires the maker to "re-derive the expected preimage
/// itself," which this makes literal.
fn taker_payment_spend_outputs<T: UtxoCommonOps>(
    coin: &T,
    dex_fee: &DexFee,
    taker_output_value: u64,
    spend_fee: u64,
    maker_script_pubkey: &Bytes,
    dex_fee_addr_raw_pubkey: &[u8],
) -> Result<(Vec<TransactionOutput>, u32), TxGenError> {
    match dex_fee {
        DexFee::Standard(amount) => {
            let dex_fee_sat = sat_from_big_decimal(&amount.to_decimal(), coin.as_ref().decimals)
                .map_err(|e| TxGenError::NumConversion(e.to_string()))?;
            let fee_out = dex_fee_standard_output(coin, dex_fee_sat, dex_fee_addr_raw_pubkey)?;
            Ok((vec![fee_out], SIGHASH_SINGLE_BASE | coin.as_ref().conf.fork_id))
        },
        DexFee::WithBurn {
            fee_amount,
            burn_amount,
            burn_destination,
        } => {
            let dex_fee_sat = sat_from_big_decimal(&fee_amount.to_decimal(), coin.as_ref().decimals)
                .map_err(|e| TxGenError::NumConversion(e.to_string()))?;
            let burn_sat = sat_from_big_decimal(&burn_amount.to_decimal(), coin.as_ref().decimals)
                .map_err(|e| TxGenError::NumConversion(e.to_string()))?;
            let maker_value = taker_output_value
                .checked_sub(dex_fee_sat)
                .and_then(|v| v.checked_sub(burn_sat))
                .and_then(|v| v.checked_sub(spend_fee))
                .ok_or(TxGenError::PrevOutputTooLow)?;
            let fee_out = dex_fee_standard_output(coin, dex_fee_sat, dex_fee_addr_raw_pubkey)?;
            let burn_out = build_burn_output(coin, burn_sat, burn_destination)?;
            let outs = vec![fee_out, burn_out, TransactionOutput {
                value: maker_value,
                script_pubkey: maker_script_pubkey.clone(),
            }];
            Ok((outs, SIGHASH_ALL_BASE | coin.as_ref().conf.fork_id))
        },
        DexFee::NoFee => {
            let maker_value = taker_output_value
                .checked_sub(spend_fee)
                .ok_or(TxGenError::PrevOutputTooLow)?;
            let outs = vec![TransactionOutput {
                value: maker_value,
                script_pubkey: maker_script_pubkey.clone(),
            }];
            Ok((outs, SIGHASH_ALL_BASE | coin.as_ref().conf.fork_id))
        },
    }
}

/// CRD ch.16 R14/R14A/R15/R20 — Taker builds the unsigned taker-payment-spend
/// preimage and partial-signs it. Output layout (fee-first, per variant):
///
/// - `Standard`: one output, the fee-collection P2PKH (`fee_sat`). Signed
///   `SINGLE` so the maker can append its own payout without invalidating
///   the signature (R18).
/// - `WithBurn`: three outputs, in order: fee-collection P2PKH, the R20 burn
///   output, then the maker payout. Signed `ALL`.
/// - `NoFee`: one output, the maker payout. Signed `ALL`.
pub async fn gen_taker_payment_spend_preimage<T>(
    coin: &T,
    args: &GenTakerPaymentSpendArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
    swap_unique_data: &[u8],
) -> GenPreimageResult<crate::utxo::utxo_standard::UtxoStandardCoin>
where
    T: UtxoCommonOps,
{
    let htlc_kp = get_htlc_key_pair_v2(coin, swap_unique_data).map_to_mm(TxGenError::Signing)?;
    let taker_payment_redeem = taker_payment_script(
        args.time_lock as u32,
        args.maker_secret_hash,
        args.taker_pub,
        args.maker_pub,
    )
    .map_to_mm(TxGenError::Other)?;
    let taker_output = args.taker_tx.outputs.get(DEFAULT_SWAP_VOUT).ok_or_else(|| {
        MmError::new(TxGenError::PrevTxIsNotValid(
            "taker-payment tx has no output 0".to_string(),
        ))
    })?;
    let spend_fee = get_v2_swap_spend_fee(coin, V2_SWAP_SPEND_TX_SIZE)
        .await
        .mm_err(|e| TxGenError::Rpc(e.to_string()))?;
    let maker_script_pubkey = output_script(args.maker_address, ScriptType::P2PKH).to_bytes();

    let (outputs, sighash_type) = taker_payment_spend_outputs(
        coin,
        args.dex_fee,
        taker_output.value,
        spend_fee,
        &maker_script_pubkey,
        args.dex_fee_addr_raw_pubkey,
    )
    .map_to_mm(|e| e)?;

    let signer = build_taker_payment_spend_preimage_tx(coin.as_ref(), args.taker_tx, outputs).map_to_mm(|e| e)?;
    let sig = sign_taker_payment_spend_input(&signer, &taker_payment_redeem, &htlc_kp, coin.as_ref(), sighash_type)
        .map_to_mm(TxGenError::Signing)?;
    Ok(TxPreimageWithSig {
        preimage: UtxoTxPreimage(signer),
        signature: sig,
    })
}

/// CRD ch.16 R17 — Maker validates the taker-payment-spend preimage's shape
/// (rebuilt exactly, no value tolerance) and the taker's partial signature.
pub async fn validate_taker_payment_spend_preimage<T>(
    coin: &T,
    gen_args: &GenTakerPaymentSpendArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
    preimage: &TxPreimageWithSig<crate::utxo::utxo_standard::UtxoStandardCoin>,
) -> ValidateTakerPaymentSpendPreimageResult
where
    T: UtxoCommonOps,
{
    let taker_output = gen_args.taker_tx.outputs.get(DEFAULT_SWAP_VOUT).ok_or_else(|| {
        MmError::new(ValidateTakerPaymentSpendPreimageError::InvalidPreimage(
            "taker-payment tx has no output 0".to_string(),
        ))
    })?;
    let spend_fee = get_v2_swap_spend_fee(coin, V2_SWAP_SPEND_TX_SIZE)
        .await
        .mm_err(|e| ValidateTakerPaymentSpendPreimageError::InternalError(e.to_string()))?;
    let maker_script_pubkey = output_script(gen_args.maker_address, ScriptType::P2PKH).to_bytes();

    let (expected_outputs, sighash_type) = taker_payment_spend_outputs(
        coin,
        gen_args.dex_fee,
        taker_output.value,
        spend_fee,
        &maker_script_pubkey,
        gen_args.dex_fee_addr_raw_pubkey,
    )
    .map_to_mm(|e| ValidateTakerPaymentSpendPreimageError::InternalError(format!("{:?}", e)))?;

    let signer = &with_spent_output_recorded(
        &preimage.preimage.0,
        taker_output,
        coin.as_ref().conf.consensus_branch_id,
    );

    if signer.inputs.len() != 1
        || signer.inputs[0].previous_output.hash != gen_args.taker_tx.hash()
        || signer.inputs[0].previous_output.index != DEFAULT_SWAP_VOUT as u32
        || signer.inputs[0].sequence != SEQUENCE_FINAL
    {
        return MmError::err(ValidateTakerPaymentSpendPreimageError::InvalidPreimage(
            "preimage input does not spend the taker-payment outpoint".to_string(),
        ));
    }
    if signer.version != coin.as_ref().conf.tx_version
        || signer.overwintered != coin.as_ref().conf.overwintered
        || signer.lock_time != 0
    {
        return MmError::err(ValidateTakerPaymentSpendPreimageError::InvalidPreimage(
            "preimage version/overwintered/lock_time does not match the expected transaction shape".to_string(),
        ));
    }
    // Exact equality on output count, order, every value and every script --
    // no value tolerance (R17). `TransactionOutput` derives `PartialEq`.
    if signer.outputs != expected_outputs {
        return MmError::err(ValidateTakerPaymentSpendPreimageError::InvalidPreimage(format!(
            "preimage outputs {:?} do not exactly match the expected {:?}",
            signer.outputs, expected_outputs
        )));
    }

    let taker_payment_redeem = taker_payment_script(
        gen_args.time_lock as u32,
        gen_args.maker_secret_hash,
        gen_args.taker_pub,
        gen_args.maker_pub,
    )
    .map_to_mm(ValidateTakerPaymentSpendPreimageError::InternalError)?;
    let digest = signer
        .signature_hash(
            DEFAULT_SWAP_VOUT,
            signer.inputs[DEFAULT_SWAP_VOUT].amount,
            &taker_payment_redeem,
            coin.as_ref().conf.signature_version,
            sighash_type,
        )
        .map_to_mm(|e| ValidateTakerPaymentSpendPreimageError::InvalidPreimage(e.to_string()))?;
    let ok = gen_args
        .taker_pub
        .verify(&digest, &preimage.signature)
        .map_to_mm(|e| ValidateTakerPaymentSpendPreimageError::InternalError(e.to_string()))?;
    if !ok {
        return MmError::err(ValidateTakerPaymentSpendPreimageError::InvalidPreimage(
            "taker signature does not verify against cooperative branch".to_string(),
        ));
    }
    Ok(())
}

/// CRD ch.16 R18 — For `Standard`, the maker first requires
/// `S + dust + fee_sat <= P`, then appends its own payout as output 1 (the
/// preimage carries the fee output alone, at output 0). For `WithBurn` and
/// `NoFee` the preimage already carries every output; the maker MUST NOT
/// add, remove, or change any of them. In every case the maker signs with
/// her HTLC key under the same sighash scheme the taker used, assembles the
/// cooperative-branch script_sig (revealing the maker secret) and
/// broadcasts.
pub async fn sign_and_broadcast_taker_payment_spend<T>(
    coin: &T,
    preimage: Option<&TxPreimageWithSig<crate::utxo::utxo_standard::UtxoStandardCoin>>,
    gen_args: &GenTakerPaymentSpendArgs<'_, crate::utxo::utxo_standard::UtxoStandardCoin>,
    secret: &[u8],
    swap_unique_data: &[u8],
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let preimage = match preimage {
        Some(p) => p,
        None => return TX_PLAIN_ERR!("UTXO sign_and_broadcast_taker_payment_spend requires Some(preimage)"),
    };
    let htlc_kp = try_tx_s!(get_htlc_key_pair_v2(coin, swap_unique_data));
    let taker_payment_redeem = try_tx_s!(taker_payment_script(
        gen_args.time_lock as u32,
        gen_args.maker_secret_hash,
        gen_args.taker_pub,
        gen_args.maker_pub,
    ));

    // CRD ch.16 R15: the taker's flag is SINGLE for `Standard`, ALL for
    // `WithBurn`/`NoFee`. R18: the maker's OWN signature is always ALL,
    // regardless of the taker's flag -- the two bytes differ for `Standard`.
    let (mut outputs, taker_sighash_type) = match gen_args.dex_fee {
        DexFee::Standard(ref amount) => {
            let taker_output = match gen_args.taker_tx.outputs.get(DEFAULT_SWAP_VOUT) {
                Some(o) => o,
                None => return TX_PLAIN_ERR!("taker-payment tx has no output 0"),
            };
            let dex_fee_sat = try_tx_s!(sat_from_big_decimal(&amount.to_decimal(), coin.as_ref().decimals));
            let spend_fee = try_tx_s!(get_v2_swap_spend_fee(coin, V2_SWAP_SPEND_TX_SIZE).await);
            let dust = coin.as_ref().dust_amount;
            let min_required = spend_fee.checked_add(dust).and_then(|v| v.checked_add(dex_fee_sat));
            let maker_value = match min_required {
                Some(min_required) if taker_output.value >= min_required => {
                    taker_output.value - spend_fee - dex_fee_sat
                },
                _ => return TX_PLAIN_ERR!("taker-payment value below spend fee + dust + dex fee"),
            };
            let maker_script_pubkey = output_script(gen_args.maker_address, ScriptType::P2PKH).to_bytes();
            let mut outs = preimage.preimage.0.outputs.clone();
            outs.push(TransactionOutput {
                value: maker_value,
                script_pubkey: maker_script_pubkey,
            });
            (outs, SIGHASH_SINGLE_BASE | coin.as_ref().conf.fork_id)
        },
        DexFee::WithBurn { .. } | DexFee::NoFee => {
            // For WithBurn / NoFee the preimage already contains the final output set;
            // the maker does not append anything.
            let outs = preimage.preimage.0.outputs.clone();
            (outs, SIGHASH_ALL_BASE | coin.as_ref().conf.fork_id)
        },
    };
    // Re-attach outputs onto a fresh signer so the maker's signature commits
    // to the final output set.
    let taker_payment_output = match gen_args.taker_tx.outputs.get(DEFAULT_SWAP_VOUT) {
        Some(output) => output,
        None => return TX_PLAIN_ERR!("taker-payment tx has no output 0"),
    };
    let signer = TransactionInputSigner {
        outputs: std::mem::take(&mut outputs),
        ..with_spent_output_recorded(
            &preimage.preimage.0,
            taker_payment_output,
            coin.as_ref().conf.consensus_branch_id,
        )
    };

    let maker_sighash_type = SIGHASH_ALL_BASE | coin.as_ref().conf.fork_id;
    let maker_sig = try_tx_s!(sign_taker_payment_spend_input(
        &signer,
        &taker_payment_redeem,
        &htlc_kp,
        coin.as_ref(),
        maker_sighash_type,
    ));

    let maker_sighash_byte = maker_sighash_type as u8;
    let taker_sighash_byte = taker_sighash_type as u8;
    let script_sig = build_taker_payment_spend_cooperative_script_sig(
        maker_sig.as_ref(),
        preimage.signature.as_ref(),
        secret,
        maker_sighash_byte,
        taker_sighash_byte,
        &taker_payment_redeem,
    );

    let signed_input = chain::TransactionInput {
        previous_output: signer.inputs[DEFAULT_SWAP_VOUT].previous_output,
        sequence: signer.inputs[DEFAULT_SWAP_VOUT].sequence,
        script_sig,
        script_witness: vec![],
    };
    let mut tx: UtxoTx = signer.clone().into();
    tx.inputs = vec![signed_input];
    tx.tx_hash_algo = coin.as_ref().tx_hash_algo;

    broadcast_v2_swap_spend(coin, tx).await
}

/// §15.5.14 — Poll the chain from `from_block` for any transaction spending
/// the taker-payment output. Polls every 10 seconds until `wait_until`
/// (unix seconds); returns the spending tx or `FindPaymentSpendError::Timeout`.
///
/// "Timed out" is answered only when the last read of the call was answered, with no spend found. A read that
/// failed ends the call at once with an undetermined error (see [`crate::swap_evidence::undetermined`]); it is
/// never repeated into "timed out". The text of the node error goes to the debug log only.
///
/// Under an adopted swap-evidence `policy` every read asks two servers, or the trusted node (CRD ch.51 R100): a
/// spend is answered only as two servers agree on it, and an undetermined read ends the call with the marker. A
/// spend that does not spend the payment at its first input is not a spend the steps can tell the kind of: the call
/// answers it as undetermined.
pub async fn find_taker_payment_spend_tx<T>(
    coin: &T,
    taker_payment: &UtxoTx,
    from_block: u64,
    wait_until: u64,
    policy: &SwapEvidencePolicy,
) -> MmResult<UtxoTx, FindPaymentSpendError>
where
    T: UtxoCommonOps,
{
    find_v2_payment_spend_tx(coin, taker_payment, "taker-payment", from_block, wait_until, policy).await
}

/// The search of [`find_taker_payment_spend_tx`] for the spend of the version-two maker payment, its output
/// [`DEFAULT_SWAP_VOUT`], on the same agreed path (claim care by chain time, step A2). Its kind is told by
/// [`is_maker_payment_refund_v2`] and the secret it carries.
pub async fn find_maker_payment_spend_tx<T>(
    coin: &T,
    maker_payment: &UtxoTx,
    from_block: u64,
    wait_until: u64,
    policy: &SwapEvidencePolicy,
) -> MmResult<UtxoTx, FindPaymentSpendError>
where
    T: UtxoCommonOps,
{
    find_v2_payment_spend_tx(coin, maker_payment, "maker-payment", from_block, wait_until, policy).await
}

/// The search of [`find_taker_payment_spend_tx`] for any version-two payment whose swap output is
/// [`DEFAULT_SWAP_VOUT`]; `payment_name` names the payment in the error of a payment without that output.
async fn find_v2_payment_spend_tx<T>(
    coin: &T,
    payment_tx: &UtxoTx,
    payment_name: &str,
    from_block: u64,
    wait_until: u64,
    policy: &SwapEvidencePolicy,
) -> MmResult<UtxoTx, FindPaymentSpendError>
where
    T: UtxoCommonOps,
{
    let output = payment_tx.outputs.get(DEFAULT_SWAP_VOUT).ok_or_else(|| {
        MmError::new(FindPaymentSpendError::InvalidInputTx(format!(
            "missing {payment_name} output 0"
        )))
    })?;
    let tx_hash = payment_tx.hash();
    let script_pubkey = output.script_pubkey.clone();
    let from_block_i64 = from_block as i64;
    let tx_hash_algo = coin.as_ref().tx_hash_algo;
    let servers = evidence_nodes(coin.as_ref(), policy);
    let payment = PaymentOutputs {
        tx_hash,
        spent_script_pubkey: script_pubkey.clone(),
    };

    poll_for_spend(
        wait_until,
        10.,
        || now_ms() / 1000,
        || async {
            let spent = match &servers {
                // No secret hash is known here, so no spend proves itself: the servers must agree.
                Some(servers) => {
                    agreed_output_spend(tx_hash_algo, policy, servers, &payment, DEFAULT_SWAP_VOUT, |_| false).await?
                },
                None => coin
                    .as_ref()
                    .rpc_client
                    .find_output_spend(
                        tx_hash,
                        &script_pubkey,
                        DEFAULT_SWAP_VOUT,
                        BlockHashOrHeight::Height(from_block_i64),
                    )
                    .compat()
                    .await
                    .map_err(|e| e.to_string())?,
            };
            spent.map(|spent| spend_at_first_input(spent, tx_hash_algo)).transpose()
        },
    )
    .await
}

/// The fixed reason of a spend of the payment that does not spend it at its first input.
const SPEND_NOT_AT_FIRST_INPUT: &str = "the spend of the payment does not spend it at its first input";

/// The transaction of a found spend, for the steps that read its first input (the refund shape of
/// [`is_taker_payment_refund_v2`] and the secret of [`extract_secret_v2`]). A spend that spends the payment at
/// another input is answered as undetermined, as the steps cannot tell its kind from the first input.
fn spend_at_first_input(spent: SpentOutputInfo, tx_hash_algo: TxHashAlgo) -> Result<UtxoTx, String> {
    if spent.input_index != 0 {
        return Err(crate::swap_evidence::undetermined(SPEND_NOT_AT_FIRST_INPUT, &[]));
    }
    let mut spend_tx = spent.spending_tx;
    spend_tx.tx_hash_algo = tx_hash_algo;
    Ok(spend_tx)
}

/// The fixed reason of a spend search whose read failed.
const SPEND_READ_FAILED: &str = "the read for the spend of the payment failed";

/// The polling of [`find_taker_payment_spend_tx`]: `read` answers `Ok(None)` when it asked its nodes and found
/// no spend. `now` is the clock in seconds.
async fn poll_for_spend<F, Fut>(
    wait_until: u64,
    poll_secs: f64,
    now: impl Fn() -> u64,
    mut read: F,
) -> MmResult<UtxoTx, FindPaymentSpendError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<UtxoTx>, String>>,
{
    loop {
        let now_secs = now();
        if now_secs > wait_until {
            return MmError::err(FindPaymentSpendError::Timeout {
                wait_until,
                now: now_secs,
            });
        }
        match read().await {
            Ok(Some(spend_tx)) => return Ok(spend_tx),
            Ok(None) => {},
            Err(e) => {
                debug!("find_output_spend error: {}", e);
                // An error that is already undetermined keeps its text; any other gets the fixed text.
                let text = if crate::swap_evidence::is_undetermined(&e) {
                    e
                } else {
                    crate::swap_evidence::undetermined(SPEND_READ_FAILED, &[])
                };
                return MmError::err(FindPaymentSpendError::Transport(text));
            },
        }
        Timer::sleep(poll_secs).await;
    }
}

#[test]
fn test_pubkey_from_script_sig() {
    let script_sig = Script::from("473044022071edae37cf518e98db3f7637b9073a7a980b957b0c7b871415dbb4898ec3ebdc022031b402a6b98e64ffdf752266449ca979a9f70144dba77ed7a6a25bfab11648f6012103ad6f89abc2e5beaa8a3ac28e22170659b3209fe2ddf439681b4b8f31508c36fa");
    let expected_pub = H264::from("03ad6f89abc2e5beaa8a3ac28e22170659b3209fe2ddf439681b4b8f31508c36fa");
    let actual_pub = pubkey_from_script_sig(&script_sig).unwrap();
    assert_eq!(expected_pub, actual_pub);

    let script_sig_err = Script::from("473044022071edae37cf518e98db3f7637b9073a7a980b957b0c7b871415dbb4898ec3ebdc022031b402a6b98e64ffdf752266449ca979a9f70144dba77ed7a6a25bfab11648f6012103ad6f89abc2e5beaa8a3ac28e22170659b3209fe2ddf439681b4b8f31508c36fa21");
    pubkey_from_script_sig(&script_sig_err).unwrap_err();

    let script_sig_err = Script::from("493044022071edae37cf518e98db3f7637b9073a7a980b957b0c7b871415dbb4898ec3ebdc022031b402a6b98e64ffdf752266449ca979a9f70144dba77ed7a6a25bfab11648f6012103ad6f89abc2e5beaa8a3ac28e22170659b3209fe2ddf439681b4b8f31508c36fa");
    pubkey_from_script_sig(&script_sig_err).unwrap_err();
}

// ch.51 R72A: htlc_hash160_comparator's whole job is to reproduce, from the
// swap's shared secret_hash alone, exactly what OP_HASH160(secret) computes
// on-chain when the real secret is later pushed. The tests below aren't
// exercisable through an integration test in this environment (every
// existing send/spend/extract test needs a live electrum connection), so
// they check the derivation directly -- most importantly, that it agrees
// with dhash160(secret) for a real secret, which is the property the whole
// fix depends on.
#[test]
fn test_htlc_hash160_comparator_20_byte_input_is_unchanged() {
    // dhash160 of the real secret used by test_extract_secret_finds_the_secret_against_a_32_byte_secret_hash below.
    let narrow = H160::from("2fb610d856c19fd57f2d0cffe8dff689074b3d8a");
    assert_eq!(htlc_hash160_comparator(&*narrow).unwrap(), narrow);
}

#[test]
fn test_htlc_hash160_comparator_32_byte_input_is_ripemd160_of_it() {
    let wide = sha256(&[7u8; 32]);
    let expected = ripemd160(wide.as_slice());
    assert_eq!(htlc_hash160_comparator(wide.as_slice()).unwrap(), expected);
}

#[test]
fn test_htlc_hash160_comparator_rejects_other_widths() {
    assert!(htlc_hash160_comparator(&[0u8; 19]).is_err());
    assert!(htlc_hash160_comparator(&[0u8; 21]).is_err());
    assert!(htlc_hash160_comparator(&[0u8; 33]).is_err());
    assert!(htlc_hash160_comparator(&[]).is_err());
}

/// The property the whole fix depends on: for a real secret, deriving the
/// comparator from R72's 32-byte alternate (`SHA-256(secret)`) must equal
/// `dhash160(secret)` -- exactly what `OP_HASH160(secret)` computes
/// on-chain when the real secret is pushed at spend time, regardless of
/// which algorithm ch.51 R71/R72 selected. If this property doesn't hold,
/// nothing built or checked with the 32-byte alternate is spendable by
/// anyone, which is the bug this fix closes.
#[test]
fn test_htlc_hash160_comparator_agrees_with_dhash160_of_the_real_secret() {
    let secret = [7u8; 32];
    let secret_hash_32 = sha256(&secret); // R72's alternate: SHA-256(secret)
    let derived = htlc_hash160_comparator(secret_hash_32.as_slice()).unwrap();
    assert_eq!(derived, dhash160(&secret));
}

#[test]
fn test_extract_secret_finds_the_secret_against_a_32_byte_secret_hash() {
    // Same real spend tx and secret as utxo_tests::test_extract_secret,
    // which confirms this raw tx's script_sig pushes this exact secret at
    // instruction index 1 and that dhash160(secret) is the 20-byte hash
    // embedded at that spend's origin (R71's default). This test checks the
    // other half of the same property (R72's 32-byte alternate): the same
    // observed spend must also extract successfully when the swap had
    // instead negotiated secret_hash = SHA-256(secret).
    let tx_hex = hex::decode("0100000001de7aa8d29524906b2b54ee2e0281f3607f75662cbc9080df81d1047b78e21dbc00000000d7473044022079b6c50820040b1fbbe9251ced32ab334d33830f6f8d0bf0a40c7f1336b67d5b0220142ccf723ddabb34e542ed65c395abc1fbf5b6c3e730396f15d25c49b668a1a401209da937e5609680cb30bff4a7661364ca1d1851c2506fa80c443f00a3d3bf7365004c6b6304f62b0e5cb175210270e75970bb20029b3879ec76c4acd320a8d0589e003636264d01a7d566504bfbac6782012088a9142fb610d856c19fd57f2d0cffe8dff689074b3d8a882103f368228456c940ac113e53dad5c104cf209f2f102a409207269383b6ab9b03deac68ffffffff01d0dc9800000000001976a9146d9d2b554d768232320587df75c4338ecc8bf37d88ac40280e5c").unwrap();
    let expected_secret = hex::decode("9da937e5609680cb30bff4a7661364ca1d1851c2506fa80c443f00a3d3bf7365").unwrap();
    let secret_hash_32 = sha256(&expected_secret);

    let extracted = extract_secret(secret_hash_32.as_slice(), &tx_hex).unwrap();
    assert_eq!(extracted, expected_secret);
}

#[cfg(test)]
mod refund_wait_tests {
    use super::*;

    #[test]
    fn spend_look_warning_carries_no_node_label() {
        let err = format!(
            "x.rs:1] {}",
            crate::swap_evidence::Undetermined {
                reason: crate::swap_evidence::UndeterminedReason::Disagree,
                per_node: vec![
                    ("a.example:50002".to_owned(), "Claimed".to_owned()),
                    ("b.example:50002".to_owned(), "NotSpent".to_owned()),
                ],
            }
            .to_err_string()
        );
        let text = spend_look_failed_text("BTC", &err);
        assert!(text.contains("BTC"), "the ticker is expected in the line");
        assert!(text.contains("the nodes disagree"), "the kind is expected in the line");
        assert!(!text.contains("a.example:50002"), "no node label may be in the line");
        assert!(!text.contains("b.example:50002"), "no node label may be in the line");
        let free = crate::swap_evidence::undetermined("srv.example:50002 refused", &["srv.example:50002"]);
        let text = spend_look_failed_text("BTC", &free);
        assert!(
            text.contains("BTC") && text.contains("undetermined"),
            "ticker and kind are expected"
        );
        assert!(!text.contains("srv.example"), "no server name may be in the line");
    }

    /// A refund as raw hex, long enough that quoting all of it would flood a log line.
    fn long_raw_refund_hex() -> String { "0400008085202f89".repeat(400) }

    #[test]
    fn a_non_final_rejection_of_a_coin_daemon_is_recognized_whatever_its_case() {
        for text in [
            "non-final (code 64)",
            "64: non-final",
            "JsonRpcError { request: \"sendrawtransaction\", error: Response(\"127.0.0.1:9332\", \
             Object({\"code\": Number(-26), \"message\": String(\"non-final\")})) }",
            "{\"result\":null,\"error\":{\"code\":-26,\"message\":\"non-final\"},\"id\":\"1\"}",
            "rpc error: Non-Final (code 64)",
            "NON-FINAL",
        ] {
            let quoted = non_final_rejection(text).unwrap_or_else(|| panic!("recognized: {text}"));
            assert!(quoted.to_lowercase().contains("non-final"), "{quoted}");
            assert!(
                text.contains(quoted.as_str()),
                "the node's own text is quoted: {quoted}"
            );
        }
    }

    #[test]
    fn a_non_final_rejection_relayed_by_an_electrum_server_is_recognized_and_quoted_around_the_marker() {
        let raw = long_raw_refund_hex();
        let text = format!(
            "utxo_common_tx.rs:1] JsonRpcError {{ client_info: \"coin: RIN\", request: \
             \"blockchain.transaction.broadcast\", error: Response(\"electrum1.example:50002\", \
             Object({{\"code\": Number(1), \"message\": String(\"the transaction was rejected by network \
             rules.\\n\\nnon-final (code 64)\\n[{raw}]\")}})) }} {raw}"
        );
        let quoted = non_final_rejection(&text).expect("recognized");
        assert!(quoted.contains("non-final (code 64)"), "{quoted}");
        assert!(quoted.contains("rejected by network"), "{quoted}");
        assert!(
            quoted.len() < 400,
            "the built transaction is not quoted: {} bytes",
            quoted.len()
        );

        let upper = text.replace("non-final", "Non-Final");
        assert!(non_final_rejection(&upper).is_some(), "the case does not matter");
    }

    #[test]
    fn a_rejection_that_is_not_non_final_is_not_recognized() {
        let raw = long_raw_refund_hex();
        for text in [
            "bad-txns-inputs-missingorspent".to_owned(),
            "{\"code\":-25,\"message\":\"bad-txns-inputs-missingorspent\"}".to_owned(),
            "insufficient fee".to_owned(),
            "min relay fee not met, 100 < 226 (code 66)".to_owned(),
            "mandatory-script-verify-flag-failed (Script failed an OP_CHECKLOCKTIMEVERIFY operation) (code 16)"
                .to_owned(),
            "non-BIP68-final (code 64)".to_owned(),
            format!("the transaction was rejected by network rules.\n\nbad-txns-inputs-missingorspent\n[{raw}]"),
            "every server is unreachable".to_owned(),
            String::new(),
        ] {
            assert_eq!(non_final_rejection(&text), None, "{text:.120}");
        }
    }

    fn empty_tx() -> UtxoTx { UtxoTx::default() }

    #[test]
    fn spend_search_with_every_read_failing_is_an_error_and_not_a_timeout() {
        let reads = std::cell::Cell::new(0u32);
        let err = common::block_on(poll_for_spend(
            u64::MAX,
            0.01,
            || 100,
            || {
                reads.set(reads.get() + 1);
                async { Err("node secret-host.example refused".to_owned()) }
            },
        ))
        .unwrap_err();
        match err.get_inner() {
            FindPaymentSpendError::Transport(text) => {
                assert!(crate::swap_evidence::is_undetermined(text));
                assert!(
                    !text.contains("secret-host.example"),
                    "no node text may be in the error"
                );
            },
            _ => panic!("a failed read is expected to be a transport error"),
        }
        assert_eq!(reads.get(), 1, "a failed read ends the call at once");
    }

    #[test]
    fn spend_search_keeps_the_undetermined_text_of_a_read() {
        let text = crate::swap_evidence::undetermined("the nodes disagree", &[]);
        let err = common::block_on(poll_for_spend(
            u64::MAX,
            0.01,
            || 100,
            || {
                let text = text.clone();
                async move { Err(text) }
            },
        ))
        .unwrap_err();
        assert!(matches!(err.get_inner(), FindPaymentSpendError::Transport(t) if t == &text));
    }

    #[test]
    fn spend_search_with_determined_nothing_found_times_out() {
        let clock = std::cell::Cell::new(100u64);
        let err = common::block_on(poll_for_spend(
            102,
            0.01,
            || {
                clock.set(clock.get() + 1);
                clock.get()
            },
            || async { Ok(None) },
        ))
        .unwrap_err();
        assert!(matches!(err.get_inner(), FindPaymentSpendError::Timeout { .. }));
    }

    #[test]
    fn spend_search_returns_a_found_spend() {
        let spend = common::block_on(poll_for_spend(
            u64::MAX,
            0.01,
            || 100,
            || async { Ok(Some(empty_tx())) },
        ));
        assert!(spend.is_ok());
    }

    const NOW: u64 = 1_700_000_000;

    #[test]
    fn wall_clock_wait_below_cap_is_not_floored() {
        // 5 minutes remaining (+1 s margin) must be returned as is, not raised to an hour.
        let r = refund_eligibility(NOW, NOW + 300, None);
        assert!(matches!(r, CanRefundHtlc::HaveToWait(301)));
    }

    #[test]
    fn wall_clock_wait_above_cap_is_capped_at_one_hour() {
        let r = refund_eligibility(NOW, NOW + 3 * 3600, None);
        assert!(matches!(r, CanRefundHtlc::HaveToWait(3600)));
    }

    #[test]
    fn mtp_wait_below_cap_is_not_floored() {
        // Wall clock is past the lock-time but the median is 5 minutes short of the P2SH lock-time.
        let r = refund_eligibility(NOW, NOW - 10, Some((1_000_300, 1_000_000)));
        assert!(matches!(r, CanRefundHtlc::HaveToWait(301)));
    }

    #[test]
    fn mtp_wait_above_cap_is_capped_at_one_hour() {
        let r = refund_eligibility(NOW, NOW - 10, Some((1_000_000 + 3 * 3600, 1_000_000)));
        assert!(matches!(r, CanRefundHtlc::HaveToWait(3600)));
    }

    #[test]
    fn past_lock_time_is_refundable() {
        let r = refund_eligibility(NOW, NOW - 10, Some((999_999, 1_000_000)));
        assert!(matches!(r, CanRefundHtlc::CanRefundNow));
    }

    /// The input script of the taker payment's timelock refund: `<signature> OP_1 <redeem script>`.
    fn refund_script_sig() -> Bytes {
        Builder::default()
            .push_data(&[0x42; 72])
            .push_opcode(Opcode::OP_1)
            .push_data(&[0xAA; 100])
            .into_script()
            .to_bytes()
    }

    /// The input script of the cooperative claim:
    /// `<maker signature> <taker signature> <secret> OP_0 <redeem script>`.
    fn claim_script_sig() -> Bytes {
        Builder::default()
            .push_data(&[0x42; 72])
            .push_data(&[0x43; 72])
            .push_data(&[0x33; 32])
            .push_opcode(Opcode::OP_0)
            .push_data(&[0xAA; 100])
            .into_script()
            .to_bytes()
    }

    fn spend_with(script_sig: Bytes) -> UtxoTx {
        let mut tx = UtxoTx::default();
        tx.inputs.push(chain::TransactionInput {
            script_sig,
            ..Default::default()
        });
        tx
    }

    /// The taker's refund of the taker payment is told by the structure of its input script.
    #[test]
    fn the_refund_path_of_the_taker_payment_is_recognized_by_its_script() {
        assert!(is_taker_payment_refund_v2(&spend_with(refund_script_sig())));
    }

    /// A claim, a spend without inputs, an empty or an unparsable input script is never told to be a refund.
    #[test]
    fn no_claim_or_unreadable_spend_is_taken_for_a_refund() {
        assert!(!is_taker_payment_refund_v2(&spend_with(claim_script_sig())));
        assert!(!is_taker_payment_refund_v2(&UtxoTx::default()));
        assert!(!is_taker_payment_refund_v2(&spend_with(Bytes::new())));
        // A push that claims more bytes than the script holds.
        assert!(!is_taker_payment_refund_v2(&spend_with(vec![0x4b, 0x01].into())));
    }

    /// The input script of `items`, each an encoded instruction.
    fn script_of(items: &[Vec<u8>]) -> Bytes { items.concat().into() }

    fn direct_push(data: &[u8]) -> Vec<u8> { Builder::default().push_data(data).into_bytes().to_vec() }

    /// CRD ch.15, the status note of 2026-12-30 at the end of §15.5 (t7): the item just below the redeem script
    /// decides, in any push form: true is the taker's refund, false the maker's claim; a script that does not read
    /// as pushes, or has fewer than two, is not the refund.
    #[test]
    fn x5_t7_the_taker_payment_refund_is_read_by_the_item_below_the_redeem_script() {
        let signature = direct_push(&[0x42; 72]);
        let redeem = direct_push(&[0xAA; 100]);
        let trues = [
            vec![Opcode::OP_1 as u8],
            direct_push(&[1]),
            direct_push(&[2]),
            vec![Opcode::OP_2 as u8],
            vec![Opcode::OP_1NEGATE as u8],
            direct_push(&[0x80, 0]),
        ];
        let falses = [
            vec![Opcode::OP_0 as u8],
            vec![Opcode::OP_PUSHDATA1 as u8, 0],
            direct_push(&[0]),
            direct_push(&[0x80]),
            direct_push(&[0, 0x80]),
        ];
        for (i, t) in trues.iter().enumerate() {
            let refund = script_of(&[signature.clone(), t.clone(), redeem.clone()]);
            assert!(
                is_taker_payment_refund_v2(&spend_with(refund)),
                "refund case: true form {i}"
            );
            // An item before the branch item does not count.
            let refund = script_of(&[signature.clone(), falses[0].clone(), t.clone(), redeem.clone()]);
            assert!(
                is_taker_payment_refund_v2(&spend_with(refund)),
                "refund case after a false item: true form {i}"
            );
        }
        for (i, f) in falses.iter().enumerate() {
            let claim = script_of(&[
                signature.clone(),
                direct_push(&[0x43; 72]),
                direct_push(&[0x33; 32]),
                f.clone(),
                redeem.clone(),
            ]);
            assert!(
                !is_taker_payment_refund_v2(&spend_with(claim)),
                "claim case: false form {i}"
            );
            let claim = script_of(&[signature.clone(), trues[0].clone(), f.clone(), redeem.clone()]);
            assert!(
                !is_taker_payment_refund_v2(&spend_with(claim)),
                "claim case below a true item: false form {i}"
            );
        }
        assert!(!is_taker_payment_refund_v2(&spend_with(claim_script_sig())));

        // The fallback: not a push, a truncated push, fewer than two pushes; with and without the secret.
        let not_a_push = vec![Opcode::OP_DUP as u8];
        for script in [
            script_of(&[signature.clone(), trues[0].clone(), not_a_push.clone(), redeem.clone()]),
            script_of(&[signature.clone(), direct_push(&[0x33; 32]), not_a_push, redeem.clone()]),
            script_of(&[signature.clone(), trues[0].clone(), vec![
                Opcode::OP_PUSHBYTES_75 as u8,
                1,
            ]]),
            script_of(&[trues[0].clone()]),
            script_of(&[direct_push(&[0x33; 32])]),
        ] {
            assert!(!is_taker_payment_refund_v2(&spend_with(script)));
        }
    }

    /// Claim care by chain time, step A2: a spend of the version-two maker payment is the maker's refund by its
    /// branch flags, in the order the maker payment's spends push them (signature, branch data, redeem script):
    /// outer true is the refund by lock time, outer false with inner false the refund with the taker's secret, outer
    /// false with inner true the taker's claim. Any push form of the flags counts; an unreadable script, or one with
    /// too few pushes for its branch, is not the refund.
    #[test]
    fn a2_the_maker_payment_refund_is_read_by_its_branch_flags() {
        let signature = direct_push(&[0x42; 72]);
        let redeem = direct_push(&[0xAA; 100]);
        let secret = direct_push(&[0x33; 32]);
        let trues = [vec![Opcode::OP_1 as u8], direct_push(&[1]), direct_push(&[0x80, 0])];
        let falses = [vec![Opcode::OP_0 as u8], direct_push(&[0]), direct_push(&[0x80])];
        for (i, t) in trues.iter().enumerate() {
            let by_lock_time = script_of(&[signature.clone(), t.clone(), redeem.clone()]);
            assert!(
                is_maker_payment_refund_v2(&spend_with(by_lock_time)),
                "lock time refund: form {i}"
            );
            for (j, f) in falses.iter().enumerate() {
                let claim = script_of(&[signature.clone(), secret.clone(), t.clone(), f.clone(), redeem.clone()]);
                assert!(!is_maker_payment_refund_v2(&spend_with(claim)), "claim: forms {i}, {j}");
            }
        }
        for (i, f) in falses.iter().enumerate() {
            for (j, g) in falses.iter().enumerate() {
                let with_secret = script_of(&[signature.clone(), secret.clone(), f.clone(), g.clone(), redeem.clone()]);
                assert!(
                    is_maker_payment_refund_v2(&spend_with(with_secret)),
                    "secret refund: forms {i}, {j}"
                );
            }
        }

        // The branch data the maker payment's spends build, with a signature in front and the redeem script after.
        let built = |data: Script| script_of(&[signature.clone(), data.to_bytes().take(), redeem.clone()]);
        let claim_data = Builder::default()
            .push_data(&[0x33; 32])
            .push_opcode(Opcode::OP_1)
            .push_opcode(Opcode::OP_0)
            .into_script();
        let secret_refund_data = Builder::default()
            .push_data(&[0x34; 32])
            .push_opcode(Opcode::OP_0)
            .push_opcode(Opcode::OP_0)
            .into_script();
        let lock_time_data = Builder::default().push_opcode(Opcode::OP_1).into_script();
        assert!(!is_maker_payment_refund_v2(&spend_with(built(claim_data))));
        assert!(is_maker_payment_refund_v2(&spend_with(built(secret_refund_data))));
        assert!(is_maker_payment_refund_v2(&spend_with(built(lock_time_data))));

        // Unreadable or too short: not the refund.
        for script in [
            Bytes::new(),
            vec![0x4b, 0x01].into(),
            script_of(&[falses[0].clone()]),
            script_of(&[
                signature.clone(),
                falses[0].clone(),
                vec![Opcode::OP_DUP as u8],
                redeem.clone(),
            ]),
            script_of(&[falses[0].clone(), redeem.clone()]),
        ] {
            assert!(!is_maker_payment_refund_v2(&spend_with(script)));
        }
        assert!(!is_maker_payment_refund_v2(&UtxoTx::default()));
    }

    /// The found spend of the funding at its input 0 with the input script of `items`.
    fn found_funding_spend(items: &[Vec<u8>]) -> Option<SpentOutputInfo> {
        Some(SpentOutputInfo {
            spending_tx: spend_with(script_of(items)),
            input_index: 0,
            spent_in_block: BlockHashOrHeight::Height(1),
        })
    }

    /// CRD ch.51 R100 and ch.15, the status note of 2026-12-30 at the end of §15.5 (t8): a funding spend proves
    /// itself only when its branches read as the refund with the secret and a push matches the funding's secret
    /// hash; a refund by lock time or a move into the taker payment that also pushes the secret proves nothing.
    #[test]
    fn x5_t8_a_funding_spend_proves_itself_only_by_the_secret_branch_and_a_matching_push() {
        let secret = [0x5a; 32];
        let signature = direct_push(&[0x42; 72]);
        let redeem = direct_push(&[0xAA; 100]);
        let op_0 = vec![Opcode::OP_0 as u8];
        let op_1 = vec![Opcode::OP_1 as u8];
        for hash in [dhash160(&secret).to_vec(), sha256(&secret).to_vec()] {
            let secret_refund = [
                signature.clone(),
                direct_push(&secret),
                op_0.clone(),
                op_0.clone(),
                redeem.clone(),
            ];
            assert!(funding_spend_proves_itself(&found_funding_spend(&secret_refund), &hash));

            let other_secret = [
                signature.clone(),
                direct_push(&[0x99; 32]),
                op_0.clone(),
                op_0.clone(),
                redeem.clone(),
            ];
            assert!(!funding_spend_proves_itself(&found_funding_spend(&other_secret), &hash));

            let timelock_with_secret = [signature.clone(), direct_push(&secret), op_1.clone(), redeem.clone()];
            assert!(!funding_spend_proves_itself(
                &found_funding_spend(&timelock_with_secret),
                &hash
            ));

            let cooperative_with_secret = [
                direct_push(&secret),
                signature.clone(),
                op_1.clone(),
                op_0.clone(),
                redeem.clone(),
            ];
            assert!(!funding_spend_proves_itself(
                &found_funding_spend(&cooperative_with_secret),
                &hash
            ));

            // The fallback with a matching push reads as the refund with the secret.
            let fallback = [
                signature.clone(),
                direct_push(&secret),
                vec![Opcode::OP_DUP as u8],
                redeem.clone(),
            ];
            assert!(funding_spend_proves_itself(&found_funding_spend(&fallback), &hash));

            assert!(!funding_spend_proves_itself(&None, &hash));
        }
        // A spend that does not have the named input proves nothing.
        let mut beyond = found_funding_spend(&[signature, direct_push(&secret), op_0.clone(), op_0, redeem]);
        if let Some(info) = beyond.as_mut() {
            info.input_index = 1;
        }
        assert!(!funding_spend_proves_itself(&beyond, dhash160(&secret).as_slice()));
    }
}

/// CRD ch.51 T91: the refusals of a transaction for its signatures (§51.6M, status note of 2026-12-29).
#[cfg(test)]
mod signature_refusal_tests {
    use super::*;

    /// A signed transaction in hex, as a server quotes it after the node's text.
    fn tx_hex() -> String { "0100000001e9a54be30d6481d6e4b9e943cfb8d7e7b908c6909d762c59f94b6b23533bbe32".repeat(4) }

    /// The error of a broadcast that an Electrum server refused with the node's `reason`, followed by the transaction.
    fn electrum_error(reason: &str) -> String {
        format!(
            "utxo_common_tx.rs:1] JsonRpcError {{ client_info: \"coin: RIN\", request: \
             \"blockchain.transaction.broadcast\", error: Response(\"electrum1.example:50002\", \
             Object({{\"code\": Number(1), \"message\": String(\"the transaction was rejected by network \
             rules.\\n\\n{reason}\\n[{}]\")}})) }}",
            tx_hex()
        )
    }

    /// The error of a broadcast that a native node refused with `reason`.
    fn native_error(reason: &str) -> String {
        format!(
            "utxo_common_tx.rs:1] JsonRpcError {{ client_info: \"coin: RIN\", request: \"sendrawtransaction\", \
             error: Response(\"127.0.0.1:9332\", Object({{\"code\": Number(-26), \"message\": String(\"{reason}\")}})) }}"
        )
    }

    /// The reasons of both groups, as a node gives them.
    fn reasons() -> Vec<(String, SignatureRefusal)> {
        let mut reasons: Vec<_> = SIGNATURE_TYPE_REASONS
            .iter()
            .map(|reason| (reason.to_string(), SignatureRefusal::SignatureType))
            .collect();
        for prefix in SCRIPT_FLAG_PREFIXES {
            for error in SIGNATURE_SCRIPT_ERRORS {
                reasons.push((format!("{prefix}{error})"), SignatureRefusal::Signature));
            }
        }
        reasons
    }

    #[test]
    fn t91_each_text_of_both_groups_is_matched_inside_a_server_error_and_a_node_error_in_any_case() {
        let reasons = reasons();
        assert_eq!(reasons.len(), 2 + 2 * 7);
        for (reason, group) in reasons {
            for text in [electrum_error(&reason), native_error(&reason)] {
                for text in [text.clone(), text.to_uppercase(), text.to_lowercase()] {
                    assert_eq!(signature_refusal(&text), Some(group), "{reason}");
                }
            }
        }
        // The texts as a node writes them.
        assert_eq!(
            signature_refusal(
                "mandatory-script-verify-flag-failed (Signature must be zero for failed CHECK(MULTI)SIG operation)"
            ),
            Some(SignatureRefusal::Signature)
        );
        assert_eq!(
            signature_refusal("non-mandatory-script-verify-flag (Signature must use SIGHASH_FORKID) (code 64)"),
            Some(SignatureRefusal::Signature)
        );
        assert_eq!(
            signature_refusal("Old-Style-Sig-Fork-Id (code 16)"),
            Some(SignatureRefusal::SignatureType)
        );
    }

    #[test]
    fn t91_a_refusal_for_another_reason_is_not_matched() {
        let not_after_the_prefix = format!(
            "{MANDATORY_SCRIPT_FLAG_PREFIX}Operation not valid with the current stack size); {SCRIPT_CHECKSIGVERIFY}"
        );
        let after_a_space = format!("{NON_MANDATORY_SCRIPT_FLAG_PREFIX} {SCRIPT_SIG_NULLFAIL})");
        let without_the_parenthesis = format!("mandatory-script-verify-flag-failed {SCRIPT_EVAL_FALSE}");
        for reason in [
            not_after_the_prefix,
            after_a_space,
            without_the_parenthesis,
            MANDATORY_SCRIPT_FLAG_PREFIX.to_owned(),
            NON_MANDATORY_SCRIPT_FLAG_PREFIX.to_owned(),
            "mandatory-script-verify-flag-failed (Script failed an OP_EQUALVERIFY operation)".to_owned(),
            "non-mandatory-script-verify-flag (Script failed an OP_EQUALVERIFY operation)".to_owned(),
            "mandatory-script-verify-flag-failed (Locktime requirement not satisfied)".to_owned(),
            "min relay fee not met, 200 < 1000".to_owned(),
            "mempool min fee not met, 226 < 704".to_owned(),
            "insufficient fee".to_owned(),
            "non-final (code 64)".to_owned(),
            "bad-txns-inputs-missingorspent".to_owned(),
            "sig-fork-id".to_owned(),
        ] {
            for text in [electrum_error(&reason), native_error(&reason), reason.clone()] {
                assert_eq!(signature_refusal(&text), None, "{reason}");
            }
        }
    }

    #[test]
    fn t91_the_phrases_are_built_from_the_group_and_the_ticker() {
        assert_eq!(
            SignatureRefusal::SignatureType.phrase("RIN"),
            "the node refused the signature type of the transaction; check fork_id and signature_version of RIN in \
             the coins file"
        );
        assert_eq!(
            SignatureRefusal::Signature.phrase("RIN"),
            "the node refused a signature of the transaction; if RIN needs another signature type, check fork_id \
             and signature_version of RIN in the coins file"
        );
    }

    #[test]
    fn t91_a_phrase_holds_no_part_of_the_server_text() {
        const HOST: &str = "leaky-host.example";
        const URL: &str = "https://leaky-host.example:50002/path";
        let tx = tx_hex();
        for (reason, group) in reasons() {
            let text = format!("{} at {HOST} ({URL}) {tx}", electrum_error(&reason));
            let refusal = signature_refusal(&text);
            assert_eq!(refusal, Some(group), "the refusal is not matched");
            let phrase = refusal.map(|refusal| refusal.phrase("RIN")).unwrap_or_default();
            assert!(!phrase.contains(HOST), "the phrase holds a part of the server text");
            assert!(!phrase.contains(URL), "the phrase holds a part of the server text");
            assert!(!phrase.contains(&tx), "the phrase holds a part of the server text");
            assert!(
                !phrase.contains(&tx[..16]),
                "the phrase holds a part of the server text"
            );
            assert!(!phrase.contains(&reason), "the phrase holds a part of the server text");
        }
    }
}
