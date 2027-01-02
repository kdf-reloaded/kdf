//! # Purpose
//! The steps of the SPL legs of the legacy swap (CRD ch.40 §40.6D) that a SOL leg does not have: the freeze check of
//! the token accounts, the token payment's send, the dex fee of a token and the fee answers and admission figure of a
//! token leg. The steps both legs share (validation, claim, refund, spend search, secret) are those of `swap_sol`,
//! called with [`SplTerms`].
//!
//! # Rules implemented
//! - R40.6D.6: the amount is a whole number of the token's smallest units; before the payment is sent, and at the swap
//!   start, the token accounts involved that exist (this node's and the counterparty's associated token account for
//!   the mint) are read, and a frozen one refuses the swap.
//! - R40.6D.7: a payment already on the chain is the answer to a repeated send.
//! - R40.6D.13: the dex fee of a token is a `TransferChecked` of the mint to the fee address's associated token
//!   account, created first when it is missing, with the memo of the swap's uuid.
//! - R40.6D.14 and the S6c status note after it: the fee answers and the admission figure, in SOL.
//! - D40.6B.4 (a): a token of any other program than the classic Token program is refused in every swap operation,
//!   without a node read.
//!
//! # Invariants
//! - Every operation needs the platform's program (`require_program` of the platform coin).
//! - A failed read of the freeze check is tried again until the validation deadline of `SwapTiming`; a state still
//!   unread then refuses the swap, it never passes it.
//! - An account at a token account's address that is not a token account of the classic Token program counts as
//!   missing: the freeze check passes it, and the claim, the refund, the dex fee, the fee answers and the admission
//!   figure add or price the creation of the token account (`classic_token_account_exists` of the platform coin).
//! - Nothing here puts a key-derived value into an error text.

use super::spl::{SplToken, SPL_TOKEN_ACCOUNT_LEN, TOKEN_2022_NOT_SUPPORTED};
use super::swap_decode::{signer_keys, SwapTxView};
use super::swap_program::{classic_token_account, classic_token_account_state, create_classic_token_account,
                          memo_instruction, SplTerms, CLASSIC_TOKEN_PROGRAM};
use super::swap_sol::{ceil_token_units, exact_token_units, judge_fee, PricingTerms, SolanaSwapTx, SwapSide,
                      PAYMENT_ACCOUNT_SPACE};
use crate::solana::solana_common::WALLET_ACCOUNT_LEN;
use crate::solana::SolanaCommonOps;
use crate::{DexFee, TradeFee, TransactionEnum, TransactionErr, ValidateFeeArgs};
use bigdecimal::BigDecimal;
use common::executor::Timer;
use common::now_ms;
use solana_message::Instruction;
use solana_pubkey::Pubkey;
use spl_token::instruction::TokenInstruction;

/// The two token accounts the freeze check reads, with the words that name each in a refusal.
const OWN_ACCOUNT: &str = "the node's own token account";
const COUNTERPARTY_ACCOUNT: &str = "the counterparty's token account";

/// Whether `view` holds a `TransferChecked` of the classic Token program, top-level or inner, of `mint` from
/// `authority`'s associated token account for `mint` to `destination`, whose authority is `authority` and a signer of
/// the transaction, moving at least `expected` by itself (R40.6D.13: the source is a token account that key owns and
/// signs for). Amounts of several transfers are not summed, and a plain `Transfer` does not count.
fn moves_token_fee(
    view: &SwapTxView,
    signers: &[Pubkey],
    mint: &Pubkey,
    authority: &Pubkey,
    destination: &Pubkey,
    expected: u64,
) -> bool {
    let source = classic_token_account(authority, mint);
    signers.contains(authority)
        && view.instructions.iter().any(|ix| {
            ix.program == CLASSIC_TOKEN_PROGRAM
                && matches!(
                    TokenInstruction::unpack(&ix.data),
                    Ok(TokenInstruction::TransferChecked { amount, .. }) if amount >= expected
                )
                && ix.accounts.first() == Some(&source)
                && ix.accounts.get(1) == Some(mint)
                && ix.accounts.get(2) == Some(destination)
                && ix.accounts.get(3) == Some(authority)
        })
}

impl SplToken {
    /// The refusal of a token of any other program than the classic Token program (D40.6B.4 (a)): the activation's
    /// text, after the ticker and a colon.
    pub(crate) fn require_classic(&self) -> Result<(), String> {
        if self.conf.program_id == CLASSIC_TOKEN_PROGRAM {
            Ok(())
        } else {
            Err(format!("{}: {}", self.conf.ticker, TOKEN_2022_NOT_SUPPORTED))
        }
    }

    /// The platform's program, once the token is a classic one.
    pub(crate) fn require_swap_program(&self) -> Result<Pubkey, String> {
        self.require_classic()?;
        self.platform_coin.require_program()
    }

    pub(crate) fn mint(&self) -> Pubkey { self.conf.token_contract_address }

    /// The start check of an SPL leg (R40.6D.6): the token accounts of the mint of this node and of the counterparty
    /// (its swap key field `other_field`) that exist must not be frozen. S11d calls it at the swap start.
    ///
    /// # Errors
    ///
    /// The token is not a classic one, the platform cannot trade, the key field is refused, an account is frozen, or
    /// the accounts could not be read before the deadline.
    pub async fn check_swap_token_accounts(&self, other_field: &[u8]) -> Result<(), String> {
        self.require_swap_program()?;
        let counterparty = self.platform_coin.counterparty_key(other_field)?;
        self.token_accounts_not_frozen(&counterparty).await
    }

    /// The freeze check of R40.6D.6 against `counterparty`: both accounts are read from one node of the pool at
    /// `finalized`; an account that does not exist is not frozen, and an account at the address that is not a token
    /// account of the classic Token program counts as one that does not exist. A failed read is tried again with the
    /// validation's deadline and poll interval; an account still unread at the deadline refuses.
    pub(crate) async fn token_accounts_not_frozen(&self, counterparty: &Pubkey) -> Result<(), String> {
        let platform = &self.platform_coin;
        let mint = self.mint();
        let accounts = [
            (classic_token_account(&platform.my_pubkey(), &mint), OWN_ACCOUNT),
            (classic_token_account(counterparty, &mint), COUNTERPARTY_ACCOUNT),
        ];
        let timing = platform.timing();
        let deadline =
            now_ms().saturating_add(u64::try_from(timing.validation_deadline.as_millis()).unwrap_or(u64::MAX));
        loop {
            let read = platform
                .rpc()
                .run(|node| async move {
                    let mut found = Vec::with_capacity(accounts.len());
                    for (address, _) in &accounts {
                        found.push(node.get_account_info_finalized(address).await?);
                    }
                    Ok(found)
                })
                .await;
            match read {
                Ok(found) => {
                    for ((_, name), account) in accounts.iter().zip(found) {
                        let frozen = account
                            .and_then(|account| classic_token_account_state(&account.owner, &account.data))
                            .is_some_and(|state| state.frozen);
                        if frozen {
                            return Err(format!("The swap is refused: {name} for the token is frozen"));
                        }
                    }
                    return Ok(());
                },
                Err(e) => {
                    if now_ms() >= deadline {
                        return Err(format!(
                            "The swap is refused: the token accounts could not be read: {e}"
                        ));
                    }
                    Timer::sleep(timing.poll.as_secs_f64()).await;
                },
            }
        }
    }

    /// The terms of a token payment this node sends.
    fn my_terms(
        &self,
        my_field: &[u8],
        other_field: &[u8],
        secret_hash: &[u8],
        time_lock: u32,
        amount: &BigDecimal,
    ) -> Result<SplTerms, String> {
        self.platform_coin.my_spl_payment_terms(
            my_field,
            other_field,
            secret_hash,
            time_lock,
            amount,
            &self.mint(),
            self.conf.decimals,
        )
    }

    /// Sends the token payment (R40.6D.6, R40.6D.7): a payment with the same terms already on the chain is the answer
    /// and nothing is sent; otherwise the freeze check runs, and only when it passes is the payment sent.
    pub(crate) async fn send_spl_payment(
        &self,
        my_field: &[u8],
        other_field: &[u8],
        secret_hash: &[u8],
        time_lock: u32,
        amount: &BigDecimal,
    ) -> Result<SolanaSwapTx, TransactionErr> {
        let plain = TransactionErr::Plain;
        self.require_classic().map_err(plain)?;
        let terms = self
            .my_terms(my_field, other_field, secret_hash, time_lock, amount)
            .map_err(plain)?;
        let platform = &self.platform_coin;
        let program = platform.require_program().map_err(plain)?;
        match platform.find_payment_wire(&program, &terms).await {
            Err(e) => Err(plain(e)),
            Ok(Some(wire)) => SolanaSwapTx::from_wire(&wire).map_err(plain),
            Ok(None) => {
                self.token_accounts_not_frozen(&terms.receiver).await.map_err(plain)?;
                platform
                    .send_instructions(vec![terms.payment_instruction(&program)])
                    .await
            },
        }
    }

    /// Whether the classic token account of `wallet` for the mint exists at `finalized`, from one node. An account at
    /// its address that is not a token account counts as missing.
    async fn token_account_exists(&self, wallet: &Pubkey) -> Result<bool, String> {
        let account = classic_token_account(wallet, &self.mint());
        self.platform_coin.classic_token_account_exists(&account).await
    }

    /// The instructions of a token dex fee of `units` to `owner` (R40.6D.13): the creation of the fee address's token
    /// account when `create`, the `TransferChecked` from this node's token account, signed by its key, and the memo.
    fn fee_instructions(
        &self,
        owner: &Pubkey,
        units: u64,
        memo: &str,
        create: bool,
    ) -> Result<Vec<Instruction>, String> {
        let me = self.platform_coin.my_pubkey();
        let mint = self.mint();
        let mut instructions = Vec::with_capacity(3);
        if create {
            instructions.push(create_classic_token_account(&me, owner, &mint));
        }
        instructions.push(
            spl_token::instruction::transfer_checked(
                &CLASSIC_TOKEN_PROGRAM,
                &classic_token_account(&me, &mint),
                &mint,
                &classic_token_account(owner, &mint),
                &me,
                &[],
                units,
                self.conf.decimals,
            )
            .map_err(|_| "The token transfer could not be built".to_owned())?,
        );
        instructions.push(memo_instruction(memo));
        Ok(instructions)
    }

    /// Sends the dex fee of a token (R40.6D.13): the fee amount rounded up to the token's smallest unit. When the fee
    /// address's token account is not known to exist, the same transaction first creates it (idempotently, this node
    /// paying); a failed read adds the creation too, which creates nothing when the account exists.
    pub(crate) async fn send_spl_taker_fee(
        &self,
        dex_fee: &DexFee,
        fee_addr: &[u8],
        uuid: &[u8],
    ) -> Result<SolanaSwapTx, TransactionErr> {
        let plain = TransactionErr::Plain;
        self.require_swap_program().map_err(plain)?;
        let DexFee::Standard(amount) = dex_fee else {
            return Err(plain("Only the standard dex fee is sent for Solana coins".to_owned()));
        };
        let owner = Pubkey::new_from_array(
            <[u8; 32]>::try_from(fee_addr).map_err(|_| plain("The fee address is not 32 bytes".to_owned()))?,
        );
        let units = ceil_token_units(&amount.to_decimal(), self.conf.decimals).map_err(plain)?;
        let memo = crate::SolanaCoin::memo_text(uuid).map_err(plain)?;
        let create = !matches!(self.token_account_exists(&owner).await, Ok(true));
        let instructions = self.fee_instructions(&owner, units, &memo, create).map_err(plain)?;
        self.platform_coin.send_instructions(instructions).await
    }

    /// Validates the dex fee of a token (R40.6D.13): as for SOL (final and successful, paid by the taker's key, the
    /// memo, the block height), and one `TransferChecked` of the classic Token program for the mint, from the taker's
    /// associated token account for the mint and whose authority is the taker's key and a signer, moves at least the
    /// expected amount to the fee address's token account.
    pub(crate) async fn validate_spl_fee(&self, args: ValidateFeeArgs<'_>) -> Result<(), String> {
        self.require_swap_program()?;
        let TransactionEnum::SolanaTransaction(tx) = args.fee_tx else {
            return Err("The fee transaction is not a Solana transaction".to_owned());
        };
        let DexFee::Standard(amount) = args.dex_fee else {
            return Err("Only the standard dex fee is valid for Solana coins".to_owned());
        };
        let platform = &self.platform_coin;
        let expected = ceil_token_units(&amount.to_decimal(), self.conf.decimals)?;
        let sender = platform.fee_sender(args.expected_sender)?;
        let owner = Pubkey::new_from_array(
            <[u8; 32]>::try_from(args.fee_addr).map_err(|_| "The fee address is not 32 bytes".to_owned())?,
        );
        let mint = self.mint();
        let destination = classic_token_account(&owner, &mint);
        let memo = crate::SolanaCoin::memo_text(args.uuid)?;
        let (view, height) = platform.read_fee_transaction(tx.signature()).await?;
        let signers = signer_keys(&view.wire)?;
        judge_fee(&view, height, &sender, &memo, args.min_block_number, |view| {
            moves_token_fee(view, &signers, &mint, &sender, &destination, expected)
        })
    }

    /// Terms for pricing only: the type has no way into a sent transaction.
    fn pricing_terms(&self) -> PricingTerms<SplTerms> {
        PricingTerms::new(SplTerms {
            sender: self.platform_coin.my_pubkey(),
            receiver: Pubkey::new_from_array([1u8; 32]),
            mint: self.mint(),
            secret_hash: [0u8; 32],
            lock_time: 0,
            amount: 1,
        })
    }

    /// The rent-exempt minimum of an account of `len` bytes, read from the node.
    async fn rent(&self, len: usize) -> Result<u64, String> {
        self.platform_coin
            .rpc()
            .get_minimum_balance_for_rent_exemption(len)
            .await
            .map_err(|e| format!("The rent could not be read: {e}"))
    }

    /// The sender's figures (R40.6D.14): the payment's transaction fee and the rents it deposits, the payment account
    /// and the vault.
    async fn payment_fee_and_rents(&self, program: &Pubkey) -> Result<(u64, u64), String> {
        let platform = &self.platform_coin;
        let fee = platform
            .fee_of(vec![self.pricing_terms().payment_instruction(program)])
            .await?;
        let rents = self
            .rent(PAYMENT_ACCOUNT_SPACE)
            .await?
            .checked_add(self.rent(SPL_TOKEN_ACCOUNT_LEN).await?)
            .ok_or("The rent overflows")?;
        Ok((fee, rents))
    }

    /// The receiver's figure (R40.6D.14): the claim's fee, plus the rent of this node's token account when it has none
    /// (the claim then creates it).
    async fn claim_lamports(&self, program: &Pubkey) -> Result<u64, String> {
        let me = self.platform_coin.my_pubkey();
        let pricing = self.pricing_terms();
        let create = !self.token_account_exists(&me).await?;
        let mut instructions: Vec<Instruction> = Vec::with_capacity(2);
        if create {
            instructions.extend(pricing.create_token_account(&me));
        }
        instructions.push(pricing.spend_instruction(program));
        let fee = self.platform_coin.fee_of(instructions).await?;
        let rent = if create {
            self.rent(SPL_TOKEN_ACCOUNT_LEN).await?
        } else {
            0
        };
        fee.checked_add(rent).ok_or_else(|| "The fee overflows".to_owned())
    }

    /// The taker fee's figure (R40.6D.14): the fee transaction's fee, plus the rent of the fee address's token account
    /// when it does not exist (the fee transaction then creates it).
    async fn taker_fee_lamports(&self) -> Result<u64, String> {
        let owner = self
            .platform_coin
            .dex_fee_owner()
            .ok_or_else(|| "The network's dex-fee address is not known".to_owned())?;
        let create = !self.token_account_exists(&owner).await?;
        let instructions = self.fee_instructions(&owner, 1, "00000000-0000-0000-0000-000000000000", create)?;
        let fee = self.platform_coin.fee_of(instructions).await?;
        let rent = if create {
            self.rent(SPL_TOKEN_ACCOUNT_LEN).await?
        } else {
            0
        };
        fee.checked_add(rent).ok_or_else(|| "The fee overflows".to_owned())
    }

    /// The sender's fee answer (R40.6D.14): the payment's fee plus the rents it deposits, in SOL. Its errors name the
    /// token.
    pub(crate) async fn spl_sender_trade_fee(&self) -> Result<TradeFee, String> {
        let answer = async {
            let program = self.require_swap_program()?;
            let (fee, rents) = self.payment_fee_and_rents(&program).await?;
            Ok::<_, String>(
                self.platform_coin
                    .sol_fee(fee.checked_add(rents).ok_or("The fee overflows")?),
            )
        };
        answer.await.map_err(|e| self.named(e))
    }

    /// An error of a fee answer names the token: its ticker, a colon and the error, unless the error starts with the
    /// ticker already.
    fn named(&self, error: String) -> String {
        let ticker = &self.conf.ticker;
        if error.starts_with(ticker.as_str()) {
            error
        } else {
            format!("{ticker}: {error}")
        }
    }

    /// The receiver's fee answer (R40.6D.14), in SOL.
    pub(crate) async fn spl_receiver_trade_fee(&self) -> Result<TradeFee, String> {
        let answer = async {
            let program = self.require_swap_program()?;
            Ok::<_, String>(self.platform_coin.sol_fee(self.claim_lamports(&program).await?))
        };
        answer.await.map_err(|e| self.named(e))
    }

    /// The taker fee's fee answer (R40.6D.14), in SOL.
    pub(crate) async fn spl_taker_fee_trade_fee(&self) -> Result<TradeFee, String> {
        let answer = async {
            self.require_swap_program()?;
            Ok::<_, String>(self.platform_coin.sol_fee(self.taker_fee_lamports().await?))
        };
        answer.await.map_err(|e| self.named(e))
    }

    /// The SOL a node must hold to be admitted to a token swap as `side` (R40.6D.14, the S6c status note): the sending
    /// side's payment fee, its rent deposits (the payment account and the vault), one refund's fee, the rent of one
    /// classic token account (the refund may have to create the sender's token account again, and pays that rent
    /// before the deposits come back in the same transaction), the rent-exempt minimum of the wallet's own account,
    /// and for a taker the taker fee's figures; the receiving side's claim fee and the rent of its token account when
    /// it has none. The token amount is not part of it.
    ///
    /// # Errors
    ///
    /// The token is not a classic one, the platform cannot trade, a read failed, or the figure overflows.
    pub async fn swap_admission_lamports(&self, side: SwapSide) -> Result<u64, String> {
        let program = self.require_swap_program()?;
        let overflow = || "The admission figure overflows".to_owned();
        match side {
            SwapSide::Receiver => self.claim_lamports(&program).await,
            SwapSide::Sender { taker_fee } => {
                let platform = &self.platform_coin;
                let me = platform.my_pubkey();
                let pricing = self.pricing_terms();
                let (fee, rents) = self.payment_fee_and_rents(&program).await?;
                let mut refund: Vec<Instruction> = pricing.create_token_account(&me).into_iter().collect();
                refund.push(pricing.refund_instruction(&program));
                let refund = platform.fee_of(refund).await?;
                let recreated = self.rent(SPL_TOKEN_ACCOUNT_LEN).await?;
                // Not spent, so not part of any fee answer.
                let reserve = self.rent(WALLET_ACCOUNT_LEN).await?;
                let mut total = fee
                    .checked_add(rents)
                    .and_then(|t| t.checked_add(refund))
                    .and_then(|t| t.checked_add(recreated))
                    .and_then(|t| t.checked_add(reserve))
                    .ok_or_else(overflow)?;
                if taker_fee {
                    total = total
                        .checked_add(self.taker_fee_lamports().await?)
                        .ok_or_else(overflow)?;
                }
                Ok(total)
            },
        }
    }

    /// A volume that is not a whole number of the token's smallest units is refused (R40.6D.6).
    pub(crate) fn check_spl_volume_units(&self, volume: &BigDecimal) -> Result<(), String> {
        self.require_classic()?;
        exact_token_units(volume, self.conf.decimals).map(|_| ())
    }
}
