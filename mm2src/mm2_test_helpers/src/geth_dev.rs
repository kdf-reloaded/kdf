//! A throwaway `geth --dev` node for EVM integration tests, shared by the
//! `coins` and `mm2_main` test suites.
//!
//! [`GethDev::start`] spawns a fresh, prefunded `geth --dev` chain on a random
//! port and returns handles for the JSON-RPC endpoint, the unlocked developer
//! account, and the chain id. It exposes just enough JSON-RPC (`deploy`,
//! `fund_eth`, `send_call`, `wait_receipt`, `rpc`) to set up EVM test fixtures.
//! The node is killed and its datadir removed on drop.
//!
//! `start` returns `None` when the `geth` binary is not on `PATH`, so callers
//! can skip the test and keep the default offline suite green; a CI job with
//! geth installed runs them.
//!
//! That skip is a hazard in a job whose purpose is to run these tests: a missing or
//! broken geth would make every one of them pass vacuously. Setting
//! [`REQUIRE_GETH_ENV`] (`KDF_REQUIRE_GETH=1`) turns every `None` into a panic with the
//! reason, so such a job fails instead of skipping. The `evm-geth-tests` job in
//! `.github/workflows/test.yml` sets it; any job copied from that one inherits the
//! guarantee only if it keeps the variable.
//!
//! Deployable bytecode for a clean-room `EtomicSwap` HTLC contract and a minimal
//! ERC20 is embedded here (compiled with solc 0.8.26; sources in
//! `for_tests/*.sol`). Addresses are passed around as `0x`-prefixed hex strings
//! so the harness stays free of any coin-crate types.

use common::block_on;
use common::custom_futures::FutureTimerExt;
use http::Request;
use mm2_net::transport::slurp_req;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Deployable bytecode of the clean-room `EtomicSwap` v1 HTLC contract. No `0x` prefix.
pub const ETOMIC_SWAP_BYTECODE: &str = include_str!("../for_tests/EtomicSwap_sol_EtomicSwap.bin");
/// Deployable bytecode of a minimal ERC20 that mints its supply to the deployer. No `0x` prefix.
pub const TEST_ERC20_BYTECODE: &str = include_str!("../for_tests/TestErc20_sol_TestErc20.bin");

/// When this environment variable is set to a non-empty value, [`GethDev::start`] panics
/// instead of returning `None`, so a missing or broken geth fails the test rather than
/// skipping it.
pub const REQUIRE_GETH_ENV: &str = "KDF_REQUIRE_GETH";

fn geth_required() -> bool { std::env::var(REQUIRE_GETH_ENV).is_ok_and(|v| !v.is_empty()) }

/// The `None` path of [`GethDev::start`]: panics when geth is required, otherwise skips.
fn unavailable(reason: &str) -> Option<GethDev> {
    if geth_required() {
        panic!("{REQUIRE_GETH_ENV} is set but a geth --dev node is unavailable: {reason}");
    }
    None
}

/// A running `geth --dev` node. Killed and its datadir removed on drop.
pub struct GethDev {
    child: Child,
    datadir: std::path::PathBuf,
    /// HTTP JSON-RPC endpoint, e.g. `http://127.0.0.1:PORT`.
    pub rpc_url: String,
    /// The prefunded, unlocked developer account (`0x`-prefixed hex).
    pub dev_account: String,
    /// The chain id geth --dev picked (usually 1337).
    pub chain_id: u64,
}

/// How many times [`GethDev::start`] takes a new port and starts over when the node it started
/// is not the one answering on the port.
const START_ATTEMPTS: usize = 5;
/// Number of 250 ms polls that each wait of the start (RPC up, developer account listed) may take.
const START_POLLS: usize = 120;

/// The longest one JSON-RPC call to the node may take.
const RPC_TIMEOUT: Duration = Duration::from_secs(20);

/// Makes the data directory of every started node unique within the process, also when two
/// attempts or two tests pick the same port.
static NODE_SEQ: AtomicU64 = AtomicU64::new(0);

/// The file in the data directory that receives geth's stderr.
const STDERR_FILE: &str = "geth-stderr.log";
/// Most lines and most bytes of geth's stderr that go into an error message.
const STDERR_TAIL_LINES: usize = 10;
const STDERR_TAIL_BYTES: usize = 2000;
/// What geth 1.17.2 prints when the HTTP port is taken (checked by running it):
/// `Fatal: Error starting protocol stack: listen tcp 127.0.0.1:PORT: bind: address already in use`.
/// Matched case-insensitively; it is the Go error text for EADDRINUSE.
const ADDRESS_IN_USE: &str = "address already in use";

/// Whether the two paths name the same directory. Equal paths do; otherwise both are
/// canonicalized (which needs both to exist; if either cannot be resolved they are different).
fn same_dir(a: &Path, b: &Path) -> bool {
    a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

/// The last lines of the stderr file, bounded; a note when it cannot be read or is empty.
fn stderr_tail(path: &Path) -> String {
    let text = match std::fs::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(e) => return format!("(geth's stderr is not readable: {e})"),
    };
    let lines: Vec<&str> = text.lines().collect();
    let mut tail = lines[lines.len().saturating_sub(STDERR_TAIL_LINES)..].join("\n");
    if tail.len() > STDERR_TAIL_BYTES {
        let mut cut = tail.len() - STDERR_TAIL_BYTES;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail = tail[cut..].to_owned();
    }
    if tail.trim().is_empty() {
        "(geth printed nothing on stderr)".to_owned()
    } else {
        tail
    }
}

/// Classifies a geth that exited before serving RPC: a lost port only when its stderr says the
/// address is in use, otherwise a failure that quotes the stderr.
fn early_exit_error(stderr_path: &Path, context: String) -> AttemptError {
    let text = std::fs::read(stderr_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    match text.lines().find(|l| l.to_lowercase().contains(ADDRESS_IN_USE)) {
        Some(line) => AttemptError::PortLost(format!("{context}: {}", line.trim())),
        None => AttemptError::Failed(format!("{context}: {}", stderr_tail(stderr_path))),
    }
}

/// Why one start attempt gave up.
enum AttemptError {
    /// The port was taken by something else or the node died on its way up. A new port may help.
    PortLost(String),
    /// The node is ours but did not come up as needed. A new port will not help.
    Failed(String),
}

impl GethDev {
    /// Starts a `geth --dev` node, or returns `None` if the `geth` binary is not
    /// on `PATH` (so callers can skip the test) or it fails to come up. With
    /// [`REQUIRE_GETH_ENV`] set, those cases panic instead.
    ///
    /// The port is picked by binding port 0 and releasing it, so another process (or another
    /// test of the same run) can take it before geth does. Every attempt therefore checks that
    /// the node answering on the port is the process it started, and an attempt that lost the
    /// port is repeated on a new one, up to [`START_ATTEMPTS`] times. The nodes of attempts
    /// that were given up are cleaned up like any other.
    pub fn start() -> Option<GethDev> {
        match Command::new("geth").arg("version").output() {
            Ok(out) if out.status.success() => {},
            Ok(out) => return unavailable(&format!("`geth version` exited with {}", out.status)),
            Err(e) => return unavailable(&format!("cannot run `geth version`: {e}")),
        }

        let mut lost = Vec::new();
        for attempt in 1..=START_ATTEMPTS {
            // Grab a free TCP port for the HTTP-RPC endpoint.
            let port = {
                let listener = match std::net::TcpListener::bind("127.0.0.1:0") {
                    Ok(l) => l,
                    Err(e) => return unavailable(&format!("cannot bind a free port: {e}")),
                };
                match listener.local_addr() {
                    Ok(a) => a.port(),
                    Err(e) => return unavailable(&format!("cannot read the bound port: {e}")),
                }
            };
            match Self::start_on(port) {
                Ok(node) => return Some(node),
                Err(AttemptError::PortLost(why)) => lost.push(format!("attempt {attempt} on port {port}: {why}")),
                Err(AttemptError::Failed(why)) => return unavailable(&format!("on port {port}: {why}")),
            }
        }
        unavailable(&format!(
            "could not get a port of its own in {START_ATTEMPTS} attempts: {}",
            lost.join("; ")
        ))
    }

    /// One start attempt on `port`. On any error the node is dropped (killed, datadir removed).
    fn start_on(port: u16) -> Result<GethDev, AttemptError> { Self::start_in(port, &std::env::temp_dir(), &[]) }

    /// [`Self::start_on`] with the directory that holds the node's data directory and extra geth
    /// arguments as parameters. The tests reach through this seam instead of changing `TMPDIR`,
    /// which is process-wide.
    fn start_in(port: u16, base_dir: &Path, extra_args: &[&str]) -> Result<GethDev, AttemptError> {
        let rpc_url = format!("http://127.0.0.1:{}", port);
        let seq = NODE_SEQ.fetch_add(1, Ordering::Relaxed);
        let datadir = base_dir.join(format!("kdf-geth-dev-{}-{}-{}", std::process::id(), port, seq));
        // geth answers `admin_datadir` with an absolute path, so the node is given one too.
        let datadir = match std::path::absolute(&datadir) {
            Ok(dir) => dir,
            Err(e) => {
                return Err(AttemptError::Failed(format!(
                    "cannot make the data directory {} absolute: {e}",
                    datadir.display()
                )))
            },
        };
        let _ = std::fs::create_dir_all(&datadir);
        // geth's stderr says why it exited; the file lives (and dies) with the data directory.
        let stderr_path = datadir.join(STDERR_FILE);
        let stderr = match std::fs::File::create(&stderr_path) {
            Ok(file) => Stdio::from(file),
            Err(_) => Stdio::null(),
        };

        let spawned = Command::new("geth")
            .args([
                "--dev",
                "--http",
                "--http.addr",
                "127.0.0.1",
                "--http.port",
                &port.to_string(),
                // `admin` is only used to prove the node on the port is the one started here.
                "--http.api",
                "eth,web3,net,debug,admin",
                "--datadir",
                datadir.to_str().unwrap(),
                "--ipcdisable",
                "--nodiscover",
                "--maxpeers",
                "0",
                "--rpc.allow-unprotected-txs",
                "--verbosity",
                "1",
            ])
            .args(extra_args)
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn();
        let child = match spawned {
            Ok(child) => child,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&datadir);
                return Err(AttemptError::Failed(format!("cannot spawn geth --dev: {e}")));
            },
        };

        // From here on `node` cleans up on every early return.
        let mut node = GethDev {
            child,
            datadir,
            rpc_url,
            dev_account: String::new(),
            chain_id: 0,
        };

        // Wait for our own node's RPC to come up. `admin_datadir` answers with the datadir
        // only this node was given, which a foreign server on the port cannot know.
        let want = node.datadir.clone();
        let mut last_error = String::from("no answer");
        let mut ready = false;
        for _ in 0..START_POLLS {
            if let Ok(Some(status)) = node.child.try_wait() {
                let context =
                    format!("geth --dev exited with {status} before serving RPC (last RPC error: {last_error})");
                return Err(early_exit_error(&stderr_path, context));
            }
            match node.rpc_response("admin_datadir", json!([])) {
                Ok(resp) => {
                    if resp.get("error").is_some_and(|e| !e.is_null()) {
                        return Err(AttemptError::PortLost(format!(
                            "another JSON-RPC server answers on the port (admin_datadir: {})",
                            resp["error"]
                        )));
                    }
                    match resp.get("result").and_then(Value::as_str) {
                        Some(dir) if same_dir(Path::new(dir), &want) => {
                            ready = true;
                            break;
                        },
                        other => {
                            return Err(AttemptError::PortLost(format!(
                                "the node on the port is not the one started: its datadir is {other:?}, expected {}",
                                want.display()
                            )))
                        },
                    }
                },
                Err(e) => last_error = e,
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        if !ready {
            return Err(AttemptError::Failed(format!(
                "geth --dev did not answer admin_datadir within {} s (last error: {last_error})",
                START_POLLS / 4
            )));
        }

        // The RPC can answer before the developer account is listed.
        let mut account = None;
        for _ in 0..START_POLLS {
            if let Ok(Some(status)) = node.child.try_wait() {
                return Err(AttemptError::Failed(format!(
                    "geth --dev exited with {status} before listing its developer account: {}",
                    stderr_tail(&stderr_path)
                )));
            }
            if let Ok(accounts) = node.rpc_result("eth_accounts", json!([])) {
                account = accounts
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if account.is_some() {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        node.dev_account = account.ok_or_else(|| {
            AttemptError::Failed(format!(
                "geth --dev listed no developer account within {} s",
                START_POLLS / 4
            ))
        })?;

        let chain_id_hex = node
            .rpc_result("eth_chainId", json!([]))
            .map_err(|e| AttemptError::Failed(format!("eth_chainId failed: {e}")))?;
        node.chain_id = chain_id_hex
            .as_str()
            .and_then(|h| u64::from_str_radix(h.trim_start_matches("0x"), 16).ok())
            .ok_or_else(|| AttemptError::Failed(format!("eth_chainId returned no chain id: {chain_id_hex}")))?;
        Ok(node)
    }

    /// One JSON-RPC call; returns the whole response object (it may carry an `error` member).
    /// `Err` is a transport or decoding failure.
    fn rpc_response(&self, method: &str, params: Value) -> Result<Value, String> {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let payload = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
        let request = Request::builder()
            .method("POST")
            .uri(&self.rpc_url)
            .header("Content-Type", "application/json")
            .body(payload)
            .map_err(|e| e.to_string())?;
        // A server that accepts the connection and never answers (a stub of another test that took
        // the port) must not hang the start.
        let (_status, _headers, resp) = block_on(Box::pin(slurp_req(request)).timeout(RPC_TIMEOUT))
            .map_err(|e| format!("no answer from {} within {RPC_TIMEOUT:?}: {e}", self.rpc_url))?
            .map_err(|e| e.to_string())?;
        serde_json::from_slice(&resp).map_err(|e| e.to_string())
    }

    fn rpc_result(&self, method: &str, params: Value) -> Result<Value, String> {
        let resp = self.rpc_response(method, params)?;
        if let Some(err) = resp.get("error") {
            if !err.is_null() {
                return Err(err.to_string());
            }
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Single JSON-RPC call; panics on transport/RPC error.
    pub fn rpc(&self, method: &str, params: Value) -> Value {
        self.rpc_result(method, params.clone())
            .unwrap_or_else(|e| panic!("rpc {} failed: {} (params={})", method, e, params))
    }

    /// Waits for a transaction receipt and returns it.
    pub fn wait_receipt(&self, tx_hash: &str) -> Value {
        for _ in 0..200 {
            // Tolerate the transient "transaction indexing is in progress" error geth
            // returns right after startup, and a null (not-yet-mined) result.
            if let Ok(receipt) = self.rpc_result("eth_getTransactionReceipt", json!([tx_hash])) {
                if !receipt.is_null() {
                    return receipt;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("timed out waiting for receipt of {}", tx_hash);
    }

    /// Deploys a contract from the unlocked dev account, returning its `0x`-address.
    /// `ctor_args_hex` is the ABI-encoded constructor arguments (no `0x`), or `""`.
    pub fn deploy(&self, bytecode: &str, ctor_args_hex: &str) -> String {
        let data = format!("0x{}{}", bytecode.trim(), ctor_args_hex);
        let tx = json!({
            "from": self.dev_account,
            "data": data,
            "gas": "0x3d0900", // 4_000_000
        });
        let hash = self.rpc("eth_sendTransaction", json!([tx]));
        let receipt = self.wait_receipt(hash.as_str().unwrap());
        assert_eq!(
            receipt["status"].as_str(),
            Some("0x1"),
            "contract deploy failed: receipt={}",
            receipt
        );
        receipt["contractAddress"]
            .as_str()
            .expect("deploy receipt has contractAddress")
            .to_owned()
    }

    /// Sends `wei` from the dev account to `to` (`0x`-address).
    pub fn fund_eth(&self, to: &str, wei: u128) {
        let tx = json!({
            "from": self.dev_account,
            "to": to,
            "value": format!("0x{:x}", wei),
        });
        let hash = self.rpc("eth_sendTransaction", json!([tx]));
        self.wait_receipt(hash.as_str().unwrap());
    }

    /// Sends a contract call (`data`) from the dev account to `to` (`0x`-address).
    pub fn send_call(&self, to: &str, data: &[u8]) {
        let tx = json!({
            "from": self.dev_account,
            "to": to,
            "data": format!("0x{}", hex::encode(data)),
            "gas": "0x100000",
        });
        let hash = self.rpc("eth_sendTransaction", json!([tx]));
        self.wait_receipt(hash.as_str().unwrap());
    }
}

impl Drop for GethDev {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.datadir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn geth_present() -> bool {
        Command::new("geth")
            .arg("version")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    fn leftover_dirs(port: u16) -> usize {
        let prefix = format!("kdf-geth-dev-{}-{}-", std::process::id(), port);
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .count()
    }

    /// A JSON-RPC server that is not geth: it answers every request with a block number, as the old
    /// readiness check wanted, and an `error` for everything else.
    fn foreign_server() -> (u16, std::net::TcpListener) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let serving = listener.try_clone().unwrap();
        std::thread::spawn(move || {
            for stream in serving.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]);
                let body = if request.contains("eth_blockNumber") {
                    r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#
                } else {
                    r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"the method does not exist"}}"#
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
            }
        });
        (port, listener)
    }

    /// A foreign JSON-RPC server on the port must not be taken for the node that was started.
    #[test]
    fn foreign_server_on_the_port_is_reported_as_lost_port() {
        if !geth_present() {
            return;
        }
        let (port, _listener) = foreign_server();
        match GethDev::start_on(port) {
            Err(AttemptError::PortLost(why)) => eprintln!("reported: {why}"),
            Err(AttemptError::Failed(why)) => panic!("expected a lost port, got a failure: {why}"),
            Ok(_) => panic!("took a foreign server for the geth node"),
        }
        assert_eq!(leftover_dirs(port), 0, "the given-up attempt left its datadir");
    }

    /// A server that accepts connections and never answers (a stub of another test) must neither
    /// hang the start nor be taken for the node.
    #[test]
    fn silent_server_on_the_port_does_not_hang_the_start() {
        if !geth_present() {
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let _held = std::thread::spawn(move || {
            // Keeps every accepted connection open and silent.
            let mut open = Vec::new();
            for stream in listener.incoming() {
                match stream {
                    Ok(s) => open.push(s),
                    Err(_) => return,
                }
            }
        });
        match GethDev::start_on(port) {
            Err(AttemptError::PortLost(why)) => {
                eprintln!("reported: {why}");
                // geth itself failed to bind (not a timeout of the RPC check).
                assert!(why.to_lowercase().contains(ADDRESS_IN_USE), "{why}");
            },
            Err(AttemptError::Failed(why)) => panic!("expected a lost port, got a failure: {why}"),
            Ok(_) => panic!("took a silent server for the geth node"),
        }
        assert_eq!(leftover_dirs(port), 0, "the given-up attempt left its datadir");
    }

    /// Removes the directory on drop, also when an assert of the test fails.
    struct RemoveOnDrop(std::path::PathBuf);

    impl Drop for RemoveOnDrop {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    /// A relative base that is not normalized and points into the temp directory: one `..` per
    /// component of the current directory, then the temp directory without its root, then `name`.
    /// `None` when the temp directory has a Windows-style prefix, as no common root can be assumed.
    fn relative_route(name: &str) -> Option<std::path::PathBuf> {
        use std::path::Component;
        let temp = std::path::absolute(std::env::temp_dir()).ok()?;
        let cwd = std::env::current_dir().ok()?;
        let mut route = std::path::PathBuf::new();
        for component in cwd.components() {
            if matches!(component, Component::Normal(_)) {
                route.push("..");
            }
        }
        for component in temp.components() {
            match component {
                Component::Normal(part) => route.push(part),
                Component::RootDir => {},
                _ => return None,
            }
        }
        Some(route.join(name))
    }

    /// A relative (and not normalized) base directory must still end with a node, not with lost
    /// ports: the node is given an absolute path and answers with one.
    #[test]
    fn relative_base_directory_still_starts_a_node() {
        if !geth_present() {
            return;
        }
        let name = format!("kdf-geth-relbase-{}", std::process::id());
        let temp = std::path::absolute(std::env::temp_dir()).unwrap();
        let (base, real) = match relative_route(&name) {
            Some(route) => (route, temp.join(&name)),
            None => {
                eprintln!("no relative route from the current directory to the temp directory; using an absolute base");
                (temp.join(&name).join("..").join(&name), temp.join(&name))
            },
        };
        let _guard = RemoveOnDrop(real.clone());
        std::fs::create_dir_all(&base).unwrap();
        eprintln!("base {base:?} is {real:?}");

        let mut why_lost = Vec::new();
        for attempt in 1..=START_ATTEMPTS {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            match GethDev::start_in(port, &base, &[]) {
                Ok(node) => {
                    assert!(node.datadir.is_absolute(), "{:?}", node.datadir);
                    let entries: Vec<_> = std::fs::read_dir(&real)
                        .unwrap()
                        .map(|e| e.unwrap().file_name())
                        .collect();
                    assert_eq!(entries, vec![node.datadir.file_name().unwrap().to_owned()]);
                    drop(node);
                    assert_eq!(
                        std::fs::read_dir(&real).unwrap().count(),
                        0,
                        "the node left its datadir in the base"
                    );
                    return;
                },
                // The port was taken by someone else between bind and start: take the next one.
                Err(AttemptError::PortLost(why))
                    if why.to_lowercase().contains(ADDRESS_IN_USE) || why.contains("another JSON-RPC server") =>
                {
                    why_lost.push(format!("attempt {attempt} on port {port}: {why}"));
                },
                Err(AttemptError::PortLost(why)) => panic!("the node on the port is not the one started: {why}"),
                Err(AttemptError::Failed(why)) => panic!("the start failed: {why}"),
            }
        }
        panic!("no node in {START_ATTEMPTS} attempts: {}", why_lost.join("; "));
    }

    /// A geth that exits for a reason other than a taken port is a failure with geth's own words,
    /// found in one attempt (no new port will help).
    #[test]
    fn other_exit_of_geth_is_a_failure_with_its_stderr() {
        if !geth_present() {
            return;
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        match GethDev::start_in(port, &std::env::temp_dir(), &["--no-such-flag-for-the-test"]) {
            Err(AttemptError::Failed(why)) => {
                eprintln!("reported: {why}");
                assert!(why.contains("no-such-flag-for-the-test"), "{why}");
            },
            Err(AttemptError::PortLost(why)) => panic!("expected a failure, got a lost port: {why}"),
            Ok(_) => panic!("geth started with an unknown flag"),
        }
        assert_eq!(leftover_dirs(port), 0, "the failed attempt left its datadir");
    }

    /// Many nodes started at once, next to code that binds many ports, each talk to their own geth.
    #[test]
    fn parallel_starts_get_their_own_account_and_chain() {
        if !geth_present() {
            return;
        }
        let threads: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    let node = GethDev::start().expect("geth is present");
                    assert!(node.dev_account.starts_with("0x"), "{}", node.dev_account);
                    assert_ne!(node.chain_id, 0);
                    node.rpc_url.clone()
                })
            })
            .collect();
        let urls: Vec<String> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let unique: std::collections::HashSet<_> = urls.iter().collect();
        assert_eq!(unique.len(), urls.len(), "two nodes share a port: {urls:?}");
    }
}
