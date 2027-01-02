//! Grouped balance and allowance reads through a Multicall3 contract (CRD ch.35, status note of 2027-01-01 after
//! T35.78, items 1 to 5).
//!
//! # Purpose
//!
//! A platform whose coins-file entry gives `multicall3_address` reads the entries of its group — the platform coin's
//! balance, each token's balance and each token's allowance for its swap contract — in one `eth_call` of
//! `aggregate3`, with `allowFailure` set on every inner call. A cache miss of one entry of the group fills the whole
//! group (item 4). Every failure falls back to the single read the entry has without the group (item 5).
//!
//! # Crate exports
//!
//! - [`MULTICALL3_KEY`] and [`multicall3_address_from`] — the coins-file key and its check at the activation.
//! - [`GroupItem`], [`GroupPlan`] — what one grouped read asks.
//! - [`encode_aggregate3`] / [`decode_aggregate3`] — the call and its answer.
//! - [`CodeCheck`] — what the session knows of the code at the address (item 2).
//! - `EthCoin::group_plan`, `EthCoin::read_group` — the plan of the coin's platform group and the grouped read.
//!
//! # Invariants
//!
//! - Without the key nothing here sends anything: the key is the switch (item 1).
//! - The code check is made once per session and platform; only an answer is a result, so a transport error or an
//!   error answer leaves it unknown and the next grouped read asks again (item 2).
//! - The grouped call goes through the platform coin's nodes, in the order and under the health record a single read
//!   of the platform uses (item 3, CRD ch.64). Only the coins of the platform that share its node set and its address
//!   belong to the group; any other coin reads alone, as before.
//! - An inner call that failed, or whose answer is not one 32-byte word, is missing from the answer; the group as a
//!   whole fails on no code, an error of the transport or of the node (a revert included), and an answer that does not
//!   decode (item 5).
//! - The interface of `aggregate3` and `getEthBalance` is the public interface of Multicall3
//!   (<https://github.com/mds1/multicall3>, MIT); only the function signatures are used here.

use super::abi::{AbiError, Contract, Token};
use super::alloy_compat::assert_send_future;
use super::eth_read_cache::ReadKey;
use super::{Address, BlockNumber, Bytes, EthCoin, EthCoinType, Future01CompatExt, MmArc, ERC20_CONTRACT, U256};
use crate::{CoinsContext, MmCoinEnum};
use alloy::providers::Provider;
use common::log::info;
use serde_json::Value as Json;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

/// The coins-file key of the platform coin's entry that names the Multicall3 contract (item 1).
pub(crate) const MULTICALL3_KEY: &str = "multicall3_address";

/// The interface of the two Multicall3 functions that are called, written from their public signatures
/// `aggregate3((address,bool,bytes)[])` and `getEthBalance(address)`.
const MULTICALL3_ABI: &str = r#"[
  {"type":"function","name":"aggregate3","stateMutability":"payable",
   "inputs":[{"name":"calls","type":"(address,bool,bytes)[]"}],
   "outputs":[{"name":"returnData","type":"(bool,bytes)[]"}]},
  {"type":"function","name":"getEthBalance","stateMutability":"view",
   "inputs":[{"name":"addr","type":"address"}],
   "outputs":[{"name":"balance","type":"uint256"}]}
]"#;

lazy_static! {
    static ref MULTICALL3: Result<Contract, AbiError> = Contract::load(MULTICALL3_ABI.as_bytes());
}

pub(crate) fn multicall3() -> Result<&'static Contract, AbiError> { MULTICALL3.as_ref().map_err(Clone::clone) }

/// The Multicall3 address of a platform coin's coins-file entry `entry` (item 1). A token uses its platform's entry.
///
/// # Errors
///
/// A value that is not a string of `0x` and 40 hex digits is an error naming the key; the activation fails with it.
/// The text does not repeat the value.
pub(crate) fn multicall3_address_from(entry: &Json) -> Result<Option<Address>, String> {
    let Some(value) = entry.get(MULTICALL3_KEY) else {
        return Ok(None);
    };
    let address = value
        .as_str()
        .and_then(|text| text.strip_prefix("0x"))
        // The parse takes exactly 40 hex digits.
        .and_then(|hex| Address::from_str(hex).ok());
    match address {
        Some(address) => Ok(Some(address)),
        None => Err(format!(
            "{MULTICALL3_KEY} must be a string of 0x and 40 hex digits, the address of a Multicall3 contract"
        )),
    }
}

/// What the session knows of the code at a platform's Multicall3 address (item 2).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CodeCheck {
    /// Not asked yet, or not answered.
    #[default]
    Unknown,
    /// `eth_getCode` answered code: the group is read through the contract.
    Present,
    /// `eth_getCode` answered no code: no grouped read for the rest of the session.
    Absent,
}

/// One inner call of a grouped read: the entry it answers, the contract it calls and its call data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GroupItem {
    pub(crate) key: ReadKey,
    pub(crate) target: Address,
    pub(crate) data: Vec<u8>,
}

/// The group of a platform: its Multicall3 address, the inner calls and the platform coin that sends the call.
#[derive(Clone, Debug)]
pub(crate) struct GroupPlan {
    pub(crate) multicall: Address,
    pub(crate) items: Vec<GroupItem>,
    pub(crate) platform: EthCoin,
}

impl GroupPlan {
    /// The entries the group answers, in the order of its inner calls.
    pub(crate) fn keys(&self) -> Vec<ReadKey> { self.items.iter().map(|item| item.key).collect() }
}

/// The call data of `aggregate3` over `items`, each with `allowFailure` set.
///
/// # Errors
///
/// An encoding error of the ABI layer.
pub(crate) fn encode_aggregate3(items: &[GroupItem]) -> Result<Vec<u8>, AbiError> {
    let calls = items
        .iter()
        .map(|item| {
            Token::Tuple(vec![
                Token::Address(item.target),
                Token::Bool(true),
                Token::Bytes(item.data.clone()),
            ])
        })
        .collect();
    multicall3()?
        .function("aggregate3")?
        .encode_input(&[Token::Array(calls)])
}

/// The answers of an `aggregate3` call of `count` inner calls, in their order: the amount of each inner call that
/// succeeded with one 32-byte word, `None` for each other.
///
/// # Errors
///
/// An answer that does not decode as the result of `aggregate3`, or that holds another number of results.
pub(crate) fn decode_aggregate3(raw: &[u8], count: usize) -> Result<Vec<Option<U256>>, AbiError> {
    let decoded = multicall3()?.function("aggregate3")?.decode_output(raw)?;
    let Some(Token::Array(results)) = decoded.into_iter().next() else {
        return Err(AbiError::InvalidData);
    };
    if results.len() != count {
        return Err(AbiError::InvalidData);
    }
    results
        .into_iter()
        .map(|result| match result {
            Token::Tuple(fields) => match fields.as_slice() {
                [Token::Bool(true), Token::Bytes(word)] if word.len() == 32 => Ok(Some(U256::from_big_endian(word))),
                [Token::Bool(_), Token::Bytes(_)] => Ok(None),
                _ => Err(AbiError::InvalidData),
            },
            _ => Err(AbiError::InvalidData),
        })
        .collect()
}

/// The call data of `getEthBalance(owner)`.
fn get_eth_balance_data(owner: Address) -> Result<Vec<u8>, AbiError> {
    multicall3()?
        .function("getEthBalance")?
        .encode_input(&[Token::Address(owner)])
}

impl EthCoin {
    /// The Multicall3 address of this coin's platform, read once per session from the platform coin's coins-file
    /// entry (item 1); `None` without the key, for the TRON family, and when the node's context is gone.
    pub(crate) fn multicall3_address(&self) -> Option<Address> {
        if self.is_tron_family() {
            return None;
        }
        let ctx = MmArc::from_weak(&self.ctx)?;
        let cache = CoinsContext::from_ctx(&ctx).ok()?.evm_read_cache.clone();
        let platform = self.gas_price_chain();
        cache.multicall3_address(&platform, || {
            // The activation refused an unusable value; one that still cannot be read switches the group off.
            multicall3_address_from(&crate::coin_conf(&ctx, &platform))
                .ok()
                .flatten()
        })
    }

    /// The group of this coin's platform (items 3 and 4): the platform coin's balance, and the balance and the
    /// allowance for the swap contract of each token of the platform that shares the platform coin's node set and
    /// address. `None` without a Multicall3 address, once the session found no code there, and when this coin is not a
    /// member itself (a token with a node list of its own).
    pub(crate) async fn group_plan(&self) -> Option<GroupPlan> {
        let multicall = self.multicall3_address()?;
        let ctx = MmArc::from_weak(&self.ctx)?;
        let coins_ctx = CoinsContext::from_ctx(&ctx).ok()?;
        let platform_ticker = self.gas_price_chain();
        if coins_ctx.evm_read_cache.code_check(&platform_ticker) == CodeCheck::Absent {
            return None;
        }
        let (platform, tokens) = {
            let coins = coins_ctx.coins.lock().await;
            let registered = coins.registered();
            let platform = match registered.get(&platform_ticker) {
                Some(MmCoinEnum::EthCoin(coin)) if matches!(coin.coin_type, EthCoinType::Eth) => coin.clone(),
                _ => return None,
            };
            let tokens: Vec<EthCoin> = coins
                .dependents_of(&platform_ticker)
                .iter()
                .filter_map(|ticker| match registered.get(ticker) {
                    Some(MmCoinEnum::EthCoin(coin)) => Some(coin.clone()),
                    _ => None,
                })
                .collect();
            (platform, tokens)
        };
        let owner = platform.my_address;
        let members: Vec<&EthCoin> = tokens
            .iter()
            .filter(|token| token.shares_nodes_with(&platform))
            .collect();
        let is_member = self.ticker == platform.ticker || members.iter().any(|token| token.ticker == self.ticker);
        if !is_member {
            return None;
        }
        let mut items = vec![GroupItem {
            key: ReadKey::Balance { owner, token: None },
            target: multicall,
            data: get_eth_balance_data(owner).ok()?,
        }];
        let balance_of = ERC20_CONTRACT.function("balanceOf").ok()?;
        let allowance = ERC20_CONTRACT.function("allowance").ok()?;
        for token in members {
            let EthCoinType::Erc20 { token_addr, .. } = token.coin_type else {
                continue;
            };
            items.push(GroupItem {
                key: ReadKey::Balance {
                    owner,
                    token: Some(token_addr),
                },
                target: token_addr,
                data: balance_of.encode_input(&[Token::Address(owner)]).ok()?,
            });
            let spender = token.swap_contract_address;
            if !spender.is_zero() {
                items.push(GroupItem {
                    key: ReadKey::Allowance {
                        owner,
                        token: token_addr,
                        spender,
                    },
                    target: token_addr,
                    data: allowance
                        .encode_input(&[Token::Address(owner), Token::Address(spender)])
                        .ok()?,
                });
            }
        }
        Some(GroupPlan {
            multicall,
            items,
            platform,
        })
    }

    /// Whether this coin is a member of `platform`'s group: an ERC-20 token of it with the same address and the same
    /// nodes, either the node set it shares with the platform coin (a token of the platform's activation) or a node
    /// set of its own over the same node list in the same order (a token of the legacy `enable`). A token with other
    /// nodes is read on its own nodes, one by one.
    fn shares_nodes_with(&self, platform: &EthCoin) -> bool {
        let same_platform = matches!(&self.coin_type, EthCoinType::Erc20 { platform: p, .. } if *p == platform.ticker);
        let same_set = match (self.web3_instances.first(), platform.web3_instances.first()) {
            (Some(own), Some(theirs)) => Arc::ptr_eq(own.place.set(), theirs.place.set()),
            _ => false,
        };
        let same_list = !self.web3_instances.is_empty()
            && self.web3_instances.len() == platform.web3_instances.len()
            && self
                .web3_instances
                .iter()
                .zip(platform.web3_instances.iter())
                .all(|(own, theirs)| own.url == theirs.url);
        same_platform && (same_set || same_list) && self.my_address == platform.my_address
    }
}

/// The grouped read of `plan` (items 2, 3 and 5): the code check when the session has none, then one `eth_call` of
/// `aggregate3` through the platform coin's nodes. The amounts of the inner calls that answered, by entry; `None`
/// when the group as a whole failed.
pub(crate) async fn read_group(plan: GroupPlan) -> Option<HashMap<ReadKey, U256>> {
    let platform = &plan.platform;
    let cache = {
        let ctx = MmArc::from_weak(&platform.ctx)?;
        CoinsContext::from_ctx(&ctx).ok()?.evm_read_cache.clone()
    };
    if cache.code_check(&platform.ticker) == CodeCheck::Unknown {
        let code = assert_send_future(
            platform
                .alloy_provider()
                .client()
                .request::<_, Bytes>("eth_getCode", (plan.multicall, BlockNumber::Latest)),
        )
        .await
        .ok()?;
        let present = !code.0.is_empty();
        if cache.note_code_check(&platform.ticker, present) && !present {
            info!(
                "[{}] no contract code at the configured {MULTICALL3_KEY}; balances are read one by one for this session",
                platform.ticker
            );
        }
        if !present {
            return None;
        }
    }
    let data = encode_aggregate3(&plan.items).ok()?;
    let answer = platform
        .call_request(plan.multicall, None, Some(data.into()))
        .compat()
        .await
        .ok()?;
    let amounts = decode_aggregate3(&answer.0, plan.items.len()).ok()?;
    Some(
        plan.items
            .iter()
            .zip(amounts)
            .filter_map(|(item, amount)| Some((item.key, amount?)))
            .collect(),
    )
}

/// Plays the `aggregate3` of Multicall3 for the stub nodes of the tests of other crates: decodes the call data `data`
/// (with its selector) and answers each inner call with `inner(target, call data)`, `None` for an inner call that
/// fails. `None` when `data` is no `aggregate3` call.
#[cfg(any(test, feature = "test-helpers"))]
pub fn answer_aggregate3_for_test(data: &[u8], inner: impl Fn(Address, &[u8]) -> Option<Vec<u8>>) -> Option<Vec<u8>> {
    let function = multicall3().ok()?.function("aggregate3").ok()?;
    if data.get(..4)? != function.short_signature().as_slice() {
        return None;
    }
    let Some(Token::Array(calls)) = function.decode_input(&data[4..]).ok()?.into_iter().next() else {
        return None;
    };
    let mut results = Vec::new();
    for call in calls {
        let Token::Tuple(fields) = call else {
            return None;
        };
        let [Token::Address(target), Token::Bool(_), Token::Bytes(data)] = fields.as_slice() else {
            return None;
        };
        let (success, answer) = match inner(*target, data) {
            Some(answer) => (true, answer),
            None => (false, Vec::new()),
        };
        results.push(Token::Tuple(vec![Token::Bool(success), Token::Bytes(answer)]));
    }
    Some(super::abi::encode(&[Token::Array(results)]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn item(key_owner: u64, target: u64, data: &[u8]) -> GroupItem {
        GroupItem {
            key: ReadKey::Balance {
                owner: Address::from_low_u64_be(key_owner),
                token: Some(Address::from_low_u64_be(target)),
            },
            target: Address::from_low_u64_be(target),
            data: data.to_vec(),
        }
    }

    #[test]
    fn the_selectors_are_those_of_multicall3() {
        let contract = multicall3().expect("the interface loads");
        assert_eq!(contract.function("aggregate3").unwrap().short_signature(), [
            0x82, 0xad, 0x56, 0xcb
        ]);
        assert_eq!(contract.function("getEthBalance").unwrap().short_signature(), [
            0x4d, 0x23, 0x01, 0xcc
        ]);
    }

    #[test]
    fn aggregate3_is_encoded_with_allow_failure_on_every_call() {
        let items = [item(1, 0xaa, &[0x70, 0xa0, 0x82, 0x31]), item(1, 0xbb, &[0x01])];
        let data = encode_aggregate3(&items).unwrap();
        assert_eq!(&data[..4], &[0x82, 0xad, 0x56, 0xcb]);
        let decoded = multicall3()
            .unwrap()
            .function("aggregate3")
            .unwrap()
            .decode_input(&data[4..])
            .unwrap();
        let expected = Token::Array(
            items
                .iter()
                .map(|item| {
                    Token::Tuple(vec![
                        Token::Address(item.target),
                        Token::Bool(true),
                        Token::Bytes(item.data.clone()),
                    ])
                })
                .collect(),
        );
        // A literal message, since the calls hold addresses.
        assert!(decoded == vec![expected], "the calls round-trip");
    }

    /// The answer of `aggregate3` with `results` as `(success, returnData)`.
    fn answer(results: &[(bool, Vec<u8>)]) -> Vec<u8> {
        let results = results
            .iter()
            .map(|(ok, data)| Token::Tuple(vec![Token::Bool(*ok), Token::Bytes(data.clone())]))
            .collect();
        super::super::abi::encode(&[Token::Array(results)])
    }

    fn word(value: u64) -> Vec<u8> {
        let mut word = [0u8; 32];
        U256::from(value).to_big_endian(&mut word);
        word.to_vec()
    }

    #[test]
    fn a_failed_inner_call_is_missing_and_the_others_are_read() {
        let raw = answer(&[(true, word(5)), (false, word(6)), (true, vec![1, 2]), (true, word(7))]);
        assert_eq!(decode_aggregate3(&raw, 4).unwrap(), vec![
            Some(U256::from(5)),
            None,
            None,
            Some(U256::from(7))
        ]);
    }

    #[test]
    fn an_answer_of_another_count_or_shape_does_not_decode() {
        let raw = answer(&[(true, word(5))]);
        assert!(decode_aggregate3(&raw, 2).is_err(), "another count");
        assert!(decode_aggregate3(&[0x01, 0x02], 1).is_err(), "not an answer");
        assert!(decode_aggregate3(&[], 0).is_err(), "an empty answer");
    }

    #[test]
    fn the_key_is_an_address_or_an_error_naming_it() {
        // Literal messages only: the values compared here are addresses.
        assert!(multicall3_address_from(&json!({})) == Ok(None), "no key, no address");
        let canonical = "0xcA11bde05977b3631167028862bE2a173976CA11";
        let expected = Address::from_str(&canonical[2..]).expect("the canonical address parses");
        assert!(
            multicall3_address_from(&json!({ "multicall3_address": canonical })) == Ok(Some(expected)),
            "the canonical address is read"
        );
        for bad in [
            json!("cA11bde05977b3631167028862bE2a173976CA11"),
            json!("0xcA11"),
            json!("0xzz11bde05977b3631167028862bE2a173976CA11"),
            json!(1),
            json!(true),
            Json::Null,
        ] {
            let error = match multicall3_address_from(&json!({ "multicall3_address": bad })) {
                Err(error) => error,
                Ok(_) => panic!("a bad value is an error"),
            };
            assert!(error.contains(MULTICALL3_KEY), "the error names the key");
        }
    }
}
