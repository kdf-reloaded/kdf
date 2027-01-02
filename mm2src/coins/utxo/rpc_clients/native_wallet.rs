//! The wallet of the daemon that a coin read through its own daemon uses (plan `native-daemon-descriptor-wallets`):
//! the choice of the wallet at activation, the requests that go to it, the descriptor an import is made of with its
//! BIP 380 checksum, and the texts of the activation.

use super::*;

/// The wallet the requests of a native client go to. The default is the daemon's own default wallet, read at the
/// daemon's root address as a legacy wallet: the form every daemon had before the choice of a wallet, and the form the
/// shielded coins' daemons keep.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeWallet {
    /// The name of the wallet when the requests go to its address on the daemon (`/wallet/<name>`); `None` for the
    /// daemon's default wallet.
    pub name: Option<String>,
    /// Whether the wallet is a descriptor wallet (`getwalletinfo` says `descriptors` true).
    pub descriptors: bool,
}

/// The address a request is sent to for `wallet` of the daemon whose own address is `uri`.
pub(crate) fn wallet_request_uri(uri: &str, wallet: &NativeWallet) -> String {
    match &wallet.name {
        Some(name) => format!("{}/wallet/{}", uri.trim_end_matches('/'), name),
        None => uri.to_owned(),
    }
}

/// The wallet choice and the check of the node's own address that a coin activated with `require_local_daemon`
/// false still owes. The choice is made on a private client of the same daemon, and the chosen wallet is taken into
/// use by the coin's client only when the whole choice and check succeeded; a failure leaves everything as it was.
pub struct DeferredActivation {
    ticker: String,
    wallet_name: String,
    own_address: String,
    uri: String,
    auth: String,
    event_handlers: Vec<RpcTransportEventHandlerShared>,
    /// The wallet cell of the coin's client.
    wallet: Arc<std::sync::Mutex<NativeWallet>>,
    done: std::sync::atomic::AtomicBool,
    /// Held while a try runs, so that two requests at once make one try after the other and never together.
    lock: futures::lock::Mutex<()>,
}

impl fmt::Debug for DeferredActivation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeferredActivation")
            .field("ticker", &self.ticker)
            .finish_non_exhaustive()
    }
}

impl DeferredActivation {
    /// Whether a try succeeded already; the choice is not made again in this run then.
    pub fn is_done(&self) -> bool { self.done.load(std::sync::atomic::Ordering::SeqCst) }

    /// Makes the try unless one succeeded, and fails with its text when it fails. A failure is not kept.
    pub async fn ensure(&self) -> Result<(), String> {
        if self.is_done() {
            return Ok(());
        }
        let _guard = self.lock.lock().await;
        // A request that waited for the lock finds the try of the one before it done.
        if self.is_done() {
            return Ok(());
        }
        let probe = NativeClientImpl {
            coin_ticker: self.ticker.clone(),
            uri: self.uri.clone(),
            auth: self.auth.clone(),
            event_handlers: self.event_handlers.clone(),
            request_id: 0u64.into(),
            list_unspent_concurrent_map: ConcurrentRequestMap::new(),
            watcher_tx_index: Default::default(),
            wallet: Default::default(),
            deferred: Default::default(),
            fee_method: Default::default(),
        };
        probe
            .activate_wallet(&self.ticker, &self.wallet_name, &self.own_address)
            .await?;
        *self.wallet.lock().unwrap_or_else(|e| e.into_inner()) = probe.wallet();
        self.done.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

/// The part of the `getwalletinfo` answer that is read: the kind of the wallet. An answer without `descriptors` is a
/// legacy wallet.
#[derive(Clone, Debug, Deserialize)]
struct WalletInfo {
    #[serde(default)]
    descriptors: Option<bool>,
}

/// One answer of `importdescriptors`.
#[derive(Clone, Debug, Deserialize)]
struct ImportDescriptorResult {
    success: bool,
    #[serde(default)]
    error: Option<Json>,
}

/// The name of the wallet of a node: `kdf-` and the first 8 hex digits of the node's `rmd160`.
pub fn wallet_name_from_rmd160(rmd160: &[u8]) -> String {
    let hex = hex::encode(rmd160);
    format!("kdf-{}", &hex[..8.min(hex.len())])
}

const INPUT_CHARSET: &str =
    "0123456789()[],'/*abcdefgh@:$%{}IJKLMNOPQRSTUVWXYZ&+-.;<=>?!^_|~ijklmnopqrstuvwxyzABCDEFGH`#\"\\ ";
const CHECKSUM_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const CHECKSUM_GENERATOR: [u64; 5] = [0xf5dee51989, 0xa9fdca3312, 0x1bab10e32d, 0x3706b1677a, 0x644d626ffd];

fn descriptor_polymod(symbols: &[u64]) -> u64 {
    let mut chk: u64 = 1;
    for value in symbols {
        let top = chk >> 35;
        chk = ((chk & 0x7ffffffff) << 5) ^ value;
        for (i, generator) in CHECKSUM_GENERATOR.iter().enumerate() {
            if (top >> i) & 1 == 1 {
                chk ^= generator;
            }
        }
    }
    chk
}

/// The symbols of a descriptor text; `None` for a character outside the input charset (BIP 380).
fn descriptor_expand(text: &str) -> Option<Vec<u64>> {
    let mut groups: Vec<u64> = Vec::new();
    let mut symbols = Vec::new();
    for c in text.chars() {
        let value = INPUT_CHARSET.chars().position(|known| known == c)? as u64;
        symbols.push(value & 31);
        groups.push(value >> 5);
        if groups.len() == 3 {
            symbols.push(groups[0] * 9 + groups[1] * 3 + groups[2]);
            groups.clear();
        }
    }
    match groups.len() {
        1 => symbols.push(groups[0]),
        2 => symbols.push(groups[0] * 3 + groups[1]),
        _ => {},
    }
    Some(symbols)
}

/// `descriptor` followed by `#` and its BIP 380 checksum; `None` for a character outside the input charset.
pub fn descriptor_with_checksum(descriptor: &str) -> Option<String> {
    let mut symbols = descriptor_expand(descriptor)?;
    symbols.extend([0u64; 8]);
    let checksum = descriptor_polymod(&symbols) ^ 1;
    let mut result = format!("{descriptor}#");
    for i in 0..8 {
        result.push(CHECKSUM_CHARSET[((checksum >> (5 * (7 - i))) & 31) as usize] as char);
    }
    Some(result)
}

/// Whether `text` is a descriptor with a correct checksum (`descsum_check` of BIP 380).
pub fn descriptor_checksum_is_valid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 9 || bytes[bytes.len() - 9] != b'#' || !text.is_char_boundary(text.len() - 9) {
        return false;
    }
    let (payload, checksum) = text.split_at(text.len() - 9);
    let mut symbols = match descriptor_expand(payload) {
        Some(symbols) => symbols,
        None => return false,
    };
    for c in checksum[1..].bytes() {
        match CHECKSUM_CHARSET.iter().position(|known| *known == c) {
            Some(value) => symbols.push(value as u64),
            None => return false,
        }
    }
    descriptor_polymod(&symbols) == 1
}

/// The descriptor `addr(<address>)#<checksum>` of an address (BIP 385).
pub fn address_descriptor(address: &str) -> Option<String> { descriptor_with_checksum(&format!("addr({address})")) }

/// The text of the activation error of decision 3: the node's own address is not in the wallet. It names the coin, the
/// address, the wallet and the daemon's import command for that wallet; it quotes no text of the daemon and names no
/// URL, host or server (CRD ch.38 R38.6.9b, ch.51 R80/R81). `None` when the address cannot be written as a descriptor
/// and the wallet is a descriptor wallet.
pub fn own_address_missing_text(ticker: &str, wallet: &NativeWallet, address: &str) -> Option<String> {
    if wallet.descriptors {
        let name = wallet.name.as_deref().unwrap_or("the default wallet");
        let descriptor = address_descriptor(address)?;
        Some(format!(
            "{ticker}: the address {address} of this node is not in the wallet \"{name}\" of the coin's daemon, and \
             the node imports nothing for its own address. Import it into that wallet with the daemon's command \
             importdescriptors and the request [{{\"desc\": \"{descriptor}\", \"timestamp\": <time>}}], where <time> \
             is the Unix time from which the address was used (0 scans the whole chain), then activate the coin again."
        ))
    } else {
        let which = match wallet.name.as_deref() {
            Some(name) => format!("wallet \"{name}\""),
            None => "default wallet".to_owned(),
        };
        Some(format!(
            "{ticker}: the address {address} of this node is not in the {which} of the coin's daemon, and the node \
             imports nothing for its own address. Import it with the daemon's command importaddress \"{address}\" \
             \"{address}\" true, which scans the whole chain (false scans nothing, and rescanblockchain scans from a \
             block height), then activate the coin again."
        ))
    }
}

/// The Info line that names the wallet a coin is read through.
pub fn wallet_info_line(ticker: &str, wallet: &NativeWallet) -> String {
    let kind = if wallet.descriptors { "descriptor" } else { "legacy" };
    match wallet.name.as_deref() {
        Some(name) => format!("{ticker}: native mode reads the daemon's wallet \"{name}\" ({kind} wallet)"),
        None => format!("{ticker}: native mode reads the daemon's default wallet ({kind} wallet)"),
    }
}

/// The text of the activation error for a `getwalletinfo` answer that cannot be read. It quotes nothing of the answer.
pub fn unreadable_wallet_info_text(ticker: &str) -> String {
    format!(
        "{ticker}: the daemon's answer to getwalletinfo cannot be read, so the kind of its wallet is unknown and the \
         coin is not activated"
    )
}

/// The text of an activation error for a failed request of the wallet choice: the coin, what was asked, and the
/// request's own error text (the name of the method, the daemon's error code and message).
///
/// A request that got no answer from the daemon is named by one fixed text: it names the coin and says the daemon
/// could not be reached, and nothing else (no address of the daemon, no text of the transport).
fn wallet_request_failed_text(ticker: &str, what: &str, error: &JsonRpcError) -> String {
    // A daemon that answered with an HTTP error status reaches the client as a transport error too: it was reached.
    if matches!(&error.error, JsonRpcErrorType::Transport(text) if !text.contains("HTTP status code")) {
        return daemon_not_reached_text(ticker);
    }
    format!("{ticker}: {what} failed: {error}")
}

/// The text of the error of a wallet choice that could not ask the daemon.
pub fn daemon_not_reached_text(ticker: &str) -> String {
    format!("{ticker}: the daemon of the coin could not be reached, so the wallet of the node cannot be chosen")
}

/// What the first step of decision 4 found.
enum NamedWallet {
    Usable,
    /// The daemon has no such wallet, or no named wallets at all.
    NotApplicable,
}

impl NativeClientImpl {
    /// The wallet the requests go to.
    pub fn wallet(&self) -> NativeWallet { self.wallet.lock().unwrap_or_else(|e| e.into_inner()).clone() }

    fn set_wallet(&self, wallet: NativeWallet) { *self.wallet.lock().unwrap_or_else(|e| e.into_inner()) = wallet; }

    /// The address a request is sent to: the client's address, and the wallet's address on the daemon when a named
    /// wallet is in use. The client's own address (`uri`), used in texts and in the match of the nodes of swap
    /// evidence, is not changed.
    pub(crate) fn request_uri(&self) -> String { wallet_request_uri(&self.uri, &self.wallet()) }

    /// Leaves the choice of the wallet and the check of the node's own address to the first request that reaches
    /// the daemon (`require_local_daemon` false). Until a try succeeds, each request makes the try again and fails
    /// with its text when it fails; nothing is sent to the daemon now.
    pub fn defer_activation(&self, ticker: &str, wallet_name: &str, own_address: &str) {
        let deferred = DeferredActivation {
            ticker: ticker.to_owned(),
            wallet_name: wallet_name.to_owned(),
            own_address: own_address.to_owned(),
            uri: self.uri.clone(),
            auth: self.auth.clone(),
            event_handlers: self.event_handlers.clone(),
            wallet: self.wallet.clone(),
            done: std::sync::atomic::AtomicBool::new(false),
            lock: futures::lock::Mutex::new(()),
        };
        *self.deferred.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(deferred));
    }

    /// The text of a failed request of the check of the node's own address: what was asked and why it failed, with
    /// no address of the daemon and no quote of its answer (only the daemon's own error code and message).
    pub(crate) fn check_failed_text(&self, method: &str, error: &JsonRpcError) -> String {
        match &error.error {
            JsonRpcErrorType::Transport(text) if !text.contains("HTTP status code") => {
                "the daemon could not be reached".to_owned()
            },
            // Already written without the daemon's address.
            JsonRpcErrorType::Transport(text) => format!("the request {method} failed: {text}"),
            JsonRpcErrorType::Parse(..) => format!("the daemon's answer to {method} cannot be read"),
            JsonRpcErrorType::Response(_, answer) => {
                let code = answer["code"]
                    .as_i64()
                    .map(|code| format!(" with daemon error code {code}"));
                let message = answer["message"]
                    .as_str()
                    .map(|message| format!(", daemon error message: {}", scrub_node_url(message, &self.uri)));
                format!(
                    "the request {method} failed{}{}",
                    code.unwrap_or_default(),
                    message.unwrap_or_default()
                )
            },
            JsonRpcErrorType::InvalidRequest(text) => format!("the request {method} was refused: {text}"),
        }
    }

    /// Whether the wallet choice of this coin is deferred (`require_local_daemon` false) and not made yet. No request
    /// is sent to answer it. It is the state at the time of the call: it turns false once a request made the choice.
    /// (The activation asks it at a time no request has run, so it says "deferred at build" there; a coin whose
    /// choice is done reads its balance like any other.)
    pub fn wallet_choice_pending(&self) -> bool { self.pending_deferred().is_some() }

    /// The deferred wallet choice that is still owed, if any.
    fn pending_deferred(&self) -> Option<Arc<DeferredActivation>> {
        self.deferred
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .filter(|deferred| !deferred.is_done())
    }

    /// Finishes the deferred wallet choice (`require_local_daemon` false) when it is still owed, so that what is
    /// read of the wallet after it is the kind of the chosen wallet. Nothing on the eager path.
    pub(crate) async fn ensure_wallet_choice(&self) -> Result<(), String> {
        match self.pending_deferred() {
            Some(deferred) => deferred.ensure().await,
            None => Ok(()),
        }
    }

    /// A request whose form depends on the kind of the wallet (`importdescriptors` or `importaddress`, with or
    /// without `include_watchonly`). The kind is read after the deferred wallet choice is finished: while the choice
    /// is owed both forms are prepared (nothing is sent by a prepared form) and the one that fits the chosen
    /// wallet is the one that is sent. On the eager path the kind is known and only its form is built.
    pub(crate) fn by_wallet_kind<T: Send + 'static>(
        &self,
        method: &str,
        legacy: impl FnOnce() -> RpcRes<T>,
        descriptor: impl FnOnce() -> RpcRes<T>,
    ) -> RpcRes<T> {
        let Some(deferred) = self.pending_deferred() else {
            return if self.wallet().descriptors {
                descriptor()
            } else {
                legacy()
            };
        };
        let (legacy, descriptor) = (legacy(), descriptor());
        let wallet = self.wallet.clone();
        let (client_info, request) = (JsonRpcClient::client_info(self), rpc_req!(self, method));
        Box::new(
            async move {
                if let Err(text) = deferred.ensure().await {
                    return Err(JsonRpcError {
                        client_info,
                        request: JsonRpcRequestEnum::Single(request),
                        error: JsonRpcErrorType::Transport(text),
                    });
                }
                let descriptors = wallet.lock().unwrap_or_else(|e| e.into_inner()).descriptors;
                if descriptors {
                    descriptor.compat().await
                } else {
                    legacy.compat().await
                }
            }
            .boxed()
            .compat(),
        )
    }

    /// https://developer.bitcoin.org/reference/rpc/listwallets.html
    pub fn list_wallets(&self) -> RpcRes<Vec<String>> { rpc_func!(self, "listwallets") }

    /// https://developer.bitcoin.org/reference/rpc/loadwallet.html
    pub fn load_wallet(&self, name: &str) -> RpcRes<Json> { rpc_func!(self, "loadwallet", name) }

    /// https://developer.bitcoin.org/reference/rpc/createwallet.html
    /// A watch-only descriptor wallet with no keys (`disable_private_keys` and `blank`), loaded at the daemon's start.
    pub fn create_wallet(&self, name: &str) -> RpcRes<Json> {
        let (disable_private_keys, blank, passphrase, avoid_reuse, descriptors, load_on_startup) =
            (true, true, "", false, true, true);
        rpc_func!(
            self,
            "createwallet",
            name,
            disable_private_keys,
            blank,
            passphrase,
            avoid_reuse,
            descriptors,
            load_on_startup
        )
    }

    /// https://developer.bitcoin.org/reference/rpc/getwalletinfo.html
    fn get_wallet_info(&self) -> RpcRes<WalletInfo> { rpc_func!(self, "getwalletinfo") }

    /// The import of an address into a descriptor wallet: `importdescriptors` with the descriptor of the address, the
    /// time stamp `now` (`0` when `rescan`) and `label`. An answer with `success` false is an error.
    pub(crate) fn import_address_descriptor(&self, address: &str, label: &str, rescan: bool) -> RpcRes<()> {
        let timestamp = if rescan { json!(0) } else { json!("now") };
        let Some(descriptor) = address_descriptor(address) else {
            let request = rpc_req!(self, "importdescriptors");
            return Box::new(futures01::future::err(JsonRpcError {
                client_info: JsonRpcClient::client_info(self),
                request: JsonRpcRequestEnum::Single(request),
                error: JsonRpcErrorType::InvalidRequest("the address cannot be written as a descriptor".to_owned()),
            }));
        };
        let requests = json!([{ "desc": descriptor, "timestamp": timestamp, "label": label }]);
        let request = rpc_req!(self, "importdescriptors", requests);
        let client_info = JsonRpcClient::client_info(self);
        let remote = JsonRpcRemoteAddr(host_only(&self.uri));
        let sent = request.clone();
        let fut = self
            .send_request::<Vec<ImportDescriptorResult>>(request)
            .and_then(move |results| {
                let failed = match results.iter().find(|result| !result.success) {
                    Some(result) => Some(result.error.clone()),
                    None if results.is_empty() => Some(None),
                    None => None,
                };
                match failed {
                    None => Ok(()),
                    Some(error) => Err(JsonRpcError {
                        client_info,
                        request: JsonRpcRequestEnum::Single(sent),
                        error: JsonRpcErrorType::Response(
                            remote,
                            error.unwrap_or_else(|| json!({"message": "the import was not successful"})),
                        ),
                    }),
                }
            });
        Box::new(fut)
    }

    /// The first step of decision 4: the wallet of the node, loaded, loaded now, or not available.
    async fn use_named_wallet(&self, ticker: &str, name: &str) -> Result<NamedWallet, String> {
        let failed = |what: &str, e: &JsonRpcError| wallet_request_failed_text(ticker, what, e);
        match self.list_wallets().compat().await {
            Ok(listed) if listed.iter().any(|listed| listed == name) => return Ok(NamedWallet::Usable),
            Ok(_) => {},
            Err(e) if is_daemon_error_code(&e, -32601) => return Ok(NamedWallet::NotApplicable),
            Err(e) => return Err(failed("the list of the daemon's wallets", &e)),
        }
        match self.load_wallet(name).compat().await {
            Ok(_) => Ok(NamedWallet::Usable),
            // The wallet is loaded already.
            Err(e) if is_daemon_error_code(&e, -35) => Ok(NamedWallet::Usable),
            // The daemon has no such wallet.
            Err(e) if is_daemon_error_code(&e, -18) => Ok(NamedWallet::NotApplicable),
            Err(e) if is_daemon_error_code(&e, -32601) => Ok(NamedWallet::NotApplicable),
            Err(e) => Err(failed("the load of the node's wallet", &e)),
        }
    }

    /// Reads the kind of the wallet the requests go to now.
    async fn read_wallet_kind(&self, ticker: &str) -> Result<bool, String> {
        match self.get_wallet_info().compat().await {
            Ok(info) => Ok(info.descriptors == Some(true)),
            Err(e) if matches!(e.error, JsonRpcErrorType::Parse(..)) => Err(unreadable_wallet_info_text(ticker)),
            Err(e) => Err(wallet_request_failed_text(ticker, "the read of the wallet's kind", &e)),
        }
    }

    /// A client of the daemon that the configuration file `conf_path` describes (the keys `rpcuser`, `rpcpassword`
    /// and `rpcport`, read from the file's top and from its `[regtest]` section when `regtest` is set), the wallet
    /// still the default one. It is meant for tools and tests that talk to a daemon before a coin is built, for
    /// instance to import the node's own address.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn from_conf_file(ticker: &str, conf_path: &std::path::Path, regtest: bool) -> Result<NativeClient, String> {
        use base64::{encode_config as base64_encode, URL_SAFE};

        let conf = ini::Ini::load_from_file(conf_path)
            .map_err(|e| format!("Error reading the daemon configuration '{}': {e}", conf_path.display()))?;
        let read = |key: &str| -> Option<String> {
            let section = if regtest { conf.section(Some("regtest")) } else { None };
            section
                .and_then(|props| props.get(key))
                .or_else(|| conf.general_section().get(key))
                .map(|v| v.to_owned())
        };
        let user = read("rpcuser").ok_or_else(|| format!("{}: no rpcuser key", conf_path.display()))?;
        let password = read("rpcpassword").ok_or_else(|| format!("{}: no rpcpassword key", conf_path.display()))?;
        let port: u16 = read("rpcport")
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| format!("{}: no usable rpcport key", conf_path.display()))?;
        Ok(NativeClient(Arc::new(NativeClientImpl {
            coin_ticker: ticker.to_owned(),
            uri: format!("http://127.0.0.1:{port}"),
            auth: format!("Basic {}", base64_encode(&format!("{user}:{password}"), URL_SAFE)),
            event_handlers: vec![],
            request_id: 0u64.into(),
            list_unspent_concurrent_map: ConcurrentRequestMap::new(),
            watcher_tx_index: Default::default(),
            wallet: Default::default(),
            deferred: Default::default(),
            fee_method: Default::default(),
        })))
    }

    /// Chooses the wallet of the coin by the order of decision 4 and checks that the node's own address is in it
    /// (decision 3). The requests go to the chosen wallet from then on.
    pub async fn activate_wallet(&self, ticker: &str, wallet_name: &str, own_address: &str) -> Result<(), String> {
        // The choice itself is asked at the daemon's root address.
        self.set_wallet(NativeWallet::default());
        let named = match self.use_named_wallet(ticker, wallet_name).await? {
            NamedWallet::Usable => true,
            NamedWallet::NotApplicable => false,
        };
        let create = !named;
        if create {
            // Step 2: the daemon's default wallet, when it is a legacy wallet.
            match self.get_wallet_info().compat().await {
                Ok(info) if info.descriptors != Some(true) => {
                    return self
                        .finish_activation(ticker, NativeWallet::default(), own_address)
                        .await;
                },
                Ok(_) => {},
                // No wallet is loaded, or no wallet is named while two or more are loaded.
                Err(e) if is_daemon_error_code(&e, -18) || is_daemon_error_code(&e, -19) => {},
                Err(e) if matches!(e.error, JsonRpcErrorType::Parse(..)) => {
                    return Err(unreadable_wallet_info_text(ticker));
                },
                Err(e) => return Err(wallet_request_failed_text(ticker, "the read of the default wallet", &e)),
            }
        }
        if create {
            // Step 3: the wallet of the node, created.
            if let Err(e) = self.create_wallet(wallet_name).compat().await {
                return Err(wallet_request_failed_text(
                    ticker,
                    "the creation of the node's wallet",
                    &e,
                ));
            }
        }
        self.set_wallet(NativeWallet {
            name: Some(wallet_name.to_owned()),
            descriptors: false,
        });
        let descriptors = self.read_wallet_kind(ticker).await?;
        let wallet = NativeWallet {
            name: Some(wallet_name.to_owned()),
            descriptors,
        };
        self.finish_activation(ticker, wallet, own_address).await
    }

    /// Takes `wallet` into use, logs its name once and checks the node's own address in it.
    async fn finish_activation(&self, ticker: &str, wallet: NativeWallet, own_address: &str) -> Result<(), String> {
        self.set_wallet(wallet.clone());
        common::log::info!("{}", wallet_info_line(ticker, &wallet));
        let imported = self.is_address_in_chosen_wallet(own_address).await.map_err(|e| {
            format!("{ticker}: the check whether the address {own_address} is in the wallet failed: {e}")
        })?;
        if imported {
            return Ok(());
        }
        Err(
            own_address_missing_text(ticker, &wallet, own_address).unwrap_or_else(|| {
                format!("{ticker}: the address {own_address} of this node cannot be written as a descriptor")
            }),
        )
    }
}
