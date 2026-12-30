//! The swap contract's code check (CRD ch.21 R21.B2).
//!
//! A TRON coin that can trade is bound to a swap contract, and maybe a fallback contract, by its activation
//! request. The runtime code of each bound contract must be the reviewed build's, [`REVIEWED_SWAP_CONTRACT_SHA256`].
//!
//! # Invariants
//!
//! - The code is asked of each node of the coin's list on its own ([`TronApiClient::get_contract_info_from_node`],
//!   no failover) and counts only through the core's agreement ([`crate::swap_evidence::agree`]) under the coin's
//!   evidence policy: two distinct hosts, or the one trusted node (`swap_evidence_node`), or the one host of a coin
//!   relaxed by `swap_evidence_allow_single_host`, which counts as the trusted node.
//! - Per contract address there are three outcomes. [`ContractOutcome::Verified`] and [`ContractOutcome::Differs`]
//!   are kept for the life of the process, shared by a platform, its tokens and a later activation of the same
//!   address, and are never read again. [`ContractOutcome::NotConfirmed`] keeps nothing: the next readiness call
//!   reads again.
//! - Only new swaps are affected. The wallet activates whatever the outcome, and a swap that is already running
//!   keeps claiming and refunding against its stored contract.
//! - A coin that binds no contract (a wallet-only coin) reads nothing.
//! - The agreement's decision is the hash of the code, so two hosts that both return other code are `Differs`,
//!   while two hosts that return different answers are `NotConfirmed` (no outvoting).

use crate::eth::tron::api::{ContractInfoResponse, TronApiClient};
use crate::eth::tron::TronAddress;
use crate::eth::EthCoin;
use crate::swap_evidence::{self, node_name, Agreement, Undetermined};
use crate::{MarketCoinOps, MmCoin};
use common::log::{debug, warn};
use ethereum_types::Address;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// The sha256 of the runtime code of the reviewed build of the public V1 TRON swap contract, in hex (CRD ch.21
/// R21.B2). A contract whose code hashes to anything else is not the one the swap protocol was reviewed against.
pub(crate) const REVIEWED_SWAP_CONTRACT_SHA256: &str =
    "bc0b35a2c2501f843f6498db6e001153f213e714485f8361b91e17d2e5ceb693";

/// What the check found for one contract address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContractOutcome {
    /// The nodes agree that the code is the reviewed build's. Kept for the life of the process.
    Verified,
    /// The nodes agree that the code is something else, or that there is none. Kept for the life of the process.
    Differs,
    /// A node failed, the nodes disagree, or too few answered. Nothing is kept; the reason says why, and its text
    /// carries what each node said.
    NotConfirmed(Undetermined),
}

/// The outcomes kept for the life of the process, per network and contract address: `true` for verified, `false` for
/// differs. The network is the ticker of the platform coin (`TRX`, `TRXT`, ...), which a platform and its tokens share
/// and which differs between networks, so an address's outcome on one network never stands for another.
fn kept() -> &'static Mutex<HashMap<(String, Address), bool>> {
    static KEPT: OnceLock<Mutex<HashMap<(String, Address), bool>>> = OnceLock::new();
    KEPT.get_or_init(Default::default)
}

fn kept_outcome(network: &str, address: &Address) -> Option<ContractOutcome> {
    let kept = kept().lock().unwrap_or_else(|e| e.into_inner());
    kept.get(&(network.to_owned(), *address)).map(|verified| {
        if *verified {
            ContractOutcome::Verified
        } else {
            ContractOutcome::Differs
        }
    })
}

/// The reviewed hash a contract at `address` is judged against. A test may name its own for an address.
fn reviewed_hash(address: &Address) -> [u8; 32] {
    #[cfg(test)]
    if let Some(hash) = tests_support::reviewed_for(address) {
        return hash;
    }
    let _ = address;
    let mut hash = [0u8; 32];
    // The constant is valid hex of 32 bytes; a unit test pins it.
    hex::decode_to_slice(REVIEWED_SWAP_CONTRACT_SHA256, &mut hash).expect("the reviewed hash is 64 hex digits");
    hash
}

/// The hash of the code a node returned, `None` for an answer without code.
fn code_hash(info: &ContractInfoResponse) -> Result<Option<[u8; 32]>, String> {
    match info.runtimecode.as_deref().filter(|code| !code.is_empty()) {
        None => Ok(None),
        Some(code) => {
            let bytes = hex::decode(code).map_err(|_| "the runtime code is not hex".to_owned())?;
            Ok(Some(Sha256::digest(&bytes).into()))
        },
    }
}

fn log_energy_settings(ticker: &str, address: &TronAddress, info: &ContractInfoResponse) {
    let nested = info.smart_contract.as_ref();
    let consume = info
        .consume_user_resource_percent
        .or_else(|| nested.and_then(|s| s.consume_user_resource_percent));
    let origin_limit = info
        .origin_energy_limit
        .or_else(|| nested.and_then(|s| s.origin_energy_limit));
    debug!(
        "{ticker}: swap contract {}: consume_user_resource_percent {consume:?}, origin_energy_limit {origin_limit:?}",
        address.to_base58()
    );
}

/// The outcome for the contract `address`: the kept one, or the one the nodes of `api` agree on under `policy`.
async fn check_contract(
    ticker: &str,
    network: &str,
    api: &TronApiClient,
    policy: &swap_evidence::SwapEvidencePolicy,
    address: Address,
) -> ContractOutcome {
    if let Some(outcome) = kept_outcome(network, &address) {
        return outcome;
    }
    let reviewed = reviewed_hash(&address);
    let tron_address = TronAddress::from_evm_address(address);
    let nodes = api.node_urls();
    let ask = |url: &String| {
        let index = api.index_of_url(url);
        let tron_address = &tron_address;
        async move {
            let Some(index) = index else {
                return Err("no such node".to_owned());
            };
            let info = api
                .get_contract_info_from_node(index, tron_address)
                .await
                .map_err(|e| e.to_string())?;
            let hash = code_hash(&info)?;
            Ok((hash, info))
        }
    };
    let agreement = swap_evidence::agree(
        policy,
        &nodes,
        |url: &String| node_name(url),
        ask,
        |(hash, _): &(Option<[u8; 32]>, ContractInfoResponse)| *hash,
        |_| false,
    )
    .await;
    let outcome = match agreement {
        Agreement::Agreed {
            answer: (_, info),
            decision,
        } => {
            log_energy_settings(ticker, &tron_address, &info);
            if decision == Some(reviewed) {
                ContractOutcome::Verified
            } else {
                ContractOutcome::Differs
            }
        },
        Agreement::Undetermined(why) => ContractOutcome::NotConfirmed(why),
    };
    let verdict = match &outcome {
        ContractOutcome::Verified => Some(true),
        ContractOutcome::Differs => Some(false),
        ContractOutcome::NotConfirmed(_) => None,
    };
    if let Some(verdict) = verdict {
        kept()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((network.to_owned(), address), verdict);
    }
    outcome
}

impl EthCoin {
    /// The contracts this coin is bound to, none for a coin that binds no contract.
    fn bound_swap_contracts(&self) -> Vec<Address> {
        if !self.is_tron_family() || self.swap_contract_address.is_zero() {
            return Vec::new();
        }
        let mut bound = vec![self.swap_contract_address];
        bound.extend(self.fallback_swap_contract);
        bound
    }

    /// The outcome per bound contract address (CRD ch.21 R21.B2): each from the kept outcome or from a read.
    async fn swap_contract_outcomes(&self) -> Vec<(Address, ContractOutcome)> {
        let Some(api) = self.tron_api.as_ref() else {
            return Vec::new();
        };
        let policy = self.swap_evidence_policy();
        let mut outcomes = Vec::new();
        for address in self.bound_swap_contracts() {
            outcomes.push((
                address,
                check_contract(&self.ticker, self.platform_ticker(), api, &policy, address).await,
            ));
        }
        outcomes
    }

    /// The check at activation (CRD ch.21 R21.B2): reads the bound contracts once, bounded in time by the
    /// per-node cutoff, and logs what it found. It never fails the activation; a contract not confirmed is read
    /// again by [`Self::swap_contract_ready`].
    pub(crate) async fn check_swap_contracts_at_activation(&self) {
        for (address, outcome) in self.swap_contract_outcomes().await {
            let contract = TronAddress::from_evm_address(address).to_base58();
            match outcome {
                ContractOutcome::Verified => {
                    debug!("{}: the swap contract {contract} is the reviewed build", self.ticker)
                },
                ContractOutcome::Differs => warn!("{}", differs_text(&self.ticker, &contract)),
                ContractOutcome::NotConfirmed(why) => {
                    // One WARN with the reason phrase; what each node said stays at DEBUG, as on the watch side.
                    debug!(
                        "{}: the swap contract {contract} is not verified yet: {why}",
                        self.ticker
                    );
                    warn!(
                        "{}: the swap contract {contract} is not verified yet: {}",
                        self.ticker,
                        why.reason.phrase()
                    )
                },
            }
        }
    }

    /// Whether a new order or swap of this coin may start as far as the swap contract goes (CRD ch.21 R21.B2).
    /// The readiness check of the coin calls it for a TRON coin.
    ///
    /// # Errors
    ///
    /// A text naming the coin and the contract when a bound contract is not the reviewed build (for good), or
    /// "not ready" when a bound contract is not verified yet (it is read again at the next call). A coin that binds
    /// no contract is not refused here.
    pub(crate) async fn swap_contract_ready(&self) -> Result<(), String> {
        let mut not_confirmed = None;
        for (address, outcome) in self.swap_contract_outcomes().await {
            let contract = TronAddress::from_evm_address(address).to_base58();
            match outcome {
                ContractOutcome::Verified => {},
                ContractOutcome::Differs => return Err(differs_text(&self.ticker, &contract)),
                ContractOutcome::NotConfirmed(why) => {
                    debug!("{}: the swap contract {contract} is not verified: {why}", self.ticker);
                    not_confirmed.get_or_insert(contract);
                },
            }
        }
        match not_confirmed {
            None => Ok(()),
            Some(contract) => Err(format!(
                "{}: not ready: the swap contract {contract} is not verified",
                self.ticker
            )),
        }
    }
}

fn differs_text(ticker: &str, contract: &str) -> String {
    format!("{ticker}: swaps are refused: the code of the swap contract {contract} is not the reviewed build")
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    fn overrides() -> &'static Mutex<HashMap<Address, [u8; 32]>> {
        static OVERRIDES: OnceLock<Mutex<HashMap<Address, [u8; 32]>>> = OnceLock::new();
        OVERRIDES.get_or_init(Default::default)
    }

    /// Judges the contract at `address` against `hash` instead of the reviewed one. A test uses an address of its
    /// own, as the kept outcomes are per process.
    pub(crate) fn set_reviewed_for(address: Address, hash: [u8; 32]) {
        overrides()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(address, hash);
    }

    pub(super) fn reviewed_for(address: &Address) -> Option<[u8; 32]> {
        overrides()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(address)
            .copied()
    }
}
