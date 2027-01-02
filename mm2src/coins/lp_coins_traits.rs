use super::*;
use crate::claim_fee_limit::ClaimFeeLimit;
use crate::utxo::utxo_common::SignatureRefusal;
use keys::Public;

/// The answer of [`SwapOps::check_payment_pays_htlc`].
#[derive(Clone, Debug, PartialEq)]
pub enum HtlcPaymentCheck {
    /// Output 0 of the payment pays the script rebuilt from the given keys.
    Pays,
    /// The payment was read, and it pays another script. `payment_id` is its transaction id in display order.
    PaysAnotherScript { payment_id: String },
}

/// The raised gas limit a legacy claim is sent with when it is sent again (CRD ch.51 §51.6L R130 item 10): the
/// claim's normal gas limit times 1.5, 2 or 3, rounded up to a whole unit of gas. The first claim of a swap keeps
/// the normal limit and is not sent through this type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimGasStep {
    /// Resend attempt 1 of a run: 1.5 times the normal limit, rounded up.
    OneAndAHalf,
    /// Resend attempt 2 of a run: 2 times the normal limit.
    Double,
    /// Resend attempt 3 of a run, and the cap: 3 times the normal limit.
    Triple,
}

impl ClaimGasStep {
    /// The cap, three times the normal limit: the highest a resend uses, and the limit of a manual recovery that
    /// sends a recorded claim again (CRD ch.51 R135 item 4, R139).
    pub const CAP: ClaimGasStep = ClaimGasStep::Triple;

    /// The step of resend attempt `attempt` of a run, counted from 1. An attempt past the third stays at the cap.
    pub fn for_resend(attempt: u32) -> ClaimGasStep {
        match attempt {
            0 | 1 => ClaimGasStep::OneAndAHalf,
            2 => ClaimGasStep::Double,
            _ => ClaimGasStep::Triple,
        }
    }

    /// The gas limit of this step for a claim whose normal limit is `normal`.
    pub fn limit(self, normal: u64) -> u64 {
        match self {
            ClaimGasStep::OneAndAHalf => normal.saturating_mul(3).div_ceil(2),
            ClaimGasStep::Double => normal.saturating_mul(2),
            ClaimGasStep::Triple => normal.saturating_mul(3),
        }
    }
}

/// Which side of a legacy swap sends a claim: the maker claims the taker payment, the taker claims the maker
/// payment (CRD ch.51 R30, R31).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyClaimant {
    Maker,
    Taker,
}

/// A legacy claim whose fee [`SwapOps::replace_pending_legacy_claim`] raises (plan
/// `legacy-claim-finality-and-fee-raise`, part 3): the inputs of the claim as
/// [`SwapOps::send_maker_spends_taker_payment`] and [`SwapOps::send_taker_spends_maker_payment`] take them, the
/// variants of the claim the swap's run holds, and what the cap of the fee is computed from.
pub struct PendingClaimReplacement<'a> {
    pub claimant: LegacyClaimant,
    pub payment_tx: &'a [u8],
    pub time_lock: u32,
    pub other_pub: &'a [u8],
    pub secret: &'a [u8],
    pub htlc_privkey: &'a [u8],
    pub swap_contract_address: &'a Option<BytesJson>,
    /// The bytes of every variant of the claim the run holds, oldest first; the last one is the newest.
    pub variants: &'a [Vec<u8>],
    /// The bytes of the first variant of the claim: the claim the swap's events record, also after a restart, or in
    /// a run the claim sent again after a claim that was mined and failed. Its worst-case fee sets the default cap of a
    /// token's replacement.
    pub first_variant: &'a [u8],
    /// The bytes of the last replacement the nodes refused for its fee, when the last attempt ended so: the next
    /// replacement is raised from its fee instead of the fee of the pending variant.
    pub fee_floor: Option<&'a [u8]>,
    /// The minimum the nodes named when they last refused a variant of the claim for its fee, as a rate in base units
    /// per kilobyte: the next replacement pays at least that rate. Only a UTXO coin reads it (plan part 4).
    pub named_min_rate: Option<u64>,
    /// The amount the claim takes, in units of the claimed coin.
    pub claimed_amount: &'a BigDecimal,
}

/// What [`SwapOps::replace_pending_legacy_claim`] did.
#[derive(Debug)]
pub enum ClaimReplacement {
    /// A replacement with a higher fee was sent, or a node answered that it holds its bytes already.
    Sent {
        tx: TransactionEnum,
        /// The nonce of the replacement, which is the one of the claim it replaces; `None` for a coin whose
        /// transactions carry no nonce (a UTXO coin, whose replacement spends the same payment output instead).
        nonce: Option<u64>,
        /// The fee of the replacement, in words.
        fee: String,
    },
    /// A variant of the claim is mined, successful or failed: nothing was sent. The swap reads that variant from now
    /// on.
    Mined(TransactionEnum),
    /// No node knows a variant of the claim, and the address's pending nonce count is past the claim's nonce, so
    /// another transaction may hold it: nothing was sent, and the swap sends a new claim through its ordinary send.
    NonceTaken,
    /// The replacement would cost more than the cap allows, and a replacement at the cap would not be enough for the
    /// nodes: it was not sent. The next raise on the schedule computes everything again, on every coin.
    AtCap {
        /// Whether a node answered a broadcast of this attempt before: it refused a cheaper replacement for its fee.
        node_answered: bool,
    },
    /// Every node refused the replacement for its fee: nothing was sent. The refused transaction `tx` is the fee floor
    /// of the next attempt; `named_min_rate` is the minimum the refusal named
    /// ([`PendingClaimReplacement::named_min_rate`]), `None` when it named none and on a coin that does not read it.
    RefusedForFee {
        tx: TransactionEnum,
        named_min_rate: Option<u64>,
    },
    /// The wallet's own record shows the output of a variant of the claim spent by another transaction of the node
    /// (plan `legacy-claim-finality-and-fee-raise`, part 4): nothing was sent, as a replacement would be refused or
    /// would make that transaction unconfirmable, and the scheduled raises of this run end. The spending transaction
    /// carries the claim.
    OutputSpent,
    /// The pending claim cannot be replaced: it does not signal that it can be, a node answered so, or it is a claim
    /// of another shape than the one this node builds (part 4). Nothing was sent, and the scheduled raises of this run
    /// end.
    NotReplaceable {
        /// Whether a node answered so to a broadcast of a replacement.
        node_answered: bool,
    },
    /// The nodes answered the broadcast of a replacement and did not take it, for another reason than its fee; the
    /// next attempt comes at its time. The text names no node. Only a UTXO coin answers so (part 4).
    NotTaken(String),
    /// The nodes refused the replacement for its signatures (CRD ch.51 §51.6M, status note of 2026-12-30, item 2):
    /// nothing was sent, and the next attempt comes at its time. `refusal` is the group of the refusal; no text of a
    /// node is kept. Only a UTXO coin answers so (part 4).
    RefusedForSignatures {
        refusal: SignatureRefusal,
        /// The first replacement of the attempt when the nodes refused it for its fee: the fee floor of the next
        /// attempt, as in [`ClaimReplacement::RefusedForFee`]; `None` otherwise.
        fee_floor: Option<TransactionEnum>,
        /// The minimum that refusal named, in base units per kilobyte; `None` without such a refusal.
        named_min_rate: Option<u64>,
    },
    /// Nothing was sent for another reason, such as a variant whose state could not be read or a node answer that
    /// the nonce is too low; the next attempt comes at its time. The text names no node.
    NotSent(String),
}

/// Swap operations (mostly based on the Hash/Time locked transactions implemented by coin wallets).
#[async_trait]
pub trait SwapOps {
    fn send_taker_fee(&self, dex_fee: &DexFee, fee_addr: &[u8], uuid: &[u8]) -> TransactionFut;

    /// The taker fee of [`SwapOps::send_taker_fee`], with its bytes saved before they are broadcast (CRD ch.51 R27).
    /// The coin builds and signs the fee as `send_taker_fee` does, calls `save` with the signed bytes, and broadcasts
    /// only once `save` has answered `Ok`; when it answers an error, nothing is broadcast and the send ends with an
    /// error. A coin that signs again within the same send (the UTXO retry at a raised fee rate) calls `save` again
    /// before that broadcast. After the broadcast the coin does whatever `send_taker_fee` does after it, and the
    /// answer is the fee transaction as `send_taker_fee` answers it.
    ///
    /// The coin keeps the inputs of the fee away from its other sends from their selection until the broadcast has
    /// been answered, as `send_taker_fee` does, and a refused broadcast frees them as it does there.
    ///
    /// `None` says that the coin does not support it, which is the default: the swap then sends its fee through
    /// `send_taker_fee`, as before.
    async fn send_taker_fee_saved_first(
        &self,
        _dex_fee: &DexFee,
        _fee_addr: &[u8],
        _uuid: &[u8],
        _save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        None
    }

    /// Broadcasts again the taker fee whose bytes `tx_bytes` a fee step saved through
    /// [`SwapOps::send_taker_fee_saved_first`] (CRD ch.51 R27). Nothing is signed. The coin first asks the chain for
    /// the transaction by its id; a transaction the chain shows, mined or waiting, counts as sent and is not
    /// broadcast. Otherwise it broadcasts the bytes; an answer that means "already known" or "already in a block"
    /// counts as sent, and after any other error the chain is asked once more. Then the coin does what it does after
    /// the broadcast of a new fee, and answers the fee transaction. An error says that the transaction was not
    /// sent and can be sent no more in this swap. An EVM coin also answers an error that keeps the transaction, when
    /// it can still be mined and no node was seen to hold it; the fee step follows that transaction as the one of a
    /// new fee (CRD ch.51 §51.6M R140).
    ///
    /// `None` says that the coin cannot broadcast a saved fee, which is the default. The swap then ends its fee step
    /// with a failure: it never signs a second fee.
    async fn broadcast_saved_taker_fee(&self, _tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        None
    }

    fn send_maker_payment(
        &self,
        time_lock: u32,
        maker_pub: &[u8],
        taker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut;

    fn send_taker_payment(
        &self,
        time_lock: u32,
        taker_pub: &[u8],
        maker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut;

    /// [`SwapOps::send_maker_payment`] for a swap machine that holds the block lock figure of the payment (CRD ch.18
    /// R18.11.83). A coin whose payment lock is a block count takes the figure from `lock`; every other coin ignores
    /// it, which is the default.
    #[allow(clippy::too_many_arguments)]
    fn send_maker_payment_with_block_lock(
        &self,
        _lock: PaymentBlockLock,
        time_lock: u32,
        maker_pub: &[u8],
        taker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        self.send_maker_payment(
            time_lock,
            maker_pub,
            taker_pub,
            secret_hash,
            amount,
            swap_contract_address,
        )
    }

    /// [`SwapOps::send_taker_payment`] with the block lock figure of the payment; see
    /// [`SwapOps::send_maker_payment_with_block_lock`].
    #[allow(clippy::too_many_arguments)]
    fn send_taker_payment_with_block_lock(
        &self,
        _lock: PaymentBlockLock,
        time_lock: u32,
        taker_pub: &[u8],
        maker_pub: &[u8],
        secret_hash: &[u8],
        amount: BigDecimal,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        self.send_taker_payment(
            time_lock,
            taker_pub,
            maker_pub,
            secret_hash,
            amount,
            swap_contract_address,
        )
    }

    fn send_maker_spends_taker_payment(
        &self,
        taker_payment_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut;

    fn send_taker_spends_maker_payment(
        &self,
        maker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut;

    /// The legacy claim of the counterparty's payment, sent again with the raised gas limit of `step` (CRD ch.51
    /// §51.6L R130 item 10): `Maker` sends the claim of [`SwapOps::send_maker_spends_taker_payment`], `Taker` the
    /// claim of [`SwapOps::send_taker_spends_maker_payment`], with the same arguments. Only the gas limit differs; the
    /// gas price follows the coin's price rule unchanged.
    ///
    /// The default ignores `step` and sends the normal claim: a coin whose claim carries no gas limit has nothing to
    /// raise. A coin whose claim carries one overrides this and [`SwapOps::legacy_claim_gas_limit`].
    #[allow(clippy::too_many_arguments)]
    fn send_legacy_claim_at_gas_step(
        &self,
        claimant: LegacyClaimant,
        payment_tx: &[u8],
        time_lock: u32,
        other_pub: &[u8],
        secret: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
        _step: ClaimGasStep,
    ) -> TransactionFut {
        match claimant {
            LegacyClaimant::Maker => self.send_maker_spends_taker_payment(
                payment_tx,
                time_lock,
                other_pub,
                secret,
                htlc_privkey,
                swap_contract_address,
            ),
            LegacyClaimant::Taker => self.send_taker_spends_maker_payment(
                payment_tx,
                time_lock,
                other_pub,
                secret,
                htlc_privkey,
                swap_contract_address,
            ),
        }
    }

    /// The gas limit [`SwapOps::send_legacy_claim_at_gas_step`] uses at `step`, for the log line of a claim sent
    /// again (CRD ch.51 R130 item 8). `None` for a coin whose claim carries no gas limit, which is the default.
    fn legacy_claim_gas_limit(&self, _step: ClaimGasStep) -> Option<u64> { None }

    /// Whether this coin's legacy claim is a UTXO-based transaction whose stored bytes a swap may broadcast again
    /// while it waits for the claim's confirmation (CRD ch.51 §51.6L R138): the standard UTXO coins, BCH, the QTUM
    /// base coin, QRC20 tokens, SLP tokens, the transparent HTLC side of a shielded coin, and Sia. The bytes are sent
    /// through [`MarketCoinOps::send_raw_tx_bytes`]. The default is `false`.
    fn claim_is_utxo_transaction(&self) -> bool { false }

    /// Whether a legacy claim of this coin that waits to be mined gets a replacement with a higher fee
    /// ([`SwapOps::replace_pending_legacy_claim`]; plan `legacy-claim-finality-and-fee-raise`): an EVM claim signed
    /// with the same nonce (part 3), a UTXO claim that spends the same payment output (part 4). The default is
    /// `false`: the claim stages then behave as they did without it.
    fn raises_pending_claim_fee(&self) -> bool { false }

    /// Replaces the pending legacy claim `claim` with the same claim at a higher fee: on an EVM coin under the nonce
    /// lock of the coin's address (plan `legacy-claim-finality-and-fee-raise`, part 3), on a UTXO coin as a BIP 125
    /// replacement of the same payment output (part 4). Only a coin whose
    /// [`SwapOps::raises_pending_claim_fee`] answers `true` is asked; the default sends nothing.
    async fn replace_pending_legacy_claim(&self, _claim: PendingClaimReplacement<'_>) -> ClaimReplacement {
        ClaimReplacement::NotSent("the coin does not replace a pending claim".to_owned())
    }

    /// For a coin whose claim expires and which has no read of a kept transaction ([`SwapOps::read_kept_transaction`]),
    /// a TRON coin: the seconds after which a claim sent is no longer waited for: its expiry, the grace for node lag
    /// and the lag of the solidified state that a look reads. The taker's confirm stage signs a new claim only after
    /// a look that agrees the payment is unspent, and at least this long after it signed the last claim. `None`, the default, for every other coin.
    fn claim_expiry_bound_secs(&self) -> Option<u64> { None }

    /// For a coin whose transactions expire, a TRON coin: until when, in unix milliseconds, the recorded refund
    /// `tx_hex` still blocks a new refund at the local time `now_ms`, or `None` when it does not (the bytes are not a
    /// transaction of this coin, the refund can no longer be mined, or the time left is longer than a refund can
    /// wait for). A repeated recovery signs no new refund before that time (CRD ch.51, status note of 2026-12-22
    /// after R117). `None`, the default, for every other coin.
    fn recorded_refund_blocks_until_ms(&self, _tx_hex: &[u8], _now_ms: u64) -> Option<u64> { None }

    fn send_taker_refunds_payment(
        &self,
        taker_payment_tx: &[u8],
        time_lock: u32,
        maker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut;

    fn send_maker_refunds_payment(
        &self,
        maker_payment_tx: &[u8],
        time_lock: u32,
        taker_pub: &[u8],
        secret_hash: &[u8],
        htlc_privkey: &[u8],
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut;

    fn validate_fee(&self, args: ValidateFeeArgs<'_>) -> Box<dyn Future<Item = (), Error = String> + Send>;

    fn validate_maker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send>;

    fn validate_taker_payment(&self, input: ValidatePaymentInput) -> Box<dyn Future<Item = (), Error = String> + Send>;

    /// [`SwapOps::validate_maker_payment`] with the block lock the machine asks of the payment (CRD ch.18 R18.11.84).
    /// A coin whose payment lock is a block count checks it against `lock`; every other coin ignores it, which is the
    /// default.
    fn validate_maker_payment_with_block_lock(
        &self,
        input: ValidatePaymentInput,
        _lock: PaymentBlockLock,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        self.validate_maker_payment(input)
    }

    /// [`SwapOps::validate_taker_payment`] with the block lock the machine asks of the payment; see
    /// [`SwapOps::validate_maker_payment_with_block_lock`].
    fn validate_taker_payment_with_block_lock(
        &self,
        input: ValidatePaymentInput,
        _lock: PaymentBlockLock,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        self.validate_taker_payment(input)
    }

    fn check_if_my_payment_sent(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send>;

    /// [`SwapOps::check_if_my_payment_sent`] for a coin whose lookup needs the amount the payment was sent with
    /// (CRD ch.18 R18.11.22: the Tendermint HTLC id covers the amount). The swap machine calls this method,
    /// passing the exact amount of its payment send.
    ///
    /// The default ignores `amount` and answers the question of [`SwapOps::check_if_my_payment_sent`], so a coin
    /// that does not need the amount is not changed.
    #[allow(clippy::too_many_arguments)]
    fn check_if_my_payment_sent_for_amount(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
        _amount: &BigDecimal,
    ) -> Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send> {
        self.check_if_my_payment_sent(
            time_lock,
            my_pub,
            other_pub,
            secret_hash,
            search_from_block,
            swap_contract_address,
        )
    }

    /// Whether a payment of this swap is on chain after a payment send that ended with an error which kept the
    /// signed transaction `failed_tx` ([`TransactionErr::get_tx`]): a broadcast no node confirmed, which a node may
    /// still have taken (CRD ch.51, status note of 2026-11-28 after R29). The swap machine asks it instead of
    /// ending the payment step at once.
    ///
    /// `None` says that this coin has no such read for `failed_tx`, which is the default: the payment step then
    /// ends as it always did. A coin that has the read returns it, and the read answers in the shape of
    /// [`SwapOps::check_if_my_payment_sent`]:
    ///
    /// - `Ok(Some(tx))`: a payment of this swap is on chain; `tx` is that payment, which may be `failed_tx` or an
    ///   earlier payment of the same swap;
    /// - `Ok(None)`: `failed_tx` did not pay and can pay no more;
    /// - `Err`: the read cannot decide. The text carries the marker of [`crate::swap_evidence::undetermined`].
    fn check_if_my_payment_sent_after_failed_send(
        &self,
        _failed_tx: &TransactionEnum,
        _time_lock: u32,
        _secret_hash: &[u8],
        _search_from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> Option<Box<dyn Future<Item = Option<TransactionEnum>, Error = String> + Send>> {
        None
    }

    /// Whether the coin saves a swap payment before it broadcasts it: it then has
    /// [`SwapOps::send_payment_saved_first`], [`SwapOps::broadcast_saved_payment`] and
    /// [`SwapOps::is_saved_payment_dead`]. The default says that this coin has none of them; the payment is then sent
    /// through [`SwapOps::send_maker_payment`] or [`SwapOps::send_taker_payment`], as before.
    fn saves_payment_before_broadcast(&self) -> bool { false }

    /// The maker or the taker payment of a legacy swap (`payment` names this wallet's key and the other side's, so one
    /// op serves both), with its bytes saved before they are broadcast. The coin builds and signs the payment as
    /// `send_maker_payment` and `send_taker_payment` do, calls `save` with the signed bytes, and broadcasts only once
    /// `save` has answered `Ok`; when it answers an error, nothing is broadcast and the send ends with a plain error.
    /// A coin that signs again within the same send (the UTXO retry at a raised fee rate) calls `save` again before
    /// that broadcast. Every transaction signed in one send spends the first input of the earlier ones.
    ///
    /// An error of the broadcast keeps the signed transaction ([`TransactionErr::get_tx`]).
    ///
    /// `None` says that the coin has no such send, which is the default.
    async fn send_payment_saved_first(
        &self,
        _payment: &crate::saved_payment::SwapPaymentArgs,
        _save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<TransactionEnum, TransactionErr>> {
        None
    }

    /// Broadcasts again the payment whose bytes `tx_bytes` a payment step saved through
    /// [`SwapOps::send_payment_saved_first`]. Nothing is signed. It works as [`SwapOps::broadcast_saved_taker_fee`]: a
    /// transaction the chain shows counts as sent and is not broadcast, an answer that means "already known" counts as
    /// sent, and after any other error the chain is asked once more. An error does not say that the payment can be
    /// sent no more.
    ///
    /// `None` says that the coin cannot do it, which is the default.
    async fn broadcast_saved_payment(&self, _tx_bytes: &[u8]) -> Option<Result<TransactionEnum, TransactionErr>> {
        None
    }

    /// Whether the saved payment `tx_bytes`, and with it every version of it that was signed in the same send, can no
    /// longer be mined. `Ok(true)` only when the first input of `tx_bytes` is spent by another transaction that is in a
    /// block and is no version of this swap's payment; a new payment may be signed then, and only then. Everything else
    /// is `Ok(false)` or an error: the input unspent, its spender waiting in a memory pool, a spender that pays this
    /// swap, nodes that do not agree, and an answer that cannot be read.
    ///
    /// The default is `Ok(false)`.
    async fn is_saved_payment_dead(
        &self,
        _tx_bytes: &[u8],
        _payment: &crate::saved_payment::SwapPaymentArgs,
    ) -> Result<bool, String> {
        Ok(false)
    }

    /// Broadcasts once more the signed payment transaction `kept_tx` whose send ended with an error
    /// ([`TransactionErr::get_tx`]): the same bytes, to every node of the coin. Nothing is signed. The swap machine
    /// calls it while it waits after such a send and the read of
    /// [`SwapOps::check_if_my_payment_sent_after_failed_send`] answers that no node returns the transaction and
    /// its nonce is unused ([`crate::swap_evidence::is_failed_send_nonce_unused`]).
    ///
    /// `None` says that this coin has no such op for `kept_tx`, which is the default. A coin has it only for a
    /// transaction for which it has the read of [`SwapOps::check_if_my_payment_sent_after_failed_send`].
    async fn rebroadcast_payment_after_failed_send(
        &self,
        _kept_tx: &TransactionEnum,
        _time_lock: u32,
        _secret_hash: &[u8],
        _swap_contract_address: &Option<BytesJson>,
    ) -> Option<PaymentRebroadcast> {
        None
    }

    /// What became of the signed transaction `kept_tx` of a fee, claim or refund send that ended with an error
    /// ([`TransactionErr::get_tx`]): a broadcast no node confirmed, which a node may still have taken (CRD ch.51
    /// §51.6M R141; CRD ch.35, status note of 2026-12-13 after R35.1.12, item 1). The read answers for the
    /// transaction only; it asks no swap contract for a state.
    ///
    /// `None` says that this coin has no such read for `kept_tx`, which is the default: the step then ends as it
    /// did without the read. A coin that has the read returns it, and the read answers:
    ///
    /// - `Ok(state)`: see [`KeptTransactionState`];
    /// - `Err`: the read cannot decide. The text carries the marker of [`crate::swap_evidence::undetermined`]. The
    ///   answer that no node returns the transaction and its nonce is unused is the error that
    ///   [`crate::swap_evidence::is_failed_send_nonce_unused`] recognizes.
    fn read_kept_transaction(
        &self,
        _kept_tx: &TransactionEnum,
    ) -> Option<Box<dyn Future<Item = KeptTransactionState, Error = String> + Send>> {
        None
    }

    /// Broadcasts once more the signed transaction `kept_tx` of a send that ended with an error
    /// ([`TransactionErr::get_tx`]): the same bytes, to every node of the coin. Nothing is signed (CRD ch.51 §51.6M
    /// R142 item 3; CRD ch.35, status note of 2026-12-13 after R35.1.12, item 2). The swap machine calls it while
    /// the read of [`SwapOps::read_kept_transaction`] answers that no node returns the transaction and its nonce is
    /// unused.
    ///
    /// `None` says that this coin has no such op for `kept_tx`, which is the default. A coin has it only for a
    /// transaction for which it has the read of [`SwapOps::read_kept_transaction`].
    ///
    /// `kind` says what the transaction is to the swap. An EVM coin looks at the nonce of the transaction before it
    /// broadcasts and decides by the kind what it does when its nodes do not agree; it then answers
    /// [`PaymentRebroadcast::NonceTaken`] or [`PaymentRebroadcast::NotMade`] when it broadcast nothing. Every other
    /// coin ignores it.
    async fn rebroadcast_kept_transaction(
        &self,
        _kept_tx: &TransactionEnum,
        _kind: KeptTransactionKind,
    ) -> Option<PaymentRebroadcast> {
        None
    }

    async fn search_for_swap_tx_spend_my(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String>;

    /// CRD ch.51 R31a, status note of 2026-11-21: the spend or refund of the taker's own payment `tx`, looked
    /// for once on every usable server of the coin's rank at the same time, for a coin that reads its chain
    /// through Electrum servers. The first spend or refund a server finds is returned; `None` when none finds
    /// one. The caller bounds the time the search takes.
    ///
    /// The default is `None`: a coin that is not an Electrum-backed UTXO coin has no other source than the
    /// single search of [`SwapOps::search_for_swap_tx_spend_my`].
    async fn search_for_swap_tx_spend_my_on_every_server(
        &self,
        _time_lock: u32,
        _my_pub: &[u8],
        _other_pub: &[u8],
        _secret_hash: &[u8],
        _tx: &[u8],
    ) -> Option<FoundSwapTxSpend> {
        None
    }

    async fn search_for_swap_tx_spend_other(
        &self,
        time_lock: u32,
        my_pub: &[u8],
        other_pub: &[u8],
        secret_hash: &[u8],
        tx: &[u8],
        search_from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> Result<Option<FoundSwapTxSpend>, String>;

    /// Whether `payment_tx` pays the HTLC script rebuilt from `first_pub` (the refund key) and `second_pub`
    /// (the spend key). Swap recovery asks it to pick between the swap's own HTLC key and the coin's
    /// persistent key (CRD ch.39 R39.5.4) before it searches for, refunds or spends the payment.
    ///
    /// The default answers [`HtlcPaymentCheck::Pays`]: a coin whose HTLC script is not built from the
    /// swap's keys, or whose swap key is always the persistent key, has nothing to choose between, and
    /// recovery uses the swap's own key as it always did.
    async fn check_payment_pays_htlc(
        &self,
        _time_lock: u32,
        _first_pub: &[u8],
        _second_pub: &[u8],
        _secret_hash: &[u8],
        _payment_tx: &[u8],
    ) -> Result<HtlcPaymentCheck, String> {
        Ok(HtlcPaymentCheck::Pays)
    }

    /// What the shielded HTLC detection in flight for the payment script built from these parameters is
    /// reading (the endpoint and address form it read last), for the error of the recovery bound
    /// (CRD ch.39 R39.5.5, R39.11.4h). The parameters are those of the search or sent-check call:
    /// `first_pub` is the refund key, `second_pub` the spend key.
    ///
    /// The default is `None`: only a coin that detects HTLCs over a remote index has anything to report.
    fn htlc_detection_progress(
        &self,
        _time_lock: u32,
        _first_pub: &[u8],
        _second_pub: &[u8],
        _secret_hash: &[u8],
    ) -> Option<String> {
        None
    }

    /// What the coin's search for the spend of the payment with these parameters has done so far, for the error of
    /// the recovery bound when its stage is the search for a spend (CRD ch.39 R39.5.5, status note of 2026-12-13).
    /// The parameters are those of the search call: `first_pub` is the refund key, `second_pub` the spend key.
    /// The text names a node by host and port only and holds no text of a node.
    ///
    /// The default is `None`: only a coin whose spend search keeps its progress between two calls has anything to
    /// report.
    fn spend_search_progress(
        &self,
        _time_lock: u32,
        _first_pub: &[u8],
        _second_pub: &[u8],
        _secret_hash: &[u8],
    ) -> Option<String> {
        None
    }

    /// Whether this coin's HTLC script is unique to one swap by construction: the key it pays to is
    /// unique per swap (random, or derived from the swap's unique input, see
    /// [`SwapOps::derives_swap_htlc_key`]) and the secret hash is fresh, so no payment to
    /// the script can exist unless the swap sent it (CRD ch.39 R39.5.4, R39.11.27). The swap layer uses
    /// this to skip the already-sent question in a swap this process started a moment ago.
    ///
    /// The default is `false`: every other coin pays a script that the persistent key (or the chain's own
    /// rules) can reproduce, and keeps asking.
    fn htlc_key_is_random_per_swap(&self) -> bool { false }

    /// Whether the id under which this coin's swap contract keeps a payment is new for each swap by construction: it
    /// is made of values that are new for each swap (for a TRON coin, SHA-256 of the lock time and the secret hash),
    /// so no payment under it can exist unless the swap sent it. The swap layer uses this as it uses
    /// [`SwapOps::htlc_key_is_random_per_swap`]: to skip the already-sent question in a swap this process started a
    /// moment ago (CRD ch.39 R39.11.27, ch.51 R100, ch.21 §21.11D). For the taker the secret hash is the maker's, so
    /// "new for each swap" rests on the maker; an id reused with an equal lock time can only meet a payment that is
    /// not this swap's, and the send's dry run refuses that before signing.
    ///
    /// The default is `false`: such a coin keeps asking.
    fn payment_id_is_new_per_swap(&self) -> bool { false }

    /// Whether this coin's legacy claim and refund are sent by a send path that hands each built transaction and the
    /// outcome of its broadcast to a recovery attempt ([`crate::broadcast_watch`], CRD ch.51 R114), and their recorded
    /// bytes can be broadcast again ([`SwapOps::rebroadcast_recorded_spend`]). The default is
    /// `false`; the common UTXO path and the shielded coin's HTLC spend answer `true`, and so do an EVM coin and an
    /// ERC20 token, whose send of a signed transaction is the third covered path (CRD ch.51 §51.6J, status note of
    /// 2026-12-14, items 1 and 3). A coin of the TRON family answers `false` (item 5 of that note): only its refund
    /// hands its transaction over, and its recorded bytes are not broadcast again.
    fn legacy_htlc_spend_is_covered(&self) -> bool { false }

    /// Whether the maker's refund step of a legacy swap reads its own payment with
    /// [`SwapOps::search_for_swap_tx_spend_my`] once before it sends the refund, and once more after a send that was
    /// refused because the payment is no longer in the sent state ([`crate::swap_evidence::is_not_in_sent_state`]).
    /// A read that finds the payment refunded ends the step with the refund event and nothing is sent (CRD ch.51,
    /// status note of 2026-12-19 after R118, item 4). The default is `false`; an EVM coin and an ERC20 token answer
    /// `true`, a coin of the TRON family `false`.
    fn reads_own_refund_before_refund_send(&self) -> bool { false }

    /// Whether the chain refunds this coin's own payment by itself, so that the swap machine broadcasts no refund and
    /// waits for the chain's refund instead (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 2). The default
    /// is `false`; a Tendermint coin and token answer `true`.
    fn refunds_own_payment_by_chain(&self) -> bool { false }

    /// The interval in seconds at which the machine polls [`SwapOps::look_at_own_payment_for_chain_refund`] (the same
    /// note, item 2). Only a coin that [`SwapOps::refunds_own_payment_by_chain`] has a figure of its own.
    fn chain_refund_poll_secs(&self) -> f64 { 5. }

    /// The state of the coin's own payment `payment_tx` while the chain's refund is awaited: settled (spent by the other
    /// side or refunded by the chain), or open, and then whether the wait for the chain's refund is overdue (the same
    /// note, item 2). Asked of a coin that [`SwapOps::refunds_own_payment_by_chain`] only; the default answers an
    /// error.
    async fn look_at_own_payment_for_chain_refund(
        &self,
        _payment_tx: &[u8],
        _secret_hash: &[u8],
    ) -> Result<crate::OwnPaymentLook, String> {
        ERR!("The coin does not refund its payments by the chain")
    }

    /// Broadcasts the recorded bytes `tx_hex` of a legacy claim or refund again, builds nothing, and tells the outcome
    /// (CRD ch.51 R117 item 4). Asked of a covered coin only ([`SwapOps::legacy_htlc_spend_is_covered`]); the default
    /// sends nothing and answers that the outcome is not known.
    ///
    /// An EVM coin and an ERC20 token send the bytes to every node of the coin and sign nothing (CRD ch.51 §51.6J,
    /// status note of 2026-12-14, item 4). When every node refuses the bytes, such a coin reads the state of the
    /// transaction, and `known_to_server` of its refusal tells whether the coin's nodes hold the transaction: a
    /// node returns it, or it is mined and succeeded. A coin whose look at the nonce did not allow the broadcast sends
    /// nothing; it answers [`crate::broadcast_watch::RecordedRebroadcast::NotMade`] when the outcome of the
    /// transaction is not known either.
    async fn rebroadcast_recorded_spend(&self, _tx_hex: &[u8]) -> crate::broadcast_watch::RecordedRebroadcast {
        crate::broadcast_watch::RecordedRebroadcast::Unknown(
            "this coin does not broadcast a recorded transaction".into(),
        )
    }

    /// Whether this coin can watch the taker's own payment for the maker's spend, checked before the taker
    /// fee is sent (CRD ch.39 R39.11.28). The error names every source that could not answer.
    ///
    /// The default is `Ok(())`: only a Light-mode shielded coin, whose watch depends on the address
    /// questions of a remote index, can be unable to watch.
    async fn ensure_own_payment_watchable(&self) -> Result<(), String> { Ok(()) }

    fn extract_secret(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String>;

    /// The secret of `secret_hash` read from the transaction that spent the payment (CRD ch.51 §51.6E). The
    /// answer is a value that passes the secret-hash rule, or an error.
    ///
    /// The default is [`SwapOps::extract_secret`] followed by that rule. A coin that needs its node to read
    /// the secret overrides it.
    async fn extract_secret_from_spend(&self, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
        let secret = self.extract_secret(secret_hash, spend_tx)?;
        crypto::secret_hash_algo::ensure_secret_matches_hash(secret, secret_hash)
    }

    /// Whether the refund transaction can be sent now
    /// For example: there are no additional conditions for ETH, but for some UTXO coins we should wait for
    /// locktime < MTP
    fn can_refund_htlc(&self, locktime: u64) -> Box<dyn Future<Item = CanRefundHtlc, Error = String> + Send + '_> {
        Box::new(futures01::future::ok(wall_clock_refund_eligibility(
            now_ms() / 1000,
            locktime,
        )))
    }

    /// [`SwapOps::can_refund_htlc`] for the payment `payment_tx` of the swap with `secret_hash`, which is locked until
    /// `locktime` (plan `claim-care-by-chain-time`, decision 7). The caller that asks about a payment it can name uses
    /// this form, so that a coin whose refund depends on more than the lock time can answer by the payment itself.
    ///
    /// The default answers as [`SwapOps::can_refund_htlc`] does for `locktime`, so no other coin and no other caller of
    /// that method changes.
    async fn can_refund_htlc_of_payment(
        &self,
        _payment_tx: &[u8],
        _secret_hash: &[u8],
        locktime: u64,
    ) -> Result<CanRefundHtlc, String> {
        self.can_refund_htlc(locktime).compat().await
    }

    /// CRD ch.39 R39.5.13. When the refund broadcast of this coin was rejected with `rejection` (the plain
    /// text of the failure) and the rejection says that the transaction is not yet final, returns the part
    /// of the node's text worth logging; the refund stage then waits and goes back to the refund gate
    /// instead of ending the swap in the refund-failed state. Every other rejection, and every other coin,
    /// is terminal as before, which is the default.
    fn retriable_refund_rejection(&self, _rejection: &str) -> Option<String> { None }

    /// CRD ch.39 R39.5.13. For a coin whose refund gate waits for the chain's median time past: why the
    /// refund may not be built yet, or `None` when the gate is open. `recover_funds_of_swap` asks it after
    /// its own deadline check. The default reads nothing and answers `None`, so every other coin's
    /// recovery is unchanged.
    fn refund_gate_closed_note(
        &self,
        _locktime: u64,
    ) -> Box<dyn Future<Item = Option<String>, Error = String> + Send + '_> {
        Box::new(futures01::future::ok(None))
    }

    fn negotiate_swap_contract_addr(
        &self,
        other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>>;

    /// The swap contract the legacy taker selects for this coin when the maker declared `other_side_address`
    /// (CRD ch.51 R99, R98). The maker judges the taker's reply with [`SwapOps::negotiate_swap_contract_addr`]
    /// and never substitutes an address.
    ///
    /// A coin with a fallback contract answers a maker address it does not accept with its own fallback
    /// instead of an error, and the taker sends that address in its reply. The default answers what
    /// [`SwapOps::negotiate_swap_contract_addr`] answers, which is right for every coin without a fallback.
    ///
    /// # Errors
    ///
    /// The error of [`SwapOps::negotiate_swap_contract_addr`], when the coin has no address to select: the
    /// taker then ends the swap without a reply.
    fn negotiate_swap_contract_addr_as_taker(
        &self,
        other_side_address: Option<&[u8]>,
    ) -> Result<Option<BytesJson>, MmError<NegotiateSwapContractAddrErr>> {
        self.negotiate_swap_contract_addr(other_side_address)
    }

    /// Whether `volume` can be a swap volume of this coin: a coin whose payment address derives from the amount in
    /// its smallest units refuses a volume that is not a whole number of them (CRD ch.40 R40.6D.6). The default
    /// accepts every volume. The order placement and the swap start of both sides ask it (CRD ch.40 §40.6D, S11d).
    fn check_swap_volume_units(&self, _volume: &BigDecimal) -> Result<(), String> { Ok(()) }

    fn get_htlc_key_pair(&self) -> Option<KeyPair>;

    /// The key pair this coin signs its swap transactions with, for a coin that holds one key of its own that
    /// [`SwapOps::get_htlc_key_pair`] does not already supply: a UTXO-family coin with a single key and an EVM
    /// coin with a software signer (CRD ch.05 R41 items 2 and 3).
    ///
    /// The swap announces and saves this pair only when it is not the node's persistent key
    /// (`lp_swap::start_htlc_key_pair`); a coin whose key is the persistent key announces the persistent key and
    /// saves nothing, as it always did. The default answers `None`: a coin with an HD key policy, a Tendermint
    /// coin, a shielded coin, Sia, a hardware or external signer.
    fn own_signing_key_pair(&self) -> Option<KeyPair> { None }

    /// Whether the key a legacy swap of this coin announces (CRD ch.05 R36, the swap key) differs from the
    /// key it pays from (the paying key), under a global-HD login. `node_pubkey` is the node's persistent
    /// key, the swap key of a coin that supplies no [`SwapOps::get_htlc_key_pair`] of its own.
    ///
    /// `None` when the two agree and for a coin the rule does not apply to; the default answers `None`:
    /// a coin that derives a fresh key for every swap, a coin whose key is not a secp256k1 key, a coin
    /// activated with the Trezor policy, a coin that cannot trade. The caller asks only under a global-HD
    /// login; under an iguana login the keys are one key.
    fn swap_key_disagreement(&self, _node_pubkey: &Public) -> Option<SwapKeyDisagreement> { None }

    /// Whether this coin's per-swap HTLC key is derived from the swap (CRD ch.39 R39.5.6) rather than
    /// taken from [`SwapOps::get_htlc_key_pair`]. A derived key is never saved with the swap: every
    /// later use derives it again with [`SwapOps::derive_swap_htlc_key_pair`].
    fn derives_swap_htlc_key(&self) -> bool { false }

    /// This node's HTLC key pair for one swap, derived from the coin's transparent key and
    /// `swap_unique_input` (R39.5.7: the maker's secret-hash bytes, the taker's 16 raw uuid bytes).
    /// Only a coin whose [`SwapOps::derives_swap_htlc_key`] is true has one.
    ///
    /// # Errors
    ///
    /// Fails for a coin that does not derive its key, and when the derivation fails.
    fn derive_swap_htlc_key_pair(&self, _swap_unique_input: &[u8]) -> Result<KeyPair, String> {
        ERR!("This coin does not derive a per-swap HTLC key")
    }

    /// This node's hash-time-locked-contract public key for this coin, in the
    /// form the legacy negotiation carries (CRD ch.51 R63).
    ///
    /// The result is exactly [`SWAP_HTLC_PUBKEY_LEN`] bytes on every chain, so
    /// a swap machine never has to know which curve a coin signs with.
    /// `node_secp_pubkey` is the secp256k1 key the swap machine resolved for
    /// this coin — this coin's [`SwapOps::get_htlc_key_pair`] public key when
    /// it has one, otherwise the node's persistent public key.
    ///
    /// The default is the secp256k1 case of R64: the field carries that key
    /// unchanged. A chain whose native key is not a 33-byte secp256k1 point
    /// overrides this and fills the field by the convention R64 dictates for
    /// its key type; it ignores `node_secp_pubkey`, which is not a key it can
    /// sign with.
    ///
    /// # Errors
    ///
    /// Fails when this coin has no key of the bound width to offer.
    fn derive_htlc_pubkey(&self, node_secp_pubkey: &Public) -> MmResult<[u8; SWAP_HTLC_PUBKEY_LEN], HtlcPubkeyError> {
        let bytes: &[u8] = node_secp_pubkey;
        bytes
            .try_into()
            .map_to_mm(|_| HtlcPubkeyError::UnexpectedLength(bytes.len()))
    }

    /// Validate the counterparty's hash-time-locked-contract public key for
    /// this coin (CRD ch.51 R63).
    ///
    /// Accepts exactly [`SWAP_HTLC_PUBKEY_LEN`] bytes and nothing else. The
    /// default also enforces the rest of R64's secp256k1 case: a chain whose
    /// native key is a 33-byte secp256k1 point rejects anything that is not a
    /// well-formed point. A chain with another key type overrides this and
    /// checks the key its own convention puts in the field.
    ///
    /// # Errors
    ///
    /// Fails when the field is not exactly the bound width, or holds something
    /// this chain cannot use as a counterparty key.
    fn validate_other_pubkey(&self, raw_pubkey: &[u8]) -> MmResult<(), HtlcPubkeyError> {
        if raw_pubkey.len() != SWAP_HTLC_PUBKEY_LEN {
            return MmError::err(HtlcPubkeyError::UnexpectedLength(raw_pubkey.len()));
        }
        secp256k1::PublicKey::from_slice(raw_pubkey)
            .map(|_| ())
            .map_to_mm(|e| HtlcPubkeyError::NotOnCurve("secp256k1", e.to_string()))
    }
}
/// Operations required for watcher node functionality.
///
/// Coins that support watcher nodes implement these methods to allow third-party
/// watchers to validate, spend, or refund swap payments when one party disappears.
#[async_trait]
pub trait WatcherOps {
    /// Whether this coin supports being monitored by watcher nodes.
    fn is_supported_by_watchers(&self) -> bool { false }

    /// The watcher's check of the taker fee (CRD ch.09 R10b, §9.10B B3): one fetch of the fee transaction by its
    /// identifier, then the checks of R10b. No amount is checked.
    ///
    /// # Errors
    ///
    /// Fails only when the coin cannot run the check; every answer of the chain is a [`WatcherAnswer`].
    fn watcher_validate_taker_fee(
        &self,
        _input: WatcherValidateTakerFeeInput,
    ) -> Box<dyn Future<Item = WatcherAnswer<()>, Error = String> + Send> {
        Box::new(futures01::future::err(
            "watcher_validate_taker_fee not supported".into(),
        ))
    }

    /// The watcher's check of the taker payment (CRD ch.09 §9.10A item 1, §9.10B B3): one fetch of the payment by its
    /// identifier. On a pass it returns the fetched payment, which the spend search takes. No amount is checked.
    ///
    /// # Errors
    ///
    /// Fails only when the coin cannot run the check; every answer of the chain is a [`WatcherAnswer`].
    fn watcher_validate_taker_payment(
        &self,
        _input: WatcherValidatePaymentInput,
    ) -> Box<dyn Future<Item = WatcherAnswer<TransactionEnum>, Error = String> + Send> {
        Box::new(futures01::future::err(
            "watcher_validate_taker_payment not supported".into(),
        ))
    }

    /// Builds and signs the claim template of the maker payment (CRD ch.09 §9.10A item 3): `maker_pub` is the
    /// maker's key, the refunding side of the maker payment's HTLC, and `htlc_privkey` the private key of the swap's
    /// HTLC key pair on this coin, the claiming side. The template is never broadcast.
    fn create_maker_payment_spend_preimage(
        &self,
        _maker_payment_tx: &[u8],
        _time_lock: u32,
        _maker_pub: &[u8],
        _secret_hash: &[u8],
        _htlc_privkey: &[u8],
        _swap_unique_data: &[u8],
    ) -> TransactionFut {
        Box::new(futures01::future::err(TransactionErr::Plain(
            "create_maker_payment_spend_preimage not supported".into(),
        )))
    }

    /// Builds and signs the refund template of the taker payment (CRD ch.09 §9.10A item 3): `maker_pub` is the
    /// maker's key, the claiming side of the taker payment's HTLC, and `htlc_privkey` the private key of the swap's
    /// HTLC key pair on this coin, the refunding side. The template is never broadcast.
    fn create_taker_payment_refund_preimage(
        &self,
        _taker_payment_tx: &[u8],
        _time_lock: u32,
        _maker_pub: &[u8],
        _secret_hash: &[u8],
        _htlc_privkey: &[u8],
        _swap_unique_data: &[u8],
    ) -> TransactionFut {
        Box::new(futures01::future::err(TransactionErr::Plain(
            "create_taker_payment_refund_preimage not supported".into(),
        )))
    }

    /// Puts `secret` into the claim template (CRD ch.09 §9.10A item 4) and returns the transaction to broadcast.
    ///
    /// # Errors
    ///
    /// Fails for a coin without claim templates and for a template the coin cannot use; the text carries neither the
    /// secret nor the template's signature.
    fn watcher_insert_secret_into_claim(&self, _claim_template: &[u8], _secret: &[u8; 32]) -> Result<Vec<u8>, String> {
        Err("watcher_insert_secret_into_claim not supported".into())
    }

    /// The watcher's search for a spend of the taker payment (CRD ch.09 §9.10A item 2.2, §9.10B B3): one attempt.
    ///
    /// # Errors
    ///
    /// Fails when the coin cannot search, for a spend that selects neither branch, and for a lookup that failed and
    /// is not an undetermined read; a failure is never "not spent".
    async fn watcher_search_for_swap_tx_spend(
        &self,
        _input: WatcherSearchForSwapTxSpendInput<'_>,
    ) -> Result<WatcherSpendSearch, String> {
        Err("watcher_search_for_swap_tx_spend not supported".into())
    }

    /// The watcher's fetch of the maker payment by its identifier (CRD ch.09 §9.10A items 2.4 and 9, §9.10B B8): one
    /// attempt, found, not yet or undetermined.
    ///
    /// # Errors
    ///
    /// Fails only when the coin cannot run the fetch.
    async fn watcher_fetch_maker_payment(
        &self,
        _maker_payment_hash: [u8; 32],
    ) -> Result<WatcherAnswer<TransactionEnum>, String> {
        Err("watcher_fetch_maker_payment not supported".into())
    }

    /// The watcher's search for any spend of the maker payment (CRD ch.09 §9.10A item 2.4, §9.10B B8): one attempt,
    /// with the answers of [`WatcherOps::watcher_search_for_swap_tx_spend`].
    ///
    /// # Errors
    ///
    /// As [`WatcherOps::watcher_search_for_swap_tx_spend`].
    async fn watcher_search_for_maker_payment_spend(
        &self,
        _input: WatcherSearchMakerPaymentSpendInput<'_>,
    ) -> Result<WatcherSpendSearch, String> {
        Err("watcher_search_for_maker_payment_spend not supported".into())
    }

    /// Whether the coin can serve the watcher's lookups of a transaction by its identifier (CRD ch.09 §9.10B, status
    /// note of 2026-12-22); the watcher's admission asks it for both coins of a payload. A coin without the
    /// detection answers that it cannot, so it never passes the admission by default.
    async fn watcher_tx_index(&self) -> WatcherTxIndex { WatcherTxIndex::NotKept(WatcherTxIndexGap::NoDetection) }
}
/// Operations that coins have independently from the MarketMaker.
/// That is, things implemented by the coin wallets or public coin services.
pub trait MarketCoinOps {
    fn ticker(&self) -> &str;

    fn my_address(&self) -> Result<String, String>;

    fn get_public_key(&self) -> Result<String, MmError<UnexpectedDerivationMethod>>;

    fn sign_message_hash(&self, _message: &str) -> Option<[u8; 32]>;

    fn sign_message(&self, _message: &str) -> SignatureResult<String>;

    fn verify_message(&self, _signature: &str, _message: &str, _address: &str) -> VerificationResult<bool>;

    fn get_non_zero_balance(&self) -> NonZeroBalanceFut<MmNumber> {
        let closure = |spendable: BigDecimal| {
            if spendable.is_zero() {
                return MmError::err(GetNonZeroBalance::BalanceIsZero);
            }
            Ok(MmNumber::from(spendable))
        };
        Box::new(
            self.my_spendable_balance()
                .map_err(|e| e.map(GetNonZeroBalance::from))
                .and_then(closure),
        )
    }

    fn my_balance(&self) -> BalanceFut<CoinBalance>;

    fn my_spendable_balance(&self) -> BalanceFut<BigDecimal> {
        Box::new(self.my_balance().map(|CoinBalance { spendable, .. }| spendable))
    }

    /// Base coin balance for tokens, e.g. ETH balance in ERC20 case
    fn base_coin_balance(&self) -> BalanceFut<BigDecimal>;

    /// [`Self::my_balance`] read in `mode` (CRD ch.35, status note of 2026-12-27 after T35.69, item 1). A coin without
    /// a read cache ignores the mode and reads as [`Self::my_balance`] does.
    fn my_balance_by_mode(&self, _mode: ReadMode) -> BalanceFut<CoinBalance> { self.my_balance() }

    /// [`Self::my_spendable_balance`] read in `mode`; see [`Self::my_balance_by_mode`].
    fn my_spendable_balance_by_mode(&self, _mode: ReadMode) -> BalanceFut<BigDecimal> { self.my_spendable_balance() }

    /// [`Self::base_coin_balance`] read in `mode`; see [`Self::my_balance_by_mode`].
    fn base_coin_balance_by_mode(&self, _mode: ReadMode) -> BalanceFut<BigDecimal> { self.base_coin_balance() }

    fn platform_ticker(&self) -> &str;

    /// Receives raw transaction bytes in hexadecimal format as input and returns tx hash in hexadecimal format
    fn send_raw_tx(&self, tx: &str) -> Box<dyn Future<Item = String, Error = String> + Send>;

    /// Receives raw transaction bytes as input and returns tx hash in hexadecimal format
    fn send_raw_tx_bytes(&self, tx: &[u8]) -> Box<dyn Future<Item = String, Error = String> + Send>;

    fn wait_for_confirmations(
        &self,
        tx: &[u8],
        confirmations: u64,
        requires_nota: bool,
        wait_until: u64,
        check_every: u64,
    ) -> Box<dyn Future<Item = (), Error = String> + Send>;

    fn wait_for_tx_spend(
        &self,
        transaction: &[u8],
        wait_until: u64,
        from_block: u64,
        swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut;

    fn tx_enum_from_bytes(&self, bytes: &[u8]) -> Result<TransactionEnum, String>;

    fn current_block(&self) -> Box<dyn Future<Item = u64, Error = String> + Send>;

    /// Whether the coin's daemon is not read at activation: the coin is native and its wallet choice is deferred
    /// (`require_local_daemon` false) and not made yet. Answered without a request.
    fn daemon_read_deferred(&self) -> bool { false }

    fn display_priv_key(&self) -> Result<String, String>;

    /// Get the minimum amount to send.
    fn min_tx_amount(&self) -> BigDecimal;

    /// Get the minimum amount to trade.
    fn min_trading_vol(&self) -> MmNumber;

    /// Signs a raw transaction without broadcasting.
    /// Default implementation returns NotImplemented for coins that don't support it.
    fn sign_raw_tx(&self, _args: &SignRawTransactionRequest) -> RawTransactionFut {
        let coin = self.ticker().to_string();
        Box::new(futures01::future::err(MmError::new(
            RawTransactionError::NotImplemented { coin },
        )))
    }

    fn is_privacy(&self) -> bool { false }
}
/// Rename to `GetWithdrawSenderAddresses` when withdraw supports multiple `from` addresses.
#[async_trait]
pub trait GetWithdrawSenderAddress {
    type Address;
    type Pubkey;

    async fn get_withdraw_sender_address(
        &self,
        req: &WithdrawRequest,
    ) -> MmResult<WithdrawSenderAddress<Self::Address, Self::Pubkey>, WithdrawError>;
}
/// Conversion to raw bytes, used by V2 swap associated types (pubkeys, preimages, signatures).
pub trait ToBytes {
    fn to_bytes(&self) -> Vec<u8>;
}
/// Blanket impl: anything that can deref to `[u8]` can produce bytes.
impl<T: AsRef<[u8]>> ToBytes for T {
    fn to_bytes(&self) -> Vec<u8> { self.as_ref().to_vec() }
}
/// Converts an address to its canonical string representation.
/// Separated from `fmt::Display` so impls can have both a debug repr and a wire repr.
pub trait AddrToString {
    fn addr_to_string(&self) -> String;
}
/// Blanket: any `Display` type can produce an address string.
impl<T: fmt::Display> AddrToString for T {
    fn addr_to_string(&self) -> String { self.to_string() }
}
/// Allows a coin to parse its strongly-typed associated types from raw bytes.
///
/// Every V2 coin must define concrete types for addresses, pubkeys, transactions,
/// preimages (unsigned-tx fragments), and signatures.  The `parse_*` methods
/// reconstruct those types from the byte representations exchanged over P2P.
#[async_trait]
pub trait ParseCoinAssocTypes {
    type Address: Send + Sync + fmt::Display + AddrToString;
    type AddressParseError: fmt::Debug + Send + fmt::Display;
    type Pubkey: ToBytes + Send + Sync;
    type PubkeyParseError: fmt::Debug + Send + fmt::Display;
    type Tx: Transaction + Send + Sync;
    type TxParseError: fmt::Debug + Send + fmt::Display;
    type Preimage: ToBytes + Send + Sync;
    type PreimageParseError: fmt::Debug + Send + fmt::Display;
    type Sig: ToBytes + Send + Sync;
    type SigParseError: fmt::Debug + Send + fmt::Display;

    /// Returns this coin's current HTLC address.
    async fn my_addr(&self) -> Self::Address;

    /// Fallible form of [`ParseCoinAssocTypes::my_addr`] for V2 paths that can
    /// report address-selection errors before constructing P2P messages.
    async fn try_my_addr(&self) -> Result<Self::Address, String> { Ok(self.my_addr().await) }

    fn parse_address(&self, address: &str) -> Result<Self::Address, Self::AddressParseError>;
    fn parse_pubkey(&self, pubkey: &[u8]) -> Result<Self::Pubkey, Self::PubkeyParseError>;
    fn parse_tx(&self, tx: &[u8]) -> Result<Self::Tx, Self::TxParseError>;
    fn parse_preimage(&self, preimage: &[u8]) -> Result<Self::Preimage, Self::PreimageParseError>;
    fn parse_signature(&self, sig: &[u8]) -> Result<Self::Sig, Self::SigParseError>;
}
/// Operations shared between maker-coin and taker-coin V2 roles.
#[async_trait]
pub trait CommonSwapOpsV2: ParseCoinAssocTypes + Send + Sync + 'static {
    /// Derive the HTLC pubkey for this swap (may differ from the main wallet pubkey).
    fn derive_htlc_pubkey_v2(&self, swap_unique_data: &[u8]) -> Self::Pubkey;

    /// Fallible form of [`CommonSwapOpsV2::derive_htlc_pubkey_v2`] used by
    /// state-machine call sites that must reject unsupported key policies
    /// before P2P negotiation or transaction construction.
    fn try_derive_htlc_pubkey_v2(&self, swap_unique_data: &[u8]) -> Result<Self::Pubkey, String> {
        Ok(self.derive_htlc_pubkey_v2(swap_unique_data))
    }

    /// Same as [`derive_htlc_pubkey_v2`] but returns raw bytes for P2P transmission.
    fn derive_htlc_pubkey_v2_bytes(&self, swap_unique_data: &[u8]) -> Vec<u8>;

    /// Fallible form of [`CommonSwapOpsV2::derive_htlc_pubkey_v2_bytes`].
    fn try_derive_htlc_pubkey_v2_bytes(&self, swap_unique_data: &[u8]) -> Result<Vec<u8>, String> {
        Ok(self.derive_htlc_pubkey_v2_bytes(swap_unique_data))
    }
}
/// V2 swap operations for the **maker coin** (the coin the maker locks first).
#[async_trait]
pub trait MakerCoinSwapOpsV2: ParseCoinAssocTypes + CommonSwapOpsV2 + Send + Sync + 'static {
    async fn send_maker_payment_v2(&self, args: SendMakerPaymentArgs<'_, Self>) -> Result<Self::Tx, TransactionErr>;

    /// The maker payment of [`MakerCoinSwapOpsV2::send_maker_payment_v2`], with its bytes saved before they are
    /// broadcast (CRD ch.52 R4 and R8, on the model of ch.51 R27a). The coin builds and signs the payment as
    /// `send_maker_payment_v2` does, calls `save` with the signed bytes, and broadcasts only once `save` has answered
    /// `Ok`; when it answers an error, nothing is broadcast and the send ends with an error that keeps no
    /// transaction. A coin that signs again within the same send (the UTXO repeat at a raised fee rate) calls `save`
    /// again before that broadcast. A broadcast that a node answers as already known, or after which the coin's nodes
    /// show the transaction, counts as sent.
    ///
    /// `None` says that the coin has no such send, which is the default: the swap then sends through
    /// `send_maker_payment_v2`, as before. Only the standard UTXO coin saves first; other coins keep the plain send.
    async fn send_maker_payment_v2_saved_first(
        &self,
        _args: SendMakerPaymentArgs<'_, Self>,
        _save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<Self::Tx, TransactionErr>> {
        None
    }

    /// Broadcasts again the maker payment whose bytes `tx_bytes` the payment step saved through
    /// [`MakerCoinSwapOpsV2::send_maker_payment_v2_saved_first`]. Nothing is signed. A transaction the coin's nodes
    /// show, waiting or mined, counts as sent without a broadcast; otherwise the bytes are broadcast as they are, an
    /// "already known" answer counts as sent, and after any other error the nodes are asked once more. An error says
    /// that the saved transaction was not sent again.
    ///
    /// `None` says that the coin cannot broadcast a saved payment, which is the default. Only the standard UTXO coin
    /// can.
    async fn broadcast_saved_maker_payment_v2(&self, _tx_bytes: &[u8]) -> Option<Result<Self::Tx, TransactionErr>> {
        None
    }

    async fn validate_maker_payment_v2(&self, args: ValidateMakerPaymentArgs<'_, Self>) -> ValidateSwapV2TxResult;

    async fn refund_maker_payment_v2_timelock(
        &self,
        args: RefundMakerPaymentTimelockArgs<'_>,
    ) -> Result<Self::Tx, TransactionErr>;

    async fn refund_maker_payment_v2_secret(
        &self,
        args: RefundMakerPaymentSecretArgs<'_, Self>,
    ) -> Result<Self::Tx, TransactionErr>;

    async fn spend_maker_payment_v2(&self, args: SpendMakerPaymentArgs<'_, Self>) -> Result<Self::Tx, TransactionErr>;

    /// Searches the chain from `from_block` until `wait_until` (unix seconds) for the transaction that spends
    /// `maker_payment`, the version-two maker payment, as [`TakerCoinSwapOpsV2::find_taker_payment_spend_tx`] does for
    /// the taker payment. The taker's claim care reads it to see the maker's refund of the maker payment (claim care
    /// by chain time, step A2). "Timed out" is a determined "not spent"; any other error leaves the read undetermined.
    ///
    /// The default answers undetermined at once, with the marker of [`crate::swap_evidence::undetermined`]: a family
    /// that cannot read the spend never tells the taker that the maker payment is unspent. Only the standard UTXO coin
    /// reads it.
    async fn find_maker_payment_spend_tx(
        &self,
        _maker_payment: &Self::Tx,
        _from_block: u64,
        _wait_until: u64,
    ) -> MmResult<Self::Tx, FindPaymentSpendError> {
        MmError::err(FindPaymentSpendError::Internal(crate::swap_evidence::undetermined(
            MAKER_PAYMENT_SPEND_NOT_READ,
            &[],
        )))
    }

    /// Whether `spend_tx`, a found spend of the maker payment, is by its structure the maker's own refund of that
    /// payment, by lock time or with the taker's secret. `true` only when the structure shows it; a family that cannot
    /// tell the kind keeps the default `false`.
    fn is_maker_payment_refund_v2(&self, _spend_tx: &Self::Tx) -> bool { false }
}

/// The fixed reason of the default [`MakerCoinSwapOpsV2::find_maker_payment_spend_tx`].
pub const MAKER_PAYMENT_SPEND_NOT_READ: &str = "this coin does not read the spend of a version-two maker payment";

/// V2 swap operations for the **taker coin** (funding + taker payment).
#[async_trait]
pub trait TakerCoinSwapOpsV2: ParseCoinAssocTypes + CommonSwapOpsV2 + Send + Sync + 'static {
    async fn send_taker_funding(&self, args: SendTakerFundingArgs<'_>) -> Result<Self::Tx, TransactionErr>;

    /// The funding of [`TakerCoinSwapOpsV2::send_taker_funding`], with its bytes saved before they are broadcast
    /// (CRD ch.52 R4 and R8, on the model of ch.51 R27a). The coin builds and signs the funding as
    /// `send_taker_funding` does, calls `save` with the signed bytes, and broadcasts only once `save` has answered
    /// `Ok`; when it answers an error, nothing is broadcast and the send ends with an error that keeps no
    /// transaction. A coin that signs again within the same send (the UTXO repeat at a raised fee rate) calls `save`
    /// again before that broadcast. A broadcast that a node answers as already known, or after which the coin's nodes
    /// show the transaction, counts as sent.
    ///
    /// `None` says that the coin has no such send, which is the default: the swap then sends through
    /// `send_taker_funding`, as before. Only the standard UTXO coin saves first; other coins keep the plain send.
    async fn send_taker_funding_saved_first(
        &self,
        _args: SendTakerFundingArgs<'_>,
        _save: crate::saved_fee::SaveSignedFee,
    ) -> Option<Result<Self::Tx, TransactionErr>> {
        None
    }

    /// Broadcasts again the funding whose bytes `tx_bytes` the funding step saved through
    /// [`TakerCoinSwapOpsV2::send_taker_funding_saved_first`]. Nothing is signed. A transaction the coin's nodes
    /// show, waiting or mined, counts as sent without a broadcast; otherwise the bytes are broadcast as they are, an
    /// "already known" answer counts as sent, and after any other error the nodes are asked once more. An error says
    /// that the saved transaction was not sent again.
    ///
    /// `None` says that the coin cannot broadcast a saved funding, which is the default. Only the standard UTXO coin
    /// can.
    async fn broadcast_saved_taker_funding(&self, _tx_bytes: &[u8]) -> Option<Result<Self::Tx, TransactionErr>> { None }

    async fn validate_taker_funding(&self, args: ValidateTakerFundingArgs<'_, Self>) -> ValidateSwapV2TxResult;

    /// The taker's fee of the spend of its funding into the taker payment, under its own fee policy, in coin units.
    /// The taker funding holds it on top of the volume and the dex fee (the premium), so that the spend pays its own
    /// fee and the taker payment holds the volume and the dex fee exactly.
    ///
    /// # Errors
    ///
    /// When the coin's fee cannot be read.
    async fn taker_funding_spend_fee_v2(&self) -> MmResult<BigDecimal, TradePreimageError>;

    /// One read of the least fee the maker takes for the spend of the taker funding, in coin units. `skip` names the
    /// Electrum servers that already gave an error or an unreadable answer to this read; another server is asked then.
    ///
    /// # Errors
    ///
    /// [`FundingSpendMinFeeError`]: whether the read can be made again, on another server, or not at all.
    async fn funding_spend_min_fee_v2(&self, skip: &[String]) -> Result<BigDecimal, FundingSpendMinFeeError>;

    /// The premium a taker funding holds, in coin units: the value of its funding output less the exact value of the
    /// taker payment (`trading_amount` and the dex fee's total spend). Nothing is read from the network; the maker
    /// asks it only of a funding it has validated, to show the premium in its record.
    ///
    /// `None` says that the coin has no such premium or the funding does not show one, which is the default. Only
    /// the standard UTXO coin answers it.
    fn taker_funding_premium_v2(
        &self,
        _funding_tx: &Self::Tx,
        _dex_fee: &DexFee,
        _trading_amount: &BigDecimal,
    ) -> Option<BigDecimal> {
        None
    }

    async fn refund_taker_funding_timelock(&self, args: RefundTakerPaymentArgs<'_>)
        -> Result<Self::Tx, TransactionErr>;

    async fn refund_taker_funding_secret(
        &self,
        args: RefundFundingSecretArgs<'_, Self>,
    ) -> Result<Self::Tx, TransactionErr>;

    /// Look up on-chain how the taker funding output was consumed.
    async fn search_for_taker_funding_spend(
        &self,
        tx: &Self::Tx,
        from_block: u64,
        secret_hash: &[u8],
    ) -> Result<Option<FundingTxSpend<Self>>, SearchForFundingSpendErr>;

    /// Maker generates a preimage that will convert funding → taker payment.
    async fn gen_taker_funding_spend_preimage(
        &self,
        args: &GenTakerFundingSpendArgs<'_, Self>,
        swap_unique_data: &[u8],
    ) -> GenPreimageResult<Self>;

    /// Taker validates the funding-spend preimage from the maker.
    async fn validate_taker_funding_spend_preimage(
        &self,
        gen_args: &GenTakerFundingSpendArgs<'_, Self>,
        preimage: &TxPreimageWithSig<Self>,
    ) -> ValidateTakerFundingSpendPreimageResult;

    /// Taker co-signs and broadcasts the funding spend → taker payment.
    async fn sign_and_send_taker_funding_spend(
        &self,
        preimage: &TxPreimageWithSig<Self>,
        args: &GenTakerFundingSpendArgs<'_, Self>,
        swap_unique_data: &[u8],
    ) -> Result<Self::Tx, TransactionErr>;

    /// Refund a combined taker payment (after it was created from funding).
    async fn refund_combined_taker_payment(&self, args: RefundTakerPaymentArgs<'_>)
        -> Result<Self::Tx, TransactionErr>;

    /// The address the taker pays the maker at in the spend of the taker payment, the `maker_address` of
    /// [`GenTakerPaymentSpendArgs`]. `negotiated` is the taker-coin address the maker sent in its negotiation, as the
    /// maker wrote it; `maker_pub` is the maker's taker-coin public key of the same negotiation. The maker builds and
    /// checks its payout with the address it sent, so the taker maps that value and never uses its own address there.
    /// Every family maps it in its own way; the method has no default.
    ///
    /// # Errors
    ///
    /// A fixed text, which never contains `negotiated`, when the family refuses the value: it is empty, it does not
    /// parse, or it names a kind of address the family does not pay the maker at.
    fn maker_payout_address_v2(
        &self,
        negotiated: &str,
        maker_pub: &Self::Pubkey,
    ) -> Result<Self::Address, &'static str>;

    /// Whether this coin can skip taker payment spend preimage validation.
    /// Returns `true` for EVM coins that don't need preimage exchange.
    fn skip_taker_payment_spend_preimage(&self) -> bool { false }

    /// Taker generates the taker-payment spend preimage for the maker.
    async fn gen_taker_payment_spend_preimage(
        &self,
        args: &GenTakerPaymentSpendArgs<'_, Self>,
        swap_unique_data: &[u8],
    ) -> GenPreimageResult<Self>;

    /// Maker validates the taker-payment spend preimage.
    async fn validate_taker_payment_spend_preimage(
        &self,
        gen_args: &GenTakerPaymentSpendArgs<'_, Self>,
        preimage: &TxPreimageWithSig<Self>,
    ) -> ValidateTakerPaymentSpendPreimageResult;

    /// Maker signs and broadcasts the taker payment spend (revealing maker secret).
    async fn sign_and_broadcast_taker_payment_spend(
        &self,
        preimage: Option<&TxPreimageWithSig<Self>>,
        gen_args: &GenTakerPaymentSpendArgs<'_, Self>,
        secret: &[u8],
        swap_unique_data: &[u8],
    ) -> Result<Self::Tx, TransactionErr>;

    /// Wait for the taker payment to be spent on-chain.
    async fn find_taker_payment_spend_tx(
        &self,
        taker_payment: &Self::Tx,
        from_block: u64,
        wait_until: u64,
    ) -> MmResult<Self::Tx, FindPaymentSpendError>;

    /// Extract the maker secret from the taker payment spend transaction.
    async fn extract_secret_v2(&self, secret_hash: &[u8], spend_tx: &Self::Tx) -> Result<[u8; 32], String>;

    /// Whether `spend_tx`, a found spend of the taker payment, is by its structure the taker's own refund of that
    /// payment (the refund path, which carries no secret). `true` only when the structure shows it; a family that
    /// cannot tell the kind keeps the default `false`, which the maker's look treats as "undetermined".
    fn is_taker_payment_refund_v2(&self, _spend_tx: &Self::Tx) -> bool { false }
}
/// NB: Implementations are expected to follow the pImpl idiom, providing cheap reference-counted cloning and garbage collection.
#[async_trait]
pub trait MmCoin: SwapOps + WatcherOps + MarketCoinOps + fmt::Debug + Send + Sync + 'static {
    // `MmCoin` is an extension fulcrum for something that doesn't fit the `MarketCoinOps`. Practical examples:
    // name (might be required for some APIs, CoinMarketCap for instance);
    // coin statistics that we might want to share with UI;
    // state serialization, to get full rewind and debugging information about the coins participating in a SWAP operation.
    // status/availability check: https://github.com/artemii235/SuperNET/issues/156#issuecomment-446501816

    fn is_asset_chain(&self) -> bool;

    /// The coin can be initialized, but it cannot participate in the swaps: its coins-file entry says so, or this
    /// node holds no private key that signs its swap transactions ([`MmCoin::no_local_swap_key`]).
    fn wallet_only(&self, ctx: &MmArc) -> bool {
        if self.no_local_swap_key() {
            return true;
        }
        let coin_conf = coin_conf(ctx, self.ticker());
        coin_conf["wallet_only"].as_bool().unwrap_or(false)
    }

    /// Whether this node holds no private key that signs this coin's swap transactions: the coin was activated under
    /// a hardware-wallet policy or with an external signer (a browser wallet, a WalletConnect session, a public key
    /// only). The releases of a swap (claims and refunds) fall due at times nobody chooses, so the node must sign
    /// them by itself: such a coin is wallet-only, and a new swap with it is refused at its start. A swap that runs
    /// already, or is resumed, never asks. Every family answers it; a family without such a policy answers `false`.
    fn no_local_swap_key(&self) -> bool;

    fn withdraw(&self, req: WithdrawRequest) -> WithdrawFut;

    /// The error text while the coin's Electrum servers disagree about the chain, `None` otherwise and for a coin
    /// without an Electrum client (CRD ch.38 R38.6.4o item 12). While it is `Some`, a new order with the coin, the start
    /// of a new swap with it and a withdrawal of it are refused with this text.
    fn chain_disagreement(&self) -> Option<String> { None }

    /// How this coin's swap-evidence reads are judged (CRD ch.51 R100). The default is
    /// [`SwapEvidencePolicy::NotAdopted`]: today's reads and no admission refusal. A family answers its policy
    /// stored at activation once its entry in [`crate::swap_evidence::R100_ADOPTED`] is `Adopted`.
    fn swap_evidence_policy(&self) -> SwapEvidencePolicy { SwapEvidencePolicy::NotAdopted }

    /// The refusal text of an order or a swap start with this coin, `None` when the coin may trade (R100 item 4).
    fn swap_evidence_refusal(&self) -> Option<String> {
        match self.swap_evidence_policy() {
            SwapEvidencePolicy::Insufficient { .. } => Some(crate::swap_evidence::insufficient_refusal(self.ticker())),
            _ => None,
        }
    }

    /// Whether this coin's swap-evidence reads can be agreed right now, so that a swap with it may start
    /// (maintainer decision of 2026-11-25/26 under CRD ch.51 R100; see [`crate::swap_evidence::evidence_ready`]).
    /// The default, for a family that has not adopted R100 or whose swaps are off, is ready.
    ///
    /// # Errors
    ///
    /// The text `"{ticker}: swap evidence not available ({kind})"`, which names the coin and the kind only.
    async fn swap_evidence_ready(&self) -> Result<(), String> { Ok(()) }

    /// [`MmCoin::swap_evidence_ready`] for the maker's keep-alive pause: a host whose probe series has failed
    /// attempts but still has retries pending counts as answering, so the orders of the coin pause only after the
    /// last failed attempt. The swap-start refusals keep [`MmCoin::swap_evidence_ready`]. The default is the strict
    /// check, for a family without such retries.
    async fn swap_evidence_ready_for_pause(&self) -> Result<(), String> { self.swap_evidence_ready().await }

    /// Whether the wallet's chain of unconfirmed transactions on this coin has room for a swap (maintainer decisions
    /// of 2026-12-14 and 2026-12-15, see [`crate::utxo::chain_room`]); when it has and `request.reserve_for` names the
    /// swap, its places are reserved in the same step. A swap that holds places already passes without a check. The
    /// default, for a coin whose node keeps no such limit, is room.
    ///
    /// # Errors
    ///
    /// The refusal that names the coin, `A + U + N` and `L - M`.
    async fn unconfirmed_chain_room(&self, _request: ChainRoomRequest) -> Result<(), ChainRoomRefusal> { Ok(()) }

    /// [`MmCoin::unconfirmed_chain_room`] for each of `asks` at once, without a reservation: the outputs are listed and
    /// measured once for all of them. `locked` is what the running swaps still have to pay from this coin. The default,
    /// for a coin whose node keeps no such limit, is room for all.
    async fn unconfirmed_chain_rooms(
        &self,
        asks: Vec<crate::ChainRoomAsk>,
        _locked: BigDecimal,
    ) -> crate::ChainRoomJudgement {
        crate::ChainRoomJudgement::room_for_all(asks.len())
    }

    /// Whether a judgement of [`MmCoin::unconfirmed_chain_rooms`] made in the state `last` has to be made again: there
    /// is a new block, an own send, or a change of the coin's reserved places since. It sends a request only where the
    /// backend does not report new blocks by itself and a new block could change the judgement.
    async fn unconfirmed_chain_changed(&self, _last: crate::ChainRoomState) -> bool { false }

    /// The value of the node's own unconfirmed change of this coin: what the coin's own transactions sent back to the
    /// wallet and no block has mined yet (maintainer decision of 2026-12-30, Reloaded-original). It is not spendable
    /// and never funds a swap; the sizing of the maker orders counts it as still owned, so that an order is neither
    /// cancelled nor shrunk while a partly filled neighbor's change is on its way. Receipts from other senders are not
    /// counted. The default, for a coin whose spendable balance already holds its unconfirmed change, is zero.
    async fn own_unconfirmed_change(&self) -> BigDecimal { BigDecimal::from(0) }

    /// Reserves `places` in this coin's chain for the swap `uuid` without a check: a swap taking its places back after
    /// a restart, or a version-two swap at its start. The default keeps no ledger.
    fn reserve_chain_places(&self, _uuid: crate::SwapKey, _places: u32) {}

    /// Releases one place of the swap `uuid` in this coin's chain: its send was accepted by the server.
    fn release_chain_place(&self, _uuid: &crate::SwapKey) {}

    /// Releases every place of the swap `uuid` in this coin's chain: the swap ended, or its match was dropped.
    fn release_chain_places(&self, _uuid: &crate::SwapKey) {}

    fn get_raw_transaction(&self, req: RawTransactionRequest) -> RawTransactionFut;

    /// Maximum number of digits after decimal point used to denominate integer coin units (satoshis, wei, etc.)
    fn decimals(&self) -> u8;

    /// Convert input address to the specified address format.
    fn convert_to_address(&self, from: &str, to_address_format: Json) -> Result<String, String>;

    fn validate_address(&self, address: &str) -> ValidateAddressResult;

    /// Loop collecting coin transaction history and saving it to local DB
    fn process_history_loop(&self, ctx: MmArc) -> Box<dyn Future<Item = (), Error = ()> + Send>;

    /// Path to tx history file
    fn tx_history_path(&self, ctx: &MmArc) -> PathBuf {
        let my_address = self.my_address().unwrap_or_default();
        // BCH cash address format has colon after prefix, e.g. bitcoincash:
        // Colon can't be used in file names on Windows so it should be escaped
        let my_address = my_address.replace(':', "_");
        ctx.dbdir()
            .join("TRANSACTIONS")
            .join(format!("{}_{}.json", self.ticker(), my_address))
    }

    /// Loads existing tx history from file, returns empty vector if file is not found
    /// Cleans the existing file if deserialization fails
    fn load_history_from_file(&self, ctx: &MmArc) -> TxHistoryFut<Vec<TransactionDetails>> {
        load_history_from_file_impl(self, ctx)
    }

    fn save_history_to_file(&self, ctx: &MmArc, history: Vec<TransactionDetails>) -> TxHistoryFut<()> {
        save_history_to_file_impl(self, ctx, history)
    }

    /// Transaction history background sync status
    fn history_sync_status(&self) -> HistorySyncState;

    /// CRD ch.60 R60.6.7 items 1 and 2: the smallest HTLC value whose spend or refund leaves a valid output,
    /// for a coin whose HTLC spend fee is paid out of the HTLC value. `Ok(None)` means the coin is not covered
    /// by the pre-trade spend-safety check, which is the default.
    async fn spend_safe_amount(&self) -> MmResult<Option<MmNumber>, SpendSafeAmountError> { Ok(None) }

    /// Whether [`MmCoin::claim_fee_limit`] gives this coin a limit under the node's multiple `node_multiple`. It
    /// sends no request. The default is `false`: the coin has none.
    fn claim_fee_limit_applies(&self, _node_multiple: u64) -> bool { false }

    /// Plan `swap-minimum-for-claim-fee`: the least amount of this coin that an own maker order offers, a multiple of
    /// the fee of a claim (the coin's own multiple, or `node_multiple`). `Ok(None)` means the coin has no such limit,
    /// which is the default. The answer tells a real estimate of the fee rate from the default one.
    ///
    /// # Errors
    ///
    /// The fee could not be read; what the caller knows from an earlier reading stays valid.
    async fn claim_fee_limit(&self, _node_multiple: u64) -> MmResult<Option<ClaimFeeLimit>, SpendSafeAmountError> {
        Ok(None)
    }

    /// Get fee to be paid per 1 swap transaction
    fn get_trade_fee(&self) -> Box<dyn Future<Item = TradeFee, Error = String> + Send>;

    /// Get fee to be paid by sender per whole swap using the sending value and check if the wallet has sufficient balance to pay the fee.
    async fn get_sender_trade_fee(
        &self,
        value: TradePreimageValue,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee>;

    /// [`Self::get_sender_trade_fee`] with the balance and allowance reads it makes taken in `mode` (CRD ch.35, status
    /// note of 2026-12-27 after T35.69, item 4). A coin without a read cache ignores the mode.
    async fn get_sender_trade_fee_by_mode(
        &self,
        value: TradePreimageValue,
        stage: FeeApproxStage,
        _mode: ReadMode,
    ) -> TradePreimageResult<TradeFee> {
        self.get_sender_trade_fee(value, stage).await
    }

    /// Get fee to be paid by receiver per whole swap and check if the wallet has sufficient balance to pay the fee.
    fn get_receiver_trade_fee(&self, stage: FeeApproxStage) -> TradePreimageFut<TradeFee>;

    /// Get transaction fee the Taker has to pay to send a `TakerFee` transaction and check if the wallet has sufficient balance to pay the fee.
    async fn get_fee_to_send_taker_fee(
        &self,
        dex_fee_amount: BigDecimal,
        stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee>;

    /// [`Self::get_fee_to_send_taker_fee`] with the gas estimate it makes taken in `mode` (CRD ch.57, status note of
    /// 2026-12-31 after R57.5.3b, item 6). A coin without a read cache ignores the mode.
    async fn get_fee_to_send_taker_fee_by_mode(
        &self,
        dex_fee_amount: BigDecimal,
        stage: FeeApproxStage,
        _mode: ReadMode,
    ) -> TradePreimageResult<TradeFee> {
        self.get_fee_to_send_taker_fee(dex_fee_amount, stage).await
    }

    /// required transaction confirmations number to ensure double-spend safety
    fn required_confirmations(&self) -> u64;

    /// whether coin requires notarization to ensure double-spend safety
    fn requires_notarization(&self) -> bool;

    /// set required transaction confirmations number
    fn set_required_confirmations(&self, confirmations: u64);

    /// set requires notarization
    fn set_requires_notarization(&self, requires_nota: bool);

    /// Get swap contract address if the coin uses it in Atomic Swaps.
    fn swap_contract_address(&self) -> Option<BytesJson>;

    /// The minimum number of confirmations at which a transaction is considered mature.
    fn mature_confirmations(&self) -> Option<u32>;

    /// Get some of the coin config info in serialized format for p2p messaging.
    fn coin_protocol_info(&self) -> Vec<u8>;

    /// Check if serialized coin protocol info is supported by current version.
    fn is_coin_protocol_supported(&self, info: &Option<Vec<u8>>) -> bool;

    /// The capability keys whose absence from a counterparty's protocol information makes
    /// [`MmCoin::is_coin_protocol_supported`] decline it at this moment (CRD ch.59 R59.4C.1). Empty for a
    /// coin that requires nothing. The acceptance check reads the same source, so the two cannot disagree.
    /// Reading it has no side effect and writes no log line.
    fn required_counterparty_capabilities(&self) -> Vec<&'static str> { Vec::new() }

    /// Compressed public key of the network-designated burn address for this
    /// coin family. Empty when burn is not configured for the coin.
    fn burn_pubkey(&self) -> Vec<u8> { Vec::new() }

    /// True iff the burn portion should be attached as an `OP_RETURN` output
    /// rather than sent to a P2PKH burn address (currently KMD-only).
    fn should_burn_directly(&self) -> bool { false }

    /// True iff this coin participates in the pre-burn DEX-fee split.
    fn should_burn_dex_fee(&self) -> bool { false }
}
#[async_trait]
pub trait BalanceTradeFeeUpdatedHandler {
    async fn balance_updated(&self, coin: &MmCoinEnum, new_balance: &BigDecimal);
}
#[async_trait]
pub trait CoinWithDerivationMethod {
    type Address;
    type HDWallet;

    fn derivation_method(&self) -> &DerivationMethod<Self::Address, Self::HDWallet>;

    fn has_hd_wallet_derivation_method(&self) -> bool {
        matches!(self.derivation_method(), DerivationMethod::HDWallet(_))
    }
}
pub type RpcTransportEventHandlerShared = Arc<dyn RpcTransportEventHandler + Send + Sync + 'static>;
/// Common methods to measure the outgoing requests and incoming responses statistics.
pub trait RpcTransportEventHandler {
    fn debug_info(&self) -> String;

    fn on_outgoing_request(&self, data: &[u8]);

    fn on_incoming_response(&self, data: &[u8]);

    fn on_connected(&self, address: String) -> Result<(), String>;
}
impl fmt::Debug for dyn RpcTransportEventHandler + Send + Sync {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "{}", self.debug_info()) }
}
impl RpcTransportEventHandler for RpcTransportEventHandlerShared {
    fn debug_info(&self) -> String { self.deref().debug_info() }

    fn on_outgoing_request(&self, data: &[u8]) { self.as_ref().on_outgoing_request(data) }

    fn on_incoming_response(&self, data: &[u8]) { self.as_ref().on_incoming_response(data) }

    fn on_connected(&self, address: String) -> Result<(), String> { self.as_ref().on_connected(address) }
}
impl<T: RpcTransportEventHandler> RpcTransportEventHandler for Vec<T> {
    fn debug_info(&self) -> String {
        let selfi: Vec<String> = self.iter().map(|x| x.debug_info()).collect();
        format!("{:?}", selfi)
    }

    fn on_outgoing_request(&self, data: &[u8]) {
        for handler in self {
            handler.on_outgoing_request(data)
        }
    }

    fn on_incoming_response(&self, data: &[u8]) {
        for handler in self {
            handler.on_incoming_response(data)
        }
    }

    fn on_connected(&self, address: String) -> Result<(), String> {
        for handler in self {
            try_s!(handler.on_connected(address.clone()))
        }
        Ok(())
    }
}

/// The wall-clock refund rule (CRD ch.51 §51.6E R88 item 1): refundable once `now` is strictly past the lock
/// time, otherwise a wait of the difference plus one second, uncapped.
pub(crate) fn wall_clock_refund_eligibility(now: u64, locktime: u64) -> CanRefundHtlc {
    if now > locktime {
        CanRefundHtlc::CanRefundNow
    } else {
        CanRefundHtlc::HaveToWait(locktime - now + 1)
    }
}
