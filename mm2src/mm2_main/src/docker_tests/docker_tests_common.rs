// re-export the most common imports
pub use crate::mm2::mm2_tests::structs::*;
pub use common::mm_number::MmNumber;
pub use common::{block_on, now_ms};
pub use mm2_test_helpers::for_tests::{check_my_swap_status, check_recent_swaps, check_stats_swap_status,
                                      enable_native, enable_native_bch, mm_dump, MarketMakerIt,
                                      MAKER_COMPLETED_SWAP_EVENTS, MAKER_ERROR_EVENTS, MAKER_SUCCESS_EVENTS,
                                      TAKER_COMPLETED_SWAP_EVENTS, TAKER_COMPLETED_SWAP_EVENTS_WITH_WATCHERS,
                                      TAKER_ERROR_EVENTS, TAKER_SUCCESS_EVENTS};
pub use secp256k1::{PublicKey, SecretKey};
pub use std::env;
pub use std::thread;

use coins::qrc20::rpc_clients::for_tests::Qrc20NativeWalletOps;
use coins::qrc20::{qrc20_coin_from_conf_and_params, Qrc20ActivationParams, Qrc20Coin};
use coins::utxo::qtum::{qtum_coin_with_priv_key, QtumBasedCoin, QtumCoin};
use coins::utxo::rpc_clients::{NativeClient, UtxoRpcClientEnum, UtxoRpcClientOps};
use coins::utxo::utxo_standard::{utxo_standard_coin_with_priv_key, UtxoStandardCoin};
use coins::utxo::{coin_daemon_data_dir, sat_from_big_decimal, zcash_params_path, UtxoActivationParams,
                  UtxoAddressFormat, UtxoCoinFields};
use coins::MarketCoinOps;
use common::jsonrpc_client::{JsonRpcClient, JsonRpcRequest, RpcRes};
use common::mm_number::BigDecimal;
use ethereum_types::H160 as H160Eth;
use futures01::Future;
use http::StatusCode;
use kdf_crypto::{dhash160, ChecksumType};
use keys::{Address, AddressHashEnum};
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use primitives::hash::{H160, H256};
use secp256k1::Secp256k1;
use serde_json::{self as json, Value as Json};
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;
use testcontainers::clients::Cli;
use testcontainers::images::generic::{GenericImage, WaitFor};
use testcontainers::{Container, Docker, Image};

lazy_static! {
    static ref COINS_LOCK: Mutex<()> = Mutex::new(());
    pub static ref SLP_TOKEN_ID: Mutex<H256> = Mutex::new(H256::default());
    // Private keys supplied with 1000 SLP tokens on tests initialization.
    // Due to the SLP protocol limitations only 19 outputs (18 + change) can be sent in one transaction, which is sufficient for now though.
    // Supply more privkeys when 18 will be not enough.
    pub static ref SLP_TOKEN_OWNERS: Mutex<Vec<[u8; 32]>> = Mutex::new(Vec::with_capacity(18));
}

lazy_static! {
    pub static ref QICK_TOKEN_ADDRESS: Mutex<Option<H160Eth>> = Mutex::new(None);
    pub static ref QORTY_TOKEN_ADDRESS: Mutex<Option<H160Eth>> = Mutex::new(None);
    pub static ref QRC20_SWAP_CONTRACT_ADDRESS: Mutex<Option<H160Eth>> = Mutex::new(None);
    pub static ref QTUM_CONF_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);
}

pub fn get_qtum_conf_path() -> PathBuf {
    QTUM_CONF_PATH
        .lock()
        .unwrap()
        .clone()
        .expect("Qtum config is not set yet")
}

pub fn set_qtum_conf_path(conf_path: PathBuf) { *QTUM_CONF_PATH.lock().unwrap() = Some(conf_path); }

pub fn get_qrc20_contract_address(ticker: &str) -> H160Eth {
    match ticker {
        "QICK" => (*QICK_TOKEN_ADDRESS.lock().unwrap()).expect("QICK_TOKEN_ADDRESS must be set already"),
        "QORTY" => (*QORTY_TOKEN_ADDRESS.lock().unwrap()).expect("QORTY_TOKEN_ADDRESS must be set already"),
        _ => panic!("Expected QICK or QORTY ticker"),
    }
}

pub fn get_qrc20_swap_contract_address() -> H160Eth {
    (*QRC20_SWAP_CONTRACT_ADDRESS.lock().unwrap()).expect("QRC20_SWAP_CONTRACT_ADDRESS must be set already")
}

pub fn set_qrc20_contract_addresses(qick: H160Eth, qorty: H160Eth, swap: H160Eth) {
    *QICK_TOKEN_ADDRESS.lock().unwrap() = Some(qick);
    *QORTY_TOKEN_ADDRESS.lock().unwrap() = Some(qorty);
    *QRC20_SWAP_CONTRACT_ADDRESS.lock().unwrap() = Some(swap);
}

pub const UTXO_ASSET_DOCKER_IMAGE: &str = "docker.io/artempikulin/testblockchain:multiarch";

pub const QTUM_ADDRESS_LABEL: &str = "MM2_ADDRESS_LABEL";

/// The least time, in seconds, that the harness waits for a transaction on the QTUM regtest node to confirm or
/// for its fee estimator to answer. The node mines its own blocks on a timer, so a 30 s wait is shorter than
/// the node's worst gap between blocks on a busy CI runner; the bound stays finite, a node that never answers
/// still fails the test.
const QTUM_WAIT_SECS_MIN: u64 = 90;

/// How long, in seconds, the harness waits for a freshly deployed contract to show its code on the node.
const CONTRACT_CODE_WAIT_SECS: u64 = 60;

/// RPC calls only the harness needs, on top of what the product client offers: mining blocks on demand, reading a
/// contract's account info and cutting the node off from its peer. They run against the regtest node only.
trait QtumRegtestOps {
    /// https://developer.bitcoin.org/reference/rpc/generatetoaddress.html
    fn generate_to_address(&self, blocks: u32, address: &str) -> RpcRes<Vec<Json>>;

    /// https://docs.qtum.site/en/Qtum-RPC-API/#getaccountinfo; `contract` is the hex address without `0x`.
    fn get_account_info(&self, contract: &str) -> RpcRes<Json>;

    /// https://developer.bitcoin.org/reference/rpc/setnetworkactive.html; returns the state after the call.
    fn set_network_active(&self, active: bool) -> RpcRes<bool>;
}

impl QtumRegtestOps for NativeClient {
    fn generate_to_address(&self, blocks: u32, address: &str) -> RpcRes<Vec<Json>> {
        rpc_func!(self, "generatetoaddress", blocks, address)
    }

    fn get_account_info(&self, contract: &str) -> RpcRes<Json> { rpc_func!(self, "getaccountinfo", contract) }

    fn set_network_active(&self, active: bool) -> RpcRes<bool> { rpc_func!(self, "setnetworkactive", active) }
}

/// Whether `ticker` is a coin of the QTUM regtest node (the platform coin or one of its two test tokens).
fn is_qtum_regtest_ticker(ticker: &str) -> bool { matches!(ticker, "QTUM" | "QICK" | "QORTY") }

/// The wait for a coin of the QTUM regtest node is at least [`QTUM_WAIT_SECS_MIN`]; other coins keep `timeout`.
fn wait_secs_for(ticker: &str, timeout: u64) -> u64 {
    if is_qtum_regtest_ticker(ticker) {
        timeout.max(QTUM_WAIT_SECS_MIN)
    } else {
        timeout
    }
}

/// Mines `blocks` blocks on the QTUM regtest node, paying the coinbase to `address`, so that a transaction does
/// not wait for the node's own timer. Best effort: if the node refuses, the call is logged and the caller
/// goes on waiting for the node's own blocks, as it did before.
fn mine_qtum_blocks(client: &NativeClient, address: &str, blocks: u32) {
    if let Err(e) = client.generate_to_address(blocks, address).wait() {
        log!({ "mine_qtum_blocks: generatetoaddress failed, waiting for the node's own blocks: {:?}", e });
    }
}

/// Mines one block on the QTUM regtest node if `coin` is one of its coins; any other coin is left alone.
pub(crate) fn mine_qtum_block_for<T>(coin: &T)
where
    T: MarketCoinOps + AsRef<UtxoCoinFields>,
{
    if !is_qtum_regtest_ticker(coin.ticker()) {
        return;
    }
    let client = match coin.as_ref().rpc_client {
        UtxoRpcClientEnum::Native(ref client) => client,
        _ => return,
    };
    match client.get_addresses_by_label(QTUM_ADDRESS_LABEL).wait() {
        Ok(addresses) => {
            if let Some((address, _purpose)) = addresses.into_iter().next() {
                mine_qtum_blocks(client, &address, 1);
            }
        },
        Err(e) => log!({ "mine_qtum_block_for: getaddressesbylabel failed: {:?}", e }),
    }
}

/// Cuts the QTUM regtest node off from the second node of its container, which mines a block every 2 s, and waits
/// until no block comes any more. From then on the node has new blocks only from [`mine_qtum_block_for`]. Returns the
/// height at which the chain stopped.
///
/// Only for a container that no other test uses: a node that is connected again takes the longer chain of the second
/// node and drops its own blocks.
pub fn stop_blocks_of_qtum_peer(client: &NativeClient) -> u64 {
    /// Three times the second node's block interval.
    const QUIET_SECS: u64 = 6;

    let active = client.set_network_active(false).wait().expect("!setnetworkactive");
    assert!(!active, "the QTUM regtest node is still connected to its peer");
    let deadline = now_ms() / 1000 + QTUM_WAIT_SECS_MIN;
    let mut height = client.get_block_count().wait().expect("!getblockcount");
    loop {
        thread::sleep(Duration::from_secs(QUIET_SECS));
        let now = client.get_block_count().wait().expect("!getblockcount");
        if now == height {
            return height;
        }
        height = now;
        assert!(now_ms() / 1000 < deadline, "the QTUM regtest node still gets blocks");
    }
}

/// Waits until `tx_hex` has `confirmations` confirmations on the QTUM regtest node, after mining that many blocks
/// for `coin` (best effort, see [`mine_qtum_block_for`]). The node's own timer can leave a gap between blocks
/// that is longer than a short wait on a busy runner, so the test does not rely on it; the wait is at least
/// [`QTUM_WAIT_SECS_MIN`] and stays finite, a node that never confirms still fails the test.
pub fn confirm_on_qtum_regtest<T>(coin: &T, tx_hex: &[u8], confirmations: u64)
where
    T: MarketCoinOps + AsRef<UtxoCoinFields>,
{
    for _ in 0..confirmations {
        mine_qtum_block_for(coin);
    }
    let wait_until = now_ms() / 1000 + QTUM_WAIT_SECS_MIN;
    coin.wait_for_confirmations(tx_hex, confirmations, false, wait_until, 1)
        .wait()
        .unwrap_or_else(|e| panic!("{} transaction was not confirmed {} times: {}", coin.ticker(), confirmations, e));
}

/// Waits until the QTUM regtest node returns the code of the contract at `contract`, mining a block per second
/// to `mining_address` meanwhile. A contract call sent before that fails with "contract address does not exist".
pub fn wait_for_contract_code(client: &NativeClient, mining_address: &str, contract: &H160Eth) {
    let contract_hex = hex::encode(contract.as_bytes());
    let deadline = now_ms() / 1000 + CONTRACT_CODE_WAIT_SECS;
    loop {
        mine_qtum_blocks(client, mining_address, 1);
        match client.get_account_info(&contract_hex).wait() {
            Ok(info) if info["code"].as_str().is_some_and(|code| !code.is_empty()) => return,
            Ok(info) => log!({ "contract {} has no code yet: {}", contract_hex, info }),
            Err(e) => log!({ "contract {} is not known yet: {:?}", contract_hex, e }),
        }
        assert!(
            now_ms() / 1000 < deadline,
            "Contract {} has no code after {} s",
            contract_hex,
            CONTRACT_CODE_WAIT_SECS
        );
        thread::sleep(Duration::from_secs(1));
    }
}

pub trait CoinDockerOps {
    fn rpc_client(&self) -> &UtxoRpcClientEnum;

    fn native_client(&self) -> &NativeClient {
        match self.rpc_client() {
            UtxoRpcClientEnum::Native(native) => native,
            _ => panic!("UtxoRpcClientEnum::Native is expected"),
        }
    }

    fn wait_ready(&self, expected_tx_version: i32) {
        let timeout = now_ms() + 120000;
        loop {
            match self.rpc_client().get_block_count().wait() {
                Ok(n) => {
                    if n > 1 {
                        if let UtxoRpcClientEnum::Native(client) = self.rpc_client() {
                            let hash = client.get_block_hash(n).wait().unwrap();
                            let block = client.get_block(hash).wait().unwrap();
                            let coinbase = client.get_verbose_transaction(&block.tx[0]).wait().unwrap();
                            println!("Coinbase tx {:?} in block {}", coinbase, n);
                            if coinbase.version == expected_tx_version {
                                break;
                            }
                        }
                    }
                },
                Err(e) => log!([e]),
            }
            assert!(now_ms() < timeout, "Test timed out");
            thread::sleep(Duration::from_secs(1));
        }
    }
}

pub struct UtxoDockerNode<'a> {
    #[allow(dead_code)]
    pub container: Container<'a, Cli, GenericImage>,
    #[allow(dead_code)]
    pub ticker: String,
    #[allow(dead_code)]
    pub port: u16,
}

pub fn utxo_asset_docker_node<'a>(docker: &'a Cli, ticker: &'static str, port: u16) -> UtxoDockerNode<'a> {
    let args = vec![
        "-v".into(),
        format!("{}:/root/.zcash-params", zcash_params_path().expect("default Zcash parameters directory").display()),
        "-p".into(),
        format!("{}:{}", port, port),
    ];
    let image = GenericImage::new(UTXO_ASSET_DOCKER_IMAGE)
        .with_args(args)
        .with_env_var("CLIENTS", "2")
        .with_env_var("CHAIN", ticker)
        .with_env_var("TEST_ADDY", "R9imXLs1hEcU9KbFDQq2hJEEJ1P5UoekaF")
        .with_env_var("TEST_WIF", "UqqW7f766rADem9heD8vSBvvrdfJb3zg5r8du9rJxPtccjWf7RG9")
        .with_env_var(
            "TEST_PUBKEY",
            "021607076d7a2cb148d542fb9644c04ffc22d2cca752f80755a0402a24c567b17a",
        )
        .with_env_var("DAEMON_URL", "http://test:test@127.0.0.1:7000")
        .with_env_var("COIN", "Komodo")
        .with_env_var("COIN_RPC_PORT", port.to_string())
        .with_wait_for(WaitFor::message_on_stdout("config is ready"));
    let container = docker.run(image);
    let mut conf_path = coin_daemon_data_dir(ticker, true).expect("default coin data directory");
    std::fs::create_dir_all(&conf_path).unwrap();
    conf_path.push(format!("{}.conf", ticker));
    Command::new("docker")
        .arg("cp")
        .arg(format!("{}:/data/node_0/{}.conf", container.id(), ticker))
        .arg(&conf_path)
        .status()
        .expect("Failed to execute docker command");
    let timeout = now_ms() + 3000;
    loop {
        if conf_path.exists() {
            break;
        };
        assert!(now_ms() < timeout, "Test timed out");
    }
    UtxoDockerNode {
        container,
        ticker: ticker.into(),
        port,
    }
}

pub fn rmd160_from_priv(privkey: [u8; 32]) -> H160 {
    let secret = SecretKey::from_slice(&privkey).unwrap();
    let public = PublicKey::from_secret_key(&Secp256k1::new(), &secret);
    dhash160(&public.serialize())
}

pub fn get_prefilled_slp_privkey() -> [u8; 32] { SLP_TOKEN_OWNERS.lock().unwrap().remove(0) }

pub fn get_slp_token_id() -> String { hex::encode(SLP_TOKEN_ID.lock().unwrap().as_slice()) }

/// The configuration file of the daemon of a UTXO asset chain, as `utxo_asset_docker_node` stores it.
pub fn utxo_asset_conf_path(ticker: &str) -> PathBuf {
    let mut conf_path = coin_daemon_data_dir(ticker, true).expect("default coin data directory");
    conf_path.push(format!("{}.conf", ticker));
    conf_path
}

/// Builds a native coin whose own address is in the daemon's wallet before the build that is kept.
///
/// Activation refuses a coin whose own address is not in the wallet the node chooses (the node imports nothing for
/// its own address), so the harness imports it through a raw RPC client of the daemon, as the operator of a real
/// node does. The first `build` finds the address missing and says which address it is; that address is imported
/// into the wallet the node would choose, by the command that fits the wallet: `importaddress` into a legacy default
/// wallet, `importdescriptors` into the node's named descriptor wallet (created first when the daemon has none).
/// The second `build` is the one that is used. The check of the build itself is not weakened.
pub fn build_with_own_address_imported<T, E: std::fmt::Display>(
    ctx: &MmArc,
    ticker: &str,
    conf_path: &std::path::Path,
    mut build: impl FnMut() -> Result<T, E>,
) -> T {
    use coins::utxo::rpc_clients::{wallet_name_from_rmd160, NativeClientImpl};

    let error = match build() {
        Ok(coin) => return coin,
        Err(e) => e.to_string(),
    };
    let address = error
        .split("the address ")
        .nth(1)
        .filter(|rest| rest.contains(" of this node"))
        .and_then(|rest| rest.split(" of this node").next())
        .unwrap_or_else(|| panic!("the build of the coin failed for a reason other than the address of the node not being imported"))
        .to_owned();
    let client = NativeClientImpl::from_conf_file(ticker, conf_path, true).expect("daemon configuration");
    let wallet_name = wallet_name_from_rmd160(ctx.rmd160().as_slice());
    // Chooses the wallet as the build does (and creates the node's wallet on a daemon without a legacy one).
    let _ = block_on(client.activate_wallet(ticker, &wallet_name, &address));
    client.import_address(&address, &address, false).wait().unwrap();
    build().unwrap_or_else(|_| panic!("the build of the coin failed after the address of the node was imported"))
}

/// Build `Qrc20Coin` from ticker and privkey without filling the balance.
pub fn qrc20_coin_from_privkey(ticker: &str, priv_key: &[u8]) -> (MmArc, Qrc20Coin) {
    let contract_address = get_qrc20_contract_address(ticker);
    let swap_contract_address = get_qrc20_swap_contract_address();
    let platform = "QTUM";
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let confpath = get_qtum_conf_path();
    let conf = json!({
        "coin":ticker,
        "decimals": 8,
        "required_confirmations":0,
        "pubtype":120,
        "p2shtype":110,
        "wiftype":128,
        "segwit":true,
        "mm2":1,
        "mature_confirmations":500,
        "network":"regtest",
        "confpath": confpath,
        "dust": 72800,
    });
    let req = json!({
        "method": "enable",
        "swap_contract_address": format!("{:#02x}", swap_contract_address),
    });
    let params = Qrc20ActivationParams::from_legacy_req(&req).unwrap();

    let coin = build_with_own_address_imported(&ctx, ticker, &confpath, || {
        block_on(qrc20_coin_from_conf_and_params(
            &ctx,
            ticker,
            platform,
            &conf,
            &params,
            priv_key,
            contract_address,
        ))
    });

    (ctx, coin)
}

fn qrc20_coin_conf_item(ticker: &str) -> Json {
    let contract_address = get_qrc20_contract_address(ticker);
    let contract_address = format!("{:#x}", contract_address);

    let confpath = get_qtum_conf_path();
    json!({
        "coin":ticker,
        "required_confirmations":1,
        "pubtype":120,
        "p2shtype":110,
        "wiftype":128,
        "segwit":true,
        "mature_confirmations":500,
        "confpath":confpath,
        "network":"regtest",
        "protocol":{"type":"QRC20","protocol_data":{"platform":"QTUM","contract_address":contract_address}}})
}

/// The QTUM entry of the coins a node under test is started with. Its dust is the one of the public coins file and of
/// the coin objects the harness builds, so the node and the harness agree on the least amounts of the coin.
pub fn qtum_coin_conf_item() -> Json {
    json!({
        "coin":"QTUM",
        "decimals":8,
        "pubtype":120,
        "p2shtype":110,
        "wiftype":128,
        "segwit":true,
        "bech32_hrp":"qcrt",
        "txfee":0,
        "txfee_volatility_percent":0.1,
        "dust":72800,
        "mm2":1,
        "mature_confirmations":500,
        "network":"regtest",
        "confpath":get_qtum_conf_path(),
        "protocol":{"type":"UTXO"},
    })
}

/// [`qtum_coin_conf_item`] with a segwit address as the wallet's own one.
pub fn segwit_qtum_coin_conf_item() -> Json {
    let mut conf = qtum_coin_conf_item();
    conf["address_format"] = json!({"format":"segwit"});
    conf
}

/// Build asset `UtxoStandardCoin` from ticker and privkey without filling the balance.
pub fn utxo_coin_from_privkey(ticker: &str, priv_key: &[u8]) -> (MmArc, UtxoStandardCoin) {
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let conf = json!({"asset":ticker,"txversion":4,"overwintered":1,"txfee":1000,"network":"regtest"});
    let req = json!({"method":"enable"});
    let params = UtxoActivationParams::from_legacy_req(&req).unwrap();
    let coin = build_with_own_address_imported(&ctx, ticker, &utxo_asset_conf_path(ticker), || {
        block_on(utxo_standard_coin_with_priv_key(&ctx, ticker, &conf, &params, priv_key))
    });
    (ctx, coin)
}

/// Get only one address assigned the specified label.
pub fn get_address_by_label<T>(coin: T, label: &str) -> String
where
    T: AsRef<UtxoCoinFields>,
{
    let native = match coin.as_ref().rpc_client {
        UtxoRpcClientEnum::Native(ref native) => native,
        _ => panic!("NativeClient expected"),
    };
    let mut addresses = native
        .get_addresses_by_label(label)
        .wait()
        .expect("!getaddressesbylabel")
        .into_iter();
    match addresses.next() {
        Some((addr, _purpose)) if addresses.next().is_none() => addr,
        Some(_) => panic!("Expected only one address by {:?}", label),
        None => panic!("Expected one address by {:?}", label),
    }
}

pub fn fill_qrc20_address(coin: &Qrc20Coin, amount: BigDecimal, timeout: u64) {
    // prevent concurrent fill since daemon RPC returns errors if send_to_address
    // is called concurrently (insufficient funds) and it also may return other errors
    // if previous transaction is not confirmed yet
    //
    // Recover from a poisoned lock: a previous fill panicking (e.g. a flaky daemon
    // RPC) must not cascade PoisonError into every subsequent test under
    // `--test-threads=1`; the lock only guards ordering, not invariants.
    let _lock = COINS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let timeout = now_ms() / 1000 + wait_secs_for(coin.ticker(), timeout);
    let client = match coin.as_ref().rpc_client {
        UtxoRpcClientEnum::Native(ref client) => client,
        _ => panic!("Expected NativeClient"),
    };

    let from_addr = get_address_by_label(coin, QTUM_ADDRESS_LABEL);
    let to_addr = coin.my_addr_as_contract_addr().unwrap();
    let satoshis = sat_from_big_decimal(&amount, coin.as_ref().decimals).expect("!sat_from_big_decimal");

    let hash = client
        .transfer_tokens(
            &coin.contract_address,
            &from_addr,
            to_addr,
            satoshis.into(),
            coin.as_ref().decimals,
        )
        .wait()
        .expect("!transfer_tokens")
        .txid;

    let tx_bytes = client.get_transaction_bytes(&hash).wait().unwrap();
    log!({ "{:02x}", tx_bytes });
    // Mine the block that confirms the transfer instead of waiting for the node's own timer.
    mine_qtum_blocks(client, &from_addr, 1);
    coin.wait_for_confirmations(&tx_bytes, 1, false, timeout, 1)
        .wait()
        .unwrap();
}

/// Generate random privkey, create a QRC20 coin and fill it's address with the specified balance.
pub fn generate_qrc20_coin_with_random_privkey(
    ticker: &str,
    qtum_balance: BigDecimal,
    qrc20_balance: BigDecimal,
) -> (MmArc, Qrc20Coin, [u8; 32]) {
    let priv_key = SecretKey::new(&mut rand::thread_rng());
    let (ctx, coin) = qrc20_coin_from_privkey(ticker, priv_key.as_ref());

    let timeout = 30; // timeout if test takes more than 30 seconds to run
    let my_address = coin.my_address().expect("!my_address");
    fill_address(&coin, &my_address, qtum_balance, timeout);
    fill_qrc20_address(&coin, qrc20_balance, timeout);
    (ctx, coin, *priv_key.as_ref())
}

pub fn generate_qtum_coin_with_random_privkey(
    ticker: &str,
    balance: BigDecimal,
    txfee: Option<u64>,
) -> (MmArc, QtumCoin, [u8; 32]) {
    let confpath = get_qtum_conf_path();
    let conf = json!({
        "coin":ticker,
        "decimals":8,
        "required_confirmations":0,
        "pubtype":120,
        "p2shtype": 110,
        "wiftype":128,
        "segwit":true,
        "txfee": txfee,
        "txfee_volatility_percent":0.1,
        "mm2":1,
        "mature_confirmations":500,
        "network":"regtest",
        "confpath": confpath,
        "dust": 72800,
    });
    let req = json!({"method": "enable"});
    let priv_key = SecretKey::new(&mut rand::thread_rng());
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let params = UtxoActivationParams::from_legacy_req(&req).unwrap();
    let coin = build_with_own_address_imported(&ctx, "QTUM", &confpath, || {
        block_on(qtum_coin_with_priv_key(&ctx, "QTUM", &conf, &params, priv_key.as_ref()))
    });

    let timeout = 30; // timeout if test takes more than 30 seconds to run
    let my_address = coin.my_address().expect("!my_address");
    fill_address(&coin, &my_address, balance, timeout);
    (ctx, coin, *priv_key.as_ref())
}

pub fn generate_segwit_qtum_coin_with_random_privkey(
    ticker: &str,
    balance: BigDecimal,
    txfee: Option<u64>,
) -> (MmArc, QtumCoin, [u8; 32]) {
    let confpath = get_qtum_conf_path();
    let conf = json!({
        "coin":ticker,
        "decimals":8,
        "required_confirmations":0,
        "pubtype":120,
        "p2shtype": 110,
        "wiftype":128,
        "segwit":true,
        "txfee": txfee,
        "txfee_volatility_percent":0.1,
        "mm2":1,
        "mature_confirmations":500,
        "network":"regtest",
        "confpath": confpath,
        "dust": 72800,
        "bech32_hrp":"qcrt",
        "address_format": {
            "format": "segwit",
        },
    });
    let req = json!({"method": "enable"});
    let priv_key = SecretKey::new(&mut rand::thread_rng());
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let params = UtxoActivationParams::from_legacy_req(&req).unwrap();
    let coin = build_with_own_address_imported(&ctx, "QTUM", &confpath, || {
        block_on(qtum_coin_with_priv_key(&ctx, "QTUM", &conf, &params, priv_key.as_ref()))
    });

    let timeout = 30; // timeout if test takes more than 30 seconds to run
    let my_address = coin.my_address().expect("!my_address");
    fill_address(&coin, &my_address, balance, timeout);
    (ctx, coin, *priv_key.as_ref())
}

/// CRD ch.38 R38.6.6b: the sizes in bytes of the sender's swap payment transaction and of the taker fee
/// transaction, each with a change output, for a wallet that holds a single unspent.
///
/// The in-process test coins use a plain fixed fee of 1,000 per kB, which charges exactly one base unit per
/// byte, so the fee the coin reports is the size. The sizes are then priced at the rate of the coin
/// configuration a test hands to the node with [`fee_for_rate`].
pub fn single_unspent_swap_tx_sizes(coin: &UtxoStandardCoin) -> (u64, u64) {
    use coins::utxo::{ActualTxFee, UtxoTxGenerationOps};
    use coins::{FeeApproxStage, MmCoin, TradePreimageValue};

    assert_eq!(block_on(coin.get_tx_fee()).unwrap(), ActualTxFee::FixedPerKb(1000));
    let to_sat = |amount: MmNumber| -> u64 {
        (amount.to_decimal() * BigDecimal::from(100_000_000))
            .with_scale(0)
            .to_string()
            .parse()
            .unwrap()
    };
    let trade_fee = block_on(coin.get_sender_trade_fee(
        TradePreimageValue::Exact("0.001".parse().unwrap()),
        FeeApproxStage::WithoutApprox,
    ))
    .unwrap();
    let taker_fee =
        block_on(coin.get_fee_to_send_taker_fee("0.001".parse().unwrap(), FeeApproxStage::WithoutApprox)).unwrap();
    (to_sat(trade_fee.amount), to_sat(taker_fee.amount))
}

/// CRD ch.38 R38.6.6b: the plain fixed fee of a transaction of `size` bytes at `rate` base units per kB,
/// in whole coins (eight decimals).
pub fn fee_for_rate(size: u64, rate: u64) -> BigDecimal {
    let fee = coins::utxo::ActualTxFee::FixedPerKb(rate)
        .fee_for_size(size)
        .expect("a plain fixed rate has a fee for a size");
    BigDecimal::from(fee as i64) / BigDecimal::from(100_000_000)
}

/// The trade fees a taker pays out of its balance before the volume: the swap payment transaction and the
/// transaction that sends the taker fee, priced at `rate` base units per kB (CRD ch.38 R38.6.6b).
pub fn taker_send_fees(coin: &UtxoStandardCoin, rate: u64) -> BigDecimal {
    let (payment_tx_size, taker_fee_tx_size) = single_unspent_swap_tx_sizes(coin);
    fee_for_rate(payment_tx_size, rate) + fee_for_rate(taker_fee_tx_size, rate)
}

/// The maximum taker volume solving `volume + volume * dex_fee_rate + fees = balance`.
pub fn expected_max_taker_vol(balance: BigDecimal, fees: BigDecimal, dex_fee_rate: MmNumber) -> MmNumber {
    MmNumber::from(balance - fees) / (MmNumber::from(1) + dex_fee_rate)
}

pub fn fill_address<T>(coin: &T, address: &str, amount: BigDecimal, timeout: u64)
where
    T: MarketCoinOps + AsRef<UtxoCoinFields>,
{
    // prevent concurrent fill since daemon RPC returns errors if send_to_address
    // is called concurrently (insufficient funds) and it also may return other errors
    // if previous transaction is not confirmed yet
    //
    // Recover from a poisoned lock: a previous fill panicking (e.g. a flaky daemon
    // RPC) must not cascade PoisonError into every subsequent test under
    // `--test-threads=1`; the lock only guards ordering, not invariants.
    let _lock = COINS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let timeout = now_ms() / 1000 + wait_secs_for(coin.ticker(), timeout);

    if let UtxoRpcClientEnum::Native(client) = &coin.as_ref().rpc_client {
        client.import_address(address, address, false).wait().unwrap();
        let hash = client.send_to_address(address, &amount).wait().unwrap();
        let tx_bytes = client.get_transaction_bytes(&hash).wait().unwrap();
        // On the QTUM regtest node, mine the confirming block instead of waiting for the node's own timer.
        mine_qtum_block_for(coin);
        coin.wait_for_confirmations(&tx_bytes, 1, false, timeout, 1)
            .wait()
            .unwrap();
        log!({ "{:02x}", tx_bytes });
        loop {
            let unspents = client
                .list_unspent_impl(0, i32::MAX, vec![address.to_string()])
                .wait()
                .unwrap();
            if !unspents.is_empty() {
                break;
            }
            assert!(now_ms() / 1000 < timeout, "Test timed out");
            thread::sleep(Duration::from_secs(1));
        }
    };
}

/// Wait for the `estimatesmartfee` returns no errors.
pub fn wait_for_estimate_smart_fee(timeout: u64) -> Result<(), String> {
    enum EstimateSmartFeeState {
        Idle,
        Ok,
        NotAvailable,
    }
    lazy_static! {
        static ref LOCK: Mutex<EstimateSmartFeeState> = Mutex::new(EstimateSmartFeeState::Idle);
    }

    let state = &mut *LOCK.lock().unwrap();
    match state {
        EstimateSmartFeeState::Ok => return Ok(()),
        EstimateSmartFeeState::NotAvailable => return ERR!("estimatesmartfee not available"),
        EstimateSmartFeeState::Idle => log!("Start wait_for_estimate_smart_fee"),
    }

    let priv_key = SecretKey::new(&mut rand::thread_rng());
    let (_ctx, coin) = qrc20_coin_from_privkey("QICK", priv_key.as_ref());
    let timeout = now_ms() / 1000 + wait_secs_for(coin.ticker(), timeout);
    let client = match coin.as_ref().rpc_client {
        UtxoRpcClientEnum::Native(ref client) => client,
        _ => panic!("Expected NativeClient"),
    };
    // The estimator answers once enough blocks have passed, so mine them on demand while waiting.
    // Mining is best effort: if the address cannot be had, log once and rely on the node's own blocks.
    // `get_address_by_label` panics, and a panic here would poison `LOCK` for later callers.
    let mining_address = match client.get_addresses_by_label(QTUM_ADDRESS_LABEL).wait() {
        Ok(addresses) if addresses.len() == 1 => addresses.into_iter().next().map(|(addr, _purpose)| addr),
        Ok(addresses) => {
            log!({ "wait_for_estimate_smart_fee: expected one address by {:?}, got {}; not mining", QTUM_ADDRESS_LABEL, addresses.len() });
            None
        },
        Err(e) => {
            log!({ "wait_for_estimate_smart_fee: getaddressesbylabel failed, not mining: {:?}", e });
            None
        },
    };
    while now_ms() / 1000 < timeout {
        if let Ok(res) = client.estimate_smart_fee(&None, 1).wait() {
            if res.errors.is_empty() {
                *state = EstimateSmartFeeState::Ok;
                return Ok(());
            }
        }
        if let Some(ref mining_address) = mining_address {
            mine_qtum_blocks(client, mining_address, 1);
        }
        thread::sleep(Duration::from_secs(1));
    }

    *state = EstimateSmartFeeState::NotAvailable;
    ERR!("Waited too long for estimate_smart_fee to work")
}

pub async fn enable_qrc20_native(mm: &MarketMakerIt, coin: &str) -> Json {
    let swap_contract_address = get_qrc20_swap_contract_address();

    let native = mm
        .rpc(&json! ({
            "userpass": mm.userpass,
            "method": "enable",
            "coin": coin,
            "swap_contract_address": format!("{:#02x}", swap_contract_address),
            "mm2": 1,
        }))
        .await
        .unwrap();
    assert_eq!(native.0, StatusCode::OK, "'enable' failed: {}", native.1);
    json::from_str(&native.1).unwrap()
}

pub fn trade_base_rel(pair: (&str, &str)) { trade_base_rel_with_bchd(pair, &[]) }

/// [`trade_base_rel`] with `bchd_urls` as the bchd nodes of the FORSLP coin on both sides. A swap of an SLP token needs
/// at least one (CRD ch.51 R100).
pub fn trade_base_rel_with_bchd((base, rel): (&str, &str), bchd_urls: &[&str]) {
    /// Generate a wallet with the random private key and fill the wallet with Qtum (required by gas_fee) and specified in `ticker` coin.
    fn generate_and_fill_priv_key(ticker: &str) -> [u8; 32] {
        let timeout = 30; // timeout if test takes more than 30 seconds to run

        match ticker {
            "QTUM" => {
                //Segwit QTUM
                wait_for_estimate_smart_fee(timeout).expect("!wait_for_estimate_smart_fee");
                let (_ctx, _coin, priv_key) = generate_segwit_qtum_coin_with_random_privkey("QTUM", 10.into(), Some(0));

                priv_key
            },
            "QICK" | "QORTY" => {
                let priv_key = SecretKey::new(&mut rand::thread_rng());
                let (_ctx, coin) = qrc20_coin_from_privkey(ticker, priv_key.as_ref());
                let my_address = coin.my_address().expect("!my_address");
                fill_address(&coin, &my_address, 10.into(), timeout);
                fill_qrc20_address(&coin, 10.into(), timeout);

                *priv_key.as_ref()
            },
            "MYCOIN" | "MYCOIN1" => {
                let priv_key = SecretKey::new(&mut rand::thread_rng());
                let (_ctx, coin) = utxo_coin_from_privkey(ticker, priv_key.as_ref());
                let my_address = coin.my_address().expect("!my_address");
                fill_address(&coin, &my_address, 10.into(), timeout);
                // also fill the Qtum
                let (_ctx, coin) = qrc20_coin_from_privkey("QICK", priv_key.as_ref());
                let my_address = coin.my_address().expect("!my_address");
                fill_address(&coin, &my_address, 10.into(), timeout);

                *priv_key.as_ref()
            },
            "ADEXSLP" => get_prefilled_slp_privkey(),
            "FORSLP" => get_prefilled_slp_privkey(),
            _ => panic!("Expected either QICK or QORTY or MYCOIN or MYCOIN1, found {}", ticker),
        }
    }

    /// Whether the coin of `ticker` opts in to watchers: the UTXO-standard, QTUM and BCH coins of this test, each
    /// holding its private key (CRD ch.09 §9.10B B1). The QRC20 and SLP tokens do not.
    fn opts_in_to_watchers(ticker: &str) -> bool { matches!(ticker, "MYCOIN" | "MYCOIN1" | "QTUM" | "FORSLP") }

    // With both coins opting in, the taker records `WatcherMessageSent` after its payment (`use_watchers` is on).
    let taker_completed_events: &[&str] = if opts_in_to_watchers(base) && opts_in_to_watchers(rel) {
        &TAKER_COMPLETED_SWAP_EVENTS_WITH_WATCHERS
    } else {
        &TAKER_COMPLETED_SWAP_EVENTS
    };

    let bob_priv_key = generate_and_fill_priv_key(base);
    let alice_priv_key = generate_and_fill_priv_key(rel);

    let mut qtum_conf = segwit_qtum_coin_conf_item();
    qtum_conf["required_confirmations"] = 0.into();
    let coins = json! ([
        qrc20_coin_conf_item("QICK"),
        qrc20_coin_conf_item("QORTY"),
        {"coin":"MYCOIN","asset":"MYCOIN","required_confirmations":0,"txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"UTXO"}},
        {"coin":"MYCOIN1","asset":"MYCOIN1","required_confirmations":0,"txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"UTXO"}},
        qtum_conf,
        {"coin":"FORSLP","asset":"FORSLP","required_confirmations":0,"txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"BCH","protocol_data":{"slp_prefix":"slptest"}}},
        {"coin":"ADEXSLP","protocol":{"type":"SLPTOKEN","protocol_data":{"decimals":8,"token_id":get_slp_token_id(),"platform":"FORSLP"}}}
    ]);
    let mut mm_bob = MarketMakerIt::start(
        json! ({
            "gui": "nogui",
            "netid": 9000,
            "dht": "on",  // Enable DHT without delay.
            "passphrase": format!("0x{}", hex::encode(bob_priv_key)),
            "coins": coins,
            "rpc_password": "pass",
            "i_am_seed": true,
        }),
        "pass".to_string(),
        None,
    )
    .unwrap();
    let (_bob_dump_log, _bob_dump_dashboard) = mm_dump(&mm_bob.log_path);
    block_on(mm_bob.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();

    let mut mm_alice = MarketMakerIt::start(
        json! ({
            "gui": "nogui",
            "netid": 9000,
            "dht": "on",  // Enable DHT without delay.
            "passphrase": format!("0x{}", hex::encode(alice_priv_key)),
            "coins": coins,
            "rpc_password": "pass",
            "seednodes": vec![format!("{}", mm_bob.ip)],
        }),
        "pass".to_string(),
        None,
    )
    .unwrap();
    let (_alice_dump_log, _alice_dump_dashboard) = mm_dump(&mm_alice.log_path);
    block_on(mm_alice.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();

    log!([block_on(enable_qrc20_native(&mm_bob, "QICK"))]);
    log!([block_on(enable_qrc20_native(&mm_bob, "QORTY"))]);
    log!([block_on(enable_native(&mm_bob, "MYCOIN", &[]))]);
    log!([block_on(enable_native(&mm_bob, "MYCOIN1", &[]))]);
    log!([block_on(enable_native(&mm_bob, "QTUM", &[]))]);
    log!([block_on(enable_native_bch(&mm_bob, "FORSLP", bchd_urls))]);
    log!([block_on(enable_native(&mm_bob, "ADEXSLP", &[]))]);

    log!([block_on(enable_qrc20_native(&mm_alice, "QICK"))]);
    log!([block_on(enable_qrc20_native(&mm_alice, "QORTY"))]);
    log!([block_on(enable_native(&mm_alice, "MYCOIN", &[]))]);
    log!([block_on(enable_native(&mm_alice, "MYCOIN1", &[]))]);
    log!([block_on(enable_native(&mm_alice, "QTUM", &[]))]);
    log!([block_on(enable_native_bch(&mm_alice, "FORSLP", bchd_urls))]);
    log!([block_on(enable_native(&mm_alice, "ADEXSLP", &[]))]);
    let rc = block_on(mm_bob.rpc(&json! ({
        "userpass": mm_bob.userpass,
        "method": "setprice",
        "base": base,
        "rel": rel,
        "price": 1,
        "volume": "3",
    })))
    .unwrap();
    assert!(rc.0.is_success(), "!setprice: {}", rc.1);

    thread::sleep(Duration::from_secs(1));

    log!("Issue alice " (base) "/" (rel) " buy request");
    let rc = block_on(mm_alice.rpc(&json! ({
        "userpass": mm_alice.userpass,
        "method": "buy",
        "base": base,
        "rel": rel,
        "price": 1,
        "volume": "2",
    })))
    .unwrap();
    assert!(rc.0.is_success(), "!buy: {}", rc.1);
    let buy_json: Json = serde_json::from_str(&rc.1).unwrap();
    let uuid = buy_json["result"]["uuid"].as_str().unwrap().to_owned();

    // ensure the swaps are started
    block_on(mm_bob.wait_for_log(22., |log| {
        log.contains(&format!("Entering the maker_swap_loop {}/{}", base, rel))
    }))
    .unwrap();
    block_on(mm_alice.wait_for_log(22., |log| {
        log.contains(&format!("Entering the taker_swap_loop {}/{}", base, rel))
    }))
    .unwrap();

    // ensure the swaps are finished
    block_on(mm_bob.wait_for_log(600., |log| log.contains(&format!("[swap uuid={}] Finished", uuid)))).unwrap();
    block_on(mm_alice.wait_for_log(600., |log| log.contains(&format!("[swap uuid={}] Finished", uuid)))).unwrap();

    log!("Checking alice/taker status..");
    block_on(check_my_swap_status(
        &mm_alice,
        &uuid,
        &TAKER_SUCCESS_EVENTS,
        &TAKER_ERROR_EVENTS,
        taker_completed_events,
        "2".parse().unwrap(),
        "2".parse().unwrap(),
    ));

    log!("Checking bob/maker status..");
    block_on(check_my_swap_status(
        &mm_bob,
        &uuid,
        &MAKER_SUCCESS_EVENTS,
        &MAKER_ERROR_EVENTS,
        &MAKER_COMPLETED_SWAP_EVENTS,
        "2".parse().unwrap(),
        "2".parse().unwrap(),
    ));

    log!("Waiting 3 seconds for nodes to broadcast their swaps data..");
    thread::sleep(Duration::from_secs(3));

    log!("Checking alice status..");
    block_on(check_stats_swap_status(
        &mm_alice,
        &uuid,
        &MAKER_COMPLETED_SWAP_EVENTS,
        taker_completed_events,
    ));

    log!("Checking bob status..");
    block_on(check_stats_swap_status(
        &mm_bob,
        &uuid,
        &MAKER_COMPLETED_SWAP_EVENTS,
        taker_completed_events,
    ));

    log!("Checking alice recent swaps..");
    block_on(check_recent_swaps(&mm_alice, 1));
    log!("Checking bob recent swaps..");
    block_on(check_recent_swaps(&mm_bob, 1));

    block_on(mm_bob.stop()).unwrap();
    block_on(mm_alice.stop()).unwrap();
}

pub fn slp_supplied_node() -> MarketMakerIt {
    let coins = json! ([
        {"coin":"FORSLP","asset":"FORSLP","required_confirmations":0,"txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"BCH","protocol_data":{"slp_prefix":"slptest"}}},
        {"coin":"ADEXSLP","protocol":{"type":"SLPTOKEN","protocol_data":{"decimals":8,"token_id":get_slp_token_id(),"platform":"FORSLP"}}}
    ]);

    let priv_key = get_prefilled_slp_privkey();
    let mm = MarketMakerIt::start(
        json! ({
            "gui": "nogui",
            "netid": 9000,
            "dht": "on",  // Enable DHT without delay.
            "passphrase": format!("0x{}", hex::encode(priv_key)),
            "coins": coins,
            "rpc_password": "pass",
            "i_am_seed": true,
        }),
        "pass".to_string(),
        None,
    )
    .unwrap();

    mm
}

pub fn solana_supplied_node() -> MarketMakerIt {
    let coins = json! ([
        {"coin": "SOL-DEVNET","name": "solana","fname": "Solana","rpcport": 80,"mm2": 1,"required_confirmations": 1,"avg_blocktime": 0.25,"protocol": {"type": "SOLANA"}},
        {"coin":"USDC-SOL-DEVNET","protocol":{"type":"SPLTOKEN","protocol_data":{"decimals":6,"token_contract_address":"4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU","platform":"SOL-DEVNET"}},"mm2": 1},
        {"coin":"ADEX-SOL-DEVNET","protocol":{"type":"SPLTOKEN","protocol_data":{"decimals":9,"token_contract_address":"5tSm6PqMosy1rz1AqV3kD28yYT5XqZW3QYmZommuFiPJ","platform":"SOL-DEVNET"}},"mm2": 1},
    ]);

    MarketMakerIt::start(
        json! ({
            "gui": "nogui",
            "netid": 9000,
            "dht": "on",  // Enable DHT without delay.
            "passphrase": "federal stay trigger hour exist success game vapor become comfort action phone bright ill target wild nasty crumble dune close rare fabric hen iron",
            "coins": coins,
            "rpc_password": "pass",
            "i_am_seed": true,
        }),
        "pass".to_string(),
        None,
    )
    .unwrap()
}

pub fn get_balance(mm: &MarketMakerIt, coin: &str) -> MyBalanceResponse {
    let rc = block_on(mm.rpc(&json!({
        "userpass": mm.userpass,
        "method": "my_balance",
        "coin": coin,
    })))
    .unwrap();
    assert_eq!(rc.0, StatusCode::OK, "my_balance request failed {}", rc.1);
    json::from_str(&rc.1).unwrap()
}

pub fn utxo_burn_address() -> Address {
    Address {
        prefix: 60,
        hash: AddressHashEnum::default_address_hash(),
        t_addr_prefix: 0,
        checksum_type: ChecksumType::DSHA256,
        hrp: None,
        addr_format: UtxoAddressFormat::Standard,
    }
}

pub fn withdraw_max_and_send_v1(mm: &MarketMakerIt, coin: &str, to: &str) -> TransactionDetails {
    let rc = block_on(mm.rpc(&json!({
        "userpass": mm.userpass,
        "method": "withdraw",
        "coin": coin,
        "max": true,
        "to": to,
    })))
    .unwrap();
    assert_eq!(rc.0, StatusCode::OK, "withdraw request failed {}", rc.1);
    let tx_details: TransactionDetails = json::from_str(&rc.1).unwrap();

    let rc = block_on(mm.rpc(&json!({
        "userpass": mm.userpass,
        "method": "send_raw_transaction",
        "tx_hex": tx_details.tx_hex,
        "coin": coin,
    })))
    .unwrap();
    assert_eq!(rc.0, StatusCode::OK, "send_raw_transaction request failed {}", rc.1);

    tx_details
}
