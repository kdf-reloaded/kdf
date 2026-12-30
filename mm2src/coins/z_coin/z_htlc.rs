// historical milestone, first performed RICK/ZOMBIE swap
// dex fee - https://zombie.explorer.lordofthechains.com/tx/40bec29f268c349722a3228743e5c5b461cf16d124cddcfd2fc624fe895a0bdd
// maker payment - https://rick.explorer.dexstats.info/tx/9d36e95e5147450399895f0f248ac2e2de13382401c2986e134cc3d62bda738e
// taker payment - https://zombie.explorer.lordofthechains.com/tx/b248992e064fab579774c0479b04043091cf62f3975cb1664ea7d4f857ebe6f8
// taker payment spend - https://zombie.explorer.lordofthechains.com/tx/af6bb0f99f9a5a070a0c1f53d69e4189b0e9b68f9d66e69f201a6b6d9f93897e
// maker payment spend - https://rick.explorer.dexstats.info/tx/6a2dcc866ad75cebecb780a02320073a88bcf5e57ddccbe2657494e7747d591e

use super::ZCoin;
use crate::broadcast_watch::{hand_over_built, hand_over_outcome, is_electrum_refusal, outcome_of};
use crate::saved_fee::SaveSignedFee;
use crate::utxo::rpc_clients::{UtxoRpcClientEnum, UtxoRpcClientOps, UtxoRpcError};
use crate::utxo::utxo_common::payment_script;
use crate::utxo::{sat_from_big_decimal, UtxoAddressFormat};
use crate::z_coin::z_tx_addresses::AddressSide;
use crate::z_coin::z_tx_assembler::{AssemblerError, KdfP2shInput, TransparentSignature, TransparentSigner, TxAssembler};
use crate::z_coin::{z_tx_read, BuilderHeightError, SendOutputsErr, ZOutput, DEX_FEE_OVK};
use crate::{NumConversError, PrivKeyNotAllowed, TransactionEnum};
use bigdecimal::BigDecimal;
use common::log;
use derive_more::Display;
use futures::compat::Future01CompatExt;
use kdf_crypto::dhash160;
use keys::{Address, Public};
use mm2_err_handle::prelude::*;
use script::{Builder as ScriptBuilder, Opcode, Script};
use secp256k1::SecretKey;
use zcash_keys::encoding::encode_payment_address;
use zcash_primitives::transaction::fees::fixed::FeeRule as FixedFeeRule;
use zcash_primitives::transaction::Transaction as ZTransaction;
use zcash_protocol::consensus;
use zcash_protocol::memo::MemoBytes;
use zcash_protocol::value::Zatoshis as Amount;
use zcash_script::script::Code as ZCashScriptCode;
use zcash_transparent::address::Script as ZCashScript;
use zcash_transparent::bundle::{OutPoint as ZCashOutpoint, TxOut};

/// The pay-to-script-hash address of `redeem_script`, with the coin's configured prefixes (CRD ch.39
/// R39.8.9d3 (a), (c)). The payment to a swap's script lists it in `to`, and a spend or refund of that
/// payment lists it in `from`.
pub(crate) fn p2sh_address(coin: &ZCoin, redeem_script: &[u8]) -> Address {
    Address {
        prefix: coin.utxo_arc.conf.p2sh_addr_prefix,
        t_addr_prefix: coin.utxo_arc.conf.p2sh_t_addr_prefix,
        hash: dhash160(redeem_script).into(),
        checksum_type: coin.utxo_arc.conf.checksum_type,
        addr_format: UtxoAddressFormat::Standard,
        hrp: None,
    }
}

/// The swap fee address as a Sapling address with the coin's prefix, the form the wallet's own address
/// takes for `my_balance` (CRD ch.39 R39.8.9d3 (b)).
pub(crate) fn dex_fee_address_string(coin: &ZCoin) -> String {
    encode_payment_address(
        coin.z_fields.consensus_params.hrp_sapling_payment_address(),
        &coin.z_fields.dex_fee_addr,
    )
}

/// Sends HTLC output from the coin's my_z_addr
pub async fn z_send_htlc(
    coin: &ZCoin,
    time_lock: u32,
    my_pub: &Public,
    other_pub: &Public,
    secret_hash: &[u8],
    amount: BigDecimal,
) -> Result<ZTransaction, MmError<SendOutputsErr>> {
    let payment_script = payment_script(time_lock, secret_hash, my_pub, other_pub);
    let script_hash = dhash160(&payment_script);
    let htlc_address = p2sh_address(coin, &payment_script);

    let amount_sat = sat_from_big_decimal(&amount, coin.utxo_arc.decimals).mm_err(Into::into)?;
    let address = htlc_address.to_string();
    if let UtxoRpcClientEnum::Native(native) = coin.rpc_client() {
        native.import_address(&address, &address, false).compat().await.unwrap();
    }

    let htlc_script = ScriptBuilder::build_p2sh(&script_hash.into()).to_bytes().take();
    let htlc_output = TxOut::new(
        Amount::from_u64(amount_sat).map_err(|_| NumConversError::new("Invalid ZCash amount".into()))?,
        ZCashScript(ZCashScriptCode(htlc_script)),
    );

    let opret_script = ScriptBuilder::default()
        .push_opcode(Opcode::OP_RETURN)
        .push_data(&payment_script)
        .into_bytes()
        .take();
    let op_return_out = TxOut::new(Amount::ZERO, ZCashScript(ZCashScriptCode(opret_script)));
    // The script's address is the one address the payment names; the data-carrier output is not an
    // address (R39.8.9d3 (a)). The entry is written inside `send_outputs`, once the transaction is built.
    let mm_tx = coin
        .send_outputs(vec![htlc_output, op_return_out], vec![], vec![(
            AddressSide::To,
            address,
        )])
        .await?;

    Ok(mm_tx)
}

/// Sends HTLC output from the coin's my_z_addr
pub async fn z_send_dex_fee(
    coin: &ZCoin,
    amount: BigDecimal,
    uuid: &[u8],
) -> Result<ZTransaction, MmError<SendOutputsErr>> {
    let dex_fee_out = dex_fee_output(coin, amount, uuid)?;
    let tx = coin
        .send_outputs(vec![], vec![dex_fee_out], dex_fee_addresses(coin))
        .await?;

    Ok(tx)
}

/// [`z_send_dex_fee`], signed once and saved before it is broadcast (CRD ch.51 R27): the built transaction is
/// handed to `save` and broadcast only once the swap has saved it. A save that fails broadcasts nothing.
pub async fn z_send_dex_fee_saved_first(
    coin: &ZCoin,
    amount: BigDecimal,
    uuid: &[u8],
    save: SaveSignedFee,
) -> Result<ZTransaction, MmError<SendOutputsErr>> {
    let dex_fee_out = dex_fee_output(coin, amount, uuid)?;
    coin.send_outputs_saving(vec![], vec![dex_fee_out], dex_fee_addresses(coin), Some(save))
        .await
}

/// Broadcasts the DEX fee a swap saved, again, and signs nothing (CRD ch.51 R27); see
/// [`ZCoin::broadcast_saved_send`].
pub async fn z_broadcast_saved_dex_fee(coin: &ZCoin, tx_bytes: &[u8]) -> Result<ZTransaction, MmError<SendOutputsErr>> {
    coin.broadcast_saved_send(tx_bytes, dex_fee_addresses(coin)).await
}

/// The shielded output of a DEX fee of `amount`, whose memo is the swap's `uuid`.
fn dex_fee_output(coin: &ZCoin, amount: BigDecimal, uuid: &[u8]) -> Result<ZOutput, MmError<SendOutputsErr>> {
    let dex_fee_amount = sat_from_big_decimal(&amount, coin.utxo_arc.decimals).mm_err(Into::into)?;
    Ok(ZOutput {
        to_addr: coin.z_fields.dex_fee_addr.clone(),
        amount: Amount::from_u64(dex_fee_amount).map_err(|_| NumConversError::new("Invalid ZCash amount".into()))?,
        viewing_key: Some(DEX_FEE_OVK),
        memo: Some(MemoBytes::from_bytes(uuid).expect("uuid length < 512")),
    })
}

/// The address a DEX fee names: the fee address, in the Sapling form with the coin's prefix (R39.8.9d3 (b)).
fn dex_fee_addresses(coin: &ZCoin) -> Vec<(AddressSide, String)> {
    vec![(AddressSide::To, dex_fee_address_string(coin))]
}

#[derive(Debug, Display)]
#[allow(clippy::large_enum_variant, clippy::upper_case_acronyms)]
pub enum ZP2SHSpendError {
    Assembler(AssemblerError),
    PrivKeyNotAllowed(PrivKeyNotAllowed),
    Rpc(UtxoRpcError),
    #[display(fmt = "{}", _0)]
    BuilderHeight(BuilderHeightError),
    #[display(fmt = "Invalid ZCash HTLC payment transaction: {}", _0)]
    InvalidPaymentTx(String),
    #[display(fmt = "{:?} {}", _0, _1)]
    TxRecoverable(TransactionEnum, String),
}

impl From<AssemblerError> for ZP2SHSpendError {
    fn from(err: AssemblerError) -> ZP2SHSpendError { ZP2SHSpendError::Assembler(err) }
}

impl From<PrivKeyNotAllowed> for ZP2SHSpendError {
    fn from(err: PrivKeyNotAllowed) -> Self { ZP2SHSpendError::PrivKeyNotAllowed(err) }
}

impl From<BuilderHeightError> for ZP2SHSpendError {
    fn from(err: BuilderHeightError) -> ZP2SHSpendError { ZP2SHSpendError::BuilderHeight(err) }
}

impl From<UtxoRpcError> for ZP2SHSpendError {
    fn from(rpc: UtxoRpcError) -> ZP2SHSpendError { ZP2SHSpendError::Rpc(rpc) }
}

impl ZP2SHSpendError {
    #[inline]
    pub fn get_tx(&self) -> Option<TransactionEnum> {
        match self {
            ZP2SHSpendError::TxRecoverable(ref tx, _) => Some(tx.clone()),
            _ => None,
        }
    }
}

/// The identifier of `tx` in the usual display byte order.
fn txid_hex(tx: &ZTransaction) -> String { format!("{:?}", z_tx_read::txid_display(tx)) }

/// Spends P2SH output 0 to the coin's my_z_addr
pub async fn z_p2sh_spend(
    coin: &ZCoin,
    p2sh_tx: ZTransaction,
    tx_locktime: u32,
    input_sequence: u32,
    redeem_script: Script,
    script_data: Script,
    htlc_privkey: &[u8],
) -> Result<ZTransaction, MmError<ZP2SHSpendError>> {
    // The same single height authority the ordinary shielded send path uses, so a spend or refund
    // can never be born expired because its height came from a different source (R39.11.11).
    let target_height = coin
        .builder_target_height()
        .await
        .mm_err(ZP2SHSpendError::BuilderHeight)?;
    let ticker = &coin.as_ref().conf.ticker;
    let payment_txid = txid_hex(&p2sh_tx);
    log::info!(
        "{}: HTLC spend of payment {}: the builder's target height is {}",
        ticker,
        payment_txid,
        target_height
    );
    let mut assembler = TxAssembler::new(
        coin.z_fields.consensus_params.clone(),
        target_height.into(),
        sapling::Anchor::empty_tree(),
    );
    assembler.set_lock_time(tx_locktime);

    // The address of the script this input spends (R39.8.9d3 (c)), from the redeem script the input carries.
    let spent_script_address = p2sh_address(coin, &redeem_script).to_string();

    let secp_secret = SecretKey::from_slice(htlc_privkey)
        .map_err(|e| MmError::new(ZP2SHSpendError::InvalidPaymentTx(e.to_string())))?;
    let signer: TransparentSigner = Box::new(move |sighash: &[u8; 32]| {
        let secp = secp256k1::Secp256k1::signing_only();
        let message = secp256k1::Message::from_digest(*sighash);
        Ok(TransparentSignature {
            der: secp.sign_ecdsa(&message, &secp_secret).serialize_der().to_vec(),
            public_key: secp256k1::PublicKey::from_secret_key(&secp, &secp_secret)
                .serialize()
                .to_vec(),
        })
    });

    let outpoint = ZCashOutpoint::new(*p2sh_tx.txid().as_ref(), 0);
    let tx_out = p2sh_tx
        .transparent_bundle()
        .and_then(|bundle| bundle.vout.first())
        .cloned()
        .or_mm_err(|| ZP2SHSpendError::InvalidPaymentTx("transparent output 0 is missing".to_owned()))?;
    assembler.add_kdf_p2sh_input(KdfP2shInput {
        outpoint,
        coin: tx_out,
        redeem_script: redeem_script.to_vec(),
        script_data: script_data.to_vec(),
        sequence: input_sequence,
        signer,
    });
    // The coin's one fixed fee, the same value the estimates before the swap report (CRD ch.08).
    let fee_sat = coin.get_fixed_tx_fee_sat().await.mm_err(ZP2SHSpendError::Rpc)?;
    let fee = Amount::from_u64(fee_sat).map_err(|_| {
        MmError::new(ZP2SHSpendError::InvalidPaymentTx(format!(
            "invalid spend fee {fee_sat}"
        )))
    })?;
    let payment_value = p2sh_tx
        .transparent_bundle()
        .and_then(|bundle| bundle.vout.first())
        .map(TxOut::value)
        // CRD ch.60 R60.6.4: a spend whose fee is not smaller than the HTLC value is refused.
        .and_then(|value| if value > fee { value - fee } else { None })
        .or_mm_err(|| ZP2SHSpendError::InvalidPaymentTx("output 0 cannot cover the swap spend fee".to_owned()))?;
    assembler.add_sapling_output(None, coin.z_fields.my_z_addr.clone(), payment_value, MemoBytes::empty());

    log::info!(
        "{}: HTLC spend of payment {}: building the transaction",
        ticker,
        payment_txid
    );
    let zcash_tx = assembler
        .build(
            crate::z_coin::os_rng(),
            &[],
            &coin.z_fields.z_tx_prover,
            &coin.z_fields.z_tx_prover,
            &FixedFeeRule::non_standard(fee),
        )
        .map_to_mm(ZP2SHSpendError::from)?;

    // Recorded when the transaction is built, as a withdrawal's recipient is: a spend spends no wallet
    // note and shows up only once mined, and a refused broadcast leaves a harmless entry that the scan
    // removes after the expiry height (R39.8.9d2 (c)).
    coin.record_tx_addresses(&zcash_tx, &[(AddressSide::From, spent_script_address)]);

    let mut tx_buffer = Vec::with_capacity(1024);
    zcash_tx
        .write(&mut tx_buffer)
        .map_err(|e| MmError::new(ZP2SHSpendError::InvalidPaymentTx(e.to_string())))?;
    // The transaction the builder produced is returned as it is: re-reading its bytes through the
    // shared UTXO parser would give the Zcash-transaction arm a UTXO-transaction one and the version
    // coverage of that parser (R39.11.14, R39.11.16a(b)).
    let spend_txid = txid_hex(&zcash_tx);
    log::info!(
        "{}: HTLC spend of payment {}: broadcasting transaction {}",
        ticker,
        payment_txid,
        spend_txid
    );
    // CRD ch.51 R114: the built transaction and the outcome of its broadcast are handed to a recovery attempt that is
    // scoped around this send. A light-wallet server is sent to through its typed call, which tells its refusal; the
    // result is the one the plain call answers.
    hand_over_built(|| zcash_tx.clone().into()).await;
    let (sent, refused) = match coin.rpc_client() {
        UtxoRpcClientEnum::LightWalletD(client) => client.send_raw_transaction_typed(tx_buffer.into()).await,
        client => {
            let sent = client.send_raw_transaction(tx_buffer.into()).compat().await;
            let refused = is_electrum_refusal(client, &sent);
            (sent, refused)
        },
    };
    hand_over_outcome(|| outcome_of(&sent, refused));
    match sent {
        Ok(_) => log::info!(
            "{}: HTLC spend of payment {}: transaction {} was broadcast",
            ticker,
            payment_txid,
            spend_txid
        ),
        Err(e) => {
            log::info!(
                "{}: HTLC spend of payment {}: broadcasting transaction {} failed: {}",
                ticker,
                payment_txid,
                spend_txid,
                e
            );
            return Err(ZP2SHSpendError::TxRecoverable(zcash_tx.into(), e.to_string()).into());
        },
    };

    Ok(zcash_tx)
}
