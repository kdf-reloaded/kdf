//! The replacement of a pending legacy claim on an EVM coin against a scripted node (plan
//! `legacy-claim-finality-and-fee-raise`, part 3): the reads of the variants, the nonce rule, the fee, the cap and the
//! answers of the nodes to the send. Every node is played by the stub sender of the transport tests, so nothing
//! reaches a network; the coin's failover provider and its one node follow the same script.

use super::alloy_compat::transport::test_support::{error_body, result_body, stub_provider, Call, Reply};
use super::eth_claim_fee_raise::TOKEN_DEFAULT_CAP_MULTIPLE;
use super::eth_tests::eth_coin_for_test_with_providers;
use super::*;
use crate::{ClaimReplacement, LegacyClaimant, PendingClaimReplacement, SwapOps};
use common::block_on;
use mm2_core::mm_ctx::MmCtxBuilder;
use mm2_eth::keys::Secret;

const NODE: &str = "http://a.example:8545";
const FAILOVER: &str = "http://failover.example:8545";
const SECRET: [u8; 32] = [0x44; 32];
const COUNTERPARTY_KEY: &str = "4646464646464646464646464646464646464646464646464646464646464646";
const TOKEN_ADDR: &str = "2b294F029Fde858b2c62184e8390591755521d8E";
const GWEI: u64 = 1_000_000_000;
/// The nonce of the pending claim.
const N: u64 = 5;
/// The gas limit of the pending claim.
const GAS: u64 = 150_000;

/// What the node knows of one transaction.
#[derive(Clone, Copy)]
enum Known {
    Pending,
    Mined { succeeded: bool },
}

/// The chain as the node shows it.
#[derive(Default)]
struct Script {
    /// The transactions the node returns, by hash.
    known: HashMap<H256, (SignedEthTx, Known)>,
    /// The coin's transaction count at the latest block.
    latest_count: u64,
    /// The coin's transaction count with the pending transactions.
    pending_count: u64,
    /// The node's gas price, in wei.
    gas_price: u64,
    /// The node's refusal of each send, in order; a send is accepted when none is left.
    refusals: Vec<String>,
    /// The transactions sent to the node.
    sent: Vec<SignedEthTx>,
}

fn hex_u64(n: u64) -> Json { json!(format!("{n:#x}")) }

/// The `eth_getTransactionByHash` result of `tx`: the coin only asks whether the node returns it.
fn rpc_tx(tx: &SignedEthTx, known: Known) -> Json {
    let to = match &tx.action {
        Action::Call(addr) => json!(format!("{:#x}", addr)),
        Action::Create => Json::Null,
    };
    let (block_hash, block, index) = match known {
        Known::Pending => (Json::Null, Json::Null, Json::Null),
        Known::Mined { .. } => (json!(format!("0x{}", "22".repeat(32))), json!("0x5a"), json!("0x0")),
    };
    json!({
        "type": "0x0",
        "hash": format!("{:#x}", tx.tx_hash()),
        "nonce": format!("{:#x}", tx.nonce),
        "blockHash": block_hash,
        "blockNumber": block,
        "transactionIndex": index,
        "from": format!("{:#x}", tx.sender()),
        "to": to,
        "value": format!("{:#x}", tx.value),
        "gas": format!("{:#x}", tx.gas),
        "gasPrice": format!("{:#x}", tx.gas_price().unwrap_or_else(|| U256::from(GWEI))),
        "input": format!("0x{}", hex::encode(&tx.data)),
        "v": "0x1b",
        "r": format!("0x{}", "11".repeat(32)),
        "s": format!("0x{}", "12".repeat(32)),
    })
}

fn rpc_receipt(tx: &SignedEthTx, succeeded: bool) -> Json {
    json!({
        "type": "0x0",
        "status": if succeeded { "0x1" } else { "0x0" },
        "cumulativeGasUsed": "0x5208",
        "logs": [],
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "transactionHash": format!("{:#x}", tx.tx_hash()),
        "transactionIndex": "0x0",
        "blockHash": format!("0x{}", "22".repeat(32)),
        "blockNumber": "0x5a",
        "gasUsed": "0x5208",
        "effectiveGasPrice": "0x3b9aca00",
        "from": format!("{:#x}", tx.sender()),
        "to": format!("{:#x}", tx.sender()),
        "contractAddress": Json::Null,
    })
}

fn hash_param(params: &Json) -> H256 { H256::from_str(params[0].as_str().unwrap().trim_start_matches("0x")).unwrap() }

fn answer(script: &Mutex<Script>, call: &Call) -> Reply {
    let params = call.request["params"].clone();
    let mut script = script.lock().unwrap();
    let result = match call.method.as_str() {
        "eth_getTransactionByHash" => match script.known.get(&hash_param(&params)) {
            Some((tx, known)) => rpc_tx(tx, *known),
            None => Json::Null,
        },
        "eth_getTransactionReceipt" => match script.known.get(&hash_param(&params)) {
            Some((tx, Known::Mined { succeeded })) => rpc_receipt(tx, *succeeded),
            _ => Json::Null,
        },
        "eth_getTransactionCount" => match params[1].as_str() {
            Some("pending") => hex_u64(script.pending_count),
            _ => hex_u64(script.latest_count),
        },
        "parity_nextNonce" => hex_u64(script.pending_count),
        "eth_gasPrice" => hex_u64(script.gas_price),
        "eth_feeHistory" => {
            let count = match &params[0] {
                Json::String(s) => u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap(),
                other => other.as_u64().unwrap(),
            } as usize;
            let percentiles = params[2].as_array().map(|p| p.len()).unwrap_or(0);
            json!({
                "oldestBlock": "0x1",
                "baseFeePerGas": vec![hex_u64(script.gas_price); count + 1],
                "gasUsedRatio": vec![0.5; count],
                "reward": vec![vec![hex_u64(GWEI); percentiles]; count],
            })
        },
        "eth_sendRawTransaction" => {
            let raw = hex::decode(params[0].as_str().unwrap().trim_start_matches("0x")).unwrap();
            let tx = signed_eth_tx_from_bytes(&raw).unwrap();
            script.sent.push(tx.clone());
            if !script.refusals.is_empty() {
                let refusal = script.refusals.remove(0);
                return Reply::Body(error_body(&call.request, -32000, &refusal));
            }
            json!(format!("{:#x}", tx.tx_hash()))
        },
        "eth_chainId" => json!("0x1"),
        "eth_blockNumber" => json!("0x64"),
        other => panic!("the scripted node does not serve `{other}`"),
    };
    Reply::Body(result_body(&call.request, &result.to_string()))
}

/// A coin of `coin_type` over one scripted node, the payment it claims, and the script.
struct Fixture {
    _ctx: MmArc,
    coin: EthCoin,
    script: Arc<Mutex<Script>>,
    payment: SignedEthTx,
}

impl Fixture {
    fn new(coin_type: EthCoinType) -> Fixture {
        let script = Arc::new(Mutex::new(Script {
            latest_count: N,
            pending_count: N + 1,
            gas_price: 5 * GWEI,
            ..Default::default()
        }));
        let node_script = script.clone();
        let (node, _) = stub_provider(&[NODE], 10., move |call| answer(&node_script, call));
        let instances = Web3Instance::list_for_test(vec![(NODE.to_owned(), node)]);
        let failover_script = script.clone();
        let (web3, _) = stub_provider(&[FAILOVER], 10., move |call| answer(&failover_script, call));
        let (_, mut coin) = eth_coin_for_test_with_providers(
            coin_type,
            web3,
            instances,
            None,
            mm2_net_config::SUPPORTED_NETIDS[0],
            18,
        );
        // A context whose coins file lets the coin sign type-2 transactions.
        let ctx = MmCtxBuilder::new()
            .with_conf(json!({
                "netid": mm2_net_config::SUPPORTED_NETIDS[0],
                "coins": [
                    {"coin": "ETH", "protocol": {"type": "ETH"}, "max_eth_tx_type": 2, "mm2": 1},
                    {"coin": "JST", "mm2": 1, "protocol": {"type": "ERC20", "protocol_data": {"platform": "ETH",
                        "contract_address": format!("0x{TOKEN_ADDR}")}}}
                ]
            }))
            .into_mm_arc();
        Arc::get_mut(&mut coin.0).expect("the coin is not shared yet").ctx = ctx.weak();
        let payment = Fixture::payment_of(&coin);
        Fixture {
            _ctx: ctx,
            coin,
            script,
            payment,
        }
    }

    fn eth() -> Fixture { Fixture::new(EthCoinType::Eth) }

    /// A token with `cap` as its `claim_fee_raise_cap`, in wei.
    fn token(cap: Option<U256>) -> Fixture {
        let mut fixture = Fixture::new(EthCoinType::Erc20 {
            platform: "ETH".to_owned(),
            token_addr: Address::from_str(TOKEN_ADDR).unwrap(),
        });
        Arc::get_mut(&mut fixture.coin.0)
            .expect("the coin is not shared yet")
            .claim_fee_raise_cap = cap;
        fixture.payment = Fixture::payment_of(&fixture.coin);
        fixture
    }

    /// The counterparty's payment of 1 coin to this coin's address.
    fn payment_of(coin: &EthCoin) -> SignedEthTx {
        let id = Token::FixedBytes(vec![7; 32]);
        let receiver = Token::Address(coin.my_address);
        let secret_hash = Token::FixedBytes(vec![9; 20]);
        let lock = Token::Uint(U256::from(1_800_000_000u64));
        let one = U256::from(1_000_000_000_000_000_000u64);
        let (value, data) = match &coin.coin_type {
            EthCoinType::Erc20 { token_addr, .. } => {
                let function = SWAP_CONTRACT.function("erc20Payment").unwrap();
                let args = [
                    id,
                    Token::Uint(one),
                    Token::Address(*token_addr),
                    receiver,
                    secret_hash,
                    lock,
                ];
                (U256::zero(), function.encode_input(&args).unwrap())
            },
            _ => {
                let function = SWAP_CONTRACT.function("ethPayment").unwrap();
                (one, function.encode_input(&[id, receiver, secret_hash, lock]).unwrap())
            },
        };
        let unsigned = UnSignedEthTx {
            nonce: U256::from(3u64),
            gas_price: U256::from(GWEI),
            gas: U256::from(150_000u64),
            action: Action::Call(coin.swap_contract_address),
            value,
            data,
        };
        unsigned.sign(&Secret::from_str(COUNTERPARTY_KEY).unwrap(), None)
    }

    /// The call data of the claim of the payment, built here on its own.
    fn claim_data(&self) -> Vec<u8> {
        let spend = SWAP_CONTRACT.function("receiverSpend").unwrap();
        let (amount, token) = match &self.coin.coin_type {
            EthCoinType::Erc20 { token_addr, .. } => (U256::from(1_000_000_000_000_000_000u64), *token_addr),
            _ => (self.payment.value, Address::zero()),
        };
        spend
            .encode_input(&[
                Token::FixedBytes(vec![7; 32]),
                Token::Uint(amount),
                Token::FixedBytes(SECRET.to_vec()),
                Token::Address(token),
                Token::Address(self.payment.sender()),
            ])
            .unwrap()
    }

    /// A legacy variant of the claim at `nonce` and `gas_price` (in gwei).
    fn legacy_variant(&self, nonce: u64, gas_price: u64) -> SignedEthTx {
        self.legacy_variant_at(nonce, gwei(gas_price))
    }

    /// A legacy variant of the claim at `nonce` and `gas_price` (in wei).
    fn legacy_variant_at(&self, nonce: u64, gas_price: U256) -> SignedEthTx {
        self.coin
            .sign_tx_for_send(UnSignedEthTx {
                nonce: nonce.into(),
                gas_price,
                gas: GAS.into(),
                action: Action::Call(self.coin.swap_contract_address),
                value: U256::zero(),
                data: self.claim_data(),
            })
            .unwrap()
    }

    /// A type-2 variant of the claim at `nonce` with the fee cap `max` and the tip `tip` (in gwei).
    fn typed_variant(&self, nonce: u64, max: u64, tip: u64) -> SignedEthTx {
        let fee = SwapFee::Eip1559 {
            chain_id: 1,
            max_fee_per_gas: U256::from(max * GWEI),
            max_priority_fee_per_gas: U256::from(tip * GWEI),
        };
        let action = Action::Call(self.coin.swap_contract_address);
        match SwapTx::new(fee, nonce.into(), GAS.into(), action, U256::zero(), self.claim_data()) {
            SwapTx::Eip1559(tx) => self.coin.sign_eip1559_tx_for_send(tx).unwrap(),
            SwapTx::Legacy(_) => unreachable!("a type-2 fee was given"),
        }
    }

    fn know(&self, tx: &SignedEthTx, known: Known) {
        self.script
            .lock()
            .unwrap()
            .known
            .insert(tx.tx_hash(), (tx.clone(), known));
    }

    fn change(&self, change: impl FnOnce(&mut Script)) { change(&mut self.script.lock().unwrap()) }

    fn sent(&self) -> Vec<SignedEthTx> { self.script.lock().unwrap().sent.clone() }

    /// The coin's current gas price, as its send path reads it from the node.
    fn current_price(&self) -> U256 { block_on(self.coin.get_gas_price().compat()).unwrap() }

    /// Asks the coin to replace the claim whose variants are `variants`, oldest first, the first of them being the
    /// first variant of the claim; `floor` is the replacement the nodes last refused for its fee.
    fn replace(&self, variants: &[&SignedEthTx], floor: Option<&SignedEthTx>) -> ClaimReplacement {
        self.replace_from(variants[0], variants, floor)
    }

    /// [`Fixture::replace`] with `first` as the first variant of the claim.
    fn replace_from(
        &self,
        first: &SignedEthTx,
        variants: &[&SignedEthTx],
        floor: Option<&SignedEthTx>,
    ) -> ClaimReplacement {
        let payment = rlp::encode(&self.payment).to_vec();
        let first = rlp::encode(first).to_vec();
        let variants: Vec<Vec<u8>> = variants.iter().map(|tx| rlp::encode(*tx).to_vec()).collect();
        let floor = floor.map(|tx| rlp::encode(tx).to_vec());
        let contract = Some(BytesJson::from(self.coin.swap_contract_address.as_bytes().to_vec()));
        let claimed = BigDecimal::from(1);
        block_on(self.coin.replace_pending_legacy_claim(PendingClaimReplacement {
            claimant: LegacyClaimant::Taker,
            payment_tx: &payment,
            time_lock: 1_800_000_000,
            other_pub: &[],
            secret: &SECRET,
            htlc_privkey: &[],
            swap_contract_address: &contract,
            variants: &variants,
            first_variant: &first,
            fee_floor: floor.as_deref(),
            named_min_rate: None,
            claimed_amount: &claimed,
        }))
    }
}

fn gwei(n: u64) -> U256 { U256::from(n * GWEI) }

/// The sent transaction `sent` is the claim `pending` at a higher fee: the same nonce, gas limit, call, value and
/// type.
fn same_claim(sent: &SignedEthTx, pending: &SignedEthTx) {
    assert_eq!(sent.nonce, pending.nonce);
    assert_eq!(sent.gas, pending.gas);
    assert_eq!(sent.action, pending.action);
    assert_eq!(sent.value, pending.value);
    assert_eq!(sent.data, pending.data);
    assert_eq!(
        std::mem::discriminant(&sent.kind),
        std::mem::discriminant(&pending.kind)
    );
}

fn sent_one(answer: ClaimReplacement) -> (SignedEthTx, u64) {
    let (tx, nonce, _) = sent_with_text(answer);
    (tx, nonce)
}

/// [`sent_one`] with the fee text of the answer.
fn sent_with_text(answer: ClaimReplacement) -> (SignedEthTx, u64, String) {
    match answer {
        ClaimReplacement::Sent {
            tx: TransactionEnum::SignedEthTx(tx),
            nonce: Some(nonce),
            fee,
        } => (tx, nonce, fee),
        other => panic!("{other:?}"),
    }
}

/// The cap of a platform coin's claim of 1 coin: a tenth of it, in wei.
const PLATFORM_CAP: u64 = 100_000_000_000_000_000;

/// The cap of the token setting of these tests: 0.002 coin, in wei.
const TOKEN_CAP: u64 = 2_000_000_000_000_000;

/// The gas price of a legacy replacement built at `cap` for the claim's gas limit: `cap / GAS`, rounded down.
fn price_at_cap(cap: u64) -> U256 { U256::from(cap / GAS) }

/// The worst case of a fee per gas of `per_gas` is exactly the cap `cap`, rounded down: at most the cap, and less
/// than one gas limit below it.
fn exactly_the_cap(per_gas: U256, cap: u64) {
    let worst = U256::from(GAS) * per_gas;
    assert!(worst <= U256::from(cap), "{worst} is above the cap {cap}");
    assert!(
        worst > U256::from(cap - GAS),
        "{worst} is more than rounded down from the cap {cap}"
    );
}

/// The fee text of a replacement built at the cap ends with these words (brief item 6).
const AT_CAP_WORDS: &str = ", at the cap of the coin";

/// Brief items 3 and 5: a variant that the node holds and that is not mined is replaced at its nonce N with the same
/// gas limit and type; the gas price is raised by at least 10 %, and to the coin's current price, as the send path
/// reads it, when that is higher.
#[test]
fn a_held_variant_is_replaced_at_its_nonce_with_a_raised_gas_price() {
    for node_price in [5, 30] {
        let fixture = Fixture::eth();
        fixture.change(|s| s.gas_price = node_price * GWEI);
        let current = fixture.current_price();
        let pending = fixture.legacy_variant(N, 10);
        fixture.know(&pending, Known::Pending);
        let (tx, nonce) = sent_one(fixture.replace(&[&pending], None));
        assert_eq!(nonce, N);
        same_claim(&tx, &pending);
        assert_eq!(tx.gas_price(), Some(gwei(11).max(current)));
        assert!(
            node_price == 5 || current > gwei(11),
            "the current price is the higher one"
        );
        assert_eq!(fixture.sent(), [tx]);
    }
}

/// Brief item 3: a type-2 claim stays type 2, and both its fee cap and its tip are raised by at least 10 %.
#[test]
fn a_type_2_claim_is_replaced_as_type_2_with_both_fields_raised() {
    let fixture = Fixture::eth();
    let pending = fixture.typed_variant(N, 20, 2);
    fixture.know(&pending, Known::Pending);
    let (tx, _) = sent_one(fixture.replace(&[&pending], None));
    same_claim(&tx, &pending);
    match &tx.kind {
        TxKind::Typed(typed) => {
            assert_eq!(typed.tx_type, 2);
            assert_eq!(typed.max_fee_per_gas, Some(gwei(22)));
            assert_eq!(typed.max_priority_fee_per_gas, Some(U256::from(2_200_000_000u64)));
        },
        other => panic!("{other:?}"),
    }
}

/// Brief item 5: the newest variant held gives the nonce; an older variant that is mined, successful or failed,
/// sends nothing and is answered as mined.
#[test]
fn a_mined_variant_sends_nothing() {
    for succeeded in [true, false] {
        let fixture = Fixture::eth();
        let older = fixture.legacy_variant(N, 10);
        let newer = fixture.legacy_variant(N, 11);
        fixture.know(&older, Known::Mined { succeeded });
        fixture.know(&newer, Known::Pending);
        match fixture.replace(&[&older, &newer], None) {
            ClaimReplacement::Mined(TransactionEnum::SignedEthTx(mined)) => {
                assert_eq!(mined.tx_hash(), older.tx_hash())
            },
            other => panic!("{other:?}"),
        }
        assert!(fixture.sent().is_empty());
    }
    let fixture = Fixture::eth();
    let older = fixture.legacy_variant(N, 10);
    let newer = fixture.legacy_variant(N, 11);
    fixture.know(&older, Known::Pending);
    fixture.know(&newer, Known::Pending);
    let (tx, _) = sent_one(fixture.replace(&[&older, &newer], None));
    assert_eq!(
        tx.gas_price(),
        Some(U256::from(12_100_000_000u64)),
        "raised from the newest variant"
    );
}

/// Brief item 5: with no variant known, a pending count at N sends the claim at N; a pending count past N means
/// another transaction may hold N, and nothing is sent.
#[test]
fn with_no_variant_known_the_pending_count_decides() {
    let fixture = Fixture::eth();
    fixture.change(|s| s.pending_count = N);
    let pending = fixture.legacy_variant(N, 10);
    let (tx, nonce) = sent_one(fixture.replace(&[&pending], None));
    assert_eq!(nonce, N);
    same_claim(&tx, &pending);

    let fixture = Fixture::eth();
    fixture.change(|s| {
        s.latest_count = N + 1;
        s.pending_count = N + 1;
    });
    let pending = fixture.legacy_variant(N, 10);
    assert!(matches!(
        fixture.replace(&[&pending], None),
        ClaimReplacement::NonceTaken
    ));
    assert!(fixture.sent().is_empty());
}

/// Brief item 8: a refusal for the fee answers the refused replacement, and the next ask that gives it as the floor
/// is raised from its fee, not from the pending variant's; "nonce too low" sends nothing more and is no fee refusal;
/// "already known" counts as sent.
#[test]
fn the_answers_of_the_nodes_to_the_send() {
    let fixture = Fixture::eth();
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    fixture.change(|s| s.refusals = vec!["replacement transaction underpriced".to_owned()]);
    let refused = match fixture.replace(&[&pending], None) {
        ClaimReplacement::RefusedForFee {
            tx: TransactionEnum::SignedEthTx(refused),
            named_min_rate: None,
        } => refused,
        other => panic!("{other:?}"),
    };
    assert_eq!(refused.gas_price(), Some(gwei(11)));
    let (tx, _) = sent_one(fixture.replace(&[&pending], Some(&refused)));
    assert_eq!(tx.gas_price(), Some(U256::from(12_100_000_000u64)));
    assert_eq!(fixture.sent().len(), 2);

    let fixture = Fixture::eth();
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    fixture.change(|s| s.refusals = vec!["nonce too low".to_owned()]);
    match fixture.replace(&[&pending], None) {
        ClaimReplacement::NotSent(reason) => assert!(reason.contains("nonce is too low"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.sent().len(), 1);

    let fixture = Fixture::eth();
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    fixture.change(|s| s.refusals = vec!["already known".to_owned()]);
    let (tx, _) = sent_one(fixture.replace(&[&pending], None));
    assert_eq!(tx.gas_price(), Some(gwei(11)));
}

/// Brief item 4: the cap of a platform coin is a tenth of the claimed value; a token's cap is its own setting. Below
/// the cap the wanted fee is sent as it is. Above it (the maintainer's decision of 2026-12-23) one replacement at
/// exactly the cap is sent, since the cap is still a step above the pending variant: the gas price is the cap divided
/// by the gas limit, rounded down, and everything else is the pending variant's (items a, e and f of the raise at the
/// cap).
#[test]
fn the_cap_of_the_fee() {
    // The platform's cap is 0.1 coin, a tenth of the claimed 1 coin: 150 000 gas at the current price, which is above
    // the raised one here, is below it at a node price of 500 gwei and above it at 700 gwei.
    let platform_cap = U256::from(PLATFORM_CAP);
    let fixture = Fixture::eth();
    fixture.change(|s| s.gas_price = 500 * GWEI);
    assert!(U256::from(GAS) * fixture.current_price() <= platform_cap);
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    let (tx, _, text) = sent_with_text(fixture.replace(&[&pending], None));
    assert_eq!(tx.gas_price(), Some(fixture.current_price()));
    assert!(!text.ends_with(AT_CAP_WORDS), "{text}");
    let fixture = Fixture::eth();
    fixture.change(|s| s.gas_price = 700 * GWEI);
    assert!(U256::from(GAS) * fixture.current_price() > platform_cap);
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    let (tx, nonce) = sent_one(fixture.replace(&[&pending], None));
    assert_eq!(nonce, N);
    same_claim(&tx, &pending);
    assert_eq!(tx.gas_price(), Some(price_at_cap(PLATFORM_CAP)));
    exactly_the_cap(tx.gas_price().unwrap(), PLATFORM_CAP);
    assert_eq!(fixture.sent(), [tx]);

    // A token with a cap of 0.002 coin: 150 000 gas at the raised 11 gwei is 0.00165; at a node price of 20 gwei the
    // current price makes it more than 0.003, and the replacement goes out at the cap.
    let cap = U256::from(TOKEN_CAP);
    let fixture = Fixture::token(Some(cap));
    assert!(fixture.coin.raises_pending_claim_fee());
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    let (tx, _) = sent_one(fixture.replace(&[&pending], None));
    assert_eq!(tx.gas_price(), Some(gwei(11)));
    let fixture = Fixture::token(Some(cap));
    fixture.change(|s| s.gas_price = 20 * GWEI);
    assert!(U256::from(GAS) * fixture.current_price() > cap);
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    let (tx, _) = sent_one(fixture.replace(&[&pending], None));
    same_claim(&tx, &pending);
    assert_eq!(tx.gas_price(), Some(price_at_cap(TOKEN_CAP)));
    exactly_the_cap(tx.gas_price().unwrap(), TOKEN_CAP);
    assert_eq!(fixture.sent(), [tx]);
}

/// Item b of the raise at the cap: a type-2 claim above the cap is replaced as type 2 with its fee cap at exactly the
/// cap, rounded down, and a tip that is not above that fee cap; both fields are a step above the pending variant's.
#[test]
fn a_type_2_claim_above_the_cap_is_replaced_at_the_cap() {
    let fixture = Fixture::eth();
    fixture.change(|s| s.gas_price = 2_000 * GWEI);
    let pending = fixture.typed_variant(N, 20, 2);
    fixture.know(&pending, Known::Pending);
    let (tx, nonce, text) = sent_with_text(fixture.replace(&[&pending], None));
    assert_eq!(nonce, N);
    same_claim(&tx, &pending);
    match &tx.kind {
        TxKind::Typed(typed) => {
            assert_eq!(typed.tx_type, 2);
            let max = typed.max_fee_per_gas.unwrap();
            let tip = typed.max_priority_fee_per_gas.unwrap();
            assert_eq!(max, price_at_cap(PLATFORM_CAP));
            exactly_the_cap(max, PLATFORM_CAP);
            assert!(tip <= max, "the tip {tip} is above the fee cap {max}");
            assert!(max >= gwei(22) && tip >= U256::from(2_200_000_000u64), "{max} {tip}");
        },
        other => panic!("{other:?}"),
    }
    assert!(text.ends_with(AT_CAP_WORDS), "{text}");
}

/// Items c and e2 of the raise at the cap: when the cap is not a step above the pending variant, as when the version
/// at the cap is the one held already, nothing is sent and the answer is `AtCap`; the fee text of a version at the
/// cap ends with the words of the cap, and the one of an ordinary replacement does not.
#[test]
fn a_cap_that_is_not_a_step_above_the_pending_variant_sends_nothing() {
    for pending_price in [price_at_cap(PLATFORM_CAP), gwei(610)] {
        let fixture = Fixture::eth();
        fixture.change(|s| s.gas_price = 700 * GWEI);
        let pending = fixture.legacy_variant_at(N, pending_price);
        fixture.know(&pending, Known::Pending);
        assert!(matches!(fixture.replace(&[&pending], None), ClaimReplacement::AtCap {
            node_answered: false
        }));
        assert!(fixture.sent().is_empty());
    }

    // 606 gwei raised by the step is 666.6 gwei, just below the cap's 666.67 gwei: the version at the cap goes out.
    let fixture = Fixture::eth();
    fixture.change(|s| s.gas_price = 700 * GWEI);
    let pending = fixture.legacy_variant(N, 606);
    fixture.know(&pending, Known::Pending);
    let (tx, _, text) = sent_with_text(fixture.replace(&[&pending], None));
    assert_eq!(tx.gas_price(), Some(price_at_cap(PLATFORM_CAP)));
    assert_eq!(
        text,
        format!("gas price {} wei{AT_CAP_WORDS}", price_at_cap(PLATFORM_CAP))
    );

    let fixture = Fixture::eth();
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    let (_, _, text) = sent_with_text(fixture.replace(&[&pending], None));
    assert_eq!(text, format!("gas price {} wei", gwei(11)));
}

/// Items d and j of the raise at the cap: the version at the cap that the nodes refuse for its fee is the floor of the
/// next ask, which answers `AtCap` and sends nothing, as the cap is not a step above it; the ask after that, which the
/// stage makes without the floor, sends the version at the cap again. Nothing above the cap is ever sent.
#[test]
fn a_version_at_the_cap_refused_for_its_fee_is_sent_again_after_one_at_cap() {
    let fixture = Fixture::eth();
    fixture.change(|s| {
        s.gas_price = 700 * GWEI;
        s.refusals = vec!["replacement transaction underpriced".to_owned()];
    });
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    let refused = match fixture.replace(&[&pending], None) {
        ClaimReplacement::RefusedForFee {
            tx: TransactionEnum::SignedEthTx(refused),
            named_min_rate: None,
        } => refused,
        other => panic!("{other:?}"),
    };
    assert_eq!(refused.gas_price(), Some(price_at_cap(PLATFORM_CAP)));
    assert!(matches!(
        fixture.replace(&[&pending], Some(&refused)),
        ClaimReplacement::AtCap { node_answered: false }
    ));
    assert_eq!(fixture.sent().len(), 1);
    let (tx, _) = sent_one(fixture.replace(&[&pending], None));
    assert_eq!(tx.gas_price(), refused.gas_price());
    assert_eq!(fixture.sent().len(), 2);
    assert!(fixture
        .sent()
        .iter()
        .all(|sent| U256::from(GAS) * sent.gas_price().unwrap() <= U256::from(PLATFORM_CAP)));
}

/// A token without `claim_fee_raise_cap` replaces its claim up to four times the worst-case fee of the claim's first
/// variant, whichever variant is pending; above that one version at exactly that cap is sent when the cap is a step
/// above the pending variant, and nothing otherwise.
#[test]
fn a_token_without_the_setting_raises_up_to_four_times_the_first_fee() {
    assert_eq!(TOKEN_DEFAULT_CAP_MULTIPLE, 4);
    // The first variant at 10 gwei sets the cap at 150 000 gas at 40 gwei.
    let cap = U256::from(GAS) * gwei(40);
    let fixture = Fixture::token(None);
    assert!(fixture.coin.raises_pending_claim_fee());
    let (first, pending) = (fixture.legacy_variant(N, 10), fixture.legacy_variant(N, 36));
    fixture.know(&first, Known::Pending);
    fixture.know(&pending, Known::Pending);
    let (tx, _) = sent_one(fixture.replace(&[&first, &pending], None));
    same_claim(&tx, &pending);
    assert_eq!(tx.gas_price(), Some(U256::from(39_600_000_000u64)));
    assert!(U256::from(GAS) * tx.gas_price().unwrap() <= cap);

    // The raised 40.7 gwei is above the cap, and so the cap is not a step above the pending 37 gwei.
    let fixture = Fixture::token(None);
    let (first, pending) = (fixture.legacy_variant(N, 10), fixture.legacy_variant(N, 37));
    fixture.know(&first, Known::Pending);
    fixture.know(&pending, Known::Pending);
    assert!(matches!(
        fixture.replace(&[&first, &pending], None),
        ClaimReplacement::AtCap { node_answered: false }
    ));
    assert!(fixture.sent().is_empty());

    // The cap follows the first variant the stage gives, not the pending one: with the 37 gwei variant first it is
    // 148 gwei.
    let fixture = Fixture::token(None);
    let pending = fixture.legacy_variant(N, 37);
    fixture.know(&pending, Known::Pending);
    let (tx, _) = sent_one(fixture.replace_from(&pending, &[&pending], None));
    assert_eq!(tx.gas_price(), Some(U256::from(40_700_000_000u64)));

    // A current price above the cap gets the version at the cap, 40 gwei, a step above the pending 10 gwei (item e of
    // the raise at the cap).
    let fixture = Fixture::token(None);
    fixture.change(|s| s.gas_price = 45 * GWEI);
    assert!(U256::from(GAS) * fixture.current_price() > cap);
    let first = fixture.legacy_variant(N, 10);
    fixture.know(&first, Known::Pending);
    let (tx, _, text) = sent_with_text(fixture.replace(&[&first], None));
    same_claim(&tx, &first);
    assert_eq!(tx.gas_price(), Some(gwei(40)));
    assert_eq!(U256::from(GAS) * tx.gas_price().unwrap(), cap);
    assert!(text.ends_with(AT_CAP_WORDS), "{text}");
}

/// A token's `claim_fee_raise_cap` replaces the default cap: it can be above or below it, and 0 means that the claim
/// is never replaced.
#[test]
fn a_tokens_setting_replaces_the_default_cap() {
    // 0.01 coin is above the default of 150 000 gas at 40 gwei: the 37 gwei variant is replaced at 40.7 gwei.
    let fixture = Fixture::token(Some(U256::from(10_000_000_000_000_000u64)));
    let (first, pending) = (fixture.legacy_variant(N, 10), fixture.legacy_variant(N, 37));
    fixture.know(&first, Known::Pending);
    fixture.know(&pending, Known::Pending);
    let (tx, _) = sent_one(fixture.replace(&[&first, &pending], None));
    assert_eq!(tx.gas_price(), Some(U256::from(40_700_000_000u64)));

    // 0.002 coin is below it: 150 000 gas at the raised 15.4 gwei is 0.00231, which the default would allow.
    let fixture = Fixture::token(Some(U256::from(2_000_000_000_000_000u64)));
    let (first, pending) = (fixture.legacy_variant(N, 10), fixture.legacy_variant(N, 14));
    fixture.know(&first, Known::Pending);
    fixture.know(&pending, Known::Pending);
    assert!(matches!(
        fixture.replace(&[&first, &pending], None),
        ClaimReplacement::AtCap { node_answered: false }
    ));
    assert!(fixture.sent().is_empty());

    // 0: the coin does not raise, so a swap never asks it; an ask all the same answers `NotSent`, not `AtCap`, also
    // with a current fee far above any cap, and sends nothing (item i2 of the raise at the cap).
    for node_price in [5, 2_000] {
        let fixture = Fixture::token(Some(U256::zero()));
        fixture.change(|s| s.gas_price = node_price * GWEI);
        assert!(!fixture.coin.raises_pending_claim_fee());
        let pending = fixture.legacy_variant(N, 10);
        fixture.know(&pending, Known::Pending);
        match fixture.replace(&[&pending], None) {
            ClaimReplacement::NotSent(reason) => {
                assert_eq!(reason, "the coin does not replace a pending claim")
            },
            other => panic!("{other:?}"),
        }
        assert!(fixture.sent().is_empty());
    }
}

/// A newest variant that is not this swap's claim is never replaced.
#[test]
fn only_the_claim_of_the_swap_is_replaced() {
    let fixture = Fixture::eth();
    let other = fixture
        .coin
        .sign_tx_for_send(UnSignedEthTx {
            nonce: N.into(),
            gas_price: gwei(10),
            gas: GAS.into(),
            action: Action::Call(fixture.coin.swap_contract_address),
            value: U256::zero(),
            data: vec![1, 2, 3, 4],
        })
        .unwrap();
    fixture.know(&other, Known::Pending);
    assert!(matches!(fixture.replace(&[&other], None), ClaimReplacement::NotSent(_)));
    assert!(fixture.sent().is_empty());
}

/// Brief item 9: a TRON coin never replaces its claim.
#[test]
fn a_tron_coin_never_replaces_its_claim() {
    let mut fixture = Fixture::eth();
    let pending = fixture.legacy_variant(N, 10);
    fixture.know(&pending, Known::Pending);
    Arc::get_mut(&mut fixture.coin.0)
        .expect("the coin is not shared yet")
        .coin_type = EthCoinType::Tron;
    assert!(!fixture.coin.raises_pending_claim_fee());
    assert!(matches!(
        fixture.replace(&[&pending], None),
        ClaimReplacement::NotSent(_)
    ));
    assert!(fixture.sent().is_empty());
}
