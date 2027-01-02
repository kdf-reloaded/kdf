//! Acceptance tests for CRD ch.39 §39.11 (T39.11.a, c, d, f, h, i, j and the byte-order pinning of
//! R39.11.4c). Everything runs against a scripted in-process transport: no network.

use super::super::z_ironwood::{discover, IronwoodDiscoveryError, IronwoodStatus};
use super::*;
use serde_json::json;
use std::collections::VecDeque;

const SAPLING_BRANCH: u32 = 0x76b8_09bb;
const IRONWOOD_BRANCH: u32 = 0x37a5_165b;
const ARRR_TIP: u64 = 4_167_700;

fn arrr_params() -> ZcoinConsensusParams {
    serde_json::from_value(json!({
        "overwinter_activation_height": 152855,
        "sapling_activation_height": 152855,
        "blossom_activation_height": null,
        "heartwood_activation_height": null,
        "canopy_activation_height": null,
        "coin_type": 133,
        "hrp_sapling_extended_spending_key": "secret-extended-key-main",
        "hrp_sapling_extended_full_viewing_key": "zxviews",
        "hrp_sapling_payment_address": "zs",
        "b58_pubkey_address_prefix": [0x1c, 0xb8],
        "b58_script_address_prefix": [0x1c, 0xbd]
    }))
    .unwrap()
}

/// A configuration that declares every upgrade up to Canopy and nothing after it.
fn canopy_params() -> ZcoinConsensusParams {
    serde_json::from_value(json!({
        "overwinter_activation_height": 100,
        "sapling_activation_height": 200,
        "blossom_activation_height": 300,
        "heartwood_activation_height": 400,
        "canopy_activation_height": 500,
        "coin_type": 133,
        "hrp_sapling_extended_spending_key": "secret-extended-key-main",
        "hrp_sapling_extended_full_viewing_key": "zxviews",
        "hrp_sapling_payment_address": "zs",
        "b58_pubkey_address_prefix": [0x1c, 0xb8],
        "b58_script_address_prefix": [0x1c, 0xbd]
    }))
    .unwrap()
}

pub(crate) fn test_addressing() -> HtlcAddressing {
    HtlcAddressing {
        p2sh_prefix: 0xbd,
        p2sh_t_prefix: 0,
        pubkey_prefix: 0xb8,
        pubkey_t_prefix: 0,
        checksum_type: kdf_crypto::ChecksumType::DSHA256,
    }
}

pub(crate) fn info(branch: u32, height: u64) -> ServerInfo {
    ServerInfo {
        chain_name: "main".to_owned(),
        sapling_activation_height: 152855,
        consensus_branch_id: format!("{:08x}", branch),
        block_height: height,
    }
}

/// Endpoints whose compact-block cache is as current as their node.
fn probes(entries: Vec<(&str, Result<ServerInfo, &str>)>) -> Vec<(String, Result<AdmissionProbe, String>)> {
    entries
        .into_iter()
        .map(|(server, probe)| {
            let probe = probe.map_err(str::to_owned).map(|info| AdmissionProbe {
                cache_height: Ok(info.block_height),
                info,
            });
            (server.to_owned(), probe)
        })
        .collect()
}

/// An endpoint whose two heights come from different RPCs and disagree.
fn probe_with_cache(info: ServerInfo, cache_height: Result<u64, &str>) -> Result<AdmissionProbe, String> {
    Ok(AdmissionProbe {
        info,
        cache_height: cache_height.map_err(str::to_owned),
    })
}

fn fresh_wallet() -> WalletBranchState { WalletBranchState::default() }

fn scanned_wallet(recorded: u32) -> WalletBranchState {
    WalletBranchState {
        has_scanned_state: true,
        recorded: Some(recorded),
    }
}

// ---------------------------------------------------------------------------------------------
// T39.11.f -- endpoint admission
// ---------------------------------------------------------------------------------------------

#[test]
fn a_different_network_or_sapling_height_excludes_the_endpoint() {
    let policy = AdmissionPolicy::from_params(&arrr_params());
    let mut other_network = info(IRONWOOD_BRANCH, ARRR_TIP);
    other_network.chain_name = "test".to_owned();
    let mut other_sapling = info(IRONWOOD_BRANCH, ARRR_TIP);
    other_sapling.sapling_activation_height = 1;

    let outcome = decide_admission(
        probes(vec![
            ("net", Ok(other_network)),
            ("sapling", Ok(other_sapling)),
            ("a", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
            ("b", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
        ]),
        &policy,
        &fresh_wallet(),
    )
    .unwrap();

    assert_eq!(outcome.admitted, vec!["a", "b"]);
    assert!(matches!(
        outcome.excluded.iter().find(|(s, _)| s == "net"),
        Some((_, ExclusionReason::NetworkMismatch { .. }))
    ));
    assert!(matches!(
        outcome.excluded.iter().find(|(s, _)| s == "sapling"),
        Some((_, ExclusionReason::SaplingActivationMismatch { .. }))
    ));
}

/// The inversion case R39.11.7a exists for. ARRR's published configuration does not declare the
/// Ironwood upgrade, so the branch the *configuration* derives at today's tip is the pre-upgrade
/// Sapling value. A check that compares each endpoint with that expectation would admit the stale
/// fork and exclude every healthy endpoint.
#[test]
fn an_undeclared_upgrade_does_not_make_the_stale_fork_the_expected_chain() {
    let params = arrr_params();
    let policy = AdmissionPolicy::from_params(&params);

    // The naive local expectation really is the pre-upgrade value at the tip ...
    assert_eq!(
        u32::from(BranchId::for_height(&params, BlockHeight::from_u32(ARRR_TIP as u32))),
        SAPLING_BRANCH
    );
    // ... which is exactly why the configuration must decline to judge at that height.
    assert_eq!(policy.schedule.expected_at(ARRR_TIP), None);

    // Five endpoints on the healthy chain, three of cipig's on the stale fork (some of them with a
    // *higher* reported tip than the healthy ones).
    let mut entries = Vec::new();
    for healthy in ["h1", "h2", "h3", "h4", "h5"] {
        entries.push((healthy, Ok(info(IRONWOOD_BRANCH, ARRR_TIP))));
    }
    for stale in ["s1", "s2", "s3"] {
        entries.push((stale, Ok(info(SAPLING_BRANCH, ARRR_TIP + 10))));
    }
    let outcome = decide_admission(probes(entries), &policy, &fresh_wallet()).unwrap();

    // The assertion the step is built around: the healthy endpoints are admitted and the stale fork
    // is excluded -- never the other way round.
    assert_eq!(outcome.admitted, vec!["h1", "h2", "h3", "h4", "h5"]);
    assert_eq!(outcome.excluded.len(), 3);
    assert!(outcome.excluded.iter().all(|(server, reason)| server.starts_with('s')
        && matches!(reason, ExclusionReason::OutvotedBranch { majority, .. } if *majority == IRONWOOD_BRANCH)));
    assert_eq!(outcome.branch_to_record, Some(IRONWOOD_BRANCH));
}

/// Declaring the Ironwood height binds `Nu6_3` (Step E), so the configuration now determines the
/// branch at every height -- and determines it correctly on both sides of the height: Sapling's below,
/// Ironwood's from it. The inversion this guards against is a determination that is right below the
/// height and wrong above it; a configuration that declares *no* height must still decline to judge.
#[test]
fn carrying_the_ironwood_height_makes_the_expectation_follow_it_on_both_sides() {
    let mut params = serde_json::to_value(arrr_params()).unwrap();
    params["ironwood_activation_height"] = json!(4_161_185);
    let params: ZcoinConsensusParams = serde_json::from_value(params).unwrap();
    assert_eq!(params.ironwood_activation_height(), Some(4_161_185));
    let policy = AdmissionPolicy::from_params(&params);
    assert_eq!(policy.schedule.expected_at(4_161_184), Some(SAPLING_BRANCH));
    assert_eq!(policy.schedule.expected_at(4_161_185), Some(IRONWOOD_BRANCH));
    assert_eq!(policy.schedule.expected_at(ARRR_TIP), Some(IRONWOOD_BRANCH));

    // Without a declared height nothing is judged at the tip.
    let undeclared = AdmissionPolicy::from_params(&arrr_params());
    assert_eq!(undeclared.schedule.expected_at(ARRR_TIP), None);
}

/// A height *discovered* after the policy was built reaches the build through the shared parameters
/// but cannot re-arm the policy: its horizon was fixed when the upgrade was undeclared, so it keeps
/// declining to judge. That is the safe direction -- a late-learned height must never be able to
/// exclude the healthy endpoints it was learned from.
#[test]
fn a_discovered_height_does_not_re_arm_a_policy_built_before_it() {
    let params = arrr_params();
    let policy = AdmissionPolicy::from_params(&params);
    params.record_discovered_ironwood_height(4_161_185);
    assert_eq!(
        params.activation_height(NetworkUpgrade::Nu6_3),
        Some(BlockHeight::from_u32(4_161_185))
    );
    assert_eq!(policy.schedule.expected_at(ARRR_TIP), None);
}

#[test]
fn where_the_configuration_determines_the_branch_a_mismatch_excludes() {
    let policy = AdmissionPolicy::from_params(&canopy_params());
    let canopy = u32::from(BranchId::Canopy);
    let heartwood = u32::from(BranchId::Heartwood);
    // Below the horizon (the Canopy height) the configuration is authoritative.
    assert_eq!(policy.schedule.expected_at(450), Some(heartwood));

    let mut right = info(heartwood, 450);
    right.sapling_activation_height = 200;
    let mut wrong = info(canopy, 450);
    wrong.sapling_activation_height = 200;
    let outcome = decide_admission(
        probes(vec![("right", Ok(right)), ("wrong", Ok(wrong))]),
        &policy,
        &fresh_wallet(),
    )
    .unwrap();
    assert_eq!(outcome.admitted, vec!["right"]);
    assert!(matches!(
        outcome.excluded[0].1,
        ExclusionReason::ConfigBranchMismatch { reported, expected, .. } if reported == canopy && expected == heartwood
    ));
    // Determined by the configuration: nothing to record, no majority needed.
    assert_eq!(outcome.branch_to_record, None);
}

/// A wallet whose scanned state follows one chain admits only that partition, and an endpoint of
/// another partition is excluded however high its tip is. This is what stops the wallet rewinding
/// ~99 blocks and following a stale fork's chain.
#[test]
fn a_wallet_with_scanned_state_stays_on_its_recorded_branch() {
    let policy = AdmissionPolicy::from_params(&arrr_params());
    let outcome = decide_admission(
        probes(vec![
            ("fork", Ok(info(SAPLING_BRANCH, ARRR_TIP + 5_000))),
            ("mine", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
        ]),
        &policy,
        &scanned_wallet(IRONWOOD_BRANCH),
    )
    .unwrap();
    assert_eq!(outcome.admitted, vec!["mine"]);
    assert!(matches!(
        outcome.excluded[0].1,
        ExclusionReason::OutsideWalletBranch { reported, bound }
            if reported == SAPLING_BRANCH && bound == IRONWOOD_BRANCH
    ));
    // The binding is already recorded; it is never rewritten by a later decision.
    assert_eq!(outcome.branch_to_record, None);

    // A single endpoint is enough when the wallet already knows its chain.
    assert!(decide_admission(
        probes(vec![("only", Ok(info(IRONWOOD_BRANCH, ARRR_TIP)))]),
        &policy,
        &scanned_wallet(IRONWOOD_BRANCH),
    )
    .is_ok());

    // And if every endpoint is on another branch the wallet stops rather than switching.
    let err = decide_admission(
        probes(vec![("fork", Ok(info(SAPLING_BRANCH, ARRR_TIP)))]),
        &policy,
        &scanned_wallet(IRONWOOD_BRANCH),
    )
    .unwrap_err();
    assert!(matches!(err, LightwalletdError::AllExcluded(_)), "{err:?}");
}

#[test]
fn a_fresh_wallet_needs_a_strict_majority_and_never_a_single_voice() {
    let policy = AdmissionPolicy::from_params(&arrr_params());

    // One reachable endpoint: no partition holds a majority, and every observed identifier is
    // reported.
    let err = decide_admission(
        probes(vec![("only", Ok(info(IRONWOOD_BRANCH, ARRR_TIP)))]),
        &policy,
        &fresh_wallet(),
    )
    .unwrap_err();
    match err {
        LightwalletdError::NoBranchMajority(observed) => assert!(observed.contains("37a5165b x1"), "{observed}"),
        other => panic!("{other:?}"),
    }

    // A tie.
    let err = decide_admission(
        probes(vec![
            ("a", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
            ("b", Ok(info(SAPLING_BRANCH, ARRR_TIP))),
        ]),
        &policy,
        &fresh_wallet(),
    )
    .unwrap_err();
    match err {
        LightwalletdError::NoBranchMajority(observed) => {
            assert!(
                observed.contains("37a5165b x1") && observed.contains("76b809bb x1"),
                "{observed}"
            )
        },
        other => panic!("{other:?}"),
    }

    // A wallet with scanned state but no recorded identifier (it predates the binding) is decided
    // by majority and gets its identifier recorded.
    let legacy = WalletBranchState {
        has_scanned_state: true,
        recorded: None,
    };
    let outcome = decide_admission(
        probes(vec![
            ("a", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
            ("b", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
            ("c", Ok(info(SAPLING_BRANCH, ARRR_TIP))),
        ]),
        &policy,
        &legacy,
    )
    .unwrap();
    assert_eq!(outcome.admitted, vec!["a", "b"]);
    assert_eq!(outcome.branch_to_record, Some(IRONWOOD_BRANCH));
}

#[test]
fn unreachable_and_excluded_endpoint_sets_fail_with_different_errors() {
    let policy = AdmissionPolicy::from_params(&arrr_params());
    let unreachable = decide_admission(
        probes(vec![("a", Err("connection refused")), ("b", Err("timed out"))]),
        &policy,
        &fresh_wallet(),
    )
    .unwrap_err();
    assert!(
        matches!(unreachable, LightwalletdError::AllUnreachable(_)),
        "{unreachable:?}"
    );

    let mut other_network = info(IRONWOOD_BRANCH, ARRR_TIP);
    other_network.chain_name = "test".to_owned();
    let excluded = decide_admission(
        probes(vec![("a", Ok(other_network)), ("b", Err("timed out"))]),
        &policy,
        &fresh_wallet(),
    )
    .unwrap_err();
    assert!(matches!(excluded, LightwalletdError::AllExcluded(_)), "{excluded:?}");

    assert_eq!(
        decide_admission(Vec::new(), &policy, &fresh_wallet()).unwrap_err(),
        LightwalletdError::NoEndpoints
    );
}

#[test]
fn branch_identifiers_parse_as_the_service_sends_them() {
    assert_eq!(parse_branch_id("76b809bb"), Some(SAPLING_BRANCH));
    assert_eq!(parse_branch_id("0x37a5165b"), Some(IRONWOOD_BRANCH));
    assert_eq!(parse_branch_id(""), None);
    assert_eq!(parse_branch_id("not hex"), None);
    assert_eq!(parse_branch_id("1ffffffff"), None);
}

/// R39.11.4i(e): the node's no-address-index answer is its own condition, whatever the status code;
/// any other service answer stays a serve failure.
#[test]
fn status_error_classifies_the_no_address_index_message_apart_from_a_service_error() {
    let refused = status_error(tonic::Status::unknown("-5: No information available for address"));
    assert_eq!(
        refused,
        EndpointError::NoAddressIndex("Unknown error: -5: No information available for address".to_owned())
    );
    assert_eq!(
        refused.to_string(),
        "the server's node keeps no address index: Unknown error: -5: No information available for address"
    );
    assert_eq!(
        status_error(tonic::Status::internal("-5: NO INFORMATION AVAILABLE FOR ADDRESS")),
        EndpointError::NoAddressIndex("Internal error: -5: NO INFORMATION AVAILABLE FOR ADDRESS".to_owned())
    );
    assert!(matches!(
        status_error(tonic::Status::unknown("something else")),
        EndpointError::Service(_)
    ));
    // It ends a read instead of being bisected; a service error is bisected.
    assert!(!WindowError::from(&refused).serve_failure);
    assert!(WindowError::from(&status_error(tonic::Status::unknown("something else"))).serve_failure);
}

// ---------------------------------------------------------------------------------------------
// A scripted transport
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub(crate) struct Script {
    pub(crate) info: Option<Result<ServerInfo, EndpointError>>,
    /// What the first reads of `GetLightdInfo` fail with, one each, before `info` answers.
    pub(crate) info_failures: VecDeque<EndpointError>,
    /// What `GetLatestBlock` answers to admission; follows the info height when unset.
    pub(crate) cache: Option<Result<u64, EndpointError>>,
    pub(crate) tips: VecDeque<Result<u64, EndpointError>>,
    /// What `GetLatestBlock` answers once `tips` has run dry, instead of failing as unscripted. Lets a
    /// fixture hold the chain at a height for as many reads as the code under test makes.
    pub(crate) tip_floor: Option<u64>,
    /// Set as `tip_floor` the moment a broadcast is accepted: the chain mines the transaction.
    pub(crate) tip_after_send: Option<u64>,
    pub(crate) transaction: Option<Result<RawTx, EndpointError>>,
    /// Set as `transaction` the moment a broadcast is accepted: the endpoint shows the transaction from then on.
    pub(crate) transaction_after_send: Option<Result<RawTx, EndpointError>>,
    pub(crate) send: Option<Result<Option<String>, EndpointError>>,
    /// How long a broadcast takes to be answered, to widen a race around it.
    pub(crate) send_delay: Option<std::time::Duration>,
    pub(crate) balance: Option<Result<i64, EndpointError>>,
    /// The transparent-history rows every address query answers with, those mined inside the asked window.
    pub(crate) history: Vec<RawTx>,
    /// How long a transparent-history request takes to be answered.
    pub(crate) history_delay: Option<std::time::Duration>,
    /// What every transparent-address read (history, unspent listing) fails with, when set: an endpoint
    /// whose node keeps no address index answers each of them with the same rejection.
    pub(crate) address_error: Option<EndpointError>,
    /// The block hash `GetBlock` answers per height; a height not listed is unscripted.
    pub(crate) block_hashes: HashMap<u64, [u8; 32]>,
    /// Added to the time of every block this endpoint serves, so two endpoints can have different clocks.
    pub(crate) block_time_offset: u32,
    /// `GetLightdInfo` never answers, as an endpoint that holds the request.
    pub(crate) info_hold: bool,
    /// How long `GetLightdInfo` takes to be answered.
    pub(crate) info_delay: Option<std::time::Duration>,
    /// `GetLatestBlock` never answers an operation or a readiness probe.
    pub(crate) tip_hold: bool,
    /// The compact block `GetBlockRange` streams per height; a height not listed is left out of the stream.
    pub(crate) blocks: HashMap<u64, BlockListing>,
    /// `GetBlockRange` fails with this, when set.
    pub(crate) block_range_error: Option<EndpointError>,
    /// The transaction `GetTransaction` answers per identifier (internal byte order), before `transaction` is
    /// consulted.
    pub(crate) transactions: HashMap<[u8; 32], Result<RawTx, EndpointError>>,
    /// How long a `GetTransaction` or a `GetBlockRange` takes to be answered.
    pub(crate) walk_delay: Option<std::time::Duration>,
}

/// Called with the bytes of every broadcast, before the scripted answer is returned.
pub(crate) type SendObserver = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Called on every `GetLightdInfo`, before the scripted answer is returned.
pub(crate) type InfoObserver = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
pub(crate) struct FakeTransport {
    pub(crate) scripts: Mutex<HashMap<String, Script>>,
    pub(crate) calls: Mutex<Vec<(String, &'static str)>>,
    last_balance_request: Mutex<Option<Vec<String>>>,
    last_txid: Mutex<Option<[u8; 32]>>,
    /// The bytes handed to `send_transaction`, accepted or not, in call order.
    pub(crate) sent: Mutex<Vec<Vec<u8>>>,
    pub(crate) on_send: Mutex<Option<SendObserver>>,
    pub(crate) on_info: Mutex<Option<InfoObserver>>,
    /// The `GetBlockRange` requests, in call order: server, first height, last height.
    pub(crate) block_ranges: Mutex<Vec<(String, u64, u64)>>,
    /// The `GetTransaction` requests, in call order: server, identifier in internal byte order.
    pub(crate) asked_txids: Mutex<Vec<(String, [u8; 32])>>,
}

impl fmt::Debug for FakeTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("FakeTransport") }
}

impl FakeTransport {
    pub(crate) fn serve(&self, server: &str, script: Script) { self.scripts.lock().insert(server.to_owned(), script); }

    fn record(&self, server: &str, method: &'static str) { self.calls.lock().push((server.to_owned(), method)); }

    pub(crate) fn called(&self, server: &str, method: &'static str) -> usize {
        self.calls
            .lock()
            .iter()
            .filter(|(s, m)| s == server && *m == method)
            .count()
    }

    fn unscripted() -> EndpointError { EndpointError::Transport(FailureReason::Unreachable, "not scripted".to_owned()) }
}

#[async_trait]
impl LightwalletdTransport for FakeTransport {
    async fn light_info(&self, server: &str) -> Result<ServerInfo, EndpointError> {
        self.record(server, "info");
        if self.scripts.lock().get(server).is_some_and(|s| s.info_hold) {
            std::future::pending::<()>().await;
        }
        let delay = self.scripts.lock().get(server).and_then(|s| s.info_delay);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let observer = self.on_info.lock().clone();
        if let Some(observer) = observer {
            observer();
        }
        if let Some(failure) = self
            .scripts
            .lock()
            .get_mut(server)
            .and_then(|s| s.info_failures.pop_front())
        {
            return Err(failure);
        }
        self.scripts
            .lock()
            .get(server)
            .and_then(|s| s.info.clone())
            .unwrap_or_else(|| Err(Self::unscripted()))
    }

    async fn cache_height(&self, server: &str) -> Result<u64, EndpointError> {
        self.record(server, "cache");
        let scripts = self.scripts.lock();
        let script = scripts.get(server);
        match script.and_then(|s| s.cache.clone()) {
            Some(cache) => cache,
            None => match script.and_then(|s| s.info.clone()) {
                Some(Ok(info)) => Ok(info.block_height),
                _ => Err(Self::unscripted()),
            },
        }
    }

    async fn latest_block(&self, server: &str) -> Result<u64, EndpointError> {
        self.record(server, "tip");
        if self.scripts.lock().get(server).is_some_and(|s| s.tip_hold) {
            std::future::pending::<()>().await;
        }
        self.scripts
            .lock()
            .get_mut(server)
            .and_then(|s| s.tips.pop_front().or_else(|| s.tip_floor.map(Ok)))
            .unwrap_or_else(|| Err(Self::unscripted()))
    }

    async fn block_time(&self, server: &str, height: u64) -> Result<u32, EndpointError> {
        self.record(server, "time");
        let offset = self.scripts.lock().get(server).map_or(0, |s| s.block_time_offset);
        Ok(1_000 + height as u32 + offset)
    }

    async fn block_hash(&self, server: &str, height: u64) -> Result<[u8; 32], EndpointError> {
        self.record(server, "block");
        self.scripts
            .lock()
            .get(server)
            .and_then(|s| s.block_hashes.get(&height).copied())
            .ok_or_else(Self::unscripted)
    }

    async fn transaction(&self, server: &str, txid: [u8; 32]) -> Result<RawTx, EndpointError> {
        self.record(server, "tx");
        *self.last_txid.lock() = Some(txid);
        self.asked_txids.lock().push((server.to_owned(), txid));
        let delay = self.scripts.lock().get(server).and_then(|s| s.walk_delay);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        self.scripts
            .lock()
            .get(server)
            .and_then(|s| s.transactions.get(&txid).cloned().or_else(|| s.transaction.clone()))
            .unwrap_or_else(|| Err(Self::unscripted()))
    }

    async fn block_range(&self, server: &str, start: u64, end: u64) -> Result<Vec<BlockListing>, EndpointError> {
        self.record(server, "range");
        self.block_ranges.lock().push((server.to_owned(), start, end));
        let delay = self.scripts.lock().get(server).and_then(|s| s.walk_delay);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let scripts = self.scripts.lock();
        let script = scripts.get(server).ok_or_else(Self::unscripted)?;
        if let Some(error) = &script.block_range_error {
            return Err(error.clone());
        }
        Ok((start..=end).filter_map(|h| script.blocks.get(&h).cloned()).collect())
    }

    async fn send_transaction(&self, server: &str, data: Vec<u8>) -> Result<Option<String>, EndpointError> {
        self.record(server, "send");
        let observer = self.on_send.lock().clone();
        if let Some(observer) = observer {
            observer(&data);
        }
        self.sent.lock().push(data);
        let (delay, answer) = {
            let scripts = self.scripts.lock();
            let script = scripts.get(server);
            (
                script.and_then(|s| s.send_delay),
                script
                    .and_then(|s| s.send.clone())
                    .unwrap_or_else(|| Err(Self::unscripted())),
            )
        };
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        if answer.is_ok() {
            if let Some(script) = self.scripts.lock().get_mut(server) {
                if let Some(tip) = script.tip_after_send {
                    script.tip_floor = Some(tip);
                }
                if let Some(transaction) = script.transaction_after_send.clone() {
                    script.transaction = Some(transaction);
                }
            }
        }
        answer
    }

    async fn taddr_balance(&self, server: &str, addresses: Vec<String>) -> Result<i64, EndpointError> {
        self.record(server, "balance");
        *self.last_balance_request.lock() = Some(addresses);
        self.scripts
            .lock()
            .get(server)
            .and_then(|s| s.balance.clone())
            .unwrap_or_else(|| Err(Self::unscripted()))
    }

    async fn taddr_txids(&self, server: &str, _address: &str, start: u64, end: u64) -> WindowRead {
        self.record(server, "history");
        let delay = self.scripts.lock().get(server).and_then(|s| s.history_delay);
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        let refused = self.scripts.lock().get(server).and_then(|s| s.address_error.clone());
        if let Some(error) = refused {
            return WindowRead {
                txs: Vec::new(),
                error: Some(WindowError::from(&error)),
            };
        }
        let txs = self
            .scripts
            .lock()
            .get(server)
            .map(|s| {
                s.history
                    .iter()
                    .filter(|t| t.height.map_or(false, |h| (start..=end).contains(&h)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        WindowRead { txs, error: None }
    }

    async fn address_utxos(&self, server: &str, _address: &str) -> Result<Vec<TransparentUtxo>, EndpointError> {
        self.record(server, "utxos");
        match self.scripts.lock().get(server).and_then(|s| s.address_error.clone()) {
            Some(error) => Err(error),
            None => Ok(Vec::new()),
        }
    }
}

/// How far a stub that speaks HTTP/2 by hand serves each connection before it closes it.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ClosesAfter {
    TheConnect,
    TheRequest,
    /// The head of a successful answer, without a message and without its end.
    TheAnswerBegan,
    /// That head and a reset of the stream with `INTERNAL_ERROR`.
    AStreamReset,
    /// That head and a message that cannot be decoded.
    AnUnreadableMessage,
    /// A complete successful answer without a message.
    AnEmptyAnswer,
}

/// A stub that closes every connection after `stage`, and its URL.
pub(crate) async fn closing_stub(stage: ClosesAfter) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const SETTINGS: [u8; 9] = [0, 0, 0, 4, 0, 0, 0, 0, 0];
    /// `HEADERS` of stream 1: `:status 200`, `content-type: application/grpc`.
    const HEAD: &[u8] = b"\x00\x00\x13\x01\x04\x00\x00\x00\x01\x88\x5f\x10application/grpc";
    /// `RST_STREAM` of stream 1: `INTERNAL_ERROR`.
    const RESET: &[u8] = b"\x00\x00\x04\x03\x00\x00\x00\x00\x01\x00\x00\x00\x02";
    /// `DATA` of stream 1: a message of one byte that is no protobuf field.
    const UNREADABLE: &[u8] = b"\x00\x00\x06\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x01\xff";
    /// The last `HEADERS` of stream 1: `grpc-status: 0`.
    const END: &[u8] = b"\x00\x00\x0f\x01\x05\x00\x00\x00\x01\x00\x0bgrpc-status\x010";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stub = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            if matches!(stage, ClosesAfter::TheConnect) {
                continue;
            }
            let _ = stream.write_all(&SETTINGS).await;
            // The request has arrived once a pause follows the bytes read.
            let mut buffer = [0; 4096];
            while let Ok(Ok(1..)) = tokio::time::timeout(Duration::from_millis(200), stream.read(&mut buffer)).await {}
            let answer: &[&[u8]] = match stage {
                ClosesAfter::TheConnect | ClosesAfter::TheRequest => continue,
                ClosesAfter::TheAnswerBegan => &[HEAD],
                ClosesAfter::AStreamReset => &[HEAD, RESET],
                ClosesAfter::AnUnreadableMessage => &[HEAD, UNREADABLE],
                ClosesAfter::AnEmptyAnswer => &[HEAD, END],
            };
            let _ = stream.write_all(&answer.concat()).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    (url, stub)
}

pub(crate) fn backend_over(transport: &Arc<FakeTransport>, servers: &[&str]) -> LightwalletdBackend {
    LightwalletdBackend::new(
        transport.clone(),
        servers.iter().map(|s| (*s).to_owned()).collect(),
        AdmissionPolicy::from_params(&arrr_params()),
        test_addressing(),
    )
}

pub(crate) fn healthy(tips: &[u64]) -> Script {
    Script {
        info: Some(Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
        tips: tips.iter().map(|t| Ok(*t)).collect(),
        ..Script::default()
    }
}

fn stale_fork() -> Script {
    Script {
        info: Some(Ok(info(SAPLING_BRANCH, ARRR_TIP + 5_000))),
        tips: VecDeque::from([Ok(ARRR_TIP + 5_000)]),
        ..Script::default()
    }
}

#[tokio::test]
async fn an_excluded_endpoint_is_never_asked_for_anything() {
    let transport = Arc::new(FakeTransport::default());
    transport.serve("fork", stale_fork());
    transport.serve("a", healthy(&[ARRR_TIP]));
    transport.serve("b", healthy(&[ARRR_TIP]));
    let backend = backend_over(&transport, &["fork", "a", "b"]);

    assert_eq!(backend.chain_tip().await.unwrap(), ARRR_TIP);
    assert_eq!(
        transport.called("fork", "tip"),
        0,
        "an off-branch endpoint must not be used"
    );
    assert_eq!(backend.excluded_endpoints().len(), 1);
    assert_eq!(backend.excluded_endpoints()[0].0, "https://fork");
}

/// D39.11.g: an endpoint can pass admission and still fail the method that is actually needed.
#[tokio::test]
async fn an_admitted_endpoint_that_fails_the_needed_method_is_skipped() {
    let transport = Arc::new(FakeTransport::default());
    let mut broken = healthy(&[]);
    broken.tips = VecDeque::from([Err(EndpointError::Service("502 Bad Gateway".to_owned()))]);
    transport.serve("broken", broken);
    transport.serve("good", healthy(&[ARRR_TIP]));
    let backend = backend_over(&transport, &["broken", "good"]);

    assert_eq!(backend.chain_tip().await.unwrap(), ARRR_TIP);
    assert_eq!(transport.called("broken", "tip"), 1);
    assert_eq!(transport.called("good", "tip"), 1);
}

/// T39.11.i: a lagging read neither lowers the coin's height nor is reported as it.
#[tokio::test]
async fn the_reported_height_never_goes_backwards() {
    let transport = Arc::new(FakeTransport::default());
    transport.serve("a", healthy(&[ARRR_TIP, ARRR_TIP - 7, ARRR_TIP + 1]));
    transport.serve("b", healthy(&[]));
    let backend = backend_over(&transport, &["a", "b"]);

    assert_eq!(backend.chain_tip().await.unwrap(), ARRR_TIP);
    let lagging = backend.fresh_tip().await.unwrap();
    assert_eq!(lagging, FreshTip {
        read: ARRR_TIP - 7,
        highest_before: ARRR_TIP
    });
    assert_eq!(lagging.monotonic(), ARRR_TIP);
    assert_eq!(backend.chain_tip().await.unwrap(), ARRR_TIP + 1);
}

/// T39.11.c / T39.11.d: a failing tip read is an error, never a fallback value.
#[tokio::test]
async fn a_failed_tip_read_is_an_error_and_not_a_default() {
    let transport = Arc::new(FakeTransport::default());
    transport.serve("a", healthy(&[]));
    let backend = backend_over(&transport, &["a"]);
    let err = backend.fresh_tip().await.unwrap_err();
    // (a single endpoint cannot be admitted by majority on a fresh wallet, so the failure is the
    // admission one; with a recorded branch it is the read itself)
    assert!(matches!(err, LightwalletdError::NoBranchMajority(_)), "{err:?}");

    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    backend.bind_wallet(Arc::new(Bound));
    let err = backend.fresh_tip().await.unwrap_err();
    assert!(
        matches!(err, LightwalletdError::AllFailed {
            op: "GetLatestBlock",
            ..
        }),
        "{err:?}"
    );
}

#[tokio::test]
async fn a_rejected_broadcast_is_reported_and_not_retried_elsewhere() {
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    let transport = Arc::new(FakeTransport::default());
    let mut first = healthy(&[]);
    first.send = Some(Err(EndpointError::Rejected {
        code: -26,
        message: "tx-expiring-soon".to_owned(),
    }));
    let mut second = healthy(&[]);
    second.send = Some(Ok(None));
    transport.serve("first", first);
    transport.serve("second", second);
    let backend = backend_over(&transport, &["first", "second"]);
    backend.bind_wallet(Arc::new(Bound));

    let err = backend.send_transaction(vec![1, 2, 3]).await.unwrap_err();
    assert_eq!(err, LightwalletdError::BroadcastRejected {
        endpoint: "https://first".to_owned(),
        code: -26,
        message: "tx-expiring-soon".to_owned()
    });
    assert_eq!(
        transport.called("second", "send"),
        0,
        "a consensus rejection is not retried"
    );
}

#[tokio::test]
async fn a_transport_failure_on_broadcast_does_move_on_to_the_next_endpoint() {
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    let transport = Arc::new(FakeTransport::default());
    let mut first = healthy(&[]);
    first.send = Some(Err(EndpointError::Transport(
        FailureReason::Unreachable,
        "reset".to_owned(),
    )));
    let mut second = healthy(&[]);
    second.send = Some(Ok(None));
    transport.serve("first", first);
    transport.serve("second", second);
    let backend = backend_over(&transport, &["first", "second"]);
    backend.bind_wallet(Arc::new(Bound));

    backend.send_transaction(vec![1]).await.unwrap();
    assert_eq!(transport.called("second", "send"), 1);
}

/// CRD ch.39 T39.6.5a (R39.8.0bb): the identifier `send_raw_transaction` computes from the bytes -- the
/// service's answer may carry the accepted identifier; the identifier returned comes from the bytes -- is
/// the chain's, for a mainnet transaction that carries Ironwood actions, and the bytes reach the transport
/// unchanged.
#[tokio::test]
async fn t39_6_5a_send_raw_transaction_names_a_mainnet_ironwood_transaction_by_the_chain_identifier() {
    use crate::utxo::rpc_clients::UtxoRpcClientOps;
    use crate::z_coin::z_ironwood_read_tests::{DEPOSIT, WITHDRAW};
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    for recorded in [&WITHDRAW, &DEPOSIT] {
        let transport = Arc::new(FakeTransport::default());
        let mut script = healthy(&[]);
        script.send = Some(Ok(None));
        transport.serve("only", script);
        let backend = backend_over(&transport, &["only"]);
        backend.bind_wallet(Arc::new(Bound));
        let client = LightwalletdClient(Arc::new(backend));

        let bytes = recorded.bytes();
        let txid = client
            .send_raw_transaction(BytesJson::from(bytes.clone()))
            .compat()
            .await
            .unwrap();
        assert_eq!(hex::encode(txid.0), recorded.txid_display);
        assert_eq!(*transport.sent.lock(), vec![bytes]);
    }
}

/// A client over one fake endpoint `only` whose broadcast answers `send` and whose transaction lookup answers
/// `lookup`.
fn client_answering(
    send: Result<Option<String>, EndpointError>,
    lookup: Option<Result<RawTx, EndpointError>>,
) -> (LightwalletdClient, Arc<FakeTransport>) {
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    let transport = Arc::new(FakeTransport::default());
    let mut script = healthy(&[]);
    script.send = Some(send);
    script.transaction = lookup;
    transport.serve("only", script);
    let backend = backend_over(&transport, &["only"]);
    backend.bind_wallet(Arc::new(Bound));
    (LightwalletdClient(Arc::new(backend)), transport)
}

/// CRD ch.51 T47, light-wallet server: the typed send answers what the plain send answers, and tells a refusal of
/// the service apart from a transport failure and a "not found" answer, which are not refusals.
#[tokio::test]
async fn t51_t47_the_typed_send_tells_a_refusal_and_answers_as_the_plain_send() {
    use crate::utxo::rpc_clients::UtxoRpcClientOps;
    use crate::z_coin::z_ironwood_read_tests::WITHDRAW;
    let rejected = EndpointError::Rejected {
        code: -26,
        message: "bad-txns-inputs-spent".to_owned(),
    };
    for (send, refused) in [
        (Ok(None), false),
        (Err(rejected), true),
        (
            Err(EndpointError::Transport(FailureReason::Unreachable, "reset".to_owned())),
            false,
        ),
        (Err(EndpointError::NotFound("gone".to_owned())), false),
    ] {
        let bytes = BytesJson::from(WITHDRAW.bytes());
        let (client, _) = client_answering(send.clone(), None);
        let (typed, typed_refused) = client.send_raw_transaction_typed(bytes.clone()).await;
        let (client, _) = client_answering(send.clone(), None);
        let plain = client.send_raw_transaction(bytes).compat().await;
        assert_eq!(typed_refused, refused, "{send:?}");
        assert_eq!(
            typed.map_err(|e| e.to_string()),
            plain.map_err(|e| e.to_string()),
            "{send:?}"
        );
    }
}

/// CRD ch.51 T49 item 4, light-wallet server: a second broadcast of recorded bytes that is taken is `Accepted`; one
/// that is refused asks for the transaction by its id, and it is known only when the server answers it; any other
/// failure is not known.
#[tokio::test]
async fn t51_t49_a_refused_second_broadcast_asks_the_server_for_the_transaction() {
    use crate::broadcast_watch::RecordedRebroadcast;
    use crate::z_coin::z_ironwood_read_tests::WITHDRAW;
    let rejected = || {
        Err(EndpointError::Rejected {
            code: 18,
            message: "txn-already-known".to_owned(),
        })
    };
    let found = Some(Ok(RawTx {
        data: WITHDRAW.bytes(),
        height: Some(ARRR_TIP - 2),
    }));

    let (client, transport) = client_answering(Ok(None), None);
    assert_eq!(
        client.rebroadcast_recorded(WITHDRAW.bytes()).await,
        RecordedRebroadcast::Accepted
    );
    assert_eq!(*transport.sent.lock(), vec![WITHDRAW.bytes()]);
    assert_eq!(transport.called("only", "tx"), 0);

    let (client, transport) = client_answering(rejected(), found);
    match client.rebroadcast_recorded(WITHDRAW.bytes()).await {
        RecordedRebroadcast::Refused { text, known_to_server } => {
            assert!(known_to_server);
            assert!(text.contains("txn-already-known"), "{text}");
        },
        other => panic!("{other:?}"),
    }
    assert_eq!(transport.called("only", "tx"), 1);

    let (client, _) = client_answering(rejected(), Some(Err(EndpointError::NotFound("no".to_owned()))));
    assert!(matches!(
        client.rebroadcast_recorded(WITHDRAW.bytes()).await,
        RecordedRebroadcast::Refused {
            known_to_server: false,
            ..
        }
    ));

    let (client, transport) = client_answering(
        Err(EndpointError::Transport(FailureReason::Unreachable, "reset".to_owned())),
        None,
    );
    assert!(matches!(
        client.rebroadcast_recorded(WITHDRAW.bytes()).await,
        RecordedRebroadcast::Unknown(_)
    ));
    assert_eq!(transport.called("only", "tx"), 0);
}

/// The service puts the identifier the node accepted into the message of a successful answer; an empty message
/// means none was returned, and a non-zero code is a rejection.
#[test]
fn a_successful_send_answer_yields_the_returned_identifier_or_none() {
    let answer = |code: i32, message: &str| z_coin_grpc::SendResponse {
        error_code: code,
        error_message: message.to_owned(),
    };
    assert_eq!(accepted_identifier(answer(0, "ab12")), Ok(Some("ab12".to_owned())));
    assert_eq!(accepted_identifier(answer(0, " ab12\n")), Ok(Some("ab12".to_owned())));
    assert_eq!(accepted_identifier(answer(0, "\"ab12\"")), Ok(Some("ab12".to_owned())));
    assert_eq!(
        accepted_identifier(answer(0, " \"ab12\" ")),
        Ok(Some("ab12".to_owned()))
    );
    assert_eq!(accepted_identifier(answer(0, "\"\"")), Ok(None));
    assert_eq!(accepted_identifier(answer(0, "")), Ok(None));
    assert_eq!(accepted_identifier(answer(0, "  ")), Ok(None));
    assert_eq!(
        accepted_identifier(answer(-1, "bad")),
        Err(EndpointError::Rejected {
            code: -1,
            message: "bad".to_owned()
        })
    );
}

#[test]
fn the_returned_identifier_is_compared_with_the_local_one_ignoring_case_and_whitespace() {
    assert_eq!(returned_identifier_matches("ab12", None), None);
    assert_eq!(returned_identifier_matches("ab12", Some("AB12 ")), Some(true));
    assert_eq!(returned_identifier_matches("ab12", Some("cd34")), Some(false));
}

/// The backend hands back the identifier the server returned (here the fake transport, which does not strip
/// quotes; the stripping is `accepted_identifier`'s); `send_raw_transaction` still answers with the
/// locally computed identifier, whether the server returned the same one, another one or none.
#[tokio::test]
async fn send_raw_transaction_keeps_the_local_identifier_whatever_the_server_returns() {
    use crate::utxo::rpc_clients::UtxoRpcClientOps;
    use crate::z_coin::z_ironwood_read_tests::DEPOSIT;
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    let local = DEPOSIT.txid_display.to_owned();
    for returned in [
        Some(local.to_uppercase()),
        Some(format!("\"{}\"", local)),
        Some("00".repeat(32)),
        None,
    ] {
        let transport = Arc::new(FakeTransport::default());
        let mut script = healthy(&[]);
        script.send = Some(Ok(returned.clone()));
        transport.serve("only", script);
        let backend = backend_over(&transport, &["only"]);
        backend.bind_wallet(Arc::new(Bound));
        assert_eq!(backend.send_transaction(DEPOSIT.bytes()).await.unwrap(), returned);
        let client = LightwalletdClient(Arc::new(backend));

        let txid = client
            .send_raw_transaction(BytesJson::from(DEPOSIT.bytes()))
            .compat()
            .await
            .unwrap();
        assert_eq!(hex::encode(txid.0), local);
    }
}

// ---------------------------------------------------------------------------------------------
// T39.11.c -- one builder height
// ---------------------------------------------------------------------------------------------

#[test]
fn every_construction_path_derives_the_same_target_and_expiry_from_one_tip() {
    let tip = FreshTip {
        read: ARRR_TIP,
        highest_before: ARRR_TIP,
    };
    // The ordinary send path and the HTLC spend/refund path both call this one function, so one
    // injected tip gives both the same target height and therefore the same expiry height.
    let ordinary_send = builder_target_height(tip, ARRR_TIP).unwrap();
    let htlc_spend_or_refund = builder_target_height(tip, ARRR_TIP).unwrap();
    assert_eq!(ordinary_send, htlc_spend_or_refund);
    assert_eq!(u64::from(ordinary_send), ARRR_TIP + 1);
    assert_eq!(
        u64::from(ordinary_send) + u64::from(BUILDER_EXPIRY_DELTA),
        ARRR_TIP + 1 + 40
    );
}

#[test]
fn a_tip_more_than_the_expiry_delta_behind_what_was_observed_refuses_to_build() {
    let behind = FreshTip {
        read: ARRR_TIP - 6_000,
        highest_before: ARRR_TIP,
    };
    assert_eq!(
        builder_target_height(behind, ARRR_TIP).unwrap_err(),
        LightwalletdError::StaleTip {
            tip: ARRR_TIP - 6_000,
            observed: ARRR_TIP
        }
    );

    // The wallet's own scanned height corroborates too, even with no earlier tip read.
    let first_read = FreshTip {
        read: ARRR_TIP - 100,
        highest_before: 0,
    };
    assert!(matches!(
        builder_target_height(first_read, ARRR_TIP),
        Err(LightwalletdError::StaleTip { .. })
    ));

    // Within the delta it is ordinary propagation lag, and the height used does not go backwards.
    let lagging = FreshTip {
        read: ARRR_TIP - BUILDER_EXPIRY_DELTA as u64,
        highest_before: ARRR_TIP,
    };
    assert_eq!(u64::from(builder_target_height(lagging, 0).unwrap()), ARRR_TIP + 1);
}

// ---------------------------------------------------------------------------------------------
// T39.11.d -- confirmations and the uncorroborated expiry
// ---------------------------------------------------------------------------------------------

#[test]
fn confirmation_depth_is_derived_from_the_mined_height_and_the_tip() {
    assert_eq!(confirmation_depth(100, Some(100)), 1);
    assert_eq!(confirmation_depth(100, Some(91)), 10);
    assert_eq!(confirmation_depth(100, None), 0, "unmined");
    assert_eq!(confirmation_depth(100, Some(101)), 0, "above the tip");
    assert_eq!(confirmation_depth(100, Some(0)), 0);
}

#[tokio::test]
async fn an_unfetchable_transaction_past_its_expiry_is_not_declared_expired() {
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    let txid = H256Json::from([7u8; 32]);

    // The backend merely fails the lookup.
    let transport = Arc::new(FakeTransport::default());
    let mut failing = healthy(&[ARRR_TIP]);
    failing.transaction = Some(Err(EndpointError::Service("502".to_owned())));
    transport.serve("a", failing);
    let client = LightwalletdClient::new(
        transport.clone(),
        vec!["a".to_owned()],
        &arrr_params(),
        test_addressing(),
    );
    client.0.bind_wallet(Arc::new(Bound));
    let err = client
        .wait_for_confirmations(txid, (ARRR_TIP - 10) as u32, 1, u64::MAX, 1)
        .await
        .unwrap_err();
    assert!(err.contains("does not prove it expired"), "{err}");
    assert!(!err.contains("has expired"), "{err}");

    // The service explicitly answers "no such transaction": that is the corroborated expiry.
    let transport = Arc::new(FakeTransport::default());
    let mut missing = healthy(&[ARRR_TIP]);
    missing.transaction = Some(Err(EndpointError::NotFound("unknown txid".to_owned())));
    transport.serve("a", missing);
    let client = LightwalletdClient::new(
        transport.clone(),
        vec!["a".to_owned()],
        &arrr_params(),
        test_addressing(),
    );
    client.0.bind_wallet(Arc::new(Bound));
    let err = client
        .wait_for_confirmations(txid, (ARRR_TIP - 10) as u32, 1, u64::MAX, 1)
        .await
        .unwrap_err();
    assert!(err.contains("has expired"), "{err}");
}

#[tokio::test]
async fn a_confirmed_transaction_satisfies_the_wait_without_any_server_side_decode() {
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    let transport = Arc::new(FakeTransport::default());
    let mut script = healthy(&[ARRR_TIP]);
    script.transaction = Some(Ok(RawTx {
        data: vec![1, 2, 3],
        height: Some(ARRR_TIP - 2),
    }));
    transport.serve("a", script);
    let client = LightwalletdClient::new(transport, vec!["a".to_owned()], &arrr_params(), test_addressing());
    client.0.bind_wallet(Arc::new(Bound));
    client
        .wait_for_confirmations(H256Json::from([9u8; 32]), 0, 3, u64::MAX, 1)
        .await
        .unwrap();
}

/// R39.11.10a fixture: the highest observed tip is `HIGHEST_SEEN` and the following reads are the
/// scripted `fresh` ones; `tx` (when given) is the transaction the service returns.
const HIGHEST_SEEN: u64 = 110;

pub(crate) struct BoundBranch;
impl WalletBranchStore for BoundBranch {
    fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

    fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
}

fn client_after_highest_seen(
    fresh: &[u64],
    tx: Result<RawTx, EndpointError>,
) -> (Arc<FakeTransport>, LightwalletdClient) {
    let transport = Arc::new(FakeTransport::default());
    let mut script = healthy(&[HIGHEST_SEEN]);
    script.tips.extend(fresh.iter().map(|t| Ok(*t)));
    script.tip_floor = fresh.last().copied();
    script.transaction = Some(tx);
    transport.serve("a", script);
    let client = LightwalletdClient::new(
        transport.clone(),
        vec!["a".to_owned()],
        &arrr_params(),
        test_addressing(),
    );
    client.0.bind_wallet(Arc::new(BoundBranch));
    (transport, client)
}

/// T39.11.10a: highest observed 110, fresh read 105, mined at 105 -> 1 confirmation, not 6.
#[tokio::test]
async fn confirmations_use_fresh_tip_not_highest_seen() {
    let (_transport, client) = client_after_highest_seen(&[105], Ok(tx_at(105, 1)));
    assert_eq!(client.0.chain_tip().await.unwrap(), HIGHEST_SEEN);

    let tip = client.0.confirmation_tip().await.unwrap();
    assert_eq!(tip, 105, "the fresh read, not the highest observed");
    assert_eq!(confirmation_depth(tip, Some(105)), 1);
    assert_eq!(
        confirmation_depth(HIGHEST_SEEN, Some(105)),
        6,
        "the monotonic height would overcount"
    );
}

/// T39.11.10a: a wait for 2 confirmations is not done at fresh 105, and is done at a later fresh 106.
#[tokio::test]
async fn wait_for_confirmations_waits_for_fresh_tip() {
    let (transport, client) = client_after_highest_seen(&[105, 106], Ok(tx_at(105, 1)));
    assert_eq!(client.0.chain_tip().await.unwrap(), HIGHEST_SEEN);

    client
        .wait_for_confirmations(H256Json::from([9u8; 32]), 0, 2, u64::MAX, 1)
        .await
        .unwrap();
    // One read to establish the highest tip, then 105 (depth 1, keep waiting), then 106 (depth 2).
    assert_eq!(transport.called("a", "tip"), 3);
    assert_eq!(transport.called("a", "tx"), 2);
}

/// T39.11.10a: expiry 107, fresh read 105, highest observed 110 -> not expired.
#[tokio::test]
async fn expiry_not_declared_on_lowered_tip() {
    let (_transport, client) =
        client_after_highest_seen(&[105], Err(EndpointError::NotFound("unknown txid".to_owned())));
    assert_eq!(client.0.chain_tip().await.unwrap(), HIGHEST_SEEN);

    let wait_until = common::now_ms() / 1000 + 1;
    let err = client
        .wait_for_confirmations(H256Json::from([9u8; 32]), 107, 1, wait_until, 1)
        .await
        .unwrap_err();
    assert!(err.contains("Waited too long"), "{err}");
    assert!(!err.contains("expired"), "{err}");
}

/// T39.11.10a: the reported height stays monotonic while confirmations read the fresh tip.
#[tokio::test]
async fn reported_height_stays_monotonic() {
    let (_transport, client) = client_after_highest_seen(&[105, 105], Ok(tx_at(105, 1)));
    assert_eq!(client.0.chain_tip().await.unwrap(), HIGHEST_SEEN);
    assert_eq!(client.0.confirmation_tip().await.unwrap(), 105);
    assert_eq!(client.0.chain_tip().await.unwrap(), HIGHEST_SEEN);
    assert_eq!(client.get_block_count().compat().await.unwrap(), HIGHEST_SEEN);
}

/// R39.11.4e, D39.11.f: a ZHTLC coin has no notarized confirmation count, so a wait that asks for
/// notarization counts plain confirmations like any other wait.
#[tokio::test]
async fn a_wait_that_asks_for_notarization_counts_plain_confirmations() {
    let (_transport, client) = client_after_highest_seen(&[105], Ok(tx_at(105, 1)));
    assert_eq!(client.0.chain_tip().await.unwrap(), HIGHEST_SEEN);
    let client = crate::utxo::rpc_clients::UtxoRpcClientEnum::LightWalletD(client);
    client
        .wait_for_confirmations(H256Json::from([9u8; 32]), 0, 1, true, u64::MAX, 1)
        .compat()
        .await
        .unwrap();
}

// ---------------------------------------------------------------------------------------------
// R39.11.4c -- byte order
// ---------------------------------------------------------------------------------------------

#[test]
fn the_txid_conversion_point_is_explicit_and_works_in_both_directions() {
    // Not byte-order symmetric.
    let mut internal = [0u8; 32];
    for (i, byte) in internal.iter_mut().enumerate() {
        *byte = i as u8;
    }
    let display = txid_internal_to_display(internal);
    assert_eq!(display.0[0], 31);
    assert_eq!(display.0[31], 0);
    assert_eq!(txid_display_to_internal(&display), internal);
    assert_ne!(display.0, internal);
}

#[tokio::test]
async fn the_lookup_sends_the_internal_byte_order() {
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    let transport = Arc::new(FakeTransport::default());
    let mut script = healthy(&[]);
    script.transaction = Some(Ok(RawTx {
        data: vec![0],
        height: None,
    }));
    transport.serve("a", script);
    let client = LightwalletdClient::new(
        transport.clone(),
        vec!["a".to_owned()],
        &arrr_params(),
        test_addressing(),
    );
    client.0.bind_wallet(Arc::new(Bound));

    let mut display_bytes = [0u8; 32];
    for (i, byte) in display_bytes.iter_mut().enumerate() {
        *byte = i as u8;
    }
    let display = H256Json::from(display_bytes);
    client.raw_transaction(&display).await.unwrap();
    let sent = transport.last_txid.lock().unwrap();
    let mut expected = display_bytes;
    expected.reverse();
    assert_eq!(sent, expected);
}

// ---------------------------------------------------------------------------------------------
// T39.11.j -- the balance request
// ---------------------------------------------------------------------------------------------

#[test]
fn the_balance_request_is_a_flat_repeated_string_field_on_the_wire() {
    let request = balance_request(&["RM6uy".to_owned(), "RXyz".to_owned()]);
    // field 1, wire type 2, length, bytes -- once per address, nothing nested.
    let mut expected = Vec::new();
    for address in ["RM6uy", "RXyz"] {
        expected.push(0x0a);
        expected.push(address.len() as u8);
        expected.extend_from_slice(address.as_bytes());
    }
    assert_eq!(request.encode_to_vec(), expected);

    // The malformed nesting the probes tripped over: field 1 containing a submessage whose field 1
    // is the address. It encodes differently, and is what the node rejects as an invalid list.
    let mut nested = Vec::new();
    let inner = [&[0x0a, 5][..], b"RM6uy"].concat();
    nested.push(0x0a);
    nested.push(inner.len() as u8);
    nested.extend_from_slice(&inner);
    assert_ne!(request.encode_to_vec(), nested);
}

#[tokio::test]
async fn several_addresses_go_out_as_one_call() {
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    let transport = Arc::new(FakeTransport::default());
    let mut script = healthy(&[]);
    script.balance = Some(Ok(179_356_160_014));
    transport.serve("a", script);
    let backend = backend_over(&transport, &["a"]);
    backend.bind_wallet(Arc::new(Bound));

    let address = |hash: u8| Address {
        prefix: 0x3c,
        t_addr_prefix: 0,
        hrp: None,
        hash: keys::AddressHashEnum::AddressHash([hash; 20].into()),
        checksum_type: kdf_crypto::ChecksumType::DSHA256,
        addr_format: keys::AddressFormat::Standard,
    };
    let total = backend
        .taddr_balance(vec![address(1), address(2), address(3)])
        .await
        .unwrap();
    assert_eq!(total, 179_356_160_014);
    assert_eq!(transport.called("a", "balance"), 1);
    assert_eq!(transport.last_balance_request.lock().as_ref().unwrap().len(), 3);
}

#[tokio::test]
async fn a_script_hash_address_is_refused_and_never_answered_with_an_empty_success() {
    let transport = Arc::new(FakeTransport::default());
    let backend = backend_over(&transport, &["a"]);
    let p2sh = Address {
        prefix: 0xbd,
        t_addr_prefix: 0,
        hrp: None,
        hash: keys::AddressHashEnum::AddressHash([5u8; 20].into()),
        checksum_type: kdf_crypto::ChecksumType::DSHA256,
        addr_format: keys::AddressFormat::Standard,
    };
    assert!(matches!(
        backend.taddr_balance(vec![p2sh.clone()]).await,
        Err(LightwalletdError::Unsupported { .. })
    ));
    assert!(matches!(
        backend.address_utxos(&p2sh).await,
        Err(LightwalletdError::Unsupported { .. })
    ));
    assert_eq!(transport.called("a", "balance"), 0);
    assert_eq!(transport.called("a", "utxos"), 0);
}

// ---------------------------------------------------------------------------------------------
// T39.11.h -- the transparent history reader
// ---------------------------------------------------------------------------------------------

fn tx_at(height: u64, tag: u8) -> RawTx {
    RawTx {
        data: vec![tag; 4],
        height: Some(height),
    }
}

fn serve_failure() -> WindowError {
    WindowError {
        serve_failure: true,
        transport: None,
        message: "No information available about transaction".to_owned(),
    }
}

/// A server model: transactions by height, an unservable height that aborts any stream containing
/// it, and the real server's habit of dropping the last height group of every stream.
fn history_server(
    chain: Vec<RawTx>,
    unservable: Option<u64>,
    requests: Arc<Mutex<Vec<(u64, u64)>>>,
) -> impl FnMut(u64, u64) -> futures::future::Ready<WindowRead> {
    move |start, end| {
        requests.lock().push((start, end));
        let mut groups: Vec<u64> = chain
            .iter()
            .filter_map(|tx| tx.height)
            .filter(|h| *h >= start && *h <= end)
            .collect();
        groups.sort_unstable();
        groups.dedup();
        let mut delivered = Vec::new();
        for (idx, height) in groups.iter().enumerate() {
            let is_last_group = idx + 1 == groups.len();
            if Some(*height) == unservable {
                return futures::future::ready(WindowRead {
                    txs: delivered,
                    error: Some(serve_failure()),
                });
            }
            if is_last_group {
                // dropped
                continue;
            }
            delivered.extend(chain.iter().filter(|tx| tx.height == Some(*height)).cloned());
        }
        futures::future::ready(WindowRead {
            txs: delivered,
            error: None,
        })
    }
}

#[tokio::test]
async fn a_failing_stream_is_not_no_history_and_its_deliveries_are_retained() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let chain = vec![tx_at(10, 1), tx_at(20, 2), tx_at(30, 3), tx_at(40, 4)];
    let read = read_history(
        1,
        100,
        100,
        HistoryLimits::UNBOUNDED,
        history_server(chain, Some(30), requests),
    )
    .await
    .unwrap();
    assert!(!read.is_clean());
    assert_eq!(read.gaps, vec![30]);
    assert!(read.transactions.iter().any(|tx| tx.height == Some(10)));
    assert!(read.transactions.iter().any(|tx| tx.height == Some(20)));
}

#[tokio::test]
async fn the_failing_window_is_bisected_and_the_offending_height_skipped_and_recorded() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let chain = vec![
        tx_at(10, 1),
        tx_at(20, 2),
        tx_at(30, 3),
        tx_at(40, 4),
        tx_at(45, 5),
        tx_at(90, 9),
    ];
    let read = read_history(
        1,
        100,
        100,
        HistoryLimits::UNBOUNDED,
        history_server(chain, Some(30), requests.clone()),
    )
    .await
    .unwrap();
    assert_eq!(
        read.gaps,
        vec![30],
        "the skipped height is a recorded gap, not forgotten"
    );
    assert!(read.failure.is_none(), "a serve failure does not fail the pass");
    // Everything servable around the gap arrived.
    for height in [10, 20, 40, 45] {
        assert!(read.transactions.iter().any(|tx| tx.height == Some(height)), "{height}");
    }
    // Bisection narrowed the failing range down to the single height.
    assert!(requests.lock().iter().any(|(s, e)| s == e && *s == 30));
    // A swap-path negative answer over this range is refused while sync/history still advanced.
    assert!(!read.is_clean());
    assert!(!read.transactions.is_empty());
}

#[tokio::test]
async fn resumption_starts_at_the_last_received_height_and_duplicates_are_suppressed() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    // Windows of 50: the first window's last group (height 45) is dropped by the server, so the
    // next window has to start at the last *received* height (20), not at 51.
    let chain = vec![tx_at(10, 1), tx_at(20, 2), tx_at(45, 3), tx_at(70, 4), tx_at(95, 5)];
    let read = read_history(
        1,
        100,
        50,
        HistoryLimits::UNBOUNDED,
        history_server(chain, None, requests.clone()),
    )
    .await
    .unwrap();
    let starts: Vec<u64> = requests.lock().iter().map(|(s, _)| *s).collect();
    assert_eq!(starts[0], 1);
    assert_eq!(
        starts[1], 20,
        "resumed from the last received height, not one past the window"
    );
    let heights: Vec<Option<u64>> = read.transactions.iter().map(|tx| tx.height).collect();
    // The height-45 group, dropped as the tail of the first two windows, arrives once the window is
    // widened to contain a later group; height 20 was delivered several times on the wire and
    // appears once.
    assert_eq!(heights.iter().filter(|h| **h == Some(20)).count(), 1);
    assert!(heights.contains(&Some(45)));
}

#[tokio::test]
async fn no_request_is_open_ended_or_below_one() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let chain = vec![tx_at(5, 1), tx_at(2_500, 2)];
    read_history(
        0,
        3_000,
        1_000,
        HistoryLimits::UNBOUNDED,
        history_server(chain, None, requests.clone()),
    )
    .await
    .unwrap();
    let requests = requests.lock();
    assert!(!requests.is_empty());
    for (start, end) in requests.iter() {
        assert!(*start >= 1 && *end >= 1, "{start}..{end}");
        assert!(
            end - start < 1_000 * HISTORY_MAX_WIDEN_FACTOR,
            "{start}..{end} is not bounded by the widest window"
        );
    }

    assert!(matches!(
        read_history(10, 5, 100, HistoryLimits::UNBOUNDED, |_, _| futures::future::ready(
            WindowRead::default()
        ))
        .await,
        Err(LightwalletdError::InvalidRequest(_))
    ));
}

#[tokio::test]
async fn a_transport_failure_ends_the_read_without_claiming_a_clean_answer() {
    let read = read_history(1, 100, 100, HistoryLimits::UNBOUNDED, |_, _| {
        futures::future::ready(WindowRead {
            txs: vec![tx_at(3, 1)],
            error: Some(WindowError {
                serve_failure: false,
                transport: Some(FailureReason::Unreachable),
                message: "connection reset".to_owned(),
            }),
        })
    })
    .await
    .unwrap();
    assert!(!read.is_clean());
    assert_eq!(read.failure.as_deref(), Some("connection reset"));
    assert_eq!(read.transactions.len(), 1);
}

#[tokio::test]
async fn a_complete_read_with_no_gap_is_clean_even_when_it_finds_nothing() {
    let read = read_history(1, 100, 100, HistoryLimits::UNBOUNDED, |_, _| {
        futures::future::ready(WindowRead::default())
    })
    .await
    .unwrap();
    assert!(read.is_clean());
    assert!(read.transactions.is_empty());
}

// ---------------------------------------------------------------------------------------------
// R39.11.4h -- limits on a history read
// ---------------------------------------------------------------------------------------------

fn refusing_every_request(calls: Arc<Mutex<usize>>) -> impl FnMut(u64, u64) -> futures::future::Ready<WindowRead> {
    move |_, _| {
        *calls.lock() += 1;
        futures::future::ready(WindowRead {
            txs: Vec::new(),
            error: Some(WindowError {
                serve_failure: true,
                transport: None,
                message: "Internal error: the node could not serve a transaction".to_owned(),
            }),
        })
    }
}

/// The same script, with and without the limits of R39.11.4h(b), over 30,001 blocks: the unbounded
/// reader bisects every 1,000-block window down to single heights (2 * 1,000 - 1 requests each, and one
/// request for the last window of a single block).
#[tokio::test]
async fn a_refusing_endpoint_costs_about_sixty_thousand_requests_unbounded_and_eighteen_bounded() {
    let (from, to) = (4_137_700, 4_167_700);
    let unbounded_calls = Arc::new(Mutex::new(0));
    let read = read_history(
        from,
        to,
        1_000,
        HistoryLimits::UNBOUNDED,
        refusing_every_request(unbounded_calls.clone()),
    )
    .await
    .unwrap();
    assert_eq!(*unbounded_calls.lock(), 30 * 1_999 + 1);
    assert_eq!(read.gaps.len(), 30_001);
    assert!(read.failure.is_none(), "the unbounded reader never says why");

    let bounded_calls = Arc::new(Mutex::new(0));
    let read = read_history(
        from,
        to,
        1_000,
        HistoryLimits::HTLC,
        refusing_every_request(bounded_calls.clone()),
    )
    .await
    .unwrap();
    assert_eq!(*bounded_calls.lock(), 18);
    assert_eq!(read.requests, 18);
    let failure = read.failure.clone().expect("named failure");
    assert!(
        failure.starts_with("could not serve 5 heights of window 4137700..=4138699 (last error: Internal error: the node could not serve a transaction); the failure is not confined to single transactions"),
        "{failure}"
    );
    assert!(!read.is_clean());
}

/// A window with exactly four unservable heights is still bisected; the fifth ends the read.
#[tokio::test]
async fn four_unservable_heights_in_a_window_are_tolerated_and_a_fifth_is_not() {
    for (unservable, stopped) in [(vec![3, 5, 7, 9], false), (vec![3, 5, 7, 9, 11], true)] {
        let read = read_history(1, 100, 100, HistoryLimits::HTLC, move |start, end| {
            let failing = unservable.iter().any(|h| (start..=end).contains(h));
            futures::future::ready(WindowRead {
                txs: Vec::new(),
                error: failing.then(|| WindowError {
                    serve_failure: true,
                    transport: None,
                    message: "no such mempool or blockchain transaction".to_owned(),
                }),
            })
        })
        .await
        .unwrap();
        assert_eq!(read.failure.is_some(), stopped, "{read:?}");
        assert_eq!(read.gaps.len(), if stopped { 5 } else { 4 });
    }
}

#[tokio::test]
async fn a_read_is_capped_at_1024_requests() {
    let calls = Arc::new(Mutex::new(0usize));
    let counter = calls.clone();
    // Every window delivers one transaction one height above its start, so the read advances one
    // height per request and never completes the range.
    let read = read_history(1, 1_000_000, 1_000, HistoryLimits::HTLC, move |start, _end| {
        *counter.lock() += 1;
        futures::future::ready(WindowRead {
            txs: vec![RawTx {
                data: start.to_le_bytes().to_vec(),
                height: Some(start + 1),
            }],
            error: None,
        })
    })
    .await
    .unwrap();
    assert_eq!(*calls.lock(), 1_024);
    assert_eq!(read.requests, 1_024);
    let failure = read.failure.clone().expect("named failure");
    assert!(failure.contains("1024 requests"), "{failure}");
    assert!(!read.is_clean());
    assert!(!read.transactions.is_empty(), "what was delivered is kept");
}

// ---------------------------------------------------------------------------------------------
// R39.11.1 -- the median time past
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn median_time_past_is_computed_locally_from_compact_block_times() {
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }
    let transport = Arc::new(FakeTransport::default());
    transport.serve("a", healthy(&[]));
    let backend = backend_over(&transport, &["a"]);
    backend.bind_wallet(Arc::new(Bound));
    // times are 1000 + height; the median of heights 90..=100 is 95.
    assert_eq!(backend.median_time_past(100, 11).await.unwrap(), 1_095);
    assert_eq!(transport.called("a", "time"), 11);
    assert!(matches!(
        backend.median_time_past(100, MEDIAN_TIME_WINDOW_MAX + 1).await,
        Err(LightwalletdError::InvalidRequest(_))
    ));
}

// ---------------------------------------------------------------------------------------------
// Ironwood activation discovery (R39.6.4e) against the scripted transport, whose block at height
// `h` carries time `1000 + h`.
// ---------------------------------------------------------------------------------------------

/// The activation time under which block `transition` is the first one over it.
fn time_of_transition(transition: u64) -> u32 { 1_000 + transition as u32 - 1 }

async fn discovered(
    branch: u32,
    tip: u64,
    activation_time: Option<u32>,
) -> Result<IronwoodStatus, IronwoodDiscoveryError> {
    let transport = Arc::new(FakeTransport::default());
    for server in ["a", "b"] {
        transport.serve(server, Script {
            info: Some(Ok(info(branch, tip))),
            ..Script::default()
        });
    }
    discover(&backend_over(&transport, &["a", "b"]), activation_time).await
}

#[tokio::test]
async fn a_server_on_ironwood_with_a_known_time_gives_the_derived_height() {
    // Transition at 4_000_000, tip far beyond: height is the transition plus the settling margin.
    let status = discovered(IRONWOOD_BRANCH, ARRR_TIP, Some(time_of_transition(4_000_000))).await;
    assert_eq!(status, Ok(IronwoodStatus::ActiveFrom(4_000_060)));
}

#[tokio::test]
async fn a_server_on_ironwood_without_a_time_is_taken_at_its_word() {
    // The test chain's case: no built-in time applies, the server says Ironwood is active.
    assert_eq!(
        discovered(IRONWOOD_BRANCH, ARRR_TIP, None).await,
        Ok(IronwoodStatus::ActiveFrom(ARRR_TIP as u32))
    );
}

#[tokio::test]
async fn a_server_before_ironwood_stays_not_activated_until_the_height_is_known() {
    let t = time_of_transition(4_167_000);
    // The tip has not reached the activation time at all.
    assert_eq!(
        discovered(SAPLING_BRANCH, 4_166_999, Some(t)).await,
        Ok(IronwoodStatus::NotActivated)
    );
    // The transition block exists but is not yet 30 deep: the chain itself does not know the height.
    assert_eq!(
        discovered(SAPLING_BRANCH, 4_167_020, Some(t)).await,
        Ok(IronwoodStatus::NotActivated)
    );
    // Buried: the upcoming height is known, and the tip is still below it.
    assert_eq!(
        discovered(SAPLING_BRANCH, 4_167_030, Some(t)).await,
        Ok(IronwoodStatus::ActiveFrom(4_167_060))
    );
}

#[tokio::test]
async fn a_server_that_disagrees_with_the_timestamp_rule_is_refused() {
    let t = time_of_transition(4_167_000);
    let err = discovered(SAPLING_BRANCH, ARRR_TIP, Some(t)).await.unwrap_err();
    assert!(matches!(err, IronwoodDiscoveryError::Inconsistent(_)), "{err}");
}

#[tokio::test]
async fn an_unreachable_server_is_an_error_and_not_a_default() {
    let transport = Arc::new(FakeTransport::default());
    let err = discover(&backend_over(&transport, &["a", "b"]), Some(1))
        .await
        .unwrap_err();
    assert!(matches!(err, IronwoodDiscoveryError::Unavailable(_)), "{err}");
}

// ---------------------------------------------------------------------------------------------
// R39.11.7a(h): a pre-Ironwood endpoint is stale once the activation time has passed
// ---------------------------------------------------------------------------------------------

const ARRR_ACTIVATION_TIME: u32 = 1_791_054_000;
const AFTER_ACTIVATION: u64 = ARRR_ACTIVATION_TIME as u64 + 86_400;
const STALE_TIP: u64 = 4_161_184;

fn timed_policy() -> AdmissionPolicy {
    AdmissionPolicy::from_params(&arrr_params()).with_ironwood_activation_time(Some(ARRR_ACTIVATION_TIME))
}

fn stale_three_with_healthy_unreachable() -> Vec<(String, Result<AdmissionProbe, String>)> {
    probes(vec![
        ("lightd1", Err("timed out")),
        ("piratelightd1", Err("timed out")),
        ("piratelightd2", Err("timed out")),
        ("piratelightd3", Err("timed out")),
        ("piratelightd4", Err("timed out")),
        ("cipig1", Ok(info(SAPLING_BRANCH, STALE_TIP))),
        ("cipig2", Ok(info(SAPLING_BRANCH, STALE_TIP))),
        ("cipig3", Ok(info(SAPLING_BRANCH, STALE_TIP))),
    ])
}

#[test]
fn the_pre_ironwood_branch_is_derived_from_the_configuration() {
    assert_eq!(timed_policy().pre_ironwood_branch, Some(SAPLING_BRANCH));
}

/// The live scenario: only the stale operator's three endpoints answer, all on the pre-upgrade
/// branch, after activation. They form a majority, and must still not be admitted.
#[test]
fn three_stale_endpoints_are_not_admitted_after_activation_even_as_the_only_ones_reachable() {
    let err = decide_admission_at(
        stale_three_with_healthy_unreachable(),
        &timed_policy(),
        &fresh_wallet(),
        AFTER_ACTIVATION,
    )
    .unwrap_err();
    match err {
        LightwalletdError::AllExcluded(text) => {
            assert!(text.contains("cipig1") && text.contains("pre-Ironwood"), "{text}")
        },
        other => panic!("{other:?}"),
    }
}

/// Before the activation time the pre-upgrade branch is the correct answer, and the boundary is the
/// activation second itself.
#[test]
fn the_same_three_endpoints_are_admitted_before_activation() {
    for now in [0, ARRR_ACTIVATION_TIME as u64 - 1] {
        let outcome = decide_admission_at(
            stale_three_with_healthy_unreachable(),
            &timed_policy(),
            &fresh_wallet(),
            now,
        )
        .unwrap();
        assert_eq!(outcome.admitted, vec!["cipig1", "cipig2", "cipig3"]);
        assert_eq!(outcome.branch_to_record, Some(SAPLING_BRANCH));
    }
    assert!(decide_admission_at(
        stale_three_with_healthy_unreachable(),
        &timed_policy(),
        &fresh_wallet(),
        ARRR_ACTIVATION_TIME as u64
    )
    .is_err());
}

/// Exclusion is information, not a vote: three stale endpoints outnumbering two healthy ones lose.
#[test]
fn a_stale_majority_cannot_outvote_the_current_chain() {
    let entries = || {
        probes(vec![
            ("a", Ok(info(SAPLING_BRANCH, STALE_TIP))),
            ("b", Ok(info(SAPLING_BRANCH, STALE_TIP))),
            ("c", Ok(info(SAPLING_BRANCH, STALE_TIP))),
            ("d", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
            ("e", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
        ])
    };
    let outcome = decide_admission_at(entries(), &timed_policy(), &fresh_wallet(), AFTER_ACTIVATION).unwrap();
    assert_eq!(outcome.admitted, vec!["d", "e"]);
    assert_eq!(outcome.excluded.len(), 3);
    assert_eq!(outcome.branch_to_record, Some(IRONWOOD_BRANCH));

    // Without a known activation time the earlier behaviour is unchanged: the stale three win.
    let untimed = AdmissionPolicy::from_params(&arrr_params());
    let outcome = decide_admission_at(entries(), &untimed, &fresh_wallet(), AFTER_ACTIVATION).unwrap();
    assert_eq!(outcome.admitted, vec!["a", "b", "c"]);
}

/// A wallet bound to the pre-upgrade branch by an earlier run (every wallet that synced before
/// activation is) must not stay bound once activation has passed: the binding would exclude every
/// current endpoint and leave only the stale fork.
#[test]
fn a_wallet_bound_to_the_pre_ironwood_branch_is_released_after_activation() {
    let entries_with = |cipig_height: u64| {
        probes(vec![
            ("healthy1", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
            ("healthy2", Ok(info(IRONWOOD_BRANCH, ARRR_TIP))),
            ("cipig1", Ok(info(SAPLING_BRANCH, cipig_height))),
        ])
    };
    // After activation the frozen node sits at its old tip; before it, the chain is still one
    // chain, so its node is level with the others (a frozen tip would be stale, R39.11.7a(j)).
    let entries = || entries_with(STALE_TIP);
    let bound = scanned_wallet(SAPLING_BRANCH);

    let after = decide_admission_at(entries(), &timed_policy(), &bound, AFTER_ACTIVATION).unwrap();
    assert_eq!(after.admitted, vec!["healthy1", "healthy2"]);
    assert_eq!(after.branch_to_record, Some(IRONWOOD_BRANCH));

    // Before activation the binding holds exactly as before.
    let before = decide_admission_at(
        entries_with(ARRR_TIP),
        &timed_policy(),
        &bound,
        ARRR_ACTIVATION_TIME as u64 - 1,
    )
    .unwrap();
    assert_eq!(before.admitted, vec!["cipig1"]);

    // A binding to any other branch is never released by this rule.
    let other = scanned_wallet(IRONWOOD_BRANCH);
    let outcome = decide_admission_at(entries(), &timed_policy(), &other, AFTER_ACTIVATION).unwrap();
    assert_eq!(outcome.admitted, vec!["healthy1", "healthy2"]);
    assert_eq!(outcome.branch_to_record, None);
}

/// Through the backend, which reads the clock itself: a stale-only set fails closed and the
/// failure is not cached as an admission.
#[tokio::test]
async fn the_backend_fails_closed_when_only_stale_endpoints_answer() {
    let transport = Arc::new(FakeTransport::default());
    for name in ["cipig1", "cipig2", "cipig3"] {
        transport.serve(name, stale_fork());
    }
    let backend = LightwalletdBackend::new(
        transport.clone(),
        ["lightd1", "cipig1", "cipig2", "cipig3"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
        AdmissionPolicy::from_params(&arrr_params()).with_ironwood_activation_time(Some(1)),
        test_addressing(),
    );
    assert!(matches!(
        backend.admitted().await.unwrap_err(),
        LightwalletdError::AllExcluded(_)
    ));
    for name in ["cipig1", "cipig2", "cipig3"] {
        assert_eq!(transport.called(name, "tip"), 0);
    }
    // Every configured endpoint is probed, including the unreachable one.
    assert_eq!(transport.called("lightd1", "info"), 1);
}

// ---------------------------------------------------------------------------------------------
// T39.11.k -- staleness (R39.11.7a(j))
// ---------------------------------------------------------------------------------------------

const RECOVERED_TIP: u64 = 4_181_383;
const MATHNODES_CACHE: u64 = 840_761;

fn at_tip(height: u64) -> ServerInfo { info(IRONWOOD_BRANCH, height) }

fn healthy_probe(height: u64) -> Result<AdmissionProbe, String> { probe_with_cache(at_tip(height), Ok(height)) }

fn excluded_reason<'a>(outcome: &'a AdmissionOutcome, server: &str) -> Option<&'a ExclusionReason> {
    outcome.excluded.iter().find(|(s, _)| s == server).map(|(_, r)| r)
}

/// The live 2026-10-23 specimen: the node is at the tip and on the right branch, the compact-block
/// cache stopped at 840,761. Admission read only `GetLightdInfo`, so it admitted this endpoint.
#[test]
fn an_endpoint_with_a_current_node_and_a_stale_cache_is_excluded() {
    let policy = AdmissionPolicy::from_params(&arrr_params());
    let mut entries: Vec<(String, Result<AdmissionProbe, String>)> = ["a", "b", "c", "d", "e"]
        .into_iter()
        .map(|s| (s.to_owned(), healthy_probe(RECOVERED_TIP)))
        .collect();
    entries.insert(
        2,
        (
            "mathnodes".to_owned(),
            probe_with_cache(at_tip(RECOVERED_TIP), Ok(MATHNODES_CACHE)),
        ),
    );

    let outcome = decide_admission(entries, &policy, &fresh_wallet()).unwrap();
    assert_eq!(outcome.admitted, vec!["a", "b", "c", "d", "e"]);
    assert_eq!(
        excluded_reason(&outcome, "mathnodes"),
        Some(&ExclusionReason::CacheBehindNode {
            cache: MATHNODES_CACHE,
            node: RECOVERED_TIP,
            tolerance: STALENESS_TOLERANCE_BLOCKS
        })
    );
}

/// `GetLightdInfo` answers while `GetLatestBlock` says "Cache is empty. Server is probably not yet
/// ready".
#[test]
fn an_endpoint_whose_cache_is_empty_or_errors_is_excluded() {
    let policy = AdmissionPolicy::from_params(&arrr_params());
    let outcome = decide_admission(
        vec![
            ("a".to_owned(), healthy_probe(RECOVERED_TIP)),
            ("b".to_owned(), healthy_probe(RECOVERED_TIP)),
            (
                "empty".to_owned(),
                probe_with_cache(
                    at_tip(RECOVERED_TIP),
                    Err("Unknown: Cache is empty. Server is probably not yet ready"),
                ),
            ),
        ],
        &policy,
        &fresh_wallet(),
    )
    .unwrap();
    assert_eq!(outcome.admitted, vec!["a", "b"]);
    match excluded_reason(&outcome, "empty") {
        Some(ExclusionReason::CacheUnavailable(e)) => assert!(e.contains("Cache is empty"), "{e}"),
        other => panic!("{other:?}"),
    }
}

/// A node that is itself far behind the other endpoints is excluded, with its cache in step.
#[test]
fn an_endpoint_behind_the_consensus_of_the_others_is_excluded() {
    let policy = AdmissionPolicy::from_params(&arrr_params());
    let lagging = RECOVERED_TIP - STALENESS_TOLERANCE_BLOCKS - 1;
    let outcome = decide_admission(
        probes(vec![
            ("a", Ok(at_tip(RECOVERED_TIP))),
            ("b", Ok(at_tip(RECOVERED_TIP))),
            ("c", Ok(at_tip(RECOVERED_TIP))),
            ("slow", Ok(at_tip(lagging))),
        ]),
        &policy,
        &fresh_wallet(),
    )
    .unwrap();
    assert_eq!(outcome.admitted, vec!["a", "b", "c"]);
    assert!(matches!(
        excluded_reason(&outcome, "slow"),
        Some(ExclusionReason::BehindConsensus { served, .. }) if *served == lagging
    ));
}

/// Both sides of the threshold, and the normal lag a wallet must tolerate.
#[test]
fn ordinary_lag_is_tolerated_and_the_threshold_is_exact() {
    let policy = AdmissionPolicy::from_params(&arrr_params());
    let tol = STALENESS_TOLERANCE_BLOCKS;
    let decide = |node_lag: u64, cache_lag: u64| {
        decide_admission(
            vec![
                ("a".to_owned(), healthy_probe(RECOVERED_TIP)),
                ("b".to_owned(), healthy_probe(RECOVERED_TIP)),
                (
                    "x".to_owned(),
                    probe_with_cache(
                        at_tip(RECOVERED_TIP - node_lag),
                        Ok(RECOVERED_TIP - node_lag - cache_lag),
                    ),
                ),
            ],
            &policy,
            &fresh_wallet(),
        )
        .unwrap()
    };
    // A cache a few blocks behind its node, and a node a few blocks behind the others: healthy.
    assert!(decide(0, 3).admitted.contains(&"x".to_owned()));
    assert!(decide(3, 0).admitted.contains(&"x".to_owned()));
    assert!(decide(2, 2).admitted.contains(&"x".to_owned()));
    // Exactly the tolerance is still admitted; one block more is not.
    assert!(decide(0, tol).admitted.contains(&"x".to_owned()));
    assert!(!decide(0, tol + 1).admitted.contains(&"x".to_owned()));
    assert!(decide(tol, 0).admitted.contains(&"x".to_owned()));
    assert!(!decide(tol + 1, 0).admitted.contains(&"x".to_owned()));
}

/// A stale endpoint is excluded before the vote: it neither counts toward the majority nor hides
/// that only one current endpoint remains, and the failure names every endpoint that was dropped.
#[test]
fn a_stale_endpoint_does_not_vote_and_the_failure_names_it() {
    let policy = AdmissionPolicy::from_params(&arrr_params());
    let err = decide_admission(
        vec![
            ("current".to_owned(), healthy_probe(RECOVERED_TIP)),
            (
                "stalecache".to_owned(),
                probe_with_cache(at_tip(RECOVERED_TIP), Ok(MATHNODES_CACHE)),
            ),
            ("down".to_owned(), Err("timed out".to_owned())),
        ],
        &policy,
        &fresh_wallet(),
    )
    .unwrap_err();
    match err {
        LightwalletdError::NoBranchMajority(detail) => {
            assert!(detail.contains("37a5165b x1"), "{detail}");
            assert!(
                detail.contains("stalecache") && detail.contains("compact-block cache"),
                "{detail}"
            );
            assert!(detail.contains("down: timed out"), "{detail}");
        },
        other => panic!("{other:?}"),
    }
}

/// When every endpoint is stale, the failure says so.
#[test]
fn all_endpoints_stale_fails_with_every_reason() {
    let policy = AdmissionPolicy::from_params(&arrr_params());
    let err = decide_admission(
        vec![
            (
                "a".to_owned(),
                probe_with_cache(at_tip(RECOVERED_TIP), Ok(MATHNODES_CACHE)),
            ),
            (
                "b".to_owned(),
                probe_with_cache(at_tip(RECOVERED_TIP), Err("Cache is empty")),
            ),
        ],
        &policy,
        &fresh_wallet(),
    )
    .unwrap_err();
    match err {
        LightwalletdError::AllExcluded(text) => assert!(text.contains("a ") && text.contains("b "), "{text}"),
        other => panic!("{other:?}"),
    }
}

/// Through the backend and the transport trait: the two heights come from different RPCs and the
/// fixture lets them disagree. The stale-cache endpoint is never asked for anything.
#[tokio::test]
async fn the_backend_probes_the_cache_and_never_uses_a_stale_cache_endpoint() {
    let transport = Arc::new(FakeTransport::default());
    let mut stale = healthy(&[MATHNODES_CACHE]);
    stale.info = Some(Ok(at_tip(RECOVERED_TIP)));
    stale.cache = Some(Ok(MATHNODES_CACHE));
    transport.serve("mathnodes", stale);
    for name in ["a", "b"] {
        let mut ok = healthy(&[RECOVERED_TIP]);
        ok.info = Some(Ok(at_tip(RECOVERED_TIP)));
        transport.serve(name, ok);
    }
    let backend = backend_over(&transport, &["mathnodes", "a", "b"]);

    assert_eq!(backend.chain_tip().await.unwrap(), RECOVERED_TIP);
    assert_eq!(transport.called("mathnodes", "cache"), 1);
    assert_eq!(transport.called("mathnodes", "tip"), 0);
    let excluded = backend.excluded_endpoints();
    assert_eq!(excluded.len(), 1);
    assert_eq!(excluded[0].0, "https://mathnodes");
}

/// T39.11.7b / R39.11.7b: `[A, A, B]` with A and B on different branches is two endpoints with one
/// vote each, so a fresh wallet fails with no majority instead of admitting A 2-to-1.
#[tokio::test]
async fn admission_counts_duplicate_endpoint_once() {
    let transport = Arc::new(FakeTransport::default());
    transport.serve("a", healthy(&[ARRR_TIP]));
    let mut other_branch = healthy(&[ARRR_TIP]);
    other_branch.info = Some(Ok(info(SAPLING_BRANCH, ARRR_TIP)));
    transport.serve("b", other_branch);
    let backend = backend_over(&transport, &["a", "a", "b"]);

    assert_eq!(backend.servers, vec!["a".to_owned(), "b".to_owned()]);
    match backend.admitted().await.unwrap_err() {
        LightwalletdError::NoBranchMajority(observed) => assert!(
            observed.contains("37a5165b x1") && observed.contains("76b809bb x1"),
            "{observed}"
        ),
        other => panic!("{other:?}"),
    }
    assert_eq!(transport.called("a", "info"), 1);
}

/// T39.11.7b: spellings of one endpoint collapse to the first one, in configured order.
#[test]
fn endpoint_spellings_normalize_to_one() {
    let (kept, dropped) = dedupe_lightwalletd_endpoints(vec![
        "https://a.example:443/".to_owned(),
        "a.example".to_owned(),
        "B".to_owned(),
    ]);
    assert_eq!(kept, vec!["https://a.example:443/".to_owned(), "B".to_owned()]);
    assert_eq!(dropped, vec![(
        "a.example".to_owned(),
        "https://a.example:443/".to_owned()
    )]);

    // Host case, an explicit default port and a trailing slash do not make a different endpoint;
    // another port, another scheme or another host does.
    let (kept, dropped) = dedupe_lightwalletd_endpoints(
        [
            "https://lightd.example",
            "https://LIGHTD.EXAMPLE:443/",
            "lightd.example:9067",
            "http://lightd.example",
            "lightd2.example",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect(),
    );
    assert_eq!(kept, vec![
        "https://lightd.example".to_owned(),
        "lightd.example:9067".to_owned(),
        "http://lightd.example".to_owned(),
        "lightd2.example".to_owned(),
    ]);
    assert_eq!(dropped.len(), 1);
}

/// T39.11.7b: a list made only of one endpoint's spellings is a single endpoint, and admission
/// treats it as it treats any single endpoint (a fresh wallet has no majority of one).
#[tokio::test]
async fn only_duplicates_is_one_endpoint() {
    let transport = Arc::new(FakeTransport::default());
    transport.serve("a", healthy(&[ARRR_TIP]));
    let backend = backend_over(&transport, &["a", "a"]);

    assert_eq!(backend.servers, vec!["a".to_owned()]);
    match backend.admitted().await.unwrap_err() {
        LightwalletdError::NoBranchMajority(observed) => assert!(observed.contains("37a5165b x1"), "{observed}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(transport.called("a", "info"), 1);
}

// ---------------------------------------------------------------------------------------------
// R39.11.29 -- R39.11.31: naming, the endpoint that rejected, suspension
// ---------------------------------------------------------------------------------------------

mod naming_and_suspension {
    use super::*;
    use crate::eth::alloy_compat::transport::test_support::{captured_log_lines, install_log_capture};

    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }

    fn transport_failure() -> EndpointError {
        EndpointError::Transport(FailureReason::Unreachable, "connection reset".to_owned())
    }

    /// A backend whose clock the test moves, over endpoints `a`, `b` and `c` that are all healthy.
    fn clocked(transport: &Arc<FakeTransport>, servers: &[&str]) -> (LightwalletdBackend, Arc<Mutex<f64>>) {
        let now = Arc::new(Mutex::new(1_000.0));
        let clock = now.clone();
        let backend = backend_over(transport, servers).with_clock(Arc::new(move || *clock.lock()));
        backend.bind_wallet(Arc::new(Bound));
        (backend, now)
    }

    fn fail_next_tip(transport: &FakeTransport, server: &str) {
        transport
            .scripts
            .lock()
            .get_mut(server)
            .unwrap()
            .tips
            .push_back(Err(transport_failure()));
    }

    fn serve_all(transport: &FakeTransport, servers: &[&str]) {
        for server in servers {
            transport.serve(server, healthy(&[]));
            transport.scripts.lock().get_mut(*server).unwrap().tip_floor = Some(ARRR_TIP);
        }
    }

    /// T39.11.v: 20 s, doubling, reset by an answer; suspended endpoints are asked last.
    #[tokio::test]
    async fn a_transport_failure_suspends_with_a_doubling_backoff_and_an_answer_resets_it() {
        let transport = Arc::new(FakeTransport::default());
        serve_all(&transport, &["a", "b", "c"]);
        let (backend, now) = clocked(&transport, &["a", "b", "c"]);

        fail_next_tip(&transport, "a");
        backend.fresh_tip().await.unwrap();
        assert_eq!(transport.called("a", "tip"), 1);
        assert!(backend.is_suspended("a"));

        // While suspended, `a` is sent nothing and `b` is asked first.
        backend.fresh_tip().await.unwrap();
        backend.fresh_tip().await.unwrap();
        assert_eq!(transport.called("a", "tip"), 1);
        assert_eq!(transport.called("b", "tip"), 3);

        *now.lock() += 19.0;
        assert!(backend.is_suspended("a"));
        *now.lock() += 1.0;
        assert!(!backend.is_suspended("a"), "20 s is the first suspension");

        // The second failure doubles it.
        fail_next_tip(&transport, "a");
        backend.fresh_tip().await.unwrap();
        assert_eq!(transport.called("a", "tip"), 2);
        *now.lock() += 39.0;
        assert!(backend.is_suspended("a"));
        *now.lock() += 1.0;
        assert!(!backend.is_suspended("a"), "40 s is the second suspension");

        // An answer resets it: the next suspension is 20 s again.
        backend.fresh_tip().await.unwrap();
        assert_eq!(transport.called("a", "tip"), 3);
        fail_next_tip(&transport, "a");
        backend.fresh_tip().await.unwrap();
        *now.lock() += 20.0;
        assert!(!backend.is_suspended("a"), "an answer reset the schedule");

        // The cap is the shared one.
        for _ in 0..40 {
            fail_next_tip(&transport, "a");
            backend.fresh_tip().await.unwrap();
            *now.lock() += 13.0 * 3600.0;
        }
        fail_next_tip(&transport, "a");
        backend.fresh_tip().await.unwrap();
        *now.lock() += 3600.0 - 1.0;
        assert!(backend.is_suspended("a"));
        *now.lock() += 1.0;
        assert!(!backend.is_suspended("a"));
    }

    /// T39.11.v: suspension never decides an outcome alone, and the error names each endpoint once.
    #[tokio::test]
    async fn suspended_endpoints_are_tried_before_the_operation_fails() {
        let transport = Arc::new(FakeTransport::default());
        serve_all(&transport, &[
            "https://a.naming.example:1",
            "https://b.naming.example:2",
            "https://c.naming.example:3",
        ]);
        let servers = [
            "https://a.naming.example:1",
            "https://b.naming.example:2",
            "https://c.naming.example:3",
        ];
        let (backend, _now) = clocked(&transport, &servers);
        fail_next_tip(&transport, servers[0]);
        fail_next_tip(&transport, servers[1]);
        backend.fresh_tip().await.unwrap();
        assert!(backend.is_suspended(servers[0]) && backend.is_suspended(servers[1]));

        // `c` fails now; `a` and `b` are tried after it, still fail, and only then does the operation fail.
        for server in servers {
            let mut scripts = transport.scripts.lock();
            let script = scripts.get_mut(server).unwrap();
            script.tip_floor = None;
            script.tips.push_back(Err(transport_failure()));
        }
        let before: Vec<usize> = servers.iter().map(|s| transport.called(s, "tip")).collect();
        let err = backend.fresh_tip().await.unwrap_err();
        for (server, before) in servers.iter().zip(before) {
            assert_eq!(
                transport.called(server, "tip"),
                before + 1,
                "every admitted endpoint is attempted"
            );
        }
        let text = err.to_string();
        for host in ["a.naming.example:1", "b.naming.example:2", "c.naming.example:3"] {
            assert_eq!(text.matches(host).count(), 1, "{text}");
        }
    }

    /// T39.11.v: admission probes a suspended endpoint, and its branch still counts in the vote.
    #[tokio::test]
    async fn admission_probes_suspended_endpoints_and_their_branch_still_counts() {
        let transport = Arc::new(FakeTransport::default());
        serve_all(&transport, &["a", "b"]);
        transport.serve("c", stale_fork());
        let (backend, _now) = clocked(&transport, &["a", "b", "c"]);
        backend.bind_wallet(Arc::new(NoBinding));

        // `a` and `b` are on one branch, `c` on another: without `a`'s vote there is no strict majority.
        backend.exchange_ended("a", backend.now(), Err(&transport_failure()));
        assert!(backend.is_suspended("a"));
        let probes_before = transport.called("a", "info");
        let admitted = backend.admitted().await.unwrap();
        assert_eq!(admitted, vec!["a".to_owned(), "b".to_owned()]);
        assert_eq!(
            transport.called("a", "info"),
            probes_before + 1,
            "the suspended endpoint was probed"
        );
        // A successful server-information read resets it.
        assert!(!backend.is_suspended("a"));
    }

    struct NoBinding;
    impl WalletBranchStore for NoBinding {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(WalletBranchState::default()) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }

    /// T39.11.v: only a transport-level failure suspends; every service-level answer leaves the endpoint alone.
    #[tokio::test]
    async fn service_level_answers_never_suspend() {
        let transport = Arc::new(FakeTransport::default());
        let mut a = healthy(&[]);
        a.transaction = Some(Err(EndpointError::NotFound("unknown txid".to_owned())));
        a.send = Some(Err(EndpointError::Rejected {
            code: -26,
            message: "rejected".to_owned(),
        }));
        a.balance = Some(Err(EndpointError::NoAddressIndex(
            "No information available for address".to_owned(),
        )));
        a.tips = VecDeque::from([Err(EndpointError::Service("undecodable answer".to_owned()))]);
        transport.serve("a", a);
        let (backend, _now) = clocked(&transport, &["a"]);

        assert!(matches!(
            backend.transaction([1; 32]).await,
            Err(LightwalletdError::NoSuchTransaction(_))
        ));
        assert!(!backend.is_suspended("a"));
        assert!(matches!(
            backend.send_transaction(vec![1, 2, 3]).await,
            Err(LightwalletdError::BroadcastRejected { .. })
        ));
        assert!(!backend.is_suspended("a"));
        assert!(backend.fresh_tip().await.is_err());
        assert!(!backend.is_suspended("a"));
        assert!(backend.taddr_balance(Vec::new()).await.is_err());
        assert!(!backend.is_suspended("a"));
        // A new backend starts with nothing suspended.
        assert!(!clocked(&transport, &["a"]).0.is_suspended("a"));
    }

    /// T39.11.v: with every endpoint unreachable, activation still reports it after attempting each one.
    #[tokio::test]
    async fn every_endpoint_unreachable_is_reported_after_attempting_each() {
        let transport = Arc::new(FakeTransport::default());
        let mut down = Script::default();
        down.info = Some(Err(transport_failure()));
        transport.serve("https://a.naming.example:1", down);
        let mut down = Script::default();
        down.info = Some(Err(transport_failure()));
        transport.serve("https://b.naming.example:2", down);
        let (backend, _now) = clocked(&transport, &[
            "https://a.naming.example:1",
            "https://b.naming.example:2",
        ]);
        backend.exchange_ended("https://a.naming.example:1", backend.now(), Err(&transport_failure()));

        let err = backend.admitted().await.unwrap_err();
        assert!(matches!(err, LightwalletdError::AllUnreachable(_)), "{err:?}");
        assert_eq!(transport.called("https://a.naming.example:1", "info"), 1);
        assert_eq!(transport.called("https://b.naming.example:2", "info"), 1);
        assert!(
            backend.is_suspended("https://b.naming.example:2"),
            "a failed probe suspends"
        );
    }

    /// T39.11.u: a rejection names the endpoint, logs one warn line, is not retried and suspends nothing.
    #[tokio::test]
    async fn a_rejection_names_the_endpoint_in_the_error_and_in_one_warn_line() {
        let capturing = install_log_capture();
        let first = "https://user:secret@first.rejecting.example:9067/path?key=SECRET";
        let transport = Arc::new(FakeTransport::default());
        let mut a = healthy(&[]);
        a.send = Some(Err(EndpointError::Rejected {
            code: -26,
            message: "tx-expiring-soon".to_owned(),
        }));
        transport.serve(first, a);
        let mut b = healthy(&[]);
        b.send = Some(Ok(None));
        transport.serve("https://second.rejecting.example:9067", b);
        let (backend, _now) = clocked(&transport, &[first, "https://second.rejecting.example:9067"]);

        let err = backend.send_transaction(vec![1, 2, 3]).await.unwrap_err();
        assert_eq!(err, LightwalletdError::BroadcastRejected {
            endpoint: "https://first.rejecting.example:9067".to_owned(),
            code: -26,
            message: "tx-expiring-soon".to_owned(),
        });
        let text = err.to_string();
        assert!(text.contains("https://first.rejecting.example:9067") && text.contains("-26"));
        assert!(text.contains("tx-expiring-soon"));
        assert_eq!(transport.called("https://second.rejecting.example:9067", "send"), 0);
        assert!(!backend.is_suspended(first));

        if capturing {
            let lines: Vec<String> = captured_log_lines()
                .into_iter()
                .filter(|line| line.contains("first.rejecting.example"))
                .collect();
            let warns: Vec<&String> = lines.iter().filter(|line| line.starts_with("WARN ")).collect();
            assert_eq!(warns.len(), 1, "{lines:?}");
            assert!(warns[0].contains("https://first.rejecting.example:9067"));
            assert!(warns[0].contains("code -26") && warns[0].contains("tx-expiring-soon"));
        }
    }

    /// T39.11.t: no text, log line or debug form carries more of an endpoint than its host-only name.
    #[tokio::test]
    async fn endpoints_are_named_host_only_everywhere() {
        let capturing = install_log_capture();
        let failing = "https://user:secret@failing.naming.example:9067/path?key=SECRET";
        let healthy_a = "http://user:secret@a.naming.example:9067/path?key=SECRET";
        let healthy_b = "b.naming.example:9067/path?key=SECRET";
        let fork = "https://fork.naming.example:9067/path?key=SECRET";
        let transport = Arc::new(FakeTransport::default());
        let mut failing_script = Script::default();
        failing_script.info = Some(Err(EndpointError::Transport(
            FailureReason::Unreachable,
            format!("connect to {failing} refused"),
        )));
        transport.serve(failing, failing_script);
        transport.serve(healthy_a, healthy(&[]));
        transport.serve(healthy_b, healthy(&[]));
        transport.serve(fork, stale_fork());
        for server in [healthy_a, healthy_b] {
            transport.scripts.lock().get_mut(server).unwrap().tip_floor = Some(ARRR_TIP);
        }
        let servers = [failing, healthy_a, healthy_b, fork, "not a url SECRET"];
        let (backend, _now) = clocked(&transport, &servers);
        backend.bind_wallet(Arc::new(NoBinding));

        let mut texts = vec![format!("{backend:?}")];
        // The excluded set, a failing operation and a lower-layer text.
        backend.admitted().await.unwrap();
        for (server, reason) in backend.excluded_endpoints() {
            texts.push(format!("{server} {reason}"));
        }
        // A detection error and the all-failed error.
        transport.scripts.lock().get_mut(healthy_a).unwrap().tip_floor = None;
        transport.scripts.lock().get_mut(healthy_b).unwrap().tip_floor = None;
        for server in [healthy_a, healthy_b] {
            transport
                .scripts
                .lock()
                .get_mut(server)
                .unwrap()
                .tips
                .push_back(Err(EndpointError::Transport(
                    FailureReason::Unreachable,
                    format!(
                        "error sending request for url ({}) failed",
                        crate::node_url::lightwalletd_endpoint_url(server)
                    ),
                )));
        }
        texts.push(backend.fresh_tip().await.unwrap_err().to_string());
        texts.push(backend.scrub(&format!("dns error for {failing}"), failing));

        for text in &texts {
            for secret in ["user", "secret", "SECRET", "/path", "key="] {
                assert!(!text.contains(secret), "a credential part reaches a text");
            }
        }
        assert!(texts.iter().any(|t| t.contains("https://failing.naming.example:9067")));
        // An entry without a scheme takes the scheme the client uses.
        assert_eq!(backend.name(healthy_b), "https://b.naming.example:9067");
        // An entry that cannot be parsed is named by the placeholder and its list position.
        assert_eq!(backend.name("not a url SECRET"), "<invalid lightwalletd endpoint> #5");
        if capturing {
            for line in captured_log_lines()
                .into_iter()
                .filter(|l| l.contains("naming.example"))
            {
                for secret in ["user", "secret", "SECRET", "/path", "key="] {
                    assert!(!line.contains(secret), "a credential part reaches a log line");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// CRD ch.64 and the status note of 2026-12-15 after R39.11.31 (T39.11.w)
// ---------------------------------------------------------------------------------------------

mod node_holds {
    use super::htlc_index::{p2sh_script_pubkey, DetectionLog, HtlcIndexError, SentOutcome};
    use super::*;
    use crate::eth::alloy_compat::transport::test_support::{captured_log_lines_of_this_thread, install_log_capture};
    use crate::node_health::HoldReason;
    use crate::swap_evidence::SwapEvidencePolicy;

    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }

    fn connection_failure() -> EndpointError { status_error(tonic::Status::unavailable("connection reset")) }

    /// A backend over `servers`, all healthy at the same height, and the clock its suspensions are measured by.
    fn clocked(servers: &[&str]) -> (Arc<FakeTransport>, LightwalletdBackend, Arc<Mutex<f64>>) {
        let transport = Arc::new(FakeTransport::default());
        for server in servers {
            transport.serve(server, Script {
                tip_floor: Some(ARRR_TIP),
                ..healthy(&[])
            });
        }
        let now = Arc::new(Mutex::new(1_000.0));
        let clock = now.clone();
        let backend = backend_over(&transport, servers).with_clock(Arc::new(move || *clock.lock()));
        backend.bind_wallet(Arc::new(Bound));
        (transport, backend, now)
    }

    fn edit(transport: &FakeTransport, server: &str, change: impl FnOnce(&mut Script)) {
        change(transport.scripts.lock().get_mut(server).unwrap());
    }

    fn fail_next_tip(transport: &FakeTransport, server: &str, failure: EndpointError) {
        edit(transport, server, |script| script.tips.push_back(Err(failure)));
    }

    /// Moves the clock to the end of the suspension of `server` and checks that it ends `secs` from now.
    fn assert_suspended_for(backend: &LightwalletdBackend, now: &Mutex<f64>, server: &str, secs: f64) {
        *now.lock() += secs - 1.0;
        assert!(backend.is_suspended(server), "shorter than {secs} s");
        *now.lock() += 1.0;
        assert!(!backend.is_suspended(server), "longer than {secs} s");
    }

    /// T39.11.w (a): with three endpoints free the suspensions of one double up to one hour.
    #[tokio::test]
    async fn with_three_free_endpoints_the_suspensions_double_up_to_one_hour() {
        let (transport, backend, now) = clocked(&["a", "b", "c"]);
        for secs in [20., 40., 80., 160., 320., 640., 1_280., 2_560., 3_600., 3_600.] {
            fail_next_tip(&transport, "a", connection_failure());
            assert_eq!(backend.fresh_tip().await.unwrap().read, ARRR_TIP);
            assert_suspended_for(&backend, &now, "a", secs);
        }
    }

    /// T39.11.w (a): with two endpoints a suspension never doubles.
    #[tokio::test]
    async fn with_two_endpoints_every_suspension_lasts_20_s() {
        let (transport, backend, now) = clocked(&["a", "b"]);
        for _ in 0..4 {
            fail_next_tip(&transport, "a", connection_failure());
            assert_eq!(backend.fresh_tip().await.unwrap().read, ARRR_TIP);
            assert_suspended_for(&backend, &now, "a", 20.);
        }
    }

    /// T39.11.w (b), (c): `RESOURCE_EXHAUSTED` suspends for 300 s and no answer ends that earlier, also not a passed
    /// admission; with every endpoint suspended the operation still asks it.
    #[tokio::test]
    async fn resource_exhausted_suspends_for_300_s_and_an_answer_does_not_end_it() {
        let (transport, backend, now) = clocked(&["a", "b", "c"]);
        let exhausted = || status_error(tonic::Status::resource_exhausted("slow down"));
        fail_next_tip(&transport, "a", exhausted());
        backend.fresh_tip().await.unwrap();

        *now.lock() += 100.;
        assert_eq!(backend.server_tip("a").await, Ok(ARRR_TIP));
        assert!(backend.is_suspended("a"), "an answer does not end it");
        backend.age_admission(ADMISSION_REEVALUATION_INTERVAL);
        assert_eq!(backend.admitted().await.unwrap().len(), 3);
        assert_eq!(transport.called("a", "info"), 2, "admission asks it all the same");
        assert!(backend.is_suspended("a"), "a passed admission does not end it");

        for server in ["b", "c"] {
            edit(&transport, server, |script| script.tip_floor = None);
        }
        let asked = transport.called("a", "tip");
        assert_eq!(backend.fresh_tip().await.unwrap().read, ARRR_TIP);
        assert_eq!(transport.called("a", "tip"), asked + 1);

        assert_suspended_for(&backend, &now, "a", 200.);
        assert_eq!(backend.server_tip("a").await, Ok(ARRR_TIP));
        // The answer after its end started the row over.
        fail_next_tip(&transport, "a", connection_failure());
        assert!(backend.server_tip("a").await.is_err());
        assert_suspended_for(&backend, &now, "a", 20.);
    }

    /// T39.11.w (c): a service-level answer of any kind ends the suspension after a timeout and starts none.
    #[tokio::test]
    async fn a_service_level_answer_ends_a_suspension_and_starts_none() {
        let (transport, backend, now) = clocked(&["a"]);
        edit(&transport, "a", |script| {
            script.transaction = Some(Err(EndpointError::NotFound("unknown txid".to_owned())));
            script.send = Some(Err(EndpointError::Rejected {
                code: -26,
                message: "rejected".to_owned(),
            }));
            script.balance = Some(Err(EndpointError::NoAddressIndex(NO_ADDRESS_INDEX_MESSAGE.to_owned())));
        });
        for answer in ["not found", "rejected", "no address index", "undecodable"] {
            for suspended in [false, true] {
                // The admission runs first, so that only the answer below can end the suspension.
                backend.admitted().await.unwrap();
                *now.lock() += 1.;
                let admissions = transport.called("a", "info");
                if suspended {
                    fail_next_tip(
                        &transport,
                        "a",
                        status_error(tonic::Status::deadline_exceeded("too late")),
                    );
                    assert!(backend.server_tip("a").await.is_err());
                }
                assert_eq!(backend.is_suspended("a"), suspended, "before {answer}");
                let failed = match answer {
                    "not found" => backend.transaction([1; 32]).await.is_err(),
                    "rejected" => backend.send_transaction(vec![1, 2, 3]).await.is_err(),
                    "no address index" => backend.taddr_balance(Vec::new()).await.is_err(),
                    _ => {
                        fail_next_tip(&transport, "a", EndpointError::Service("undecodable".to_owned()));
                        backend.fresh_tip().await.is_err()
                    },
                };
                assert!(failed);
                assert_eq!(transport.called("a", "info"), admissions);
                assert!(!backend.is_suspended("a"), "after {answer}");
            }
        }
    }

    /// T39.11.w (a): two calls that run at the same time and both fail give one suspension of 20 s.
    #[tokio::test]
    async fn calls_that_fail_at_the_same_time_are_one_failure() {
        let (transport, backend, now) = clocked(&["a", "b", "c"]);
        edit(&transport, "a", |script| {
            script.send = Some(Err(connection_failure()));
            script.send_delay = Some(Duration::from_millis(100));
        });
        edit(&transport, "b", |script| script.send = Some(Ok(None)));
        backend.admitted().await.unwrap();

        let later = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            *now.lock() += 5.;
        };
        let (first, second, ()) = tokio::join!(
            backend.send_transaction(vec![1]),
            backend.send_transaction(vec![2]),
            later
        );
        assert!(first.is_ok() && second.is_ok());
        assert_eq!(transport.called("a", "send"), 2);
        assert_suspended_for(&backend, &now, "a", 20.);

        // A call that begins after the suspension began takes the next place.
        assert!(backend.send_transaction(vec![3]).await.is_ok());
        assert_suspended_for(&backend, &now, "a", 40.);
    }

    /// The two settings of CRD ch.64 R64.5 set the lengths.
    #[tokio::test]
    async fn the_settings_set_the_lengths_of_the_suspensions() {
        let (transport, backend, now) = clocked(&["a", "b", "c"]);
        let conf = json!({ "node_hold_start_s": 5, "node_hold_cap_s": 12 });
        let backend = backend.with_node_holds(NodeHoldSettings::from_conf(&conf).unwrap());
        for secs in [5., 10., 12., 12.] {
            fail_next_tip(&transport, "a", connection_failure());
            backend.fresh_tip().await.unwrap();
            assert_suspended_for(&backend, &now, "a", secs);
        }
    }

    /// Item (b) of the note: the reason of each failure of R39.11.31(a); every other status code is an answer.
    #[tokio::test]
    async fn every_transport_level_failure_has_its_reason() {
        let (transport, backend, now) = clocked(&["a"]);
        backend.admitted().await.unwrap();
        for (code, reason) in [
            (Code::Unavailable, FailureReason::Unreachable),
            (Code::DeadlineExceeded, FailureReason::Timeout),
            (Code::Cancelled, FailureReason::ServerError),
            (Code::Aborted, FailureReason::ServerError),
            (Code::ResourceExhausted, FailureReason::SlowDown),
        ] {
            fail_next_tip(&transport, "a", status_error(tonic::Status::new(code, "")));
            assert!(backend.server_tip("a").await.is_err());
            let health = backend.health.health(0, *now.lock()).unwrap();
            assert_eq!(health.reason, Some(HoldReason::Failure(reason)), "{code:?}");
            *now.lock() += 300.;
            assert_eq!(backend.server_tip("a").await, Ok(ARRR_TIP));
        }
        for code in [
            Code::Unknown,
            Code::InvalidArgument,
            Code::NotFound,
            Code::PermissionDenied,
            Code::FailedPrecondition,
            Code::OutOfRange,
            Code::Unimplemented,
            Code::Internal,
            Code::DataLoss,
            Code::Unauthenticated,
        ] {
            fail_next_tip(&transport, "a", status_error(tonic::Status::new(code, "")));
            assert!(backend.server_tip("a").await.is_err());
            let health = backend.health.health(0, *now.lock()).unwrap();
            assert_eq!(health.state, NodeState::Active, "{code:?}");
        }
    }

    /// R39.11.31(a), item (b) of the note, over the real transport: a connection that is refused and one that breaks,
    /// at any stage of a call, are `unreachable`, and never an answer.
    #[tokio::test]
    async fn a_refused_and_a_broken_connection_are_unreachable() {
        let transport = GrpcTransport::default();
        let free = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let refused = format!("http://{}", free.local_addr().unwrap());
        drop(free);
        let failure = transport.light_info(&refused).await.unwrap_err();
        assert_eq!(
            failure.transport_reason(),
            Some(FailureReason::Unreachable),
            "{failure:?}"
        );

        for stage in [
            ClosesAfter::TheConnect,
            ClosesAfter::TheRequest,
            ClosesAfter::TheAnswerBegan,
        ] {
            let (url, stub) = closing_stub(stage).await;
            let failure = transport.light_info(&url).await.unwrap_err();
            assert_eq!(
                failure.transport_reason(),
                Some(FailureReason::Unreachable),
                "{stage:?}: {failure:?}"
            );
            let read = transport.taddr_txids(&url, "t1", 1, 2).await;
            let error = read.error.expect("the stream broke");
            assert_eq!(
                error.transport,
                Some(FailureReason::Unreachable),
                "{stage:?}: {error:?}"
            );
            assert!(!error.serve_failure);
            stub.abort();
        }
    }

    /// R39.11.31(a), item (b) of the note, over the real transport: a stream that is reset after the answer began is a
    /// broken connection, whatever status code the client gives it, and a message that cannot be decoded is an answer.
    #[tokio::test]
    async fn a_reset_stream_is_unreachable_and_an_unreadable_message_is_an_answer() {
        for (stage, reason) in [
            (ClosesAfter::AStreamReset, Some(FailureReason::Unreachable)),
            (ClosesAfter::AnUnreadableMessage, None),
        ] {
            let (url, stub) = closing_stub(stage).await;
            // The stub closes the connection after each answer, so each call has a transport of its own.
            let failure = GrpcTransport::default().light_info(&url).await.unwrap_err();
            assert_eq!(failure.transport_reason(), reason, "{stage:?}: {failure:?}");
            let read = GrpcTransport::default().taddr_txids(&url, "t1", 1, 2).await;
            let error = read.error.expect("the stream failed");
            assert_eq!(error.transport, reason, "{stage:?}: {error:?}");
            assert_eq!(error.serve_failure, reason.is_none(), "{stage:?}: {error:?}");
            stub.abort();
        }
    }

    /// Item (d) of the note: an endpoint that admission does not admit is left out as not checked yet and is not
    /// suspended; a later admission that admits it takes the mark back.
    #[tokio::test]
    async fn an_endpoint_that_is_not_admitted_is_left_out_and_not_suspended() {
        let (transport, backend, now) = clocked(&["a", "fork", "down"]);
        transport.serve("fork", stale_fork());
        transport.serve("down", Script {
            info: Some(Err(connection_failure())),
            ..Script::default()
        });
        let left_out = || -> Vec<Option<LeftOutCause>> {
            let health = backend.health.snapshot(*now.lock());
            health.into_iter().map(|health| health.left_out).collect()
        };
        let not_checked = Some(LeftOutCause::NotChecked);
        assert_eq!(left_out(), [not_checked; 3], "before the first admission");

        assert_eq!(backend.admitted().await, Ok(vec!["a".to_owned()]));
        assert_eq!(left_out(), [None, not_checked, not_checked]);
        assert!(!backend.is_suspended("fork"), "being excluded suspends nothing");
        assert!(backend.is_suspended("down"));

        // The fork follows the chain again, `a` leaves it.
        transport.serve("fork", healthy(&[]));
        transport.serve("a", stale_fork());
        backend.age_admission(ADMISSION_REEVALUATION_INTERVAL);
        assert_eq!(backend.admitted().await, Ok(vec!["fork".to_owned()]));
        assert_eq!(left_out(), [not_checked, None, not_checked]);

        // An admission without any endpoint leaves every one out.
        transport.serve("fork", stale_fork());
        backend.age_admission(ADMISSION_REEVALUATION_INTERVAL);
        assert!(matches!(
            backend.admitted().await,
            Err(LightwalletdError::AllExcluded(_))
        ));
        assert_eq!(left_out(), [not_checked; 3]);
    }

    /// Item (d) of the note: an evaluation ends with its slowest endpoint. A failure that another call reports meanwhile on
    /// an admitted endpoint, after its reads were answered, keeps its suspension and its place in the row.
    #[tokio::test]
    async fn a_failure_during_an_evaluation_outlives_it() {
        let (transport, backend, now) = clocked(&["a", "b", "slow"]);
        assert_eq!(backend.admitted().await.unwrap().len(), 3);
        *now.lock() += 1.;
        backend.age_admission(ADMISSION_REEVALUATION_INTERVAL);
        edit(&transport, "slow", |script| {
            script.info_delay = Some(Duration::from_millis(400))
        });
        fail_next_tip(&transport, "a", connection_failure());

        let other_call = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(transport.called("a", "cache"), 2, "the reads of `a` are over");
            *now.lock() += 1.;
            assert!(backend.server_tip("a").await.is_err());
            assert!(backend.is_suspended("a"));
        };
        let (admitted, ()) = tokio::join!(backend.admitted(), other_call);
        assert_eq!(admitted.unwrap().len(), 3);
        assert!(backend.is_suspended("a"), "the evaluation ended the suspension");
        assert_eq!(backend.health.health(0, *now.lock()).unwrap().row, 1);
    }

    /// Item (c) of the note: a readiness probe that fails, or that is not answered within its bound, suspends the
    /// endpoint; one that is answered ends the suspension. A service-level answer does not count as heard from.
    #[tokio::test]
    async fn a_readiness_probe_reports_what_it_found() {
        use crate::swap_evidence::{ReadyMode, READY_WINDOW_SECS};

        let (a, b, c) = (
            "https://hold-lwd-a.example:9067",
            "https://hold-lwd-b.example:9067",
            "https://hold-lwd-c.example:9067",
        );
        let (transport, backend, now) = clocked(&[a, b, c]);
        backend.admitted().await.unwrap();
        *now.lock() += READY_WINDOW_SECS;

        // `a` is suspended, and `b` answers with an error: neither counts as heard from.
        fail_next_tip(&transport, a, connection_failure());
        fail_next_tip(&transport, b, EndpointError::Service("undecodable".to_owned()));
        for server in [a, b] {
            assert!(backend.server_tip(server).await.is_err());
        }
        assert!(backend.is_suspended(a));
        for node in 0..3 {
            assert!(!backend.health.heard_within(node, *now.lock(), READY_WINDOW_SECS));
        }

        // The probes: `a` answers, `b` fails, `c` holds the request.
        *now.lock() += 1.;
        edit(&transport, b, |script| script.tip_floor = None);
        edit(&transport, c, |script| script.tip_hold = true);
        let two_nodes = SwapEvidencePolicy::TwoNodes {
            hosts: vec!["a".into(), "b".into()],
        };
        let ready = backend
            .swap_evidence_ready("ARRRHLD", &two_nodes, ReadyMode::Strict)
            .await;
        assert!(ready.is_err());
        assert!(!backend.is_suspended(a), "the answered probe ended the suspension");
        assert!(backend.is_suspended(b), "the failed probe suspends");
        assert!(backend.is_suspended(c), "the probe without an answer suspends");
        let reason = |node| backend.health.health(node, *now.lock()).unwrap().reason;
        assert_eq!(reason(1), Some(HoldReason::Failure(FailureReason::Unreachable)));
        assert_eq!(reason(2), Some(HoldReason::Failure(FailureReason::Timeout)));
    }

    /// T39.11.w (e): an activation whose only endpoint fails twice at transport level and then answers succeeds with
    /// three evaluations, 2 s apart.
    #[tokio::test]
    async fn an_activation_evaluates_the_admission_again_until_an_endpoint_answers() {
        let (transport, backend, _now) = clocked(&["a"]);
        edit(&transport, "a", |script| {
            script.info_failures = VecDeque::from([connection_failure(), connection_failure()]);
        });
        let began = Instant::now();
        assert_eq!(backend.admitted_at_activation().await, Ok(vec!["a".to_owned()]));
        assert_eq!(transport.called("a", "info"), 3);
        assert!(began.elapsed() >= Duration::from_secs(4), "{:?}", began.elapsed());
        assert!(!backend.is_suspended("a"));
    }

    /// T39.11.w (e): an endpoint that never answers ends the activation after three evaluations, and its failures in all
    /// of them are one failure. An operation after that does not wait.
    #[tokio::test]
    async fn an_activation_without_any_answer_ends_after_three_evaluations() {
        let (transport, backend, now) = clocked(&["a", "b", "c"]);
        let backend = backend.with_activation_gap(Duration::from_millis(5));
        for server in ["a", "b", "c"] {
            edit(&transport, server, |script| {
                script.info = Some(Err(connection_failure()))
            });
        }
        // Each evaluation takes a second of the clock.
        let clock = now.clone();
        *transport.on_info.lock() = Some(Arc::new(move || *clock.lock() += 1. / 3.));
        assert!(matches!(
            backend.admitted_at_activation().await,
            Err(LightwalletdError::AllUnreachable(_))
        ));
        for (node, server) in ["a", "b", "c"].into_iter().enumerate() {
            assert_eq!(transport.called(server, "info"), 3);
            assert_eq!(backend.health.health(node, *now.lock()).unwrap().row, 1, "{server}");
        }

        *transport.on_info.lock() = None;
        assert!(backend.admitted_ordered().await.is_err());
        assert_eq!(transport.called("a", "info"), 4, "one evaluation");
    }

    /// T39.11.w (e): an admission in which an endpoint answered is not repeated, whatever its verdict: the endpoint is
    /// excluded, or its answer is a service-level one.
    #[tokio::test]
    async fn an_activation_does_not_repeat_an_admission_an_endpoint_answered() {
        for answer in [stale_fork(), Script {
            info: Some(Err(EndpointError::Service("unimplemented".to_owned()))),
            ..Script::default()
        }] {
            let (transport, backend, _now) = clocked(&["a", "down"]);
            transport.serve("a", answer);
            edit(&transport, "down", |script| {
                script.info = Some(Err(connection_failure()))
            });
            let backend = backend.with_activation_gap(Duration::from_millis(5));
            assert!(backend.admitted_at_activation().await.is_err());
            assert_eq!(transport.called("a", "info"), 1);
            assert_eq!(transport.called("down", "info"), 1);
        }
    }

    /// Item (e) of the note: an evaluation keeps the bounds it had, so an endpoint that takes 6 s to answer passes the
    /// first one.
    #[tokio::test]
    async fn a_slow_endpoint_passes_the_first_evaluation_of_an_activation() {
        let (transport, backend, _now) = clocked(&["a"]);
        edit(&transport, "a", |script| {
            script.info_delay = Some(Duration::from_secs(6))
        });
        assert_eq!(backend.admitted_at_activation().await, Ok(vec!["a".to_owned()]));
        assert_eq!(transport.called("a", "info"), 1);
    }

    /// Item (e) of the note: no evaluation begins later than 14 s after the first one began.
    #[tokio::test]
    async fn an_activation_begins_no_evaluation_after_14_s() {
        for (secs, evaluations) in [(6.9, 3), (7.1, 2), (13.9, 2), (14.1, 1)] {
            let (transport, backend, now) = clocked(&["a"]);
            let backend = backend.with_activation_gap(Duration::from_millis(5));
            edit(&transport, "a", |script| script.info = Some(Err(connection_failure())));
            *transport.on_info.lock() = Some(Arc::new(move || *now.lock() += secs));
            assert!(backend.admitted_at_activation().await.is_err());
            assert_eq!(transport.called("a", "info"), evaluations, "{secs} s for each");
        }
    }

    // ---- item (g) of the note: an early admission ----------------------------------------------

    /// From now on every read of `server` fails at transport level.
    fn go_down(transport: &FakeTransport, server: &str) {
        transport.serve(server, Script {
            info: Some(Err(connection_failure())),
            address_error: Some(connection_failure()),
            ..Script::default()
        });
    }

    /// From now on `server` is healthy.
    fn come_up(transport: &FakeTransport, server: &str) {
        transport.serve(server, Script {
            tip_floor: Some(ARRR_TIP),
            ..healthy(&[])
        });
    }

    /// [`clocked`] after its first admission, which found the last one of `servers` unreachable and admitted the others.
    async fn admitted_without_the_last(servers: &[&str]) -> (Arc<FakeTransport>, LightwalletdBackend, Arc<Mutex<f64>>) {
        let (transport, backend, now) = clocked(servers);
        let (last, others) = servers.split_last().unwrap();
        go_down(&transport, last);
        assert_eq!(backend.admitted().await.unwrap(), others);
        (transport, backend, now)
    }

    /// The next tip read of `server` fails with `failure`.
    async fn fail_a_read(
        transport: &FakeTransport,
        backend: &LightwalletdBackend,
        server: &str,
        failure: EndpointError,
    ) {
        fail_next_tip(transport, server, failure);
        assert!(backend.server_tip(server).await.is_err());
    }

    /// T39.11.w (g): two admitted endpoints go down. One of them and one that was unreachable during the admission come
    /// back, and the next agreed read asks both.
    #[tokio::test]
    async fn an_agreed_read_uses_an_endpoint_that_came_back() {
        let (transport, backend, _now) = admitted_without_the_last(&["a", "b", "back"]).await;
        let backend = backend.with_swap_evidence(SwapEvidencePolicy::TwoNodes {
            hosts: vec!["a".into(), "b".into()],
        });
        let script = p2sh_script_pubkey(&[7; 20]);
        let log = DetectionLog {
            coin: "ARRR",
            polling: false,
        };
        let sent = || backend.detect_funding(&script, ARRR_TIP - 10, &log);
        assert_eq!(sent().await.unwrap(), SentOutcome::NotSent);

        go_down(&transport, "a");
        go_down(&transport, "b");
        let undetermined = sent().await.unwrap_err();
        assert!(
            matches!(undetermined, HtlcIndexError::SwapEvidence(_)),
            "{undetermined:?}"
        );
        assert_eq!(transport.called("back", "info"), 1);

        come_up(&transport, "b");
        come_up(&transport, "back");
        assert_eq!(sent().await.unwrap(), SentOutcome::NotSent);
        assert_eq!(transport.called("back", "info"), 2);
        assert_eq!(transport.called("back", "tip"), 1);
    }

    /// T39.11.w (g): while the endpoint that was left out stays down, each failed attempt gives one evaluation.
    #[tokio::test]
    async fn failed_attempts_give_one_evaluation_each() {
        let (transport, backend, _now) = admitted_without_the_last(&["a", "down"]).await;
        // `a` passes every admission and fails every attempt.
        edit(&transport, "a", |script| script.tip_floor = None);
        for attempt in 1..=4 {
            for _ in 0..2 {
                assert_eq!(backend.admitted_ordered().await, Ok(vec!["a".to_owned()]));
            }
            assert_eq!(transport.called("down", "info"), attempt);
            assert!(backend.server_tip("a").await.is_err());
        }
        // Now `a` fails the admission as well.
        go_down(&transport, "a");
        for attempt in 5..=8 {
            assert!(matches!(
                backend.admitted_ordered().await,
                Err(LightwalletdError::AllUnreachable(_))
            ));
            assert_eq!(transport.called("down", "info"), attempt);
        }
    }

    /// T39.11.w (g): an admitted endpoint whose latest exchange was answered keeps the admission, whatever the answer was
    /// and whether the endpoint is suspended. Once the latest exchange of every one failed, the admission is evaluated.
    #[tokio::test]
    async fn an_answer_of_an_admitted_endpoint_keeps_the_admission() {
        let exhausted = || status_error(tonic::Status::resource_exhausted("slow down"));
        for answer in ["no failure", "a result", "a service-level answer", "a result on hold"] {
            let (transport, backend, _now) = admitted_without_the_last(&["a", "b", "down"]).await;
            fail_a_read(&transport, &backend, "a", exhausted()).await;
            match answer {
                "no failure" => (),
                "a result" => {
                    fail_a_read(&transport, &backend, "b", connection_failure()).await;
                    assert_eq!(backend.server_tip("b").await, Ok(ARRR_TIP));
                },
                "a service-level answer" => {
                    fail_a_read(&transport, &backend, "b", connection_failure()).await;
                    let undecodable = EndpointError::Service("undecodable".to_owned());
                    fail_a_read(&transport, &backend, "b", undecodable).await;
                },
                _ => {
                    fail_a_read(&transport, &backend, "b", exhausted()).await;
                    assert_eq!(backend.server_tip("b").await, Ok(ARRR_TIP));
                    assert!(backend.is_suspended("a") && backend.is_suspended("b"));
                },
            }
            for _ in 0..2 {
                assert_eq!(backend.admitted().await.unwrap(), ["a", "b"]);
            }
            assert_eq!(transport.called("down", "info"), 1, "{answer}");

            fail_a_read(&transport, &backend, "b", connection_failure()).await;
            assert_eq!(backend.admitted().await.unwrap(), ["a", "b"]);
            assert_eq!(transport.called("down", "info"), 2, "after {answer}");
        }
    }

    /// T39.11.w (g): with no endpoint left out, or only one that was excluded for its verdict, the failure of every
    /// admitted endpoint does not end the admission early.
    #[tokio::test]
    async fn without_an_unreachable_endpoint_the_admission_stays() {
        for (third, admitted) in [(healthy(&[]), vec!["a", "b", "c"]), (stale_fork(), vec!["a", "b"])] {
            let (transport, backend, _now) = clocked(&["a", "b", "c"]);
            transport.serve("c", third);
            assert_eq!(backend.admitted().await.unwrap(), admitted);
            for server in &admitted {
                fail_a_read(&transport, &backend, server, connection_failure()).await;
            }
            assert_eq!(backend.admitted().await.unwrap(), admitted);
            assert_eq!(transport.called("a", "info"), 1, "{admitted:?}");
        }
    }

    /// T39.11.w (g): two uses at the same time give one evaluation, and one line in the log that names no endpoint.
    #[tokio::test]
    async fn two_uses_at_the_same_time_share_an_early_evaluation() {
        let capturing = install_log_capture();
        let servers = ["https://early-a.example:9067", "https://early-back.example:9067"];
        let (transport, backend, _now) = admitted_without_the_last(&servers).await;
        let early_lines = || -> Vec<String> {
            let lines = captured_log_lines_of_this_thread().into_iter();
            lines.filter(|line| line.contains("checked again early")).collect()
        };
        fail_a_read(&transport, &backend, servers[0], connection_failure()).await;
        come_up(&transport, servers[1]);
        for server in servers {
            edit(&transport, server, |script| {
                script.info_delay = Some(Duration::from_millis(50))
            });
        }
        assert!(early_lines().is_empty());

        let (first, second) = tokio::join!(backend.admitted(), backend.admitted());
        assert_eq!(first.unwrap(), servers);
        assert_eq!(second.unwrap(), servers);
        for server in servers {
            assert_eq!(transport.called(server, "info"), 2);
        }
        if capturing {
            let lines = early_lines();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(
                lines[0].starts_with("INFO ") && !lines[0].contains("example"),
                "{lines:?}"
            );
        }
    }

    /// T39.11.w (g): an endpoint that is back on another branch than the wallet's stays excluded, and then gives no reason
    /// for another evaluation.
    #[tokio::test]
    async fn an_endpoint_that_is_back_on_another_branch_stays_excluded() {
        let (transport, backend, _now) = admitted_without_the_last(&["a", "fork"]).await;
        fail_a_read(&transport, &backend, "a", connection_failure()).await;
        transport.serve("fork", stale_fork());
        for _ in 0..2 {
            assert_eq!(backend.admitted().await.unwrap(), ["a"]);
            assert_eq!(transport.called("fork", "info"), 2);
            let excluded = backend.cached.lock().as_ref().unwrap().outcome.excluded.clone();
            assert!(
                matches!(&excluded[..], [(server, ExclusionReason::OutsideWalletBranch { .. })] if server == "https://fork"),
                "{excluded:?}"
            );
            fail_a_read(&transport, &backend, "a", connection_failure()).await;
        }

        // The same with `a` down for the admission as well: no endpoint is left.
        let (transport, backend, _now) = admitted_without_the_last(&["a", "fork"]).await;
        go_down(&transport, "a");
        assert!(backend.server_tip("a").await.is_err());
        transport.serve("fork", stale_fork());
        assert!(matches!(
            backend.admitted().await,
            Err(LightwalletdError::AllExcluded(_))
        ));
        assert_eq!(transport.called("fork", "tip"), 0);
    }

    /// T39.11.w (g): a wallet without scanned blocks still needs two endpoints that agree. One that is back alone is
    /// refused, with the identifiers observed.
    #[tokio::test]
    async fn an_early_admission_needs_two_endpoints_for_a_wallet_without_scanned_blocks() {
        struct Unscanned;
        impl WalletBranchStore for Unscanned {
            fn state(&self) -> Result<WalletBranchState, String> { Ok(fresh_wallet()) }

            fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
        }

        let (transport, backend, _now) = clocked(&["a", "b", "back"]);
        backend.bind_wallet(Arc::new(Unscanned));
        go_down(&transport, "back");
        assert_eq!(backend.admitted().await.unwrap(), ["a", "b"]);
        for server in ["a", "b"] {
            go_down(&transport, server);
            assert!(backend.server_tip(server).await.is_err());
        }
        come_up(&transport, "back");
        match backend.admitted().await {
            Err(LightwalletdError::NoBranchMajority(observed)) => {
                assert!(observed.contains("37a5165b x1"), "{observed}")
            },
            other => panic!("{other:?}"),
        }
        assert_eq!(transport.called("back", "tip"), 0);
    }

    /// T39.11.w (g): 300 s stays the longest age of an admission when nothing failed.
    #[tokio::test]
    async fn an_admission_without_a_failure_ends_after_300_s() {
        let (transport, backend, _now) = admitted_without_the_last(&["a", "down"]).await;
        backend.age_admission(Duration::from_secs(290));
        assert_eq!(backend.admitted().await.unwrap(), ["a"]);
        assert_eq!(transport.called("a", "info"), 1);
        backend.age_admission(Duration::from_secs(10));
        assert_eq!(backend.admitted().await.unwrap(), ["a"]);
        assert_eq!(transport.called("a", "info"), 2);
    }
}

// ---------------------------------------------------------------------------------------------
// R100 (CRD ch.51 §51.6G, T42): payment state, confirmations and the chain time of the refund gate agree
// between two endpoints on distinct hosts
// ---------------------------------------------------------------------------------------------

mod r100 {
    use super::*;
    use crate::swap_evidence::SwapEvidencePolicy;

    fn two_nodes() -> SwapEvidencePolicy {
        SwapEvidencePolicy::TwoNodes {
            hosts: vec!["a".to_owned(), "b".to_owned()],
        }
    }

    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }

    fn agreeing(transport: &Arc<FakeTransport>, servers: &[&str], policy: SwapEvidencePolicy) -> LightwalletdBackend {
        let backend = backend_over(transport, servers).with_swap_evidence(policy);
        backend.bind_wallet(Arc::new(Bound));
        backend
    }

    /// An endpoint at `tip` whose clock runs `offset` seconds ahead.
    fn at(tip: u64, offset: u32) -> Script {
        Script {
            tip_floor: Some(tip),
            block_time_offset: offset,
            ..healthy(&[])
        }
    }

    // The block at height h has time 1000 + h + offset, so the median of the last 11 blocks ending at tip 100 is
    // 1095 + offset.
    const LOCK_BETWEEN: u64 = 1_100;

    /// Two endpoints whose medians differ but are both past the lock open the gate; one before it does not.
    #[tokio::test]
    async fn two_chain_times_that_differ_but_are_both_past_the_lock_agree() {
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", at(100, 10));
        transport.serve("b", at(100, 50));
        let backend = agreeing(&transport, &["a", "b"], two_nodes());

        // Medians 1105 and 1145, lock 1100: both past.
        let mtp = backend.median_time_past_agreed(11, LOCK_BETWEEN).await.unwrap();
        assert_eq!(mtp, 1_105, "the answer of the first agreeing endpoint");

        // Lock 1120: a is before it, b is past it.
        let error = backend.median_time_past_agreed(11, 1_120).await.unwrap_err();
        assert!(error.contains("disagree"), "{error}");

        // Lock 1200: both before it, which is an agreement that the gate is closed.
        let mtp = backend.median_time_past_agreed(11, 1_200).await.unwrap();
        assert!(u64::from(mtp) <= 1_200);
    }

    #[tokio::test]
    async fn the_chain_time_of_one_answering_endpoint_is_undetermined() {
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", at(100, 10));
        transport.serve("b", healthy(&[])); // no tip scripted: its read fails
        let backend = agreeing(&transport, &["a", "b"], two_nodes());

        let error = backend.median_time_past_agreed(11, LOCK_BETWEEN).await.unwrap_err();

        assert!(error.contains("fewer than two"), "{error}");
    }

    /// With `swap_evidence_node` set, that endpoint's chain time alone is taken, and when it is silent no other
    /// is asked.
    #[tokio::test]
    async fn a_trusted_endpoint_gives_the_chain_time_alone_and_when_silent_no_other_is_asked() {
        let trusted = SwapEvidencePolicy::Trusted { node: "a".to_owned() };
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", at(100, 10));
        transport.serve("b", at(100, 50));
        let backend = agreeing(&transport, &["a", "b"], trusted.clone());
        assert_eq!(backend.median_time_past_agreed(11, LOCK_BETWEEN).await.unwrap(), 1_105);
        assert_eq!(transport.called("b", "time"), 0);

        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", healthy(&[]));
        transport.serve("b", at(100, 50));
        let backend = agreeing(&transport, &["a", "b"], trusted);
        let error = backend.median_time_past_agreed(11, LOCK_BETWEEN).await.unwrap_err();
        assert!(error.contains("trusted node did not answer"), "{error}");
    }

    #[tokio::test]
    async fn an_insufficient_coin_reads_no_chain_time_and_asks_nothing() {
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", at(100, 10));
        let backend = agreeing(&transport, &["a"], SwapEvidencePolicy::Insufficient { hosts: 1 });

        assert!(backend.median_time_past_agreed(11, LOCK_BETWEEN).await.is_err());
        assert!(backend.payment_agreed([1; 32]).await.is_err());
        assert!(backend
            .confirmations_agreed(&H256Json::from([1; 32]), 0, 1)
            .await
            .is_err());
        assert!(transport.calls.lock().is_empty(), "{:?}", transport.calls.lock());
    }

    /// `read` in a relaxing scope, with the number of reads that took a single answer.
    async fn relaxed<T>(read: impl std::future::Future<Output = T>) -> (T, usize) {
        let scope = crate::one_host_refund::OneHostScope::relaxing();
        let outcome = crate::one_host_refund::within(scope.clone(), read).await;
        (outcome, scope.single_answers())
    }

    /// T83: in a relaxing scope the one answering endpoint opens the gate and gives the own payment; a chain time
    /// before the lock and the counterparty's payment are not taken from it.
    #[tokio::test]
    async fn t83_one_answering_endpoint_is_taken_toward_the_refund_only() {
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", payment(b"own", Some(90)));
        transport.serve("b", healthy(&[]));
        let backend = agreeing(&transport, &["a", "b"], two_nodes());

        // The median of the endpoint is 1095.
        assert!(backend.median_time_past_agreed(11, 1_000).await.is_err());
        let (mtp, singles) = relaxed(backend.median_time_past_agreed(11, 1_000)).await;
        assert_eq!(mtp, Ok(1_095));
        assert_eq!(singles, 1);
        let (mtp, singles) = relaxed(backend.median_time_past_agreed(11, 1_200)).await;
        assert!(mtp.is_err());
        assert_eq!(singles, 0);

        let (own, singles) = relaxed(backend.own_payment_agreed([1; 32])).await;
        assert_eq!(own.unwrap().data, b"own".to_vec());
        assert_eq!(singles, 1);
        let (other, singles) = relaxed(backend.payment_agreed([1; 32])).await;
        assert!(other.is_err());
        assert_eq!(singles, 0);
    }

    /// T83: a coin whose list is too short for R100 asks its one endpoint in a relaxing scope only.
    #[tokio::test]
    async fn t83_an_insufficient_coin_asks_its_one_endpoint_in_a_relaxing_scope() {
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", payment(b"own", Some(90)));
        let backend = agreeing(&transport, &["a"], SwapEvidencePolicy::Insufficient { hosts: 1 });
        assert!(backend.own_payment_agreed([1; 32]).await.is_err());
        assert!(transport.calls.lock().is_empty(), "{:?}", transport.calls.lock());

        let (mtp, singles) = relaxed(backend.median_time_past_agreed(11, 1_000)).await;
        assert_eq!(mtp, Ok(1_095));
        assert_eq!(singles, 1);
        let (own, singles) = relaxed(backend.own_payment_agreed([1; 32])).await;
        assert_eq!(own.unwrap().data, b"own".to_vec());
        assert_eq!(singles, 1);
    }

    fn payment(data: &[u8], height: Option<u64>) -> Script {
        Script {
            transaction: Some(Ok(RawTx {
                data: data.to_vec(),
                height,
            })),
            ..at(100, 0)
        }
    }

    #[tokio::test]
    async fn the_payment_is_read_from_two_endpoints_that_return_the_same_bytes() {
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", payment(b"tx", Some(90)));
        transport.serve("b", payment(b"tx", None));
        transport.serve("c", payment(b"other", Some(90)));
        let backend = agreeing(&transport, &["a", "b", "c"], two_nodes());

        assert_eq!(backend.payment_agreed([1; 32]).await.unwrap().data, b"tx".to_vec());

        // They differ: undetermined, and the third endpoint is not asked to outvote them.
        transport.serve("b", payment(b"forged", Some(90)));
        let error = backend.payment_agreed([1; 32]).await.unwrap_err();
        assert!(error.contains("disagree"), "{error}");
        assert_eq!(transport.called("c", "tx"), 0);
    }

    #[tokio::test]
    async fn the_confirmations_are_decided_by_two_endpoints_each_reading_its_own_tip() {
        let transport = Arc::new(FakeTransport::default());
        // Mined at 95: depth 6 at tip 100.
        transport.serve("a", payment(b"tx", Some(95)));
        transport.serve("b", payment(b"tx", Some(95)));
        let backend = agreeing(&transport, &["a", "b"], two_nodes());
        let tx = H256Json::from([1; 32]);

        assert_eq!(
            backend.confirmations_agreed(&tx, 0, 6).await.unwrap(),
            ConfirmationDecision::Reached
        );
        assert_eq!(
            backend.confirmations_agreed(&tx, 0, 7).await.unwrap(),
            ConfirmationDecision::NotYet
        );

        // One endpoint is a block behind: they differ at depth 6, which is undetermined, not reached.
        transport.serve("b", Script {
            tip_floor: Some(99),
            ..payment(b"tx", Some(95))
        });
        let error = backend.confirmations_agreed(&tx, 0, 6).await.unwrap_err();
        assert!(error.contains("disagree"), "{error}");
    }

    #[tokio::test]
    async fn a_trusted_endpoint_decides_the_confirmations_alone() {
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", payment(b"tx", Some(95)));
        transport.serve("b", healthy(&[]));
        let backend = agreeing(&transport, &["a", "b"], SwapEvidencePolicy::Trusted {
            node: "a".to_owned(),
        });

        assert_eq!(
            backend
                .confirmations_agreed(&H256Json::from([1; 32]), 0, 6)
                .await
                .unwrap(),
            ConfirmationDecision::Reached
        );
        assert_eq!(transport.called("b", "tx"), 0);
    }

    /// The wait does not return on one endpoint's say-so: with the second endpoint behind, it keeps waiting.
    #[tokio::test]
    async fn the_confirmation_wait_does_not_finish_while_the_endpoints_disagree() {
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", payment(b"tx", Some(95)));
        transport.serve("b", Script {
            tip_floor: Some(99),
            ..payment(b"tx", Some(95))
        });
        let client = LightwalletdClient(Arc::new(agreeing(&transport, &["a", "b"], two_nodes())));

        let waited = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            client.wait_for_confirmations(H256Json::from([1; 32]), 0, 6, u64::MAX / 2_000, 1),
        )
        .await;

        assert!(waited.is_err(), "the wait is still going: {waited:?}");
    }

    #[tokio::test]
    async fn the_confirmation_wait_finishes_once_two_endpoints_agree() {
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", payment(b"tx", Some(95)));
        transport.serve("b", payment(b"tx", Some(95)));
        let client = LightwalletdClient(Arc::new(agreeing(&transport, &["a", "b"], two_nodes())));

        client
            .wait_for_confirmations(H256Json::from([1; 32]), 0, 6, u64::MAX / 2_000, 0)
            .await
            .unwrap();
    }

    /// Chain times and confirmations of two endpoints whose tips are within the gap decide; beyond it they are
    /// undetermined (TipGap).
    #[tokio::test]
    async fn the_tip_gap_applies_to_the_chain_time_and_the_confirmations() {
        let gap = |error: String| error.contains("tips of the nodes differ too much");

        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", at(100, 10));
        transport.serve("b", at(100 + CHAIN_TIME_MAX_TIP_GAP_BLOCKS, 10));
        let backend = agreeing(&transport, &["a", "b"], two_nodes());
        assert!(backend.median_time_past_agreed(11, LOCK_BETWEEN).await.is_ok());

        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", at(100, 10));
        transport.serve("b", at(100 + CHAIN_TIME_MAX_TIP_GAP_BLOCKS + 1, 10));
        let backend = agreeing(&transport, &["a", "b"], two_nodes());
        assert!(gap(backend
            .median_time_past_agreed(11, LOCK_BETWEEN)
            .await
            .unwrap_err()));

        let tx = H256Json::from([1; 32]);
        let transport = Arc::new(FakeTransport::default());
        transport.serve("a", payment(b"tx", Some(50)));
        transport.serve("b", Script {
            tip_floor: Some(100 + CONFIRMATION_MAX_TIP_GAP_BLOCKS),
            ..payment(b"tx", Some(50))
        });
        let backend = agreeing(&transport, &["a", "b"], two_nodes());
        assert_eq!(
            backend.confirmations_agreed(&tx, 0, 6).await.unwrap(),
            ConfirmationDecision::Reached
        );

        transport.serve("b", Script {
            tip_floor: Some(100 + CONFIRMATION_MAX_TIP_GAP_BLOCKS + 1),
            ..payment(b"tx", Some(50))
        });
        assert!(gap(backend.confirmations_agreed(&tx, 0, 6).await.unwrap_err()));
    }

    /// CRD ch.51 R80/R81: the WARN of an undetermined read names the ticker, the step, the reason class and the
    /// policy kind, and no host, label or answer of a node. The nodes are in the error text and the DEBUG line.
    #[test]
    fn the_warning_of_an_undetermined_read_names_no_node() {
        let transport = Arc::new(FakeTransport::default());
        let backend = agreeing(&transport, &["a", "b"], SwapEvidencePolicy::Trusted {
            node: "https://user:secret@lwd.example.org:443".to_owned(),
        })
        .with_ticker("ARRR");
        let undetermined = crate::swap_evidence::Undetermined {
            reason: UndeterminedReason::Disagree,
            per_node: vec![
                ("lwd1.example.org:443".to_owned(), "spent by 5ec3e7".to_owned()),
                ("lwd2.example.org:9067".to_owned(), "not spent".to_owned()),
            ],
        };

        let warning = backend.warning_of("the spend of the HTLC output", &undetermined);

        assert!(warning.starts_with("ARRR: "), "{warning}");
        assert!(
            warning.contains("the spend of the HTLC output") && warning.contains("the nodes disagree"),
            "{warning}"
        );
        assert!(warning.contains("trusted node"), "{warning}");
        assert!(warning.contains("swap_evidence_node"), "the fixes are named");
        for forbidden in [
            "example.org",
            "lwd1",
            "lwd2",
            "9067",
            "spent by",
            "not spent",
            "user",
            "secret",
        ] {
            assert!(!warning.contains(forbidden), "the warning names a node or an answer");
        }
        // The error text for the caller keeps the labels and what each node said.
        let text = LightwalletdBackend::undetermined_text(&undetermined);
        assert!(
            text.contains("lwd1.example.org:443") && text.contains("spent by 5ec3e7"),
            "{text}"
        );
    }

    #[test]
    fn zcoin_has_adopted_r100() {
        assert!(crate::swap_evidence::family_adopted(
            crate::swap_evidence::SwapFamily::Zcoin
        ));
    }
}

/// The readiness check before a swap starts (maintainer decision of 2026-11-25/26 under CRD ch.51 R100): two
/// admitted endpoints on distinct hosts must answer. An endpoint that answered within the window counts with no probe;
/// an unknown one is asked for its latest block once, and not again within the window; a trusted endpoint must answer.
#[tokio::test]
async fn swap_evidence_readiness_of_the_endpoints() {
    let transport = Arc::new(FakeTransport::default());
    let (a, b, c) = (
        "https://rdy-lwd-a.example:9067",
        "https://rdy-lwd-b.example:9067",
        "https://rdy-lwd-c.example:9067",
    );
    transport.serve(a, Script {
        tip_floor: Some(100),
        ..healthy(&[])
    });
    transport.serve(b, healthy(&[]));
    transport.serve(c, healthy(&[]));
    let backend = backend_over(&transport, &[a, b, c]);
    let two_nodes = SwapEvidencePolicy::TwoNodes {
        hosts: vec!["a".into(), "b".into()],
    };
    // Every endpoint is admitted; the answers of the admission are forgotten, as if they were older than the window.
    assert_eq!(backend.admitted().await.unwrap().len(), 3);
    backend.forget_readiness_answers();

    // `a` answered a read just now; `b` and `c` fail their probe: one host answering is too few.
    backend.exchange_ended(a, backend.now(), Ok(()));
    let error = backend
        .swap_evidence_ready("ARRRRDY", &two_nodes, crate::swap_evidence::ReadyMode::Strict)
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "ARRRRDY: swap evidence not available (fewer than two hosts answering)"
    );
    assert!(!error.contains("example"), "{error}");
    assert_eq!(transport.called(a, "tip"), 0, "an endpoint that answered is not probed");
    assert_eq!(transport.called(b, "tip"), 1);
    assert_eq!(transport.called(c, "tip"), 1);

    // Within the window nothing is probed again, even once `b` answers.
    transport.serve(b, Script {
        tip_floor: Some(100),
        ..Script::default()
    });
    assert!(backend
        .swap_evidence_ready("ARRRRDY", &two_nodes, crate::swap_evidence::ReadyMode::Strict)
        .await
        .is_err());
    assert_eq!(transport.called(b, "tip"), 1);

    // Two endpoints that answered: ready, nothing sent.
    backend.exchange_ended(b, backend.now(), Ok(()));
    assert_eq!(
        backend
            .swap_evidence_ready("ARRRRDY", &two_nodes, crate::swap_evidence::ReadyMode::Strict)
            .await,
        Ok(())
    );
    assert_eq!(transport.called(a, "tip") + transport.called(b, "tip"), 1);

    // A trusted endpoint that does not answer is not stood in for.
    let trusted = SwapEvidencePolicy::Trusted { node: c.to_owned() };
    assert_eq!(
        backend
            .swap_evidence_ready("ARRRRDY", &trusted, crate::swap_evidence::ReadyMode::Strict)
            .await,
        Err("ARRRRDY: swap evidence not available (the trusted node is not answering)".to_owned())
    );
    let trusted_a = SwapEvidencePolicy::Trusted { node: a.to_owned() };
    assert_eq!(
        backend
            .swap_evidence_ready("ARRRRDY", &trusted_a, crate::swap_evidence::ReadyMode::Strict)
            .await,
        Ok(())
    );
}

/// The readiness check judges the admitted endpoints only, the ones the swap reads ask: an endpoint excluded by
/// admission (here one on a stale branch) never counts as answering, although it answered the admission and would
/// answer its latest block, and an excluded trusted endpoint is not ready.
#[tokio::test]
async fn swap_evidence_readiness_ignores_an_excluded_endpoint() {
    struct Bound;
    impl WalletBranchStore for Bound {
        fn state(&self) -> Result<WalletBranchState, String> { Ok(scanned_wallet(IRONWOOD_BRANCH)) }

        fn record(&self, _: u32) -> Result<(), String> { Ok(()) }
    }

    let transport = Arc::new(FakeTransport::default());
    let (fork, a) = ("https://rdy-lwd-fork.example:9067", "https://rdy-lwd-ok.example:9067");
    transport.serve(fork, Script {
        tip_floor: Some(ARRR_TIP + 5_000),
        ..stale_fork()
    });
    transport.serve(a, Script {
        tip_floor: Some(ARRR_TIP),
        ..healthy(&[])
    });
    let backend = backend_over(&transport, &[fork, a]);
    backend.bind_wallet(Arc::new(Bound));
    let two_nodes = SwapEvidencePolicy::TwoNodes {
        hosts: vec!["a".into(), "b".into()],
    };
    // The readiness check reads the last admission; it never runs one.
    backend.admitted().await.unwrap();

    assert_eq!(
        backend
            .swap_evidence_ready("ARRRXCL", &two_nodes, crate::swap_evidence::ReadyMode::Strict)
            .await,
        Err("ARRRXCL: swap evidence not available (fewer than two hosts answering)".to_owned())
    );
    assert_eq!(backend.excluded_endpoints().len(), 1, "the stale endpoint is excluded");
    assert_eq!(transport.called(fork, "tip"), 0, "an excluded endpoint is not probed");

    let trusted_fork = SwapEvidencePolicy::Trusted { node: fork.to_owned() };
    assert_eq!(
        backend
            .swap_evidence_ready("ARRRXCL", &trusted_fork, crate::swap_evidence::ReadyMode::Strict)
            .await,
        Err("ARRRXCL: swap evidence not available (the trusted node is not answering)".to_owned())
    );
    assert_eq!(transport.called(fork, "tip"), 0);
    let trusted_a = SwapEvidencePolicy::Trusted { node: a.to_owned() };
    assert_eq!(
        backend
            .swap_evidence_ready("ARRRXCL", &trusted_a, crate::swap_evidence::ReadyMode::Strict)
            .await,
        Ok(())
    );
}

/// The readiness check never starts an admission round: a stale admission is read as it is, and a backend with no
/// admission yet has no endpoint answering. A transport that holds `GetLightdInfo` cannot delay the check.
#[tokio::test]
async fn swap_evidence_readiness_never_starts_an_admission() {
    let transport = Arc::new(FakeTransport::default());
    let (a, b) = ("https://rdy-lwd-s1.example:9067", "https://rdy-lwd-s2.example:9067");
    transport.serve(a, healthy(&[]));
    transport.serve(b, healthy(&[]));
    let backend = backend_over(&transport, &[a, b]);
    let two_nodes = SwapEvidencePolicy::TwoNodes {
        hosts: vec!["a".into(), "b".into()],
    };

    // No admission yet: nothing answers, nothing is asked.
    assert_eq!(
        backend
            .swap_evidence_ready("ARRRSTL", &two_nodes, crate::swap_evidence::ReadyMode::Strict)
            .await,
        Err("ARRRSTL: swap evidence not available (fewer than two hosts answering)".to_owned())
    );
    for server in [a, b] {
        for method in ["info", "cache", "tip"] {
            assert_eq!(transport.called(server, method), 0);
        }
    }

    // A stale admission, and endpoints that hold `GetLightdInfo`: the check ends within the probe bound, over the
    // endpoints of that admission, and sends no admission request.
    assert_eq!(backend.admitted().await.unwrap().len(), 2);
    backend.forget_readiness_answers();
    backend.age_admission(ADMISSION_REEVALUATION_INTERVAL + Duration::from_secs(1));
    let (info_a, info_b) = (transport.called(a, "info"), transport.called(b, "info"));
    for server in [a, b] {
        transport.serve(server, Script {
            info_hold: true,
            tip_floor: Some(100),
            ..Script::default()
        });
    }
    let result = tokio::time::timeout(
        Duration::from_secs_f64(crate::swap_evidence::READY_PROBE_TIMEOUT_SECS + 1.0),
        backend.swap_evidence_ready("ARRRSTL", &two_nodes, crate::swap_evidence::ReadyMode::Strict),
    )
    .await
    .expect("the readiness check is bounded by the probe timeout");
    assert_eq!(result, Ok(()));
    assert_eq!(transport.called(a, "info"), info_a);
    assert_eq!(transport.called(b, "info"), info_b);
    assert_eq!(
        transport.called(a, "cache") + transport.called(b, "cache"),
        2,
        "admission asked once each"
    );
}
