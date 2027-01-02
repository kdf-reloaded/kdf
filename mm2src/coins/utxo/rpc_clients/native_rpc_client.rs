use super::*;

#[derive(Clone, Deserialize, Debug)]
#[cfg_attr(test, derive(Default))]
pub struct NativeUnspent {
    pub txid: H256Json,
    pub vout: u32,
    pub address: String,
    pub account: Option<String>,
    #[serde(rename = "scriptPubKey")]
    pub script_pub_key: BytesJson,
    pub amount: MmNumber,
    pub confirmations: u64,
    pub spendable: bool,
}

#[derive(Clone, Deserialize, Debug)]
pub struct ValidateAddressRes {
    #[serde(rename = "isvalid")]
    pub is_valid: bool,
    // A daemon answers `{"isvalid": false}` alone for an address that is not valid for it.
    #[serde(default)]
    pub address: String,
    #[serde(rename = "scriptPubKey", default)]
    pub script_pub_key: BytesJson,
    #[serde(rename = "segid")]
    pub seg_id: Option<u32>,
    #[serde(rename = "ismine")]
    pub is_mine: Option<bool>,
    #[serde(rename = "iswatchonly")]
    pub is_watch_only: Option<bool>,
    #[serde(rename = "isscript", default)]
    pub is_script: bool,
    pub account: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[cfg_attr(test, derive(Default))]
pub struct ListTransactionsItem {
    pub account: Option<String>,
    #[serde(default)]
    pub address: String,
    pub category: String,
    pub amount: f64,
    pub vout: u64,
    #[serde(default)]
    pub fee: f64,
    #[serde(default)]
    pub confirmations: i64,
    #[serde(default)]
    pub blockhash: H256Json,
    #[serde(default)]
    pub blockindex: u64,
    /// Height of the block that holds the transaction; absent for an unconfirmed transaction and
    /// for a daemon that does not report it.
    #[serde(default)]
    pub blockheight: Option<u64>,
    #[serde(default)]
    pub txid: H256Json,
    pub timereceived: u64,
    #[serde(default)]
    pub walletconflicts: Vec<String>,
}

impl ListTransactionsItem {
    /// The block height of the listed transaction, or 0 (the "unconfirmed or unknown" value of
    /// a history row, which makes the history loop look the real height up) when the daemon
    /// does not report one.
    pub fn block_height(&self) -> u64 { self.blockheight.unwrap_or(0) }

    /// Checks if the transaction is conflicting.
    /// It means the transaction has conflicts or has negative confirmations.
    pub fn is_conflicting(&self) -> bool { self.confirmations < 0 || !self.walletconflicts.is_empty() }
}

/// The part of the `getmempoolentry` answer the room check of the wallet's chain of unconfirmed transactions reads
/// (`crate::utxo::chain_room`).
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct NativeMempoolEntry {
    /// The number of the transaction's unconfirmed ancestors in the node's mempool, the transaction itself included.
    /// `None` for a daemon that does not report it.
    #[serde(default)]
    pub ancestorcount: Option<u64>,
}

/// Whether `error`, the error of a `getmempoolentry` request, is the daemon's answer that the transaction is not in
/// its mempool (JSON-RPC error code -5): a transaction this node sent that the daemon no longer holds was mined.
pub(crate) fn is_not_in_mempool_error(error: &JsonRpcError) -> bool { is_daemon_error_code(error, -5) }

/// Whether `error` is the daemon's JSON-RPC error answer with the error code `code`.
pub(crate) fn is_daemon_error_code(error: &JsonRpcError, code: i64) -> bool {
    match &error.error {
        JsonRpcErrorType::Response(_, answer) => answer["code"].as_i64() == Some(code),
        // A daemon that answers the error with an HTTP error status reaches the client as the text of
        // `failed_answer_text`, which names the daemon's error code.
        JsonRpcErrorType::Transport(text) => {
            let marker = format!("daemon error code {code}");
            text.match_indices(&marker).any(|(at, _)| {
                !text[at + marker.len()..]
                    .chars()
                    .next()
                    .is_some_and(|next| next.is_ascii_digit())
            })
        },
        _ => false,
    }
}

/// The words by which the text of a daemon's answer that the client could not take is recognized in a transport
/// error: an HTTP error status (`failed_answer_text`), a body that is not UTF-8 (`unreadable_answer_text`) and a body
/// that is not a JSON-RPC response (the parse error of the transport).
const DAEMON_ANSWER_PHRASES: [&str; 3] = [
    " failed with HTTP status code ",
    " that is not UTF-8 text",
    " that is not a JSON-RPC response",
];

/// Whether `error` is an answer of the daemon rather than a read that could not be made: a JSON-RPC error answer, a
/// result that does not parse, an invalid request, or a transport error whose text is one of the daemon's answers the
/// client could not take ([`DAEMON_ANSWER_PHRASES`]). Any other transport error (no connection, a refused or broken
/// connection, a timeout) is not.
pub(crate) fn is_daemon_answer_error(error: &JsonRpcError) -> bool {
    match &error.error {
        JsonRpcErrorType::Response(..) | JsonRpcErrorType::Parse(..) | JsonRpcErrorType::InvalidRequest(_) => true,
        JsonRpcErrorType::Transport(text) => DAEMON_ANSWER_PHRASES.iter().any(|phrase| text.contains(phrase)),
    }
}

/// Whether `error`, the failed read of a transaction by its id, is the daemon's error code -5 in either form it
/// reaches the coin: a JSON-RPC error answer ([`UtxoRpcError::ResponseParseError`]), or the text of an HTTP error
/// status that names the code ([`UtxoRpcError::Transport`]). Every other error is not.
pub(crate) fn is_not_in_mempool_rpc_error(error: &UtxoRpcError) -> bool {
    match error {
        UtxoRpcError::Transport(e) | UtxoRpcError::ResponseParseError(e) => is_not_in_mempool_error(e),
        UtxoRpcError::InvalidResponse(_) | UtxoRpcError::Internal(_) => false,
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ReceivedByAddressItem {
    #[serde(default)]
    pub account: String,
    pub address: String,
    pub txids: Vec<H256Json>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct EstimateSmartFeeRes {
    #[serde(rename = "feerate")]
    #[serde(default)]
    pub fee_rate: f64,
    #[serde(default)]
    pub errors: Vec<String>,
    pub blocks: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ListSinceBlockRes {
    transactions: Vec<ListTransactionsItem>,
    #[serde(rename = "lastblock")]
    #[allow(dead_code)]
    last_block: H256Json,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct NetworkInfoLocalAddress {
    address: String,
    port: u16,
    score: u64,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct NetworkInfoNetwork {
    name: String,
    limited: bool,
    reachable: bool,
    proxy: String,
    proxy_randomize_credentials: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[allow(dead_code)]
pub struct NetworkInfo {
    connections: u64,
    #[serde(rename = "localaddresses")]
    local_addresses: Vec<NetworkInfoLocalAddress>,
    #[serde(rename = "localservices")]
    local_services: String,
    networks: Vec<NetworkInfoNetwork>,
    #[serde(rename = "protocolversion")]
    protocol_version: u64,
    #[serde(rename = "relayfee")]
    relay_fee: BigDecimal,
    subversion: String,
    #[serde(rename = "timeoffset")]
    time_offset: i64,
    version: u64,
    warnings: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct GetAddressInfoRes {
    // as of now we are interested in ismine and iswatchonly fields only, but this response contains much more info
    #[serde(rename = "ismine")]
    pub is_mine: bool,
    /// Absent from the answer of Bitcoin Core 30 and later, which has no such field.
    #[serde(rename = "iswatchonly", default)]
    pub is_watch_only: Option<bool>,
}

#[derive(Clone, Copy, Debug)]
pub enum EstimateFeeMethod {
    /// estimatefee, deprecated in many coins: https://bitcoincore.org/en/doc/0.16.0/rpc/util/estimatefee/
    Standard,
    /// estimatesmartfee added since 0.16.0 bitcoind RPC: https://bitcoincore.org/en/doc/0.16.0/rpc/util/estimatesmartfee/
    SmartFee,
    /// Not detected yet: a coin activated with `require_local_daemon` false asks the daemon nothing at activation, so
    /// the method is detected by the first estimate (each estimate detects it again; nothing is cached).
    Detect,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum BlockNonce {
    String(String),
    U64(u64),
}

#[derive(Debug, Deserialize)]
pub struct VerboseBlock {
    /// Block hash
    pub hash: H256Json,
    /// Number of confirmations. -1 if block is on the side chain
    pub confirmations: i64,
    /// Block size
    pub size: u32,
    /// Block size, excluding witness data
    pub strippedsize: Option<u32>,
    /// Block weight
    pub weight: Option<u32>,
    /// Block height
    pub height: Option<u32>,
    /// Block version
    pub version: u32,
    /// Block version as hex
    #[serde(rename = "versionHex")]
    pub version_hex: Option<String>,
    /// Merkle root of this block
    pub merkleroot: H256Json,
    /// Transactions ids
    pub tx: Vec<H256Json>,
    /// Block time in seconds since epoch (Jan 1 1970 GMT)
    pub time: u32,
    /// Median block time in seconds since epoch (Jan 1 1970 GMT)
    pub mediantime: Option<u32>,
    /// Block nonce. FLUX daemons leave it out for a proof-of-node block (version 100).
    pub nonce: Option<BlockNonce>,
    /// Block nbits
    pub bits: String,
    /// Block difficulty
    pub difficulty: f64,
    /// Expected number of hashes required to produce the chain up to this block (in hex)
    pub chainwork: H256Json,
    /// Hash of previous block
    pub previousblockhash: Option<H256Json>,
    /// Hash of next block
    pub nextblockhash: Option<H256Json>,
    #[serde(rename = "finalsaplingroot")]
    pub final_sapling_root: Option<H256Json>,
}

pub type RpcReqSub<T> = async_oneshot::Sender<Result<T, JsonRpcError>>;

/// The part of a `getblockheader` verbose answer that the block window reads: the block time (CRD ch.38 R38.5B.10
/// item 5).
#[derive(Debug, Deserialize)]
pub struct VerboseBlockHeaderTime {
    /// Block time in seconds since epoch (Jan 1 1970 GMT), the same field as [`VerboseBlock::time`].
    pub time: u32,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ListUnspentArgs {
    min_conf: i32,
    max_conf: i32,
    addresses: Vec<String>,
}

/// RPC client for UTXO based coins
/// https://developer.bitcoin.org/reference/rpc/index.html - Bitcoin RPC API reference
/// Other coins have additional methods or miss some of these
/// This description will be updated with more info
pub struct NativeClientImpl {
    /// Name of coin the rpc client is intended to work with
    pub coin_ticker: String,
    /// The uri to send requests to
    pub uri: String,
    /// Value of Authorization header, e.g. "Basic base64(user:password)"
    pub auth: String,
    /// Transport event handlers
    pub event_handlers: Vec<RpcTransportEventHandlerShared>,
    pub request_id: AtomicU64,
    pub list_unspent_concurrent_map: ConcurrentRequestMap<ListUnspentArgs, Vec<NativeUnspent>>,
    /// The last answer of the watcher's transaction-index detection, when it was taken and how long it is kept
    /// (both in seconds) (CRD ch.09 §9.10B, status note of 2026-12-22).
    pub(crate) watcher_tx_index: std::sync::Mutex<Option<(crate::WatcherTxIndex, u64, u64)>>,
    /// The wallet the requests go to; the daemon's default wallet, read as a legacy wallet, until the activation
    /// of the coin chooses one (see `native_wallet.rs`).
    pub(crate) wallet: Arc<std::sync::Mutex<NativeWallet>>,
    /// The wallet choice a coin activated with `require_local_daemon` false still owes: made by the first request
    /// that reaches the daemon, and tried again by each request until it succeeds (see `native_wallet.rs`).
    pub(crate) deferred: std::sync::Mutex<Option<Arc<DeferredActivation>>>,
    /// The fee method the first estimate of a coin with a dynamic fee detected while the wallet choice was pending
    /// (see [`EstimateFeeMethod::Detect`]). The daemon's method does not change during a session, so one successful
    /// detection serves the client; a failed detection is not kept.
    pub(crate) fee_method: std::sync::Mutex<Option<EstimateFeeMethod>>,
}

/// The debug form shows the daemon in its host-only form and the credentials as set, never their value (CRD ch.38
/// R38.6.9b, ch.35 R35.1.17).
impl fmt::Debug for NativeClientImpl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeClientImpl")
            .field("coin_ticker", &self.coin_ticker)
            .field("uri", &host_only(&self.uri))
            .field("auth", &SECRET_SET)
            .field("request_id", &self.request_id)
            .finish_non_exhaustive()
    }
}

/// The text of a failed `estimatefee` call made while the fee method of a native coin is detected. A node that has
/// no such method gets a text that names the cause and the fix; any other failure keeps its own text.
fn estimate_fee_error_text(e: &UtxoRpcError) -> String {
    let text = e.to_string();
    if text.contains("Method not found") || text.contains("code=-32601") || text.contains("daemon error code -32601") {
        "The node has no fee estimation method ('estimatefee' is not found); set 'txfee' in the coins entry".to_owned()
    } else {
        ERRL!("{}", text)
    }
}

#[cfg(test)]
impl Default for NativeClientImpl {
    fn default() -> Self {
        NativeClientImpl {
            coin_ticker: "TEST".to_string(),
            uri: "".to_string(),
            auth: "".to_string(),
            event_handlers: vec![],
            request_id: Default::default(),
            list_unspent_concurrent_map: ConcurrentRequestMap::new(),
            watcher_tx_index: Default::default(),
            wallet: Default::default(),
            deferred: Default::default(),
            fee_method: Default::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct NativeClient(pub Arc<NativeClientImpl>);
impl Deref for NativeClient {
    type Target = NativeClientImpl;
    fn deref(&self) -> &NativeClientImpl { &*self.0 }
}

/// The trait provides methods to generate the JsonRpcClient instance info such as name of coin.
pub trait UtxoJsonRpcClientInfo: JsonRpcClient {
    /// Name of coin the rpc client is intended to work with
    fn coin_name(&self) -> &str;

    /// Generate client info from coin name
    fn client_info(&self) -> String { format!("coin: {}", self.coin_name()) }
}

impl UtxoJsonRpcClientInfo for NativeClientImpl {
    fn coin_name(&self) -> &str { self.coin_ticker.as_str() }
}

impl JsonRpcClient for NativeClientImpl {
    fn version(&self) -> &'static str { "1.0" }

    fn next_id(&self) -> String { self.request_id.fetch_add(1, AtomicOrdering::Relaxed).to_string() }

    fn client_info(&self) -> String { UtxoJsonRpcClientInfo::client_info(self) }

    #[cfg(target_arch = "wasm32")]
    fn transport(&self, _request: JsonRpcRequestEnum) -> JsonRpcResponseFut {
        Box::new(futures01::future::err(ERRL!(
            "'NativeClientImpl' must be used in native mode only"
        )))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn transport(&self, request: JsonRpcRequestEnum) -> JsonRpcResponseFut {
        let deferred = self.deferred.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let Some(deferred) = deferred.filter(|d| !d.is_done()) else {
            return send_to_daemon(
                self.request_uri(),
                self.uri.clone(),
                self.auth.clone(),
                self.event_handlers.clone(),
                request,
            );
        };
        // The wallet choice is still owed: the first request to arrive makes it, the others wait for it, and a
        // failed choice fails the request with its text and is tried again by the next request.
        let (uri, auth, handlers, wallet) = (
            self.uri.clone(),
            self.auth.clone(),
            self.event_handlers.clone(),
            self.wallet.clone(),
        );
        Box::new(
            async move {
                deferred.ensure().await?;
                let chosen = wallet.lock().unwrap_or_else(|e| e.into_inner()).clone();
                send_to_daemon(wallet_request_uri(&uri, &chosen), uri, auth, handlers, request)
                    .compat()
                    .await
            }
            .boxed()
            .compat(),
        )
    }
}

/// Sends one request to `request_uri` of the daemon whose own address (the one the texts name) is `uri`.
#[cfg(not(target_arch = "wasm32"))]
fn send_to_daemon(
    request_uri: String,
    uri: String,
    auth: String,
    event_handlers: Vec<RpcTransportEventHandlerShared>,
    request: JsonRpcRequestEnum,
) -> JsonRpcResponseFut {
    use mm2_net::transport::slurp_req;

    let request_body = try_fus!(json::to_string(&request));
    // measure now only body length, because the `hyper` crate doesn't allow to get total HTTP packet length
    event_handlers.on_outgoing_request(request_body.as_bytes());

    // The request goes to the wallet's address on the daemon when a named wallet is in use; the client's own
    // address (`uri`) stays the one the texts name.
    let http_request = try_fus!(Request::builder()
        .method("POST")
        .header(AUTHORIZATION, auth)
        .uri(request_uri)
        .body(Vec::from(request_body)));

    let event_handles = event_handlers;
    let named_uri = uri.clone();
    Box::new(slurp_req(http_request).boxed().compat().then(
        move |result| -> Result<(JsonRpcRemoteAddr, JsonRpcResponseEnum), String> {
            // The daemon is named in its host-only form in every text (CRD ch.38 R38.6.9b item 1).
            let res = result.map_err(|e| scrub_node_url(&e.to_string(), &named_uri))?;
            // measure now only body length, because the `hyper` crate doesn't allow to get total HTTP packet length
            event_handles.on_incoming_response(&res.2);

            // The daemon's answer is never quoted in a text: only its status, size, and for a JSON-RPC error
            // answer the daemon's own error code and message (CRD ch.38 R38.6.9b item 4).
            if res.0 != StatusCode::OK {
                return Err(ERRL!("{}", failed_answer_text(&request, res.0, &res.2, &named_uri)));
            }

            let body = unreadable_answer_text(&request, res.0, &res.2)?;
            let response = json::from_str(body).map_err(|e| {
                ERRL!(
                    "Rpc request {} got an answer of {} bytes that is not a JSON-RPC response: {:?} error at line {} column {}",
                    request_name(&request),
                    res.2.len(),
                    e.classify(),
                    e.line(),
                    e.column()
                )
            })?;
            Ok((uri.into(), response))
        },
    ))
}

/// What a text names of a request: the method of a single request, or the count and the distinct methods of a
/// batch. Never its parameters (CRD ch.38 R38.6.9b item 4).
#[cfg(not(target_arch = "wasm32"))]
fn request_name(request: &JsonRpcRequestEnum) -> String {
    match request {
        JsonRpcRequestEnum::Single(single) => single.method.clone(),
        JsonRpcRequestEnum::Batch(batch) => {
            let methods: std::collections::BTreeSet<&str> = batch.methods().collect();
            format!("batch of {} requests ({})", batch.len(), methods.into_iter().join(", "))
        },
    }
}

/// The error text for a daemon's answer with a non-success HTTP status: the request's name, the status and the
/// size of the body, plus the `code` and `message` of the body's JSON-RPC `error` object when it has one. Nothing
/// else of the body is quoted, and nothing of the request's parameters (CRD ch.38 R38.6.9b item 4). The message is
/// scrubbed of the daemon's URL like every other text (R38.6.9b item 1).
#[cfg(not(target_arch = "wasm32"))]
fn failed_answer_text(request: &JsonRpcRequestEnum, status: StatusCode, body: &[u8], daemon_url: &str) -> String {
    let mut text = format!(
        "Rpc request {} failed with HTTP status code {}, response body of {} bytes",
        request_name(request),
        status,
        body.len()
    );
    // `from_slice` takes bytes that are not UTF-8 too: such a body just has no readable error object.
    if let Ok(Json::Object(answer)) = json::from_slice::<Json>(body) {
        if let Some(Json::Object(error)) = answer.get("error") {
            if let Some(code) = error.get("code").and_then(Json::as_i64) {
                text.push_str(&format!(", daemon error code {}", code));
            }
            if let Some(message) = error.get("message").and_then(Json::as_str) {
                text.push_str(&format!(
                    ", daemon error message: {}",
                    scrub_node_url(message, daemon_url)
                ));
            }
        }
    }
    text
}

/// The body of a success answer as text, or the error text when it is not UTF-8. The bytes are not quoted.
#[cfg(not(target_arch = "wasm32"))]
fn unreadable_answer_text<'a>(
    request: &JsonRpcRequestEnum,
    status: StatusCode,
    body: &'a [u8],
) -> Result<&'a str, String> {
    std::str::from_utf8(body).map_err(|_| {
        ERRL!(
            "Rpc request {} got an answer of {} bytes (HTTP status code {}) that is not UTF-8 text",
            request_name(request),
            body.len(),
            status
        )
    })
}

impl JsonRpcBatchClient for NativeClientImpl {}

// if mockable is placed before async_trait there is `munmap_chunk(): invalid pointer` error on async fn mocking attempt
#[async_trait]
#[cfg_attr(test, mockable)]
impl UtxoRpcClientOps for NativeClient {
    fn list_unspent(&self, address: &Address, decimals: u8) -> UtxoRpcFut<Vec<UnspentInfo>> {
        let fut = self
            .list_unspent_impl(0, std::i32::MAX, vec![address.to_string()])
            .map_to_mm_fut(UtxoRpcError::from)
            .and_then(move |unspents| {
                let unspents: UtxoRpcResult<Vec<_>> = unspents
                    .into_iter()
                    .map(|unspent| {
                        Ok(UnspentInfo {
                            outpoint: OutPoint {
                                hash: unspent.txid.reversed().into(),
                                index: unspent.vout,
                            },
                            value: sat_from_big_decimal(&unspent.amount.to_decimal(), decimals).mm_err(Into::into)?,
                            height: None,
                            confirmation: UnspentConfirmation::from_confirmations(unspent.confirmations),
                        })
                    })
                    .collect();
                unspents
            });
        Box::new(fut)
    }

    fn list_unspent_group(&self, addresses: Vec<Address>, decimals: u8) -> UtxoRpcFut<UnspentMap> {
        let mut addresses_str = Vec::with_capacity(addresses.len());
        let mut addresses_map = HashMap::with_capacity(addresses.len());
        for addr in addresses {
            let addr_str = addr.to_string();
            addresses_str.push(addr_str.clone());
            addresses_map.insert(addr_str, addr);
        }

        let fut = self
            .list_unspent_impl(0, std::i32::MAX, addresses_str)
            .map_to_mm_fut(UtxoRpcError::from)
            .and_then(move |unspents| {
                unspents
                    .into_iter()
                    // Convert `Vec<NativeUnspent>` into `UnspentMap`.
                    .map(|unspent| {
                        let orig_address = addresses_map
                            .get(&unspent.address)
                            .or_mm_err(|| {
                                UtxoRpcError::InvalidResponse(format!("Unexpected address '{}'", unspent.address))
                            })?
                            .clone();
                        let unspent_info = UnspentInfo {
                            outpoint: OutPoint {
                                hash: unspent.txid.reversed().into(),
                                index: unspent.vout,
                            },
                            value: sat_from_big_decimal(&unspent.amount.to_decimal(), decimals).mm_err(Into::into)?,
                            height: None,
                            confirmation: UnspentConfirmation::from_confirmations(unspent.confirmations),
                        };
                        Ok((orig_address, unspent_info))
                    })
                    // Collect `(Address, UnspentInfo)` items into `HashMap<Address, Vec<UnspentInfo>>` grouped by the addresses.
                    .try_into_group_map()
            });
        Box::new(fut)
    }

    fn send_transaction(&self, tx: &UtxoTx) -> UtxoRpcFut<H256Json> {
        let tx_bytes = if tx.has_witness() {
            BytesJson::from(serialize_with_flags(tx, SERIALIZE_TRANSACTION_WITNESS))
        } else {
            BytesJson::from(serialize(tx))
        };
        Box::new(self.send_raw_transaction(tx_bytes))
    }

    /// https://developer.bitcoin.org/reference/rpc/sendrawtransaction
    /// The error does not hold the hex of `tx`.
    fn send_raw_transaction(&self, tx: BytesJson) -> UtxoRpcFut<H256Json> {
        let tx_bytes = tx.0.clone();
        Box::new(
            rpc_func!(self, "sendrawtransaction", tx)
                .map_err(move |e| broadcast_error_without_tx(e, &tx_bytes))
                .map_to_mm_fut(UtxoRpcError::from),
        )
    }

    fn get_transaction_bytes(&self, txid: &H256Json) -> UtxoRpcFut<BytesJson> {
        Box::new(self.get_raw_transaction_bytes(txid).map_to_mm_fut(UtxoRpcError::from))
    }

    fn get_verbose_transaction(&self, txid: &H256Json) -> UtxoRpcFut<RpcTransaction> {
        Box::new(self.get_raw_transaction_verbose(txid).map_to_mm_fut(UtxoRpcError::from))
    }

    fn get_verbose_transactions(&self, tx_ids: &[H256Json]) -> UtxoRpcFut<Vec<RpcTransaction>> {
        Box::new(
            self.get_raw_transaction_verbose_batch(tx_ids)
                .map_to_mm_fut(UtxoRpcError::from),
        )
    }

    fn get_block_count(&self) -> UtxoRpcFut<u64> {
        Box::new(self.0.get_block_count().map_to_mm_fut(UtxoRpcError::from))
    }

    fn display_balance(&self, address: Address, _decimals: u8) -> RpcRes<BigDecimal> {
        Box::new(
            self.list_unspent_impl(0, std::i32::MAX, vec![address.to_string()])
                .map(|unspents| {
                    unspents
                        .iter()
                        .fold(BigDecimal::from(0), |sum, unspent| sum + unspent.amount.to_decimal())
                }),
        )
    }

    fn display_balances(&self, addresses: Vec<Address>, decimals: u8) -> UtxoRpcFut<Vec<(Address, BigDecimal)>> {
        let this = self.clone();
        let fut = async move {
            let unspent_map = this.list_unspent_group(addresses.clone(), decimals).compat().await?;
            let balances = addresses
                .into_iter()
                .map(|address| {
                    let balance = address_balance_from_unspent_map(&address, &unspent_map, decimals);
                    (address, balance)
                })
                .collect();
            Ok(balances)
        };
        Box::new(fut.boxed().compat())
    }

    fn estimate_fee_sat(
        &self,
        decimals: u8,
        fee_method: &EstimateFeeMethod,
        mode: &Option<EstimateFeeMode>,
        n_blocks: u32,
    ) -> UtxoRpcFut<u64> {
        match fee_method {
            EstimateFeeMethod::Detect => {
                let selfi = self.clone();
                let mode = mode.clone();
                let fut = async move {
                    let detected = selfi.cached_fee_method().await.map_to_mm(UtxoRpcError::Internal)?;
                    selfi
                        .estimate_fee_sat(decimals, &detected, &mode, n_blocks)
                        .compat()
                        .await
                };
                Box::new(fut.boxed().compat())
            },
            EstimateFeeMethod::Standard => Box::new(self.estimate_fee(n_blocks).map(move |fee| {
                if fee > 0.00001 {
                    (fee * 10.0_f64.powf(decimals as f64)) as u64
                } else {
                    1000
                }
            })),
            EstimateFeeMethod::SmartFee => Box::new(self.estimate_smart_fee(mode, n_blocks).map(move |res| {
                if res.fee_rate > 0.00001 {
                    (res.fee_rate * 10.0_f64.powf(decimals as f64)) as u64
                } else {
                    1000
                }
            })),
        }
    }

    fn get_relay_fee(&self) -> RpcRes<BigDecimal> { Box::new(self.get_network_info().map(|info| info.relay_fee)) }

    fn find_output_spend(
        &self,
        tx_hash: H256,
        _script_pubkey: &[u8],
        vout: usize,
        from_block: BlockHashOrHeight,
    ) -> Box<dyn Future<Item = Option<SpentOutputInfo>, Error = String> + Send> {
        let selfi = self.clone();
        let fut = async move {
            let from_block_hash = match from_block {
                BlockHashOrHeight::Height(h) => try_s!(selfi.get_block_hash(h as u64).compat().await),
                BlockHashOrHeight::Hash(h) => h,
            };
            let list_since_block: ListSinceBlockRes = try_s!(selfi.list_since_block(from_block_hash).compat().await);
            for transaction in list_since_block
                .transactions
                .into_iter()
                .filter(|tx| !tx.is_conflicting())
            {
                let maybe_spend_tx_bytes = try_s!(selfi.get_raw_transaction_bytes(&transaction.txid).compat().await);
                let maybe_spend_tx: UtxoTx =
                    try_s!(crate::utxo::utxo_common::read_utxo_tx(maybe_spend_tx_bytes.as_slice())
                        .map_err(|e| ERRL!("{:?}", e)));

                for (index, input) in maybe_spend_tx.inputs.iter().enumerate() {
                    if input.previous_output.hash == tx_hash && input.previous_output.index == vout as u32 {
                        return Ok(Some(SpentOutputInfo {
                            spending_tx: maybe_spend_tx,
                            input_index: index,
                            spent_in_block: BlockHashOrHeight::Hash(transaction.blockhash),
                        }));
                    }
                }
            }
            Ok(None)
        };
        Box::new(fut.boxed().compat())
    }

    fn get_median_time_past(
        &self,
        starting_block: u64,
        count: NonZeroU64,
        _layout: &'static dyn HeaderLayout,
    ) -> UtxoRpcFut<u32> {
        let selfi = self.clone();
        let fut = async move {
            let starting_block_hash = selfi.get_block_hash(starting_block).compat().await?;
            let starting_block_data = selfi.get_block(starting_block_hash).compat().await?;
            if let Some(median) = starting_block_data.mediantime {
                return Ok(median);
            }

            let mut block_timestamps = vec![starting_block_data.time];
            let from = if starting_block <= count.get() {
                0
            } else {
                starting_block - count.get() + 1
            };
            block_timestamps.extend(selfi.block_times(from..starting_block).await?);
            // can unwrap because count is non zero
            Ok(median(block_timestamps.as_mut_slice()).unwrap())
        };
        Box::new(fut.boxed().compat())
    }

    async fn get_block_timestamp(&self, height: u64) -> Result<u64, MmError<UtxoRpcError>> {
        let block = self.get_block_by_height(height).await?;
        Ok(block.time as u64)
    }
}

#[cfg_attr(test, mockable)]
impl NativeClient {
    /// https://developer.bitcoin.org/reference/rpc/listunspent
    pub fn list_unspent_impl(
        &self,
        min_conf: i32,
        max_conf: i32,
        addresses: Vec<String>,
    ) -> RpcRes<Vec<NativeUnspent>> {
        let request_fut = rpc_func!(self, "listunspent", &min_conf, &max_conf, &addresses);
        let arc = self.clone();
        let args = ListUnspentArgs {
            min_conf,
            max_conf,
            addresses,
        };
        let fut = async move { arc.list_unspent_concurrent_map.wrap_request(args, request_fut).await };
        Box::new(fut.boxed().compat())
    }

    pub fn list_all_transactions(&self, step: u64) -> RpcRes<Vec<ListTransactionsItem>> {
        let selfi = self.clone();
        let fut = async move {
            let mut from = 0;
            let mut transaction_list = Vec::new();

            loop {
                let transactions = selfi.list_transactions(step, from).compat().await?;
                if transactions.is_empty() {
                    return Ok(transaction_list);
                }

                transaction_list.extend(transactions.into_iter());
                from += step;
            }
        };
        Box::new(fut.boxed().compat())
    }
}

impl NativeClient {
    pub async fn get_block_by_height(&self, height: u64) -> UtxoRpcResult<VerboseBlock> {
        let block_hash = self.get_block_hash(height).compat().await?;
        self.get_block(block_hash).compat().await
    }

    /// The block time of each height of `heights`, in that order.
    async fn block_times(&self, heights: std::ops::Range<u64>) -> UtxoRpcResult<Vec<u32>> {
        let mut times = Vec::new();
        for height in heights {
            let block_hash = self.get_block_hash(height).compat().await?;
            times.push(self.get_block(block_hash).compat().await?.time);
        }
        Ok(times)
    }

    /// The block time of each height of `heights`, in that order, read from the block headers only: the header and
    /// the block carry the same time, and the header leaves out the block's transaction list.
    async fn header_times(&self, heights: std::ops::Range<u64>) -> UtxoRpcResult<Vec<u32>> {
        let mut times = Vec::new();
        for height in heights {
            let block_hash = self.get_block_hash(height).compat().await?;
            times.push(self.get_block_header_time(block_hash).compat().await?.time);
        }
        Ok(times)
    }

    /// The block times of the window of `count` blocks that ends at `starting_block`, read block by block. The
    /// median time past reads the same heights when the node gives no `mediantime`; the expiry of a withdraw entry
    /// always reads them, because it needs the times and not their median (CRD ch.38 R38.5B.10 item 5). The window
    /// asks the block headers; a node that fails that read is asked the full blocks instead, as the median time past
    /// does, so the times are the same.
    pub(crate) fn window_block_times(&self, starting_block: u64, count: NonZeroU64) -> UtxoRpcFut<Vec<u32>> {
        let from = if starting_block <= count.get() {
            0
        } else {
            starting_block - count.get() + 1
        };
        let heights = from..starting_block.saturating_add(1);
        let selfi = self.clone();
        let fut = async move {
            match selfi.header_times(heights.clone()).await {
                Ok(times) => Ok(times),
                Err(_) => selfi.block_times(heights).await,
            }
        };
        Box::new(fut.boxed().compat())
    }
}

#[cfg_attr(test, mockable)]
impl NativeClientImpl {
    /// https://developer.bitcoin.org/reference/rpc/importaddress
    /// On a descriptor wallet the import is `importdescriptors` of the address's descriptor
    /// ([`Self::import_address_descriptor`]).
    pub fn import_address(&self, address: &str, label: &str, rescan: bool) -> RpcRes<()> {
        self.by_wallet_kind(
            "importaddress",
            || rpc_func!(self, "importaddress", address, label, rescan),
            || self.import_address_descriptor(address, label, rescan),
        )
    }

    /// https://developer.bitcoin.org/reference/rpc/validateaddress
    pub fn validate_address(&self, address: &str) -> RpcRes<ValidateAddressRes> {
        rpc_func!(self, "validateaddress", address)
    }

    pub fn output_amount(
        &self,
        txid: H256Json,
        index: usize,
    ) -> Box<dyn Future<Item = u64, Error = String> + Send + 'static> {
        let fut = self.get_raw_transaction_bytes(&txid).map_err(|e| ERRL!("{}", e));
        Box::new(fut.and_then(move |bytes| {
            let tx: UtxoTx = try_s!(
                crate::utxo::utxo_common::read_utxo_tx(bytes.as_slice()).map_err(|e| ERRL!(
                    "Error {:?} trying to deserialize the transaction {:?}",
                    e,
                    bytes
                ))
            );
            Ok(tx.outputs[index].value)
        }))
    }

    /// https://developer.bitcoin.org/reference/rpc/getblock.html
    /// Always returns verbose block
    pub fn get_block(&self, hash: H256Json) -> UtxoRpcFut<VerboseBlock> {
        let verbose = true;
        Box::new(rpc_func!(self, "getblock", hash, verbose).map_to_mm_fut(UtxoRpcError::from))
    }

    /// https://developer.bitcoin.org/reference/rpc/getblockheader.html
    /// The verbose answer, of which only the block time is read.
    pub fn get_block_header_time(&self, hash: H256Json) -> UtxoRpcFut<VerboseBlockHeaderTime> {
        let verbose = true;
        Box::new(rpc_func!(self, "getblockheader", hash, verbose).map_to_mm_fut(UtxoRpcError::from))
    }

    /// https://developer.bitcoin.org/reference/rpc/getblockhash.html
    pub fn get_block_hash(&self, height: u64) -> UtxoRpcFut<H256Json> {
        Box::new(rpc_func!(self, "getblockhash", height).map_to_mm_fut(UtxoRpcError::from))
    }

    /// https://developer.bitcoin.org/reference/rpc/getblockcount.html
    pub fn get_block_count(&self) -> RpcRes<u64> { rpc_func!(self, "getblockcount") }

    /// https://developer.bitcoin.org/reference/rpc/getmempoolentry.html
    pub fn get_mempool_entry(&self, txid: &H256Json) -> RpcRes<NativeMempoolEntry> {
        rpc_func!(self, "getmempoolentry", txid)
    }

    /// https://developer.bitcoin.org/reference/rpc/getrawtransaction.html
    /// Always returns verbose transaction
    fn get_raw_transaction_verbose(&self, txid: &H256Json) -> RpcRes<RpcTransaction> {
        let verbose = 1;
        rpc_func!(self, "getrawtransaction", txid, verbose)
    }

    /// https://developer.bitcoin.org/reference/rpc/getrawtransaction.html
    /// Always returns verbose transactions in the same order they were requested.
    fn get_raw_transaction_verbose_batch(&self, tx_ids: &[H256Json]) -> RpcRes<Vec<RpcTransaction>> {
        let verbose = 1;
        let requests = tx_ids
            .iter()
            .map(|txid| rpc_req!(self, "getrawtransaction", txid, verbose));
        self.batch_rpc(requests)
    }

    /// https://developer.bitcoin.org/reference/rpc/getrawtransaction.html
    /// Always returns transaction bytes
    pub fn get_raw_transaction_bytes(&self, txid: &H256Json) -> RpcRes<BytesJson> {
        let verbose = 0;
        rpc_func!(self, "getrawtransaction", txid, verbose)
    }

    /// https://developer.bitcoin.org/reference/rpc/getrawtransaction.html
    /// Returns the bytes of a transaction that the daemon is told sits in `block_hash`, so that a
    /// daemon without a transaction index can still serve it.
    pub fn get_raw_transaction_bytes_in_block(&self, txid: &H256Json, block_hash: &H256Json) -> RpcRes<BytesJson> {
        let verbose = 0;
        rpc_func!(self, "getrawtransaction", txid, verbose, block_hash)
    }

    /// https://developer.bitcoin.org/reference/rpc/gettxout.html
    /// The mempool is included: an output spent by a mempool transaction is reported as spent.
    /// `None` means that the output is spent or does not exist.
    pub fn get_tx_out(&self, txid: &H256Json, vout: u32) -> RpcRes<Option<Json>> {
        let include_mempool = true;
        rpc_func!(self, "gettxout", txid, vout, include_mempool)
    }

    /// https://developer.bitcoin.org/reference/rpc/gettxout.html
    /// The chain state alone (the mempool is not included): an output spent only by a mempool transaction is
    /// reported as unspent. `None` means that the output is spent in a block or does not exist.
    pub fn get_tx_out_in_chain(&self, txid: &H256Json, vout: u32) -> RpcRes<Option<Json>> {
        let include_mempool = false;
        rpc_func!(self, "gettxout", txid, vout, include_mempool)
    }

    /// https://developer.bitcoin.org/reference/rpc/getblock.html
    /// Asks for the block with decoded transactions (verbosity 2). A daemon that does not know
    /// verbosity 2 may answer with an error or with transaction ids only; the caller handles both.
    pub fn get_block_decoded(&self, hash: &H256Json) -> RpcRes<Json> {
        let verbosity = 2;
        rpc_func!(self, "getblock", hash, verbosity)
    }

    /// `getindexinfo`: the indexes the daemon keeps and whether each is synced. Older daemons do not know this method
    /// and answer with an error.
    pub fn get_index_info(&self) -> RpcRes<Json> { rpc_func!(self, "getindexinfo") }

    /// https://developer.bitcoin.org/reference/rpc/getrawmempool.html
    pub fn get_raw_mempool(&self) -> RpcRes<Vec<H256Json>> { rpc_func!(self, "getrawmempool") }

    /// `gettxspendingprevout`: the mempool transaction that spends the given output, if any.
    /// Older daemons do not know this method and answer with an error.
    pub fn get_tx_spending_prevout(&self, txid: &H256Json, vout: u32) -> RpcRes<Vec<Json>> {
        let outputs = json!([{ "txid": txid, "vout": vout }]);
        rpc_func!(self, "gettxspendingprevout", outputs)
    }

    /// https://developer.bitcoin.org/reference/rpc/estimatefee.html
    /// It is recommended to set n_blocks as low as possible.
    /// However, in some cases, n_blocks = 1 leads to an unreasonably high fee estimation.
    /// https://github.com/KomodoPlatform/atomicDEX-API/issues/656#issuecomment-743759659
    pub fn estimate_fee(&self, n_blocks: u32) -> UtxoRpcFut<f64> {
        Box::new(rpc_func!(self, "estimatefee", n_blocks).map_to_mm_fut(UtxoRpcError::from))
    }

    /// https://developer.bitcoin.org/reference/rpc/estimatesmartfee.html
    /// It is recommended to set n_blocks as low as possible.
    /// However, in some cases, n_blocks = 1 leads to an unreasonably high fee estimation.
    /// https://github.com/KomodoPlatform/atomicDEX-API/issues/656#issuecomment-743759659
    pub fn estimate_smart_fee(&self, mode: &Option<EstimateFeeMode>, n_blocks: u32) -> UtxoRpcFut<EstimateSmartFeeRes> {
        match mode {
            Some(m) => Box::new(rpc_func!(self, "estimatesmartfee", n_blocks, m).map_to_mm_fut(UtxoRpcError::from)),
            None => Box::new(rpc_func!(self, "estimatesmartfee", n_blocks).map_to_mm_fut(UtxoRpcError::from)),
        }
    }

    /// https://developer.bitcoin.org/reference/rpc/listtransactions.html
    pub fn list_transactions(&self, count: u64, from: u64) -> RpcRes<Vec<ListTransactionsItem>> {
        let account = "*";
        // A descriptor wallet has no `include_watchonly` argument.
        self.by_wallet_kind(
            "listtransactions",
            || {
                let watch_only = true;
                rpc_func!(self, "listtransactions", account, count, from, watch_only)
            },
            || rpc_func!(self, "listtransactions", account, count, from),
        )
    }

    /// https://developer.bitcoin.org/reference/rpc/listreceivedbyaddress.html
    pub fn list_received_by_address(
        &self,
        min_conf: u64,
        include_empty: bool,
        include_watch_only: bool,
    ) -> RpcRes<Vec<ReceivedByAddressItem>> {
        // A descriptor wallet has no `include_watchonly` argument.
        self.by_wallet_kind(
            "listreceivedbyaddress",
            || {
                rpc_func!(
                    self,
                    "listreceivedbyaddress",
                    min_conf,
                    include_empty,
                    include_watch_only
                )
            },
            || rpc_func!(self, "listreceivedbyaddress", min_conf, include_empty),
        )
    }

    /// The fee method of the daemon: detected by the first call and kept for the client; a failed detection is not kept.
    pub async fn cached_fee_method(&self) -> Result<EstimateFeeMethod, String> {
        if let Some(method) = *self.fee_method.lock().unwrap_or_else(|e| e.into_inner()) {
            return Ok(method);
        }
        let detected = self.detect_fee_method().compat().await?;
        *self.fee_method.lock().unwrap_or_else(|e| e.into_inner()) = Some(detected);
        Ok(detected)
    }

    pub fn detect_fee_method(&self) -> impl Future<Item = EstimateFeeMethod, Error = String> + Send {
        let estimate_fee_fut = self.estimate_fee(1);
        self.estimate_smart_fee(&None, 1).then(move |res| -> Box<dyn Future<Item=EstimateFeeMethod, Error=String> + Send> {
            match res {
                Ok(smart_fee) => if smart_fee.fee_rate > 0. {
                    Box::new(futures01::future::ok(EstimateFeeMethod::SmartFee))
                } else {
                    info!("fee_rate from smart fee should be above zero, but got {:?}, trying estimatefee", smart_fee);
                    Box::new(estimate_fee_fut.map_err(|e| estimate_fee_error_text(e.get_inner())).and_then(|res| if res > 0. {
                        Ok(EstimateFeeMethod::Standard)
                    } else {
                        ERR!("Estimate fee result should be above zero, but got {}, consider setting txfee in config", res)
                    }))
                },
                Err(e) => {
                    error!("Error {} on estimate smart fee, trying estimatefee", e);
                    Box::new(estimate_fee_fut.map_err(|e| estimate_fee_error_text(e.get_inner())).and_then(|res| if res > 0. {
                        Ok(EstimateFeeMethod::Standard)
                    } else {
                        ERR!("Estimate fee result should be above zero, but got {}, consider setting txfee in config", res)
                    }))
                }
            }
        })
    }

    /// https://developer.bitcoin.org/reference/rpc/listsinceblock.html
    /// uses default target confirmations 1 and always includes watch_only addresses
    pub fn list_since_block(&self, block_hash: H256Json) -> RpcRes<ListSinceBlockRes> {
        let target_confirmations = 1;
        // A descriptor wallet has no `include_watchonly` argument.
        self.by_wallet_kind(
            "listsinceblock",
            || {
                let include_watch_only = true;
                rpc_func!(
                    self,
                    "listsinceblock",
                    block_hash.clone(),
                    target_confirmations,
                    include_watch_only
                )
            },
            || rpc_func!(self, "listsinceblock", block_hash.clone(), target_confirmations),
        )
    }

    /// The ids of the wallet's transactions in a block of the active chain, from the block at height `from_block` on.
    pub(crate) async fn wallet_transactions_mined_since(&self, from_block: u64) -> Result<Vec<H256Json>, String> {
        // `listsinceblock` lists what came after the block it is given.
        let before = try_s!(self.get_block_hash(from_block.saturating_sub(1)).compat().await);
        let listed = try_s!(self.list_since_block(before).compat().await);
        // A transaction with several outputs of the wallet is listed once for each.
        let mined: std::collections::HashSet<H256Json> = listed
            .transactions
            .into_iter()
            .filter(|tx| tx.confirmations >= 1)
            .map(|tx| tx.txid)
            .collect();
        Ok(mined.into_iter().collect())
    }

    /// https://developer.bitcoin.org/reference/rpc/sendtoaddress.html
    pub fn send_to_address(&self, addr: &str, amount: &BigDecimal) -> RpcRes<H256Json> {
        rpc_func!(self, "sendtoaddress", addr, amount)
    }

    /// Returns the list of addresses assigned the specified label.
    /// https://developer.bitcoin.org/reference/rpc/getaddressesbylabel.html
    pub fn get_addresses_by_label(&self, label: &str) -> RpcRes<AddressesByLabelResult> {
        rpc_func!(self, "getaddressesbylabel", label)
    }

    /// https://developer.bitcoin.org/reference/rpc/getnetworkinfo.html
    pub fn get_network_info(&self) -> RpcRes<NetworkInfo> { rpc_func!(self, "getnetworkinfo") }

    /// https://developer.bitcoin.org/reference/rpc/getaddressinfo.html
    pub fn get_address_info(&self, address: &str) -> RpcRes<GetAddressInfoRes> {
        rpc_func!(self, "getaddressinfo", address)
    }

    /// https://developer.bitcoin.org/reference/rpc/getblockheader.html
    pub fn get_block_header_bytes(&self, block_hash: H256Json) -> RpcRes<BytesJson> {
        let verbose = 0;
        rpc_func!(self, "getblockheader", block_hash, verbose)
    }
}

impl NativeClientImpl {
    /// Check whether input address is imported to daemon.
    ///
    /// The error is a text for the operator: it names no address of the daemon and quotes nothing of the daemon's
    /// answer but its error code and message (CRD ch.51 R80/R81, ch.38 R38.6.9b). An address that the daemon does not
    /// take as valid for it is an error with its own text, not a kind of "not imported".
    pub async fn is_address_imported(&self, address: &str) -> Result<bool, String> {
        // The kind of the wallet is read after the deferred wallet choice (`require_local_daemon` false) is finished.
        self.ensure_wallet_choice().await?;
        self.is_address_in_chosen_wallet(address).await
    }

    /// [`Self::is_address_imported`] for the wallet in use now; the activation itself asks it, after it chose the
    /// wallet.
    pub(crate) async fn is_address_in_chosen_wallet(&self, address: &str) -> Result<bool, String> {
        // On a descriptor wallet `ismine` alone says that the address is in the wallet, and the daemon's
        // `validateaddress` has no `ismine`.
        if self.wallet().descriptors {
            let address_info = self
                .get_address_info(address)
                .compat()
                .await
                .map_err(|e| self.check_failed_text("getaddressinfo", &e))?;
            return Ok(address_info.is_mine);
        }
        let validated = self
            .validate_address(address)
            .compat()
            .await
            .map_err(|e| self.check_failed_text("validateaddress", &e))?;
        // A daemon that finds the address invalid answers `isvalid` false, often with nothing else.
        if !validated.is_valid {
            return Err(address_not_valid_text());
        }
        match (validated.is_mine, validated.is_watch_only) {
            (Some(is_mine), Some(is_watch_only)) => Ok(is_mine || is_watch_only),
            // ignoring (Some(_), None) and (None, Some(_)) variants, there seem to be no known daemons that return is_mine,
            // but do not return is_watch_only, so it's ok to fallback to getaddressinfo
            _ => {
                let address_info = self
                    .get_address_info(address)
                    .compat()
                    .await
                    .map_err(|e| self.check_failed_text("getaddressinfo", &e))?;
                Ok(address_info.is_mine || address_info.is_watch_only.unwrap_or(false))
            },
        }
    }
}

/// The text of the error for an address that the daemon does not take as valid for it. The address is not repeated:
/// the text that wraps this one names it.
pub fn address_not_valid_text() -> String {
    "the daemon does not take the address as valid: check that the coin entry's address prefixes (pubtype, p2shtype, \
     wiftype) and network are the daemon's"
        .to_owned()
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod node_naming_tests {
    use super::*;

    fn client() -> NativeClient {
        NativeClient(Arc::new(NativeClientImpl {
            coin_ticker: "RIN".to_owned(),
            uri: "http://127.0.0.1:1".to_owned(),
            // "Basic base64(rpcuser:rpcsecret)"
            auth: "Basic cnBjdXNlcjpycGNzZWNyZXQ=".to_owned(),
            ..Default::default()
        }))
    }

    /// T38.6.9.2 (R38.6.9b item 2): the debug form shows neither the credentials nor the header value.
    #[test]
    fn the_debug_form_of_the_native_client_hides_the_credentials() {
        let client = client();
        let utxo_client = UtxoRpcClientEnum::Native(client.clone());
        for rendered in [
            format!("{client:?}"),
            format!("{:#?}", client.0),
            format!("{utxo_client:?}"),
        ] {
            assert!(rendered.contains("http://127.0.0.1:1"), "{rendered}");
            for secret in ["rpcuser", "rpcsecret", "cnBjdXNlcjpycGNzZWNyZXQ=", "Basic"] {
                assert!(!rendered.contains(secret), "a credential is rendered");
            }
        }
    }

    /// T38.6.9.2 (R38.6.9b item 1): a request to a closed port names the daemon host-only and nothing more.
    #[test]
    fn a_failing_request_names_the_daemon_host_only() {
        let error = common::block_on(client().get_block_count().compat())
            .unwrap_err()
            .to_string();
        assert!(error.contains("http://127.0.0.1:1"), "{error}");
        assert!(!error.contains("http://127.0.0.1:1/"), "{error}");
    }
}

/// T38.6.9.3 (CRD ch.38 R38.6.9b item 4): an error text names the method, the status and the size of the daemon's
/// answer, and the daemon's own error code and message; it never quotes the answer or the request's parameters.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod daemon_answer_tests {
    use super::*;
    use crate::answer_stub::{http_response, serve};
    use crate::eth::alloy_compat::transport::test_support::{captured_log_lines, install_log_capture};

    /// Carried by the request's parameters, never to appear in a text.
    const REQUEST_MARKER: &str = "REQPARAMMARKER";
    /// Carried by the daemon's answer, never to appear in a text.
    const BODY_MARKER: &str = "DAEMONBODYMARKER";

    fn client_for(port: u16) -> NativeClient {
        NativeClient(Arc::new(NativeClientImpl {
            coin_ticker: "RIN".to_owned(),
            uri: format!("http://127.0.0.1:{port}/?key=URLMARKER"),
            auth: "Basic cnBjdXNlcjpycGNzZWNyZXQ=".to_owned(),
            ..Default::default()
        }))
    }

    /// The error text of a request that carries [`REQUEST_MARKER`] to a daemon that answers with `reply`.
    fn error_text(reply: Vec<u8>) -> String {
        let port = serve(move |_| reply.clone());
        let client = client_for(port);
        common::block_on(client.get_address_info(REQUEST_MARKER).compat())
            .unwrap_err()
            .to_string()
    }

    fn assert_no_marker_logged() {
        for line in captured_log_lines() {
            assert!(
                !line.contains(BODY_MARKER) && !line.contains(REQUEST_MARKER),
                "a log line carries a marker: {line}"
            );
        }
    }

    #[test]
    fn t38_6_9_3_a_json_rpc_error_answer_gives_status_code_message_and_size_only() {
        install_log_capture();
        let body = format!(
            r#"{{"result":null,"error":{{"code":-26,"message":"rejected by the daemon","data":"{BODY_MARKER}"}},"id":"0","extra":"{BODY_MARKER}"}}"#
        );
        let error = error_text(http_response(
            "500 Internal Server Error",
            "application/json",
            body.as_bytes(),
        ));
        assert!(error.contains("getaddressinfo"), "{error}");
        assert!(error.contains("500"), "{error}");
        assert!(error.contains("-26"), "{error}");
        assert!(error.contains("rejected by the daemon"), "{error}");
        assert!(error.contains(&format!("{} bytes", body.len())), "{error}");
        assert!(!error.contains(BODY_MARKER), "{error}");
        assert!(!error.contains(REQUEST_MARKER), "{error}");
        assert!(!error.contains("URLMARKER"), "{error}");
        assert_no_marker_logged();
    }

    #[test]
    fn t38_6_9_3_an_html_answer_gives_status_and_size_only() {
        install_log_capture();
        let body = format!("<html><body>Unauthorized {BODY_MARKER}</body></html>");
        let error = error_text(http_response("401 Unauthorized", "text/html", body.as_bytes()));
        assert!(error.contains("getaddressinfo"), "{error}");
        assert!(error.contains("401"), "{error}");
        assert!(error.contains(&format!("{} bytes", body.len())), "{error}");
        assert!(!error.contains(BODY_MARKER), "{error}");
        assert!(!error.contains(REQUEST_MARKER), "{error}");
        assert_no_marker_logged();
    }

    #[test]
    fn t38_6_9_3_an_error_object_without_a_code_or_message_gives_neither() {
        let body = format!(r#"{{"result":null,"error":{{"data":"{BODY_MARKER}"}},"id":"0"}}"#);
        let error = error_text(http_response(
            "500 Internal Server Error",
            "application/json",
            body.as_bytes(),
        ));
        assert!(
            error.contains("500") && error.contains(&format!("{} bytes", body.len())),
            "{error}"
        );
        assert!(!error.contains("daemon error"), "{error}");
        assert!(!error.contains(BODY_MARKER), "{error}");
    }

    #[test]
    fn t38_6_9_3_a_success_answer_that_is_not_json_is_not_quoted() {
        install_log_capture();
        let body = format!("this is not json {BODY_MARKER}");
        let error = error_text(http_response("200 OK", "text/plain", body.as_bytes()));
        assert!(error.contains("getaddressinfo"), "{error}");
        assert!(error.contains(&format!("{} bytes", body.len())), "{error}");
        assert!(!error.contains(BODY_MARKER), "{error}");
        assert!(!error.contains(REQUEST_MARKER), "{error}");
        assert_no_marker_logged();
    }

    #[test]
    fn t38_6_9_3_a_success_answer_that_is_not_utf8_is_not_quoted() {
        let mut body = BODY_MARKER.as_bytes().to_vec();
        body.extend_from_slice(&[0xff, 0xfe]);
        let error = error_text(http_response("200 OK", "application/octet-stream", &body));
        assert!(error.contains(&format!("{} bytes", body.len())), "{error}");
        assert!(!error.contains(BODY_MARKER), "{error}");
        // The same holds for a failing status.
        let error = error_text(http_response(
            "500 Internal Server Error",
            "application/octet-stream",
            &body,
        ));
        assert!(
            error.contains("500") && error.contains(&format!("{} bytes", body.len())),
            "{error}"
        );
        assert!(!error.contains(BODY_MARKER), "{error}");
    }

    #[test]
    fn t38_6_9_3_a_result_of_the_wrong_shape_is_not_quoted() {
        install_log_capture();
        let body = format!(r#"{{"result":"{BODY_MARKER}","error":null,"id":"0"}}"#);
        let error = error_text(http_response("200 OK", "application/json", body.as_bytes()));
        assert!(error.contains("getaddressinfo"), "{error}");
        assert!(!error.contains(BODY_MARKER), "{error}");
        assert_no_marker_logged();
    }

    #[test]
    fn t38_6_9_3_a_batch_request_is_named_by_its_count_and_methods() {
        let body = format!(
            r#"{{"result":null,"error":{{"code":-32600,"message":"bad batch"}},"id":null,"x":"{BODY_MARKER}"}}"#
        );
        let reply = http_response("500 Internal Server Error", "application/json", body.as_bytes());
        let port = serve(move |_| reply.clone());
        let client = client_for(port);
        let requests = vec![
            rpc_req!(client, "getblockhash", REQUEST_MARKER),
            rpc_req!(client, "getblockhash", REQUEST_MARKER),
            rpc_req!(client, "getblock", REQUEST_MARKER),
        ];
        let error = common::block_on(client.batch_rpc::<_, Json>(requests).compat())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("batch of 3 requests (getblock, getblockhash)"),
            "{error}"
        );
        assert!(
            error.contains("500") && error.contains("bad batch") && error.contains("-32600"),
            "{error}"
        );
        assert!(
            !error.contains(BODY_MARKER) && !error.contains(REQUEST_MARKER),
            "{error}"
        );
    }

    /// The message of the daemon's error is subject to R38.6.9b item 1 like any text: the daemon's URL in it is
    /// reduced to its host-only form.
    #[test]
    fn t38_6_9_3_the_daemon_url_in_its_message_is_host_only() {
        let port = serve(|_| Vec::new());
        let url = format!("http://127.0.0.1:{port}/?key=URLMARKER");
        let body = format!(r#"{{"error":{{"code":-1,"message":"cannot reach {url}"}}}}"#);
        let text = failed_answer_text(
            &JsonRpcRequestEnum::Single(JsonRpcRequest {
                jsonrpc: "1.0".into(),
                id: "0".into(),
                method: "getinfo".into(),
                params: vec![],
            }),
            StatusCode::INTERNAL_SERVER_ERROR,
            body.as_bytes(),
            &url,
        );
        assert!(text.contains(&format!("http://127.0.0.1:{port}")), "{text}");
        assert!(!text.contains("URLMARKER"), "{text}");
    }
}

#[cfg(test)]
mod estimate_fee_error_tests {
    use super::*;

    fn node_answer(error: JsonRpcErrorType) -> UtxoRpcError {
        UtxoRpcError::from(JsonRpcError {
            client_info: "coin: TEST".to_owned(),
            request: JsonRpcRequestEnum::Single(JsonRpcRequest {
                jsonrpc: "1.0".to_owned(),
                id: "0".to_owned(),
                method: "estimatefee".to_owned(),
                params: vec![json!(1)],
            }),
            error,
        })
    }

    #[test]
    fn method_not_found_names_the_cause_and_the_fix() {
        let answer = node_answer(JsonRpcErrorType::Response(
            JsonRpcRemoteAddr("127.0.0.1:1".to_owned()),
            json!({"code": -32601, "message": "Method not found"}),
        ));
        let text = estimate_fee_error_text(&answer);
        assert!(text.contains("no fee estimation method"), "{text}");
        assert!(text.contains("set 'txfee' in the coins entry"), "{text}");
    }

    /// A daemon that answers an unknown method with HTTP 404 reaches the client as the text of
    /// `failed_answer_text`, carried as a transport error; the code alone identifies it.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn non_200_method_not_found_names_the_cause_and_the_fix() {
        let request = JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "1.0".to_owned(),
            id: "0".to_owned(),
            method: "estimatefee".to_owned(),
            params: vec![json!(1)],
        });
        let body = r#"{"result":null,"error":{"code":-32601,"message":"No such RPC call"},"id":"0"}"#;
        let failed = failed_answer_text(&request, StatusCode::NOT_FOUND, body.as_bytes(), "http://127.0.0.1:1");
        assert!(!failed.contains("Method not found"), "{failed}");
        let answer = node_answer(JsonRpcErrorType::Transport(failed));
        let text = estimate_fee_error_text(&answer);
        assert!(text.contains("no fee estimation method"), "{text}");
        assert!(text.contains("set 'txfee' in the coins entry"), "{text}");
    }

    #[test]
    fn other_failures_keep_their_own_text() {
        let answer = node_answer(JsonRpcErrorType::Transport("connection refused".to_owned()));
        let text = estimate_fee_error_text(&answer);
        assert!(text.contains("connection refused"), "{text}");
        assert!(!text.contains("txfee"), "{text}");
    }
}
