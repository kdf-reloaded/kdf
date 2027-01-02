use super::*;
use ethereum_types::U256;

/// An EVM node rejected a transaction, or a gas-limit estimation, because its fee cap (a `maxFeePerGas`, or
/// the legacy price a node treats as one) is below the block base fee (CRD ch.56 R5).
///
/// Every error type that can carry the rejection holds this one payload as its own variant, so the
/// condition is never flattened into a transport or internal error. The amounts are those the node
/// quoted, when it quoted them; both are in wei.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FeeCapBelowBaseFee {
    /// The cap the transaction or the estimation request offered.
    #[serde(with = "optional_wei_decimal")]
    pub max_fee_per_gas: Option<U256>,
    /// The block base fee the node validated it against.
    #[serde(with = "optional_wei_decimal")]
    pub base_fee: Option<U256>,
    /// The node label the transport appended to the node's text, in its host-only form (CRD ch.35 R35.1.17).
    pub node: Option<String>,
}

impl FeeCapBelowBaseFee {
    /// An amount in gwei with the exact wei in parentheses, e.g. `0.260384509 gwei (260384509 wei)`.
    fn amount_text(wei: U256) -> String {
        let gwei = U256::from(1_000_000_000u64);
        let (whole, fraction) = (wei / gwei, (wei % gwei).as_u64());
        let fraction = format!("{fraction:09}");
        let fraction = fraction.trim_end_matches('0');
        if fraction.is_empty() {
            format!("{whole} gwei ({wei} wei)")
        } else {
            format!("{whole}.{fraction} gwei ({wei} wei)")
        }
    }
}

impl fmt::Display for FeeCapBelowBaseFee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "The fee cap is below the block base fee")?;
        match (self.max_fee_per_gas, self.base_fee) {
            (Some(cap), Some(base)) => write!(
                f,
                ": the fee cap offered was {}, the base fee {}",
                Self::amount_text(cap),
                Self::amount_text(base)
            )?,
            (Some(cap), None) => write!(f, ": the fee cap offered was {}", Self::amount_text(cap))?,
            (None, Some(base)) => write!(f, ": the base fee was {}", Self::amount_text(base))?,
            (None, None) => {},
        }
        if let Some(node) = &self.node {
            write!(f, " (node {node})")?;
        }
        Ok(())
    }
}

/// `Option<U256>` as a decimal string in the JSON of an error, not the hexadecimal of `U256`'s own form.
mod optional_wei_decimal {
    use ethereum_types::U256;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<U256>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(wei) => serializer.serialize_some(&wei.to_string()),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<U256>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| U256::from_dec_str(&text).map_err(serde::de::Error::custom))
            .transpose()
    }
}

#[derive(Debug, Deserialize, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum RawTransactionError {
    #[display(fmt = "No such coin {}", coin)]
    NoSuchCoin { coin: String },
    #[display(fmt = "Invalid  hash: {}", _0)]
    InvalidHashError(String),
    #[display(fmt = "Transport error: {}", _0)]
    Transport(String),
    #[display(fmt = "Hash does not exist: {}", _0)]
    HashNotExist(String),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
    #[display(fmt = "Transaction decode error: {}", _0)]
    DecodeError(String),
    #[display(fmt = "Invalid param: {}", _0)]
    InvalidParam(String),
    #[display(fmt = "Non-existent previous output: {}", _0)]
    NonExistentPrevOutputError(String),
    #[display(fmt = "Signing error: {}", _0)]
    SigningError(String),
    #[display(fmt = "Not implemented for this coin {}", coin)]
    NotImplemented { coin: String },
    #[display(fmt = "Transaction error {}", _0)]
    TransactionError(String),
}
impl HttpStatusCode for RawTransactionError {
    fn status_code(&self) -> StatusCode {
        match self {
            RawTransactionError::InternalError(_) | RawTransactionError::SigningError(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            },
            RawTransactionError::NoSuchCoin { .. }
            | RawTransactionError::InvalidHashError(_)
            | RawTransactionError::HashNotExist(_)
            | RawTransactionError::DecodeError(_)
            | RawTransactionError::InvalidParam(_)
            | RawTransactionError::NonExistentPrevOutputError(_)
            | RawTransactionError::TransactionError(_) => StatusCode::BAD_REQUEST,
            RawTransactionError::NotImplemented { .. } => StatusCode::NOT_IMPLEMENTED,
            RawTransactionError::Transport(_) => StatusCode::BAD_GATEWAY,
        }
    }
}
impl From<CoinFindError> for RawTransactionError {
    fn from(e: CoinFindError) -> Self {
        match e {
            CoinFindError::NoSuchCoin { coin } => RawTransactionError::NoSuchCoin { coin },
        }
    }
}
#[derive(Debug, Display)]
pub enum TxHistoryError {
    ErrorSerializing(String),
    ErrorDeserializing(String),
    ErrorSaving(String),
    ErrorLoading(String),
    ErrorClearing(String),
    NotSupported(String),
    InternalError(String),
}
#[derive(Debug, Display)]
pub enum PrivKeyNotAllowed {
    #[display(fmt = "Hardware Wallet is not supported")]
    HardwareWalletNotSupported,
    /// The coin was activated by a public key (watch-only, CRD ch.36 R36.14.16 -- R36.14.18) and holds no key this
    /// node signs with, so every path that would sign is refused with this error.
    #[display(fmt = "The coin is watch-only and holds no signing key")]
    WatchOnlyCoin,
    /// The coin was activated with a WalletConnect session (CRD ch.36 R36.14.13 -- R36.14.15): the paired wallet
    /// signs and this node holds no key, so every path that would sign with a node-held key is refused with this
    /// error.
    #[display(fmt = "The coin signs through a WalletConnect wallet and holds no signing key")]
    WalletConnectCoin,
}
#[derive(Clone, Debug, Display, PartialEq, Serialize)]
pub enum UnexpectedDerivationMethod {
    #[display(fmt = "Iguana private key is unavailable")]
    IguanaPrivKeyUnavailable,
    #[display(fmt = "HD wallet is unavailable")]
    HDWalletUnavailable,
}
/// CRD ch.60 R60.6.7 item 6: the safe amount of a coin could not be computed because a dynamic-fee estimate
/// was unavailable. No placeholder estimate is substituted.
#[derive(Debug, Display)]
pub enum SpendSafeAmountError {
    #[display(fmt = "The HTLC spend fee estimate is unavailable: {}", _0)]
    EstimateUnavailable(String),
}

#[derive(Debug, Display)]
pub enum TradePreimageError {
    #[display(
        fmt = "Not enough {} to preimage the trade: available {}, required at least {}",
        coin,
        available,
        required
    )]
    NotSufficientBalance {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
    },
    #[display(fmt = "The amount {} less than minimum transaction amount {}", amount, threshold)]
    AmountIsTooSmall { amount: BigDecimal, threshold: BigDecimal },
    #[display(fmt = "Transport error: {}", _0)]
    Transport(String),
    /// CRD ch.56 R5: an EVM node rejected the estimation or the transaction for a fee cap below the block
    /// base fee.
    #[display(fmt = "{}", _0)]
    FeeCapBelowBaseFee(FeeCapBelowBaseFee),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
}
impl From<NumConversError> for TradePreimageError {
    fn from(e: NumConversError) -> Self { TradePreimageError::InternalError(e.to_string()) }
}
impl From<UnexpectedDerivationMethod> for TradePreimageError {
    fn from(e: UnexpectedDerivationMethod) -> Self { TradePreimageError::InternalError(e.to_string()) }
}
impl TradePreimageError {
    /// Construct [`TradePreimageError`] from [`GenerateTxError`] using additional `coin` and `decimals`.
    pub fn from_generate_tx_error(
        gen_tx_err: GenerateTxError,
        coin: String,
        decimals: u8,
        is_upper_bound: bool,
    ) -> TradePreimageError {
        match gen_tx_err {
            GenerateTxError::EmptyUtxoSet { required } => {
                let required = big_decimal_from_sat_unsigned(required, decimals);
                TradePreimageError::NotSufficientBalance {
                    coin,
                    available: BigDecimal::from(0),
                    required,
                }
            },
            GenerateTxError::EmptyOutputs => TradePreimageError::InternalError(gen_tx_err.to_string()),
            GenerateTxError::OutputValueLessThanDust { value, dust } => {
                if is_upper_bound {
                    // If the preimage value is [`TradePreimageValue::UpperBound`], then we had to pass the account balance as the output value.
                    if value == 0 {
                        let required = big_decimal_from_sat_unsigned(dust, decimals);
                        TradePreimageError::NotSufficientBalance {
                            coin,
                            available: big_decimal_from_sat_unsigned(value, decimals),
                            required,
                        }
                    } else {
                        let error = format!(
                            "Output value {} (equal to the account balance) less than dust {}. Probably, dust is not set or outdated",
                            value, dust
                        );
                        TradePreimageError::InternalError(error)
                    }
                } else {
                    let amount = big_decimal_from_sat_unsigned(value, decimals);
                    let threshold = big_decimal_from_sat_unsigned(dust, decimals);
                    TradePreimageError::AmountIsTooSmall { amount, threshold }
                }
            },
            GenerateTxError::DeductFeeFromOutputFailed {
                output_value, required, ..
            } => {
                let available = big_decimal_from_sat_unsigned(output_value, decimals);
                let required = big_decimal_from_sat_unsigned(required, decimals);
                TradePreimageError::NotSufficientBalance {
                    coin,
                    available,
                    required,
                }
            },
            GenerateTxError::NotEnoughUtxos { sum_utxos, required } => {
                let available = big_decimal_from_sat_unsigned(sum_utxos, decimals);
                let required = big_decimal_from_sat_unsigned(required, decimals);
                TradePreimageError::NotSufficientBalance {
                    coin,
                    available,
                    required,
                }
            },
            GenerateTxError::Transport(e) => TradePreimageError::Transport(e),
            GenerateTxError::Internal(e) => TradePreimageError::InternalError(e),
        }
    }
}
/// The reason of unsuccessful conversion of two internal numbers, e.g. `u64` from `BigNumber`.
#[derive(Debug, Display)]
pub struct NumConversError(pub(crate) String);
impl From<ParseBigDecimalError> for NumConversError {
    fn from(e: ParseBigDecimalError) -> Self { NumConversError::new(e.to_string()) }
}
impl NumConversError {
    pub fn new(description: String) -> NumConversError { NumConversError(description) }

    pub fn description(&self) -> &str { &self.0 }
}
#[derive(Clone, Debug, Display, PartialEq)]
pub enum BalanceError {
    #[display(fmt = "Transport: {}", _0)]
    Transport(String),
    #[display(fmt = "Invalid response: {}", _0)]
    InvalidResponse(String),
    UnexpectedDerivationMethod(UnexpectedDerivationMethod),
    #[display(fmt = "Wallet storage error: {}", _0)]
    WalletStorageError(String),
    /// CRD ch.56 R5: an EVM node rejected the request for a fee cap below the block base fee.
    #[display(fmt = "{}", _0)]
    FeeCapBelowBaseFee(FeeCapBelowBaseFee),
    #[display(fmt = "Internal: {}", _0)]
    Internal(String),
}
#[derive(Debug, PartialEq, Display)]
pub enum GetNonZeroBalance {
    #[display(fmt = "Internal error when retrieving balance")]
    MyBalanceError(BalanceError),
    #[display(fmt = "Balance is zero")]
    BalanceIsZero,
}
impl From<BalanceError> for GetNonZeroBalance {
    fn from(e: BalanceError) -> Self { GetNonZeroBalance::MyBalanceError(e) }
}
impl From<NumConversError> for BalanceError {
    fn from(e: NumConversError) -> Self { BalanceError::Internal(e.to_string()) }
}
impl From<UnexpectedDerivationMethod> for BalanceError {
    fn from(e: UnexpectedDerivationMethod) -> Self { BalanceError::UnexpectedDerivationMethod(e) }
}
impl From<Bip32Error> for BalanceError {
    fn from(e: Bip32Error) -> Self { BalanceError::Internal(e.to_string()) }
}
#[derive(Debug, Deserialize, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum StakingInfosError {
    #[display(fmt = "Staking infos not available for: {}", coin)]
    CoinDoesntSupportStakingInfos { coin: String },
    #[display(fmt = "No such coin {}", coin)]
    NoSuchCoin { coin: String },
    #[display(fmt = "Derivation method is not supported: {}", _0)]
    UnexpectedDerivationMethod(String),
    #[display(fmt = "Transport error: {}", _0)]
    Transport(String),
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
    #[display(fmt = "Invalid payload: {}", reason)]
    InvalidPayload { reason: String },
}
impl From<UtxoRpcError> for StakingInfosError {
    fn from(e: UtxoRpcError) -> Self {
        match e {
            UtxoRpcError::Transport(rpc) | UtxoRpcError::ResponseParseError(rpc) => {
                StakingInfosError::Transport(rpc.to_string())
            },
            UtxoRpcError::InvalidResponse(error) => StakingInfosError::Transport(error),
            UtxoRpcError::Internal(error) => StakingInfosError::Internal(error),
        }
    }
}
impl From<UnexpectedDerivationMethod> for StakingInfosError {
    fn from(e: UnexpectedDerivationMethod) -> Self { StakingInfosError::UnexpectedDerivationMethod(e.to_string()) }
}
impl From<Qrc20AddressError> for StakingInfosError {
    fn from(e: Qrc20AddressError) -> Self {
        match e {
            Qrc20AddressError::UnexpectedDerivationMethod(e) => StakingInfosError::UnexpectedDerivationMethod(e),
            Qrc20AddressError::ScriptHashTypeNotSupported { script_hash_type } => {
                StakingInfosError::Internal(format!("Script hash type '{}' is not supported", script_hash_type))
            },
        }
    }
}
impl HttpStatusCode for StakingInfosError {
    fn status_code(&self) -> StatusCode {
        match self {
            StakingInfosError::NoSuchCoin { .. }
            | StakingInfosError::CoinDoesntSupportStakingInfos { .. }
            | StakingInfosError::UnexpectedDerivationMethod(_)
            | StakingInfosError::InvalidPayload { .. } => StatusCode::BAD_REQUEST,
            StakingInfosError::Transport(_) | StakingInfosError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}
impl From<CoinFindError> for StakingInfosError {
    fn from(e: CoinFindError) -> Self {
        match e {
            CoinFindError::NoSuchCoin { coin } => StakingInfosError::NoSuchCoin { coin },
        }
    }
}
#[derive(Debug, Deserialize, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum DelegationError {
    #[display(
        fmt = "Not enough {} to delegate: available {}, required at least {}",
        coin,
        available,
        required
    )]
    NotSufficientBalance {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
    },
    #[display(fmt = "The amount {} is too small, required at least {}", amount, threshold)]
    AmountTooLow { amount: BigDecimal, threshold: BigDecimal },
    #[display(fmt = "Delegation not available for: {}", coin)]
    CoinDoesntSupportDelegation { coin: String },
    #[display(fmt = "No such coin {}", coin)]
    NoSuchCoin { coin: String },
    #[display(fmt = "{}", _0)]
    CannotInteractWithSmartContract(String),
    #[display(fmt = "{}", _0)]
    AddressError(String),
    #[display(fmt = "Already delegating to: {}", _0)]
    AlreadyDelegating(String),
    #[display(fmt = "Delegation is not supported, reason: {}", reason)]
    DelegationOpsNotSupported { reason: String },
    #[display(fmt = "Cannot undelegate {} from {}", delegator_addr, validator_addr)]
    CanNotUndelegate {
        delegator_addr: String,
        validator_addr: String,
    },
    #[display(fmt = "Requested {} to undelegate but only {} is available", requested, available)]
    TooMuchToUndelegate {
        available: BigDecimal,
        requested: BigDecimal,
    },
    #[display(fmt = "Reward {} is less than the claiming fee {}", reward, fee)]
    UnprofitableReward { reward: BigDecimal, fee: BigDecimal },
    #[display(fmt = "Nothing to claim for {}", coin)]
    NothingToClaim { coin: String },
    #[display(fmt = "Invalid payload: {}", reason)]
    InvalidPayload { reason: String },
    #[display(fmt = "Transport error: {}", _0)]
    Transport(String),
    /// CRD ch.36 D36.15 (b): the external wallet that signs the transaction did not sign it (a refusal, no answer
    /// within the request's time-to-live, a session that is gone or no longer grants the chain, an echoed document
    /// that differs from the requested one). HTTP 500.
    #[display(fmt = "Signing error: {}", _0)]
    SigningError(String),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
}
impl From<UtxoRpcError> for DelegationError {
    fn from(e: UtxoRpcError) -> Self {
        match e {
            UtxoRpcError::Transport(transport) | UtxoRpcError::ResponseParseError(transport) => {
                DelegationError::Transport(transport.to_string())
            },
            UtxoRpcError::InvalidResponse(resp) => DelegationError::Transport(resp),
            UtxoRpcError::Internal(internal) => DelegationError::InternalError(internal),
        }
    }
}
impl From<StakingInfosError> for DelegationError {
    fn from(e: StakingInfosError) -> Self {
        match e {
            StakingInfosError::CoinDoesntSupportStakingInfos { coin } => {
                DelegationError::CoinDoesntSupportDelegation { coin }
            },
            StakingInfosError::NoSuchCoin { coin } => DelegationError::NoSuchCoin { coin },
            StakingInfosError::Transport(e) => DelegationError::Transport(e),
            StakingInfosError::UnexpectedDerivationMethod(reason) => {
                DelegationError::DelegationOpsNotSupported { reason }
            },
            StakingInfosError::Internal(e) => DelegationError::InternalError(e),
            StakingInfosError::InvalidPayload { reason } => DelegationError::InvalidPayload { reason },
        }
    }
}
impl From<CoinFindError> for DelegationError {
    fn from(e: CoinFindError) -> Self {
        match e {
            CoinFindError::NoSuchCoin { coin } => DelegationError::NoSuchCoin { coin },
        }
    }
}
impl From<BalanceError> for DelegationError {
    fn from(e: BalanceError) -> Self {
        match e {
            BalanceError::Transport(error) | BalanceError::InvalidResponse(error) => DelegationError::Transport(error),
            BalanceError::UnexpectedDerivationMethod(e) => {
                DelegationError::DelegationOpsNotSupported { reason: e.to_string() }
            },
            e @ BalanceError::WalletStorageError(_) => DelegationError::InternalError(e.to_string()),
            // A balance read sends no fee cap; the arm exists so the conversion is total, and it keeps the node's
            // text instead of dropping it.
            e @ BalanceError::FeeCapBelowBaseFee(_) => DelegationError::Transport(e.to_string()),
            BalanceError::Internal(internal) => DelegationError::InternalError(internal),
        }
    }
}
impl From<UtxoSignWithKeyPairError> for DelegationError {
    fn from(e: UtxoSignWithKeyPairError) -> Self {
        let error = format!("Error signing: {}", e);
        DelegationError::InternalError(error)
    }
}
impl From<PrivKeyNotAllowed> for DelegationError {
    fn from(e: PrivKeyNotAllowed) -> Self { DelegationError::DelegationOpsNotSupported { reason: e.to_string() } }
}
impl From<UnexpectedDerivationMethod> for DelegationError {
    fn from(e: UnexpectedDerivationMethod) -> Self {
        DelegationError::DelegationOpsNotSupported { reason: e.to_string() }
    }
}
impl From<ScriptHashTypeNotSupported> for DelegationError {
    fn from(e: ScriptHashTypeNotSupported) -> Self { DelegationError::AddressError(e.to_string()) }
}
impl HttpStatusCode for DelegationError {
    fn status_code(&self) -> StatusCode {
        match self {
            DelegationError::Transport(_) | DelegationError::SigningError(_) | DelegationError::InternalError(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            },
            _ => StatusCode::BAD_REQUEST,
        }
    }
}
impl DelegationError {
    pub fn from_generate_tx_error(gen_tx_err: GenerateTxError, coin: String, decimals: u8) -> DelegationError {
        match gen_tx_err {
            GenerateTxError::EmptyUtxoSet { required } => {
                let required = big_decimal_from_sat_unsigned(required, decimals);
                DelegationError::NotSufficientBalance {
                    coin,
                    available: BigDecimal::from(0),
                    required,
                }
            },
            GenerateTxError::EmptyOutputs => DelegationError::InternalError(gen_tx_err.to_string()),
            GenerateTxError::OutputValueLessThanDust { value, dust } => {
                let amount = big_decimal_from_sat_unsigned(value, decimals);
                let threshold = big_decimal_from_sat_unsigned(dust, decimals);
                DelegationError::AmountTooLow { amount, threshold }
            },
            GenerateTxError::DeductFeeFromOutputFailed {
                output_value, required, ..
            } => {
                let available = big_decimal_from_sat_unsigned(output_value, decimals);
                let required = big_decimal_from_sat_unsigned(required, decimals);
                DelegationError::NotSufficientBalance {
                    coin,
                    available,
                    required,
                }
            },
            GenerateTxError::NotEnoughUtxos { sum_utxos, required } => {
                let available = big_decimal_from_sat_unsigned(sum_utxos, decimals);
                let required = big_decimal_from_sat_unsigned(required, decimals);
                DelegationError::NotSufficientBalance {
                    coin,
                    available,
                    required,
                }
            },
            GenerateTxError::Transport(e) => DelegationError::Transport(e),
            GenerateTxError::Internal(e) => DelegationError::InternalError(e),
        }
    }
}
impl From<tendermint::TendermintCoinRpcError> for DelegationError {
    fn from(e: tendermint::TendermintCoinRpcError) -> Self {
        match e {
            tendermint::TendermintCoinRpcError::InvalidResponse(msg)
            | tendermint::TendermintCoinRpcError::RpcClientError(msg) => DelegationError::Transport(msg),
            tendermint::TendermintCoinRpcError::Prost(msg) | tendermint::TendermintCoinRpcError::InternalError(msg) => {
                DelegationError::InternalError(msg)
            },
            tendermint::TendermintCoinRpcError::UnexpectedAccountType { prefix } => {
                DelegationError::InternalError(format!("unexpected account type: {prefix}"))
            },
            tendermint::TendermintCoinRpcError::PerformanceFeeIsTooLow => {
                DelegationError::InternalError("performance fee is too low".into())
            },
            e @ tendermint::TendermintCoinRpcError::HtlcQueryFailed { .. } => {
                DelegationError::InternalError(e.to_string())
            },
        }
    }
}
#[derive(Clone, Debug, Deserialize, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum WithdrawError {
    /*                                              */
    /*------------ Trezor device errors ------------*/
    /*                                             */
    /// A hardware-wallet condition. The payload is exactly one name of the hardware RPC error vocabulary
    /// (CRD ch.55 R55.2.17), the string that the activation error sets carry under the same token.
    #[display(fmt = "Hardware wallet error: {}", _0)]
    HwError(String),
    /*                                         */
    /*------------- WithdrawError -------------*/
    /*                                         */
    #[display(
        fmt = "'{}' coin doesn't support 'init_withdraw' yet. Consider using 'withdraw' request instead",
        coin
    )]
    CoinDoesntSupportInitWithdraw { coin: String },
    #[display(
        fmt = "Not enough {} to withdraw: available {}, required at least {}",
        coin,
        available,
        required
    )]
    NotSufficientBalance {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
    },
    /// CRD ch.40 R40.6B.10, ch.43 R43.1D.2: a token withdrawal whose fee (plus the rent of a created recipient
    /// token account) exceeds the SOL balance. `coin` is the platform ticker, `required` is fee plus rent.
    #[display(
        fmt = "Not enough {} to pay the fee of the withdrawal: available {}, required at least {}",
        coin,
        available,
        required
    )]
    NotSufficientPlatformBalanceForFee {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
    },
    /// CRD ch.39 D39.8.0e: the withdrawal is short only because notes it would spend are committed
    /// to an earlier transaction of this daemon that is not confirmed yet. Distinct from
    /// `NotSufficientBalance` so the cause reaches the user: with the balance showing, a bare
    /// "not enough funds" cannot be connected to the send that just happened. Temporary.
    #[display(
        fmt = "Not enough spendable {} right now: available {}, required at least {}. {} is committed to a \
               transaction of yours that is not confirmed yet; retry once it confirms",
        coin,
        available,
        required,
        locked
    )]
    BalanceLockedByUnconfirmedTransaction {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
        locked: BigDecimal,
    },
    /// The Electrum servers of the coin disagree about the chain (CRD ch.38 R38.6.4o item 12); the text is the error.
    #[display(fmt = "{}", _0)]
    ChainDisagreement(String),
    /// The wallet's chain of unconfirmed transactions on the coin has no room for the withdraw
    /// (`crate::utxo::chain_room`); the text is the error. It clears with the next block.
    #[display(fmt = "{}", _0)]
    UnconfirmedChainFull(String),
    /// CRD ch.63 §63.9.2, D63.3 (c): a gasless withdraw is short at the sender's GasFree custody address, the
    /// account the provider debits. On the wire it is the shared `NotSufficientBalance` with its shared
    /// `error_data` (`coin`, `available`, `required`, the custody account's figures in token units); only the
    /// human-readable text differs, by naming the custody address, which is no member of `error_data`.
    #[display(
        fmt = "Not enough {} at the GasFree custody address {} for a gasless withdraw: available {}, required at \
               least {} (the amount plus the provider's fee). The balance of the sending address is not used on \
               this rail",
        coin,
        custody_address,
        available,
        required
    )]
    #[serde(rename(serialize = "NotSufficientBalance"))]
    NotSufficientCustodyBalance {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
        #[serde(skip_serializing, default)]
        custody_address: String,
    },
    #[display(fmt = "Balance is zero")]
    ZeroBalanceToWithdrawMax,
    #[display(fmt = "The amount {} is too small, required at least {}", amount, threshold)]
    AmountTooLow { amount: BigDecimal, threshold: BigDecimal },
    #[display(fmt = "Invalid address: {}", _0)]
    InvalidAddress(String),
    #[display(fmt = "Invalid fee policy: {}", _0)]
    InvalidFeePolicy(String),
    #[display(fmt = "No such coin {}", coin)]
    NoSuchCoin { coin: String },
    #[display(fmt = "Withdraw timed out {:?}", _0)]
    Timeout(Duration),
    #[display(fmt = "Unexpected user action. Expected '{}'", expected)]
    UnexpectedUserAction { expected: String },
    #[display(fmt = "Request should contain a 'from' address/account")]
    FromAddressNotFound,
    #[display(fmt = "Unexpected 'from' address: {}", _0)]
    UnexpectedFromAddress(String),
    #[display(fmt = "Unknown '{}' account", account_id)]
    UnknownAccount { account_id: u32 },
    #[display(fmt = "Transport error: {}", _0)]
    Transport(String),
    /// CRD ch.56 R5: an EVM node rejected the gas estimation or the transaction for a fee cap below the
    /// block base fee. Its `error_data` carries the amounts in wei as decimal strings.
    #[display(fmt = "{}", _0)]
    FeeCapBelowBaseFee(FeeCapBelowBaseFee),
    /// CRD ch.36 D36.15 (b): the external wallet that signs the transaction did not sign it (a refusal, no answer
    /// within the request's time-to-live, a session that is gone or no longer grants the chain, an echoed document
    /// that differs from the requested one). HTTP 500.
    #[display(fmt = "Signing error: {}", _0)]
    SigningError(String),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
    /// CRD ch.49 R49.27a: the one shared arm of every "unsupported operation" refusal of a withdraw; there is no
    /// per-feature discriminant. On the wire it is `error_type: "UnsupportedError"` (HTTP 400) with `error_data`
    /// a plain string of free human-readable text naming the refused operation; clients classify by
    /// `error_type` alone and never parse the text. It answers, among others:
    /// - `from` on an SLP token withdraw (R49.27);
    /// - CRD R47.5.6a / R47.6.7: the withdraw is unsupported under the MetaMask signing policy (e.g. the
    ///   non-EVM-keypair TRON family, which the delegated EVM `eth_sendTransaction` model cannot drive; the
    ///   policy exists only on the browser target);
    /// - CRD R50.20 / R50.24: the withdraw is unsupported under the Trezor hardware-wallet signing policy (the
    ///   TRON family, which the EVM Trezor signing path cannot drive, and the direct legacy `withdraw` method,
    ///   which is steered to the `task::withdraw` API required for Trezor device user-action signing; the
    ///   policy exists only on native, non-iOS targets).
    #[display(fmt = "{}", _0)]
    UnsupportedError(String),
    /// CRD ch.39 R39.6.4c: the coin's network has activated an upgrade whose
    /// transaction format this build cannot produce, so no withdrawal of it can
    /// be constructed until the build is upgraded.
    ///
    /// Distinct from `InternalError`, which this once was: nothing has gone wrong
    /// inside the process. The condition is foreseeable, permanent until the user
    /// acts, and the action is theirs — which is also why it maps to 400 rather
    /// than 500, following `UnsupportedError` above.
    #[display(fmt = "Unsupported after a network upgrade: {}", _0)]
    UnsupportedAfterNetworkUpgrade(String),
    /// CRD ch.63 §63.9.1: the error family of the gasless withdraw rail. On the wire the outer `error_type` is
    /// `Gasless` and `error_data` is an object whose own `error_type` names the member.
    #[display(fmt = "{}", _0)]
    Gasless(GaslessWithdrawError),
}
/// The members of the gasless error family of a withdraw (CRD ch.63 §63.9.1). Each carries free human-readable
/// text as its `error_data`; a client classifies by the two `error_type` values and the HTTP status alone.
#[derive(Clone, Debug, Deserialize, Display, PartialEq, Serialize)]
#[serde(tag = "error_type", content = "error_data")]
pub enum GaslessWithdrawError {
    /// No gasless rail exists for the coin the request names, or the rail is refused for its network. HTTP 503.
    #[display(fmt = "The gasless withdraw rail is unavailable: {}", _0)]
    Unavailable(String),
    /// The provider withholds submit permission while an earlier transfer of the account is unsettled. HTTP 409.
    #[display(fmt = "A gasless transfer of this account is still pending: {}", _0)]
    PendingTransfer(String),
    /// The quoted provider fee exceeds the effective cap. HTTP 400.
    #[display(fmt = "The gasless fee exceeds the accepted maximum: {}", _0)]
    MaxFeeExceeded(String),
    /// The deadline of the quote passed before use. HTTP 400.
    #[display(fmt = "The gasless quote expired: {}", _0)]
    QuoteExpired(String),
    /// The provider refused the request. HTTP 502.
    #[display(fmt = "The gasless provider rejected the request: {}", _0)]
    ProviderRejected(String),
    /// The provider's answer could not be trusted or decoded. HTTP 502.
    #[display(fmt = "The gasless provider's answer cannot be used: {}", _0)]
    InvalidProviderResponse(String),
    /// A trace id the provider does not know. HTTP 404.
    #[display(fmt = "The gasless provider does not know the trace: {}", _0)]
    TraceNotFound(String),
}
impl GaslessWithdrawError {
    /// The HTTP status of the member (CRD ch.63 §63.9.1; binding).
    pub fn status_code(&self) -> StatusCode {
        match self {
            GaslessWithdrawError::Unavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            GaslessWithdrawError::PendingTransfer(_) => StatusCode::CONFLICT,
            GaslessWithdrawError::MaxFeeExceeded(_) | GaslessWithdrawError::QuoteExpired(_) => StatusCode::BAD_REQUEST,
            GaslessWithdrawError::ProviderRejected(_) | GaslessWithdrawError::InvalidProviderResponse(_) => {
                StatusCode::BAD_GATEWAY
            },
            GaslessWithdrawError::TraceNotFound(_) => StatusCode::NOT_FOUND,
        }
    }
}
impl WithdrawError {
    /// The hardware-wallet condition `word`, as the string of the `HwError` token (CRD ch.55 R55.2.17).
    pub(crate) fn hardware_wallet(word: crypto::HwRpcError) -> Self { WithdrawError::HwError(word.to_string()) }
}
impl HttpStatusCode for WithdrawError {
    fn status_code(&self) -> StatusCode {
        match self {
            WithdrawError::NoSuchCoin { .. } => StatusCode::NOT_FOUND,
            WithdrawError::Timeout(_) => StatusCode::REQUEST_TIMEOUT,
            WithdrawError::CoinDoesntSupportInitWithdraw { .. }
            | WithdrawError::UnexpectedUserAction { .. }
            | WithdrawError::NotSufficientBalance { .. }
            | WithdrawError::NotSufficientCustodyBalance { .. }
            | WithdrawError::NotSufficientPlatformBalanceForFee { .. }
            | WithdrawError::BalanceLockedByUnconfirmedTransaction { .. }
            | WithdrawError::ChainDisagreement(_)
            | WithdrawError::UnconfirmedChainFull(_)
            | WithdrawError::ZeroBalanceToWithdrawMax
            | WithdrawError::AmountTooLow { .. }
            | WithdrawError::InvalidAddress(_)
            | WithdrawError::InvalidFeePolicy(_)
            | WithdrawError::FromAddressNotFound
            | WithdrawError::UnexpectedFromAddress(_)
            | WithdrawError::UnknownAccount { .. }
            // CRD ch.49 R49.27a (with R47.6.7 and R50.20 / R50.24): an unsupported operation is
            // the request's to change, not a server fault.
            | WithdrawError::UnsupportedError(_)
            // CRD ch.39 R39.6.4c: an upgrade this build cannot transact on is the
            // user's to resolve, not a server fault.
            | WithdrawError::UnsupportedAfterNetworkUpgrade(_) => StatusCode::BAD_REQUEST,
            WithdrawError::HwError(_) => StatusCode::GONE,
            // CRD ch.63 §63.9.1: each member of the gasless family has its own status.
            WithdrawError::Gasless(member) => member.status_code(),
            // CRD ch.43 R43.1D.2: a failure of the backend the coin talks to is a bad gateway.
            WithdrawError::Transport(_) => StatusCode::BAD_GATEWAY,
            // A node's verdict on a fee the daemon chose, transient by nature: not a fault of the request.
            WithdrawError::FeeCapBelowBaseFee(_)
            | WithdrawError::SigningError(_)
            | WithdrawError::InternalError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}
impl From<crate::ChainRoomRefusal> for WithdrawError {
    fn from(refusal: crate::ChainRoomRefusal) -> Self { WithdrawError::UnconfirmedChainFull(refusal.to_string()) }
}
impl From<NumConversError> for WithdrawError {
    fn from(e: NumConversError) -> Self { WithdrawError::InternalError(e.to_string()) }
}
impl From<BalanceError> for WithdrawError {
    fn from(e: BalanceError) -> Self {
        match e {
            BalanceError::Transport(error) | BalanceError::InvalidResponse(error) => WithdrawError::Transport(error),
            BalanceError::UnexpectedDerivationMethod(e) => WithdrawError::from(e),
            e @ BalanceError::WalletStorageError(_) => WithdrawError::InternalError(e.to_string()),
            BalanceError::FeeCapBelowBaseFee(rejection) => WithdrawError::FeeCapBelowBaseFee(rejection),
            BalanceError::Internal(internal) => WithdrawError::InternalError(internal),
        }
    }
}
impl From<CoinFindError> for WithdrawError {
    fn from(e: CoinFindError) -> Self {
        match e {
            CoinFindError::NoSuchCoin { coin } => WithdrawError::NoSuchCoin { coin },
        }
    }
}
impl From<UtxoSignWithKeyPairError> for WithdrawError {
    fn from(e: UtxoSignWithKeyPairError) -> Self {
        let error = format!("Error signing: {}", e);
        WithdrawError::InternalError(error)
    }
}
impl From<UnexpectedDerivationMethod> for WithdrawError {
    fn from(e: UnexpectedDerivationMethod) -> Self { WithdrawError::InternalError(e.to_string()) }
}
impl From<PrivKeyNotAllowed> for WithdrawError {
    fn from(e: PrivKeyNotAllowed) -> Self { WithdrawError::InternalError(e.to_string()) }
}
impl WithdrawError {
    /// Construct [`WithdrawError`] from [`GenerateTxError`] using additional `coin` and `decimals`.
    pub fn from_generate_tx_error(gen_tx_err: GenerateTxError, coin: String, decimals: u8) -> WithdrawError {
        match gen_tx_err {
            GenerateTxError::EmptyUtxoSet { required } => {
                let required = big_decimal_from_sat_unsigned(required, decimals);
                WithdrawError::NotSufficientBalance {
                    coin,
                    available: BigDecimal::from(0),
                    required,
                }
            },
            GenerateTxError::EmptyOutputs => WithdrawError::InternalError(gen_tx_err.to_string()),
            GenerateTxError::OutputValueLessThanDust { value, dust } => {
                let amount = big_decimal_from_sat_unsigned(value, decimals);
                let threshold = big_decimal_from_sat_unsigned(dust, decimals);
                WithdrawError::AmountTooLow { amount, threshold }
            },
            GenerateTxError::DeductFeeFromOutputFailed {
                output_value, required, ..
            } => {
                let available = big_decimal_from_sat_unsigned(output_value, decimals);
                let required = big_decimal_from_sat_unsigned(required, decimals);
                WithdrawError::NotSufficientBalance {
                    coin,
                    available,
                    required,
                }
            },
            GenerateTxError::NotEnoughUtxos { sum_utxos, required } => {
                let available = big_decimal_from_sat_unsigned(sum_utxos, decimals);
                let required = big_decimal_from_sat_unsigned(required, decimals);
                WithdrawError::NotSufficientBalance {
                    coin,
                    available,
                    required,
                }
            },
            GenerateTxError::Transport(e) => WithdrawError::Transport(e),
            GenerateTxError::Internal(e) => WithdrawError::InternalError(e),
        }
    }
}
#[derive(Serialize, Display, Debug, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum SignatureError {
    #[display(fmt = "Invalid request: {}", _0)]
    InvalidRequest(String),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
    #[display(fmt = "Coin is not found: {}", _0)]
    CoinIsNotFound(String),
    #[display(fmt = "sign_message_prefix is not set in coin config")]
    PrefixNotFound,
}
impl HttpStatusCode for SignatureError {
    fn status_code(&self) -> StatusCode {
        match self {
            SignatureError::InvalidRequest(_) => StatusCode::BAD_REQUEST,
            SignatureError::CoinIsNotFound(_) => StatusCode::BAD_REQUEST,
            SignatureError::InternalError(_) => StatusCode::INTERNAL_SERVER_ERROR,
            SignatureError::PrefixNotFound => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}
impl From<keys::Error> for SignatureError {
    fn from(e: keys::Error) -> Self { SignatureError::InternalError(e.to_string()) }
}
impl From<mm2_eth::keys::EthKeyError> for SignatureError {
    fn from(e: mm2_eth::keys::EthKeyError) -> Self { SignatureError::InternalError(e.to_string()) }
}
impl From<PrivKeyNotAllowed> for SignatureError {
    fn from(e: PrivKeyNotAllowed) -> Self { SignatureError::InternalError(e.to_string()) }
}
impl From<CoinFindError> for SignatureError {
    fn from(e: CoinFindError) -> Self { SignatureError::CoinIsNotFound(e.to_string()) }
}
#[derive(Serialize, Display, Debug, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum VerificationError {
    #[display(fmt = "Invalid request: {}", _0)]
    InvalidRequest(String),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
    #[display(fmt = "Signature decoding error: {}", _0)]
    SignatureDecodingError(String),
    #[display(fmt = "Address decoding error: {}", _0)]
    AddressDecodingError(String),
    #[display(fmt = "Coin is not found: {}", _0)]
    CoinIsNotFound(String),
    #[display(fmt = "sign_message_prefix is not set in coin config")]
    PrefixNotFound,
}
impl HttpStatusCode for VerificationError {
    fn status_code(&self) -> StatusCode {
        match self {
            VerificationError::InvalidRequest(_) => StatusCode::BAD_REQUEST,
            VerificationError::SignatureDecodingError(_) => StatusCode::BAD_REQUEST,
            VerificationError::AddressDecodingError(_) => StatusCode::BAD_REQUEST,
            VerificationError::CoinIsNotFound(_) => StatusCode::BAD_REQUEST,
            VerificationError::InternalError(_) => StatusCode::INTERNAL_SERVER_ERROR,
            VerificationError::PrefixNotFound => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}
impl From<base64::DecodeError> for VerificationError {
    fn from(e: base64::DecodeError) -> Self { VerificationError::SignatureDecodingError(e.to_string()) }
}
impl From<hex::FromHexError> for VerificationError {
    fn from(e: hex::FromHexError) -> Self { VerificationError::AddressDecodingError(e.to_string()) }
}
impl From<FromBase58Error> for VerificationError {
    fn from(e: FromBase58Error) -> Self {
        match e {
            FromBase58Error::InvalidBase58Character(c, _) => {
                VerificationError::AddressDecodingError(format!("Invalid Base58 Character: {}", c))
            },
            FromBase58Error::InvalidBase58Length => {
                VerificationError::AddressDecodingError(String::from("Invalid Base58 Length"))
            },
        }
    }
}
impl From<keys::Error> for VerificationError {
    fn from(e: keys::Error) -> Self { VerificationError::InternalError(e.to_string()) }
}
impl From<mm2_eth::keys::EthKeyError> for VerificationError {
    fn from(e: mm2_eth::keys::EthKeyError) -> Self { VerificationError::InternalError(e.to_string()) }
}
impl From<CoinFindError> for VerificationError {
    fn from(e: CoinFindError) -> Self { VerificationError::CoinIsNotFound(e.to_string()) }
}
/// Errors during transaction generation (preimage creation, signing).
#[derive(Debug, Display)]
pub enum TxGenError {
    #[display(fmt = "RPC error: {}", _0)]
    Rpc(String),
    #[display(fmt = "Numeric conversion error: {}", _0)]
    NumConversion(String),
    #[display(fmt = "Signing error: {}", _0)]
    Signing(String),
    #[display(fmt = "Legacy error: {}", _0)]
    Legacy(String),
    #[display(fmt = "Locktime overflow")]
    LocktimeOverflow,
    #[display(fmt = "Transaction fee too high")]
    TxFeeTooHigh,
    #[display(fmt = "Previous tx is not valid: {}", _0)]
    PrevTxIsNotValid(String),
    #[display(fmt = "Previous output value too low")]
    PrevOutputTooLow,
    #[display(fmt = "{}", _0)]
    Other(String),
}
/// Errors when validating an incoming V2 swap transaction.
#[derive(Debug, Display)]
pub enum ValidateSwapV2TxError {
    #[display(fmt = "Invalid destination or amount: {}", _0)]
    InvalidDestinationOrAmount(String),
    #[display(fmt = "Tx bytes mismatch: {}", _0)]
    TxBytesMismatch(String),
    #[display(fmt = "Unexpected payment state: {}", _0)]
    UnexpectedPaymentState(String),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
    #[display(fmt = "RPC error: {}", _0)]
    Rpc(String),
    #[display(fmt = "Invalid transaction: {}", _0)]
    InvalidTransaction(String),
    #[display(fmt = "Wrong secret hash: {}", _0)]
    WrongSecretHash(String),
    #[display(fmt = "Wrong payment tx: {}", _0)]
    WrongPaymentTx(String),
    #[display(fmt = "Not enough confirmations: {}", _0)]
    NotEnoughConfirmations(String),
    #[display(fmt = "ABI error: {}", _0)]
    ABIError(String),
    #[display(fmt = "Protocol not supported: {}", _0)]
    ProtocolNotSupported(String),
    #[display(fmt = "Overflow: {}", _0)]
    Overflow(String),
}
/// Why one read of the least fee the maker takes for the spend of a version-two taker funding gave no value.
#[derive(Clone, Debug, Display, PartialEq, Eq)]
pub enum FundingSpendMinFeeError {
    /// The read could not be made: no connected server, a transport or connection error, a timeout. The same read
    /// can be made again later.
    #[display(fmt = "the minimum fee of the funding spend could not be read yet: {}", _0)]
    NotReady(String),
    /// The Electrum server `server` answered with an error or with an answer that does not parse, and the coin has
    /// another server that has not given such an answer: the read can be made on that one at once.
    #[display(
        fmt = "an Electrum server gave no usable minimum fee of the funding spend: {}",
        reason
    )]
    BadAnswer { server: String, reason: String },
    /// No read can give the minimum: the node answered with an error or an unreadable answer, or every server of
    /// the coin has.
    #[display(fmt = "the minimum fee of the funding spend could not be read: {}", _0)]
    Refused(String),
}
/// Error validating a taker funding spend preimage.
#[derive(Debug, Display)]
pub enum ValidateTakerFundingSpendPreimageError {
    #[display(fmt = "Invalid preimage: {}", _0)]
    InvalidPreimage(String),
    #[display(fmt = "{}", _0)]
    InternalError(String),
}
/// Error validating a taker payment spend preimage.
#[derive(Debug, Display)]
pub enum ValidateTakerPaymentSpendPreimageError {
    #[display(fmt = "Invalid preimage: {}", _0)]
    InvalidPreimage(String),
    #[display(fmt = "{}", _0)]
    InternalError(String),
}
/// Error when searching for a payment spend on-chain.
#[derive(Debug, Display)]
pub enum FindPaymentSpendError {
    #[display(fmt = "Timeout waiting for payment spend (wait_until={}, now={})", wait_until, now)]
    Timeout { wait_until: u64, now: u64 },
    #[display(fmt = "Invalid input tx: {}", _0)]
    InvalidInputTx(String),
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
    #[display(fmt = "ABI error: {}", _0)]
    ABIError(String),
    #[display(fmt = "Invalid data: {}", _0)]
    InvalidData(String),
    #[display(fmt = "Transport error: {}", _0)]
    Transport(String),
}
/// Error when searching for how taker funding was spent.
#[derive(Debug, Display)]
pub enum SearchForFundingSpendErr {
    #[display(fmt = "Invalid input tx: {}", _0)]
    InvalidInputTx(String),
    #[display(fmt = "Failed to process spend tx: {}", _0)]
    FailedToProcessSpendTx(String),
    #[display(fmt = "RPC error: {}", _0)]
    Rpc(String),
    #[display(fmt = "Block number conversion error: {}", _0)]
    FromBlockConversionErr(String),
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
}

#[cfg(test)]
mod withdraw_error_wire_tests {
    use super::*;

    /// CRD ch.49 T49.27a: the shared unsupported-operation arm answers HTTP 400 with `error_type`
    /// `UnsupportedError` and `error_data` a plain JSON string. The test compares the discriminant and the JSON
    /// type of `error_data` only, never its text.
    #[test]
    fn unsupported_error_wire_form() {
        let err = WithdrawError::UnsupportedError("x".to_owned());
        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["error_type"], "UnsupportedError");
        assert!(json["error_data"].is_string());
        // The wire form is a tagged object with exactly these two members.
        assert_eq!(json.as_object().unwrap().len(), 2);
    }

    /// CRD ch.43 R43.1D.2: a transport failure of the versioned `withdraw` answers HTTP 502 with `error_type`
    /// `Transport` and `error_data` a plain JSON string; the neighboring internal failures stay at 500. The test
    /// compares the discriminant and the JSON type of `error_data` only, never its text.
    #[test]
    fn transport_error_wire_form_is_a_bad_gateway() {
        let err = WithdrawError::Transport("x".to_owned());
        assert_eq!(err.status_code(), StatusCode::BAD_GATEWAY);
        let json = serde_json::to_value(&err).unwrap();
        assert_eq!(json["error_type"], "Transport");
        assert!(json["error_data"].is_string());
        assert_eq!(json.as_object().unwrap().len(), 2);
        assert_eq!(
            WithdrawError::InternalError("x".to_owned()).status_code(),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    /// CRD ch.36 D36.15 (b): the external wallet did not sign. `SigningError` answers HTTP 500 with `error_type`
    /// `SigningError` and `error_data` a plain JSON string, for the `withdraw` set and the staking set alike. The
    /// test compares the discriminant, the JSON type of `error_data` and the status only, never its text.
    #[test]
    fn signing_error_wire_form_is_an_internal_server_error() {
        let withdraw = WithdrawError::SigningError("x".to_owned());
        assert_eq!(withdraw.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        let json = serde_json::to_value(&withdraw).unwrap();
        assert_eq!(json["error_type"], "SigningError");
        assert!(json["error_data"].is_string());
        assert_eq!(json.as_object().unwrap().len(), 2);

        let delegation = DelegationError::SigningError("x".to_owned());
        assert_eq!(delegation.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        let json = serde_json::to_value(&delegation).unwrap();
        assert_eq!(json["error_type"], "SigningError");
        assert!(json["error_data"].is_string());
        assert_eq!(json.as_object().unwrap().len(), 2);
    }

    /// CRD ch.43 R43.1D.2: every hardware-wallet condition that has a name in the hardware RPC error vocabulary is the
    /// `HwError` token with that name as its string payload, HTTP 410, and the four former hardware tokens are gone.
    /// The test compares the discriminant, the payload word and the status only.
    #[test]
    fn hardware_wallet_conditions_are_the_hw_error_token() {
        use crypto::trezor::{OperationFailure, TrezorError};
        use crypto::{HwError, HwRpcError};

        let hw_error = |error: WithdrawError, word: &str| {
            assert_eq!(error.status_code(), StatusCode::GONE, "{word}: status");
            let json = serde_json::to_value(&error).unwrap();
            assert_eq!(json["error_type"], "HwError", "{word}: error_type");
            assert_eq!(json["error_data"], word, "{word}: error_data");
            assert_eq!(json.as_object().unwrap().len(), 2, "{word}: members");
        };
        hw_error(
            WithdrawError::from(HwError::NoTrezorDeviceAvailable),
            "NoTrezorDeviceAvailable",
        );
        hw_error(
            WithdrawError::from(HwError::DeviceDisconnected),
            "NoTrezorDeviceAvailable",
        );
        hw_error(
            WithdrawError::from(HwError::CannotChooseDevice { count: 2 }),
            "FoundMultipleDevices",
        );
        hw_error(
            WithdrawError::from(HwError::DeviceFailure(HwRpcError::ButtonExpected)),
            "ButtonExpected",
        );
        hw_error(
            WithdrawError::from(TrezorError::DeviceDisconnected),
            "NoTrezorDeviceAvailable",
        );
        hw_error(
            WithdrawError::from(TrezorError::ErrorRequestingAccessPermission("x".to_owned())),
            "NoTrezorDeviceAvailable",
        );
        hw_error(
            WithdrawError::from(TrezorError::Failure(OperationFailure::InvalidPin)),
            "InvalidPin",
        );
        hw_error(
            WithdrawError::from(TrezorError::Failure(OperationFailure::Device(
                HwRpcError::UserCancelled,
            ))),
            "UserCancelled",
        );
        hw_error(
            WithdrawError::hardware_wallet(HwRpcError::InvalidSignature),
            "InvalidSignature",
        );
    }

    /// The hardware conditions that have no name in the vocabulary: a connection timeout is `Timeout` (408), any other
    /// failure of the device or of its transport is `InternalError` (500).
    #[test]
    fn hardware_wallet_conditions_without_a_vocabulary_name() {
        use crypto::trezor::TrezorError;
        use crypto::HwError;
        use std::time::Duration;

        let error = WithdrawError::from(HwError::ConnectionTimedOut {
            timeout: Duration::from_secs(300),
        });
        assert_eq!(error.status_code(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(serde_json::to_value(&error).unwrap()["error_type"], "Timeout");

        for error in [
            WithdrawError::from(HwError::Internal("x".to_owned())),
            WithdrawError::from(HwError::UnderlyingError("x".to_owned())),
            WithdrawError::from(TrezorError::ProtocolError("x".to_owned())),
        ] {
            assert_eq!(error.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
            let json = serde_json::to_value(&error).unwrap();
            assert_eq!(json["error_type"], "InternalError");
            assert!(json["error_data"].is_string());
        }
    }
}
