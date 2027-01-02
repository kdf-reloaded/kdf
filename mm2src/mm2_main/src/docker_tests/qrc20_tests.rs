use crate::docker_tests::docker_tests_common::*;
use crate::mm2::lp_swap::{dex_fee_amount, max_taker_vol_from_available};
use chain::TransactionOutput;
use coins::qrc20::rpc_clients::for_tests::Qrc20NativeWalletOps;
use coins::utxo::qtum::{qtum_coin_with_priv_key, QtumCoin};
use coins::utxo::rpc_clients::UtxoRpcClientEnum;
use coins::utxo::utxo_common::{big_decimal_from_sat, send_outputs_from_my_address};
use coins::utxo::{UtxoActivationParams, UtxoCommonOps};
use coins::{DexFee, FeeApproxStage, FoundSwapTxSpend, MarketCoinOps, MmCoin, SwapOps, TradePreimageValue,
            TransactionEnum, ValidatePaymentInput};
use common::log::debug;
use common::mm_number::BigDecimal;
use common::temp_dir;
use ethereum_types::H160;
use futures01::Future;
use http::StatusCode;
use kdf_crypto::dhash160;
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use mm2_net_config::net_config_or_panic;
use rand::Rng;
use script::Builder;
use secp256k1::Secp256k1;
use serde_json::{self as json, Value as Json};
use std::convert::TryFrom;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use testcontainers::clients::Cli;
use testcontainers::images::generic::{GenericImage, WaitFor};
use testcontainers::{Docker, Image};

// Public upstream QTUM regtest image (same provenance as the UTXO `testblockchain`
// image used elsewhere in the docker tests), pinned by the digest of its multi-arch manifest
// list (the tag `latest`, last pushed in 2022) so that CI is reproducible: a re-pushed tag
// cannot change the chain under the tests. Override with the `QTUM_REGTEST_DOCKER_IMAGE` env
// var to use a self-hosted image.
const QTUM_REGTEST_DOCKER_IMAGE_DEFAULT: &str =
    "docker.io/sergeyboyko/qtumregtest@sha256:a8b9489074e388d7b59a3ff904323c9a87d8a228287deea92d7c5f04dd0f2df6";

pub fn qtum_regtest_docker_image() -> String {
    std::env::var("QTUM_REGTEST_DOCKER_IMAGE").unwrap_or_else(|_| QTUM_REGTEST_DOCKER_IMAGE_DEFAULT.to_string())
}

const QRC20_TOKEN_BYTES: &str = "6080604052600860ff16600a0a633b9aca000260005534801561002157600080fd5b50600054600160003373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200190815260200160002081905550610c69806100776000396000f3006080604052600436106100a4576000357c0100000000000000000000000000000000000000000000000000000000900463ffffffff16806306fdde03146100a9578063095ea7b31461013957806318160ddd1461019e57806323b872dd146101c9578063313ce5671461024e5780635a3b7e421461027f57806370a082311461030f57806395d89b4114610366578063a9059cbb146103f6578063dd62ed3e1461045b575b600080fd5b3480156100b557600080fd5b506100be6104d2565b6040518080602001828103825283818151815260200191508051906020019080838360005b838110156100fe5780820151818401526020810190506100e3565b50505050905090810190601f16801561012b5780820380516001836020036101000a031916815260200191505b509250505060405180910390f35b34801561014557600080fd5b50610184600480360381019080803573ffffffffffffffffffffffffffffffffffffffff1690602001909291908035906020019092919050505061050b565b604051808215151515815260200191505060405180910390f35b3480156101aa57600080fd5b506101b36106bb565b6040518082815260200191505060405180910390f35b3480156101d557600080fd5b50610234600480360381019080803573ffffffffffffffffffffffffffffffffffffffff169060200190929190803573ffffffffffffffffffffffffffffffffffffffff169060200190929190803590602001909291905050506106c1565b604051808215151515815260200191505060405180910390f35b34801561025a57600080fd5b506102636109a1565b604051808260ff1660ff16815260200191505060405180910390f35b34801561028b57600080fd5b506102946109a6565b6040518080602001828103825283818151815260200191508051906020019080838360005b838110156102d45780820151818401526020810190506102b9565b50505050905090810190601f1680156103015780820380516001836020036101000a031916815260200191505b509250505060405180910390f35b34801561031b57600080fd5b50610350600480360381019080803573ffffffffffffffffffffffffffffffffffffffff1690602001909291905050506109df565b6040518082815260200191505060405180910390f35b34801561037257600080fd5b5061037b6109f7565b6040518080602001828103825283818151815260200191508051906020019080838360005b838110156103bb5780820151818401526020810190506103a0565b50505050905090810190601f1680156103e85780820380516001836020036101000a031916815260200191505b509250505060405180910390f35b34801561040257600080fd5b50610441600480360381019080803573ffffffffffffffffffffffffffffffffffffffff16906020019092919080359060200190929190505050610a30565b604051808215151515815260200191505060405180910390f35b34801561046757600080fd5b506104bc600480360381019080803573ffffffffffffffffffffffffffffffffffffffff169060200190929190803573ffffffffffffffffffffffffffffffffffffffff169060200190929190505050610be1565b6040518082815260200191505060405180910390f35b6040805190810160405280600881526020017f515243205445535400000000000000000000000000000000000000000000000081525081565b60008260008173ffffffffffffffffffffffffffffffffffffffff161415151561053457600080fd5b60008314806105bf57506000600260003373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200190815260200160002060008673ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200190815260200160002054145b15156105ca57600080fd5b82600260003373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200190815260200160002060008673ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff168152602001908152602001600020819055508373ffffffffffffffffffffffffffffffffffffffff163373ffffffffffffffffffffffffffffffffffffffff167f8c5be1e5ebec7d5bd14f71427d1e84f3dd0314c0f7b2291e5b200ac8c7c3b925856040518082815260200191505060405180910390a3600191505092915050565b60005481565b60008360008173ffffffffffffffffffffffffffffffffffffffff16141515156106ea57600080fd5b8360008173ffffffffffffffffffffffffffffffffffffffff161415151561071157600080fd5b610797600260008873ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200190815260200160002060003373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1681526020019081526020016000205485610c06565b600260008873ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200190815260200160002060003373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200190815260200160002081905550610860600160008873ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1681526020019081526020016000205485610c06565b600160008873ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff168152602001908152602001600020819055506108ec600160008773ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1681526020019081526020016000205485610c1f565b600160008773ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff168152602001908152602001600020819055508473ffffffffffffffffffffffffffffffffffffffff168673ffffffffffffffffffffffffffffffffffffffff167fddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef866040518082815260200191505060405180910390a36001925050509392505050565b600881565b6040805190810160405280600981526020017f546f6b656e20302e31000000000000000000000000000000000000000000000081525081565b60016020528060005260406000206000915090505481565b6040805190810160405280600381526020017f515443000000000000000000000000000000000000000000000000000000000081525081565b60008260008173ffffffffffffffffffffffffffffffffffffffff1614151515610a5957600080fd5b610aa2600160003373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1681526020019081526020016000205484610c06565b600160003373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200190815260200160002081905550610b2e600160008673ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1681526020019081526020016000205484610c1f565b600160008673ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff168152602001908152602001600020819055508373ffffffffffffffffffffffffffffffffffffffff163373ffffffffffffffffffffffffffffffffffffffff167fddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef856040518082815260200191505060405180910390a3600191505092915050565b6002602052816000526040600020602052806000526040600020600091509150505481565b6000818310151515610c1457fe5b818303905092915050565b6000808284019050838110151515610c3357fe5b80915050929150505600a165627a7a723058207f2e5248b61b80365ea08a0f6d11ac0b47374c4dfd538de76bc2f19591bbbba40029";
const QRC20_SWAP_CONTRACT_BYTES: &str = "608060405234801561001057600080fd5b50611437806100206000396000f3fe60806040526004361061004a5760003560e01c806302ed292b1461004f5780630716326d146100de578063152cf3af1461017b57806346fc0294146101f65780639b415b2a14610294575b600080fd5b34801561005b57600080fd5b506100dc600480360360a081101561007257600080fd5b81019080803590602001909291908035906020019092919080359060200190929190803573ffffffffffffffffffffffffffffffffffffffff169060200190929190803573ffffffffffffffffffffffffffffffffffffffff169060200190929190505050610339565b005b3480156100ea57600080fd5b506101176004803603602081101561010157600080fd5b8101908080359060200190929190505050610867565b60405180846bffffffffffffffffffffffff19166bffffffffffffffffffffffff191681526020018367ffffffffffffffff1667ffffffffffffffff16815260200182600381111561016557fe5b60ff168152602001935050505060405180910390f35b6101f46004803603608081101561019157600080fd5b8101908080359060200190929190803573ffffffffffffffffffffffffffffffffffffffff16906020019092919080356bffffffffffffffffffffffff19169060200190929190803567ffffffffffffffff1690602001909291905050506108bf565b005b34801561020257600080fd5b50610292600480360360a081101561021957600080fd5b81019080803590602001909291908035906020019092919080356bffffffffffffffffffffffff19169060200190929190803573ffffffffffffffffffffffffffffffffffffffff169060200190929190803573ffffffffffffffffffffffffffffffffffffffff169060200190929190505050610bd9565b005b610337600480360360c08110156102aa57600080fd5b810190808035906020019092919080359060200190929190803573ffffffffffffffffffffffffffffffffffffffff169060200190929190803573ffffffffffffffffffffffffffffffffffffffff16906020019092919080356bffffffffffffffffffffffff19169060200190929190803567ffffffffffffffff169060200190929190505050610fe2565b005b6001600381111561034657fe5b600080878152602001908152602001600020600001601c9054906101000a900460ff16600381111561037457fe5b1461037e57600080fd5b6000600333836003600288604051602001808281526020019150506040516020818303038152906040526040518082805190602001908083835b602083106103db57805182526020820191506020810190506020830392506103b8565b6001836020036101000a038019825116818451168082178552505050505050905001915050602060405180830381855afa15801561041d573d6000803e3d6000fd5b5050506040513d602081101561043257600080fd5b8101908080519060200190929190505050604051602001808281526020019150506040516020818303038152906040526040518082805190602001908083835b602083106104955780518252602082019150602081019050602083039250610472565b6001836020036101000a038019825116818451168082178552505050505050905001915050602060405180830381855afa1580156104d7573d6000803e3d6000fd5b5050506040515160601b8689604051602001808673ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b81526014018573ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b8152601401846bffffffffffffffffffffffff19166bffffffffffffffffffffffff191681526014018373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b8152601401828152602001955050505050506040516020818303038152906040526040518082805190602001908083835b602083106105fc57805182526020820191506020810190506020830392506105d9565b6001836020036101000a038019825116818451168082178552505050505050905001915050602060405180830381855afa15801561063e573d6000803e3d6000fd5b5050506040515160601b905060008087815260200190815260200160002060000160009054906101000a900460601b6bffffffffffffffffffffffff1916816bffffffffffffffffffffffff19161461069657600080fd5b6002600080888152602001908152602001600020600001601c6101000a81548160ff021916908360038111156106c857fe5b0217905550600073ffffffffffffffffffffffffffffffffffffffff168373ffffffffffffffffffffffffffffffffffffffff16141561074e573373ffffffffffffffffffffffffffffffffffffffff166108fc869081150290604051600060405180830381858888f19350505050158015610748573d6000803e3d6000fd5b50610820565b60008390508073ffffffffffffffffffffffffffffffffffffffff1663a9059cbb33886040518363ffffffff1660e01b8152600401808373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200182815260200192505050602060405180830381600087803b1580156107da57600080fd5b505af11580156107ee573d6000803e3d6000fd5b505050506040513d602081101561080457600080fd5b810190808051906020019092919050505061081e57600080fd5b505b7f36c177bcb01c6d568244f05261e2946c8c977fa50822f3fa098c470770ee1f3e8685604051808381526020018281526020019250505060405180910390a1505050505050565b60006020528060005260406000206000915090508060000160009054906101000a900460601b908060000160149054906101000a900467ffffffffffffffff169080600001601c9054906101000a900460ff16905083565b600073ffffffffffffffffffffffffffffffffffffffff168373ffffffffffffffffffffffffffffffffffffffff16141580156108fc5750600034115b801561094057506000600381111561091057fe5b600080868152602001908152602001600020600001601c9054906101000a900460ff16600381111561093e57fe5b145b61094957600080fd5b60006003843385600034604051602001808673ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b81526014018573ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b8152601401846bffffffffffffffffffffffff19166bffffffffffffffffffffffff191681526014018373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b8152601401828152602001955050505050506040516020818303038152906040526040518082805190602001908083835b60208310610a6c5780518252602082019150602081019050602083039250610a49565b6001836020036101000a038019825116818451168082178552505050505050905001915050602060405180830381855afa158015610aae573d6000803e3d6000fd5b5050506040515160601b90506040518060600160405280826bffffffffffffffffffffffff191681526020018367ffffffffffffffff16815260200160016003811115610af757fe5b81525060008087815260200190815260200160002060008201518160000160006101000a81548173ffffffffffffffffffffffffffffffffffffffff021916908360601c021790555060208201518160000160146101000a81548167ffffffffffffffff021916908367ffffffffffffffff160217905550604082015181600001601c6101000a81548160ff02191690836003811115610b9357fe5b02179055509050507fccc9c05183599bd3135da606eaaf535daffe256e9de33c048014cffcccd4ad57856040518082815260200191505060405180910390a15050505050565b60016003811115610be657fe5b600080878152602001908152602001600020600001601c9054906101000a900460ff166003811115610c1457fe5b14610c1e57600080fd5b600060038233868689604051602001808673ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b81526014018573ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b8152601401846bffffffffffffffffffffffff19166bffffffffffffffffffffffff191681526014018373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b8152601401828152602001955050505050506040516020818303038152906040526040518082805190602001908083835b60208310610d405780518252602082019150602081019050602083039250610d1d565b6001836020036101000a038019825116818451168082178552505050505050905001915050602060405180830381855afa158015610d82573d6000803e3d6000fd5b5050506040515160601b905060008087815260200190815260200160002060000160009054906101000a900460601b6bffffffffffffffffffffffff1916816bffffffffffffffffffffffff1916148015610e10575060008087815260200190815260200160002060000160149054906101000a900467ffffffffffffffff1667ffffffffffffffff164210155b610e1957600080fd5b6003600080888152602001908152602001600020600001601c6101000a81548160ff02191690836003811115610e4b57fe5b0217905550600073ffffffffffffffffffffffffffffffffffffffff168373ffffffffffffffffffffffffffffffffffffffff161415610ed1573373ffffffffffffffffffffffffffffffffffffffff166108fc869081150290604051600060405180830381858888f19350505050158015610ecb573d6000803e3d6000fd5b50610fa3565b60008390508073ffffffffffffffffffffffffffffffffffffffff1663a9059cbb33886040518363ffffffff1660e01b8152600401808373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff16815260200182815260200192505050602060405180830381600087803b158015610f5d57600080fd5b505af1158015610f71573d6000803e3d6000fd5b505050506040513d6020811015610f8757600080fd5b8101908080519060200190929190505050610fa157600080fd5b505b7f1797d500133f8e427eb9da9523aa4a25cb40f50ebc7dbda3c7c81778973f35ba866040518082815260200191505060405180910390a1505050505050565b600073ffffffffffffffffffffffffffffffffffffffff168373ffffffffffffffffffffffffffffffffffffffff161415801561101f5750600085115b801561106357506000600381111561103357fe5b600080888152602001908152602001600020600001601c9054906101000a900460ff16600381111561106157fe5b145b61106c57600080fd5b60006003843385888a604051602001808673ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b81526014018573ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b8152601401846bffffffffffffffffffffffff19166bffffffffffffffffffffffff191681526014018373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1660601b8152601401828152602001955050505050506040516020818303038152906040526040518082805190602001908083835b6020831061118e578051825260208201915060208101905060208303925061116b565b6001836020036101000a038019825116818451168082178552505050505050905001915050602060405180830381855afa1580156111d0573d6000803e3d6000fd5b5050506040515160601b90506040518060600160405280826bffffffffffffffffffffffff191681526020018367ffffffffffffffff1681526020016001600381111561121957fe5b81525060008089815260200190815260200160002060008201518160000160006101000a81548173ffffffffffffffffffffffffffffffffffffffff021916908360601c021790555060208201518160000160146101000a81548167ffffffffffffffff021916908367ffffffffffffffff160217905550604082015181600001601c6101000a81548160ff021916908360038111156112b557fe5b021790555090505060008590508073ffffffffffffffffffffffffffffffffffffffff166323b872dd33308a6040518463ffffffff1660e01b8152600401808473ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1681526020018373ffffffffffffffffffffffffffffffffffffffff1673ffffffffffffffffffffffffffffffffffffffff1681526020018281526020019350505050602060405180830381600087803b15801561137d57600080fd5b505af1158015611391573d6000803e3d6000fd5b505050506040513d60208110156113a757600080fd5b81019080805190602001909291905050506113c157600080fd5b7fccc9c05183599bd3135da606eaaf535daffe256e9de33c048014cffcccd4ad57886040518082815260200191505060405180910390a1505050505050505056fea265627a7a723158208c83db436905afce0b7be1012be64818c49323c12d451fe2ab6bce76ff6421c964736f6c63430005110032";

pub struct QtumDockerOps {
    #[allow(dead_code)]
    ctx: MmArc,
    coin: QtumCoin,
}

impl CoinDockerOps for QtumDockerOps {
    fn rpc_client(&self) -> &UtxoRpcClientEnum { &self.coin.as_ref().rpc_client }
}

impl QtumDockerOps {
    pub fn new() -> QtumDockerOps {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        let confpath = get_qtum_conf_path();
        // The address prefixes of the QTUM regtest daemon: without them the coin's own address is in the default
        // (KMD) form, which the daemon does not take as valid (it answers `isvalid` false and refuses `importaddress`).
        let conf = json!({
            "decimals":8,"network":"regtest","confpath":confpath,
            "pubtype":120,"p2shtype":110,"wiftype":128,
        });
        let req = json!({
            "method": "enable",
        });
        let priv_key = hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap();
        let params = UtxoActivationParams::from_legacy_req(&req).unwrap();
        let coin = build_with_own_address_imported(&ctx, "QTUM", &confpath, || {
            block_on(qtum_coin_with_priv_key(&ctx, "QTUM", &conf, &params, &priv_key))
        });
        QtumDockerOps { ctx, coin }
    }

    pub fn initialize_contracts(&self) {
        let sender = get_address_by_label(&self.coin, QTUM_ADDRESS_LABEL);
        set_qrc20_contract_addresses(
            self.create_contract(&sender, QRC20_TOKEN_BYTES),
            self.create_contract(&sender, QRC20_TOKEN_BYTES),
            self.create_contract(&sender, QRC20_SWAP_CONTRACT_BYTES),
        );
    }

    fn create_contract(&self, sender: &str, hexbytes: &str) -> H160 {
        let bytecode = hex::decode(hexbytes).expect("Hex encoded bytes expected");
        let gas_limit = 2_500_000u64;
        let gas_price = BigDecimal::from_str("0.0000004").unwrap();

        match self.coin.as_ref().rpc_client {
            UtxoRpcClientEnum::Native(ref native) => {
                let result = native
                    .create_contract(&bytecode.into(), gas_limit, gas_price, sender)
                    .wait()
                    .expect("!createcontract");
                let address: H160 = result.address.0.into();
                // A call to the contract before its creation is mined fails with "contract address does
                // not exist", so return only once the node shows the contract's code.
                wait_for_contract_code(native, sender, &address);
                address
            },
            _ => panic!("Native client expected"),
        }
    }
}

/// The QTUM regtest node all the tests share. Its config path is the one [`get_qtum_conf_path`] gives.
pub fn qtum_docker_node(docker: &Cli, port: u16) -> UtxoDockerNode<'_> {
    let (node, conf_path) = start_qtum_docker_node(docker, port, "qtum-regtest");
    set_qtum_conf_path(conf_path);
    node
}

/// Starts a QTUM regtest node on `port` and copies its config to the directory `conf_dir` of the temporary directory.
/// Returns the node and the path of the config.
fn start_qtum_docker_node<'a>(docker: &'a Cli, port: u16, conf_dir: &str) -> (UtxoDockerNode<'a>, PathBuf) {
    let args = vec!["-p".into(), format!("127.0.0.1:{}:{}", port, port)];
    let image = GenericImage::new(qtum_regtest_docker_image())
        .with_args(args)
        .with_env_var("CLIENTS", "2")
        .with_env_var("COIN_RPC_PORT", port.to_string())
        .with_env_var("ADDRESS_LABEL", QTUM_ADDRESS_LABEL)
        .with_env_var("FILL_MEMPOOL", "true")
        .with_wait_for(WaitFor::message_on_stdout("config is ready"));
    let container = docker.run(image);

    let name = "qtum";
    let mut conf_path = temp_dir().join(conf_dir);
    std::fs::create_dir_all(&conf_path).unwrap();
    conf_path.push(format!("{}.conf", name));
    Command::new("docker")
        .arg("cp")
        .arg(format!("{}:/data/node_0/{}.conf", container.id(), name))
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

    let node = UtxoDockerNode {
        container,
        ticker: name.to_owned(),
        port,
    };
    (node, conf_path)
}

fn withdraw_and_send(mm: &MarketMakerIt, coin: &str, to: &str, amount: f64) {
    let withdraw = block_on(mm.rpc(&json! ({
        "mmrpc": "2.0",
        "userpass": mm.userpass,
        "method": "withdraw",
        "params": {
            "coin": coin,
            "to": to,
            "amount": amount,
        },
        "id": 0,
    })))
    .unwrap();

    assert!(withdraw.0.is_success(), "!withdraw: {}", withdraw.1);
    let res: RpcSuccessResponse<TransactionDetails> =
        json::from_str(&withdraw.1).expect("Expected 'RpcSuccessResponse<TransactionDetails>'");
    let tx_details = res.result;

    log!("Balance Change: "[tx_details.my_balance_change]);

    assert_eq!(tx_details.to, vec![to.to_owned()]);
    assert!(BigDecimal::try_from(amount).unwrap() + tx_details.my_balance_change < 0.into());

    let send = block_on(mm.rpc(&json! ({
        "userpass": mm.userpass,
        "method": "send_raw_transaction",
        "coin": coin,
        "tx_hex": tx_details.tx_hex,
    })))
    .unwrap();
    assert!(send.0.is_success(), "!{} send: {}", coin, send.1);
    let send_json: Json = json::from_str(&send.1).unwrap();
    assert_eq!(tx_details.tx_hash, send_json["tx_hash"]);
}

#[test]
fn test_taker_spends_maker_payment() {
    let (_ctx, maker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let (_ctx, taker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 1.into());
    let maker_old_balance = maker_coin
        .my_spendable_balance()
        .wait()
        .expect("Error on get maker balance");
    let taker_old_balance = taker_coin
        .my_spendable_balance()
        .wait()
        .expect("Error on get taker balance");
    assert_eq!(maker_old_balance, BigDecimal::from(10));
    assert_eq!(taker_old_balance, BigDecimal::from(1));

    let timelock = (now_ms() / 1000) as u32 - 200;
    let maker_pub = maker_coin.my_public_key().unwrap().to_vec();
    let taker_pub = taker_coin.my_public_key().unwrap().to_vec();
    let secret = &rand::random::<[u8; 32]>();
    let secret_hash = dhash160(secret).to_vec();
    let amount = BigDecimal::try_from(0.2).unwrap();

    let payment = maker_coin
        .send_maker_payment(
            timelock,
            &[],
            &taker_pub,
            &secret_hash,
            amount.clone(),
            &maker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let payment_tx_hash = payment.tx_hash();
    let payment_tx_hex = payment.tx_hex();
    log!("Maker payment: "[payment_tx_hash]);

    let confirmations = 1;
    confirm_on_qtum_regtest(&taker_coin, &payment_tx_hex, confirmations);

    let input = ValidatePaymentInput {
        payment_tx: payment_tx_hex.clone(),
        time_lock: timelock,
        taker_pub: taker_pub.clone(),
        maker_pub: maker_pub.clone(),
        secret_hash,
        amount: amount.clone(),
        swap_contract_address: taker_coin.swap_contract_address(),
        try_spv_proof_until: (now_ms() / 1000) + 70,
        confirmations,
    };
    taker_coin.validate_maker_payment(input).wait().unwrap();

    let spend = taker_coin
        .send_taker_spends_maker_payment(
            &payment_tx_hex,
            timelock,
            &maker_pub,
            secret,
            &[],
            &taker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let spend_tx_hash = spend.tx_hash();
    let spend_tx_hex = spend.tx_hex();
    log!("Taker spends tx: "[spend_tx_hash]);

    confirm_on_qtum_regtest(&taker_coin, &spend_tx_hex, confirmations);

    let maker_balance = maker_coin
        .my_spendable_balance()
        .wait()
        .expect("Error on get maker balance");
    let taker_balance = taker_coin
        .my_spendable_balance()
        .wait()
        .expect("Error on get taker balance");
    assert_eq!(maker_old_balance - amount.clone(), maker_balance);
    assert_eq!(taker_old_balance + amount, taker_balance);
}

#[test]
fn test_maker_spends_taker_payment() {
    let (_ctx, maker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let (_ctx, taker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let maker_old_balance = maker_coin
        .my_spendable_balance()
        .wait()
        .expect("Error on get maker balance");
    let taker_old_balance = taker_coin
        .my_spendable_balance()
        .wait()
        .expect("Error on get taker balance");
    assert_eq!(maker_old_balance, BigDecimal::from(10));
    assert_eq!(taker_old_balance, BigDecimal::from(10));

    let timelock = (now_ms() / 1000) as u32 - 200;
    let maker_pub = maker_coin.my_public_key().unwrap().to_vec();
    let taker_pub = taker_coin.my_public_key().unwrap().to_vec();
    let secret = &rand::random::<[u8; 32]>();
    let secret_hash = dhash160(secret).to_vec();
    let amount = BigDecimal::try_from(0.2).unwrap();

    let payment = taker_coin
        .send_taker_payment(
            timelock,
            &[],
            &maker_pub,
            &secret_hash,
            amount.clone(),
            &taker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let payment_tx_hash = payment.tx_hash();
    let payment_tx_hex = payment.tx_hex();
    log!("Taker payment: "[payment_tx_hash]);

    let confirmations = 1;
    confirm_on_qtum_regtest(&maker_coin, &payment_tx_hex, confirmations);

    let input = ValidatePaymentInput {
        payment_tx: payment_tx_hex.clone(),
        time_lock: timelock,
        taker_pub: taker_pub.clone(),
        maker_pub: maker_pub.clone(),
        secret_hash: secret_hash.clone(),
        amount: amount.clone(),
        swap_contract_address: maker_coin.swap_contract_address(),
        try_spv_proof_until: (now_ms() / 1000) + 70,
        confirmations,
    };
    maker_coin.validate_taker_payment(input).wait().unwrap();

    let spend = maker_coin
        .send_maker_spends_taker_payment(
            &payment_tx_hex,
            timelock,
            &taker_pub,
            secret,
            &[],
            &maker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let spend_tx_hash = spend.tx_hash();
    let spend_tx_hex = spend.tx_hex();
    log!("Maker spends tx: "[spend_tx_hash]);

    confirm_on_qtum_regtest(&maker_coin, &spend_tx_hex, confirmations);

    let maker_balance = maker_coin
        .my_spendable_balance()
        .wait()
        .expect("Error on get maker balance");
    let taker_balance = taker_coin
        .my_spendable_balance()
        .wait()
        .expect("Error on get taker balance");
    assert_eq!(maker_old_balance + amount.clone(), maker_balance);
    assert_eq!(taker_old_balance - amount, taker_balance);
}

#[test]
fn test_maker_refunds_payment() {
    let (_ctx, coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let expected_balance = coin.my_spendable_balance().wait().unwrap();
    assert_eq!(expected_balance, BigDecimal::from(10));

    let timelock = (now_ms() / 1000) as u32 - 200;
    let taker_pub = hex::decode("022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1a").unwrap();
    let secret_hash = &rand::random::<[u8; 20]>();
    let amount = BigDecimal::from_str("0.2").unwrap();

    let payment = coin
        .send_maker_payment(
            timelock,
            &[],
            &taker_pub,
            secret_hash,
            amount.clone(),
            &coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let payment_tx_hash = payment.tx_hash();
    let payment_tx_hex = payment.tx_hex();
    log!("Maker payment: "[payment_tx_hash]);

    let confirmations = 1;
    confirm_on_qtum_regtest(&coin, &payment_tx_hex, confirmations);

    let balance_after_payment = coin.my_spendable_balance().wait().unwrap();
    assert_eq!(expected_balance.clone() - amount, balance_after_payment);

    let refund = coin
        .send_maker_refunds_payment(
            &payment_tx_hex,
            timelock,
            &taker_pub,
            secret_hash,
            &[],
            &coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let refund_tx_hash = refund.tx_hash();
    let refund_tx_hex = refund.tx_hex();
    log!("Maker refunds payment: "[refund_tx_hash]);

    confirm_on_qtum_regtest(&coin, &refund_tx_hex, confirmations);

    let balance_after_refund = coin.my_spendable_balance().wait().unwrap();
    assert_eq!(expected_balance, balance_after_refund);
}

#[test]
fn test_taker_refunds_payment() {
    let (_ctx, coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let expected_balance = coin.my_spendable_balance().wait().unwrap();
    assert_eq!(expected_balance, BigDecimal::from(10));

    let timelock = (now_ms() / 1000) as u32 - 200;
    let maker_pub = hex::decode("022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1a").unwrap();
    let secret_hash = &rand::random::<[u8; 20]>();
    let amount = BigDecimal::from_str("0.2").unwrap();

    let payment = coin
        .send_taker_payment(
            timelock,
            &[],
            &maker_pub,
            secret_hash,
            amount.clone(),
            &coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let payment_tx_hash = payment.tx_hash();
    let payment_tx_hex = payment.tx_hex();
    log!("Taker payment: "[payment_tx_hash]);

    let confirmations = 1;
    confirm_on_qtum_regtest(&coin, &payment_tx_hex, confirmations);

    let balance_after_payment = coin.my_spendable_balance().wait().unwrap();
    assert_eq!(expected_balance.clone() - amount, balance_after_payment);

    let refund = coin
        .send_taker_refunds_payment(
            &payment_tx_hex,
            timelock,
            &maker_pub,
            secret_hash,
            &[],
            &coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let refund_tx_hash = refund.tx_hash();
    let refund_tx_hex = refund.tx_hex();
    log!("Taker refunds payment: "[refund_tx_hash]);

    confirm_on_qtum_regtest(&coin, &refund_tx_hex, confirmations);

    let balance_after_refund = coin.my_spendable_balance().wait().unwrap();
    assert_eq!(expected_balance, balance_after_refund);
}

#[test]
fn test_check_if_my_payment_sent() {
    let (_ctx, coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let timelock = (now_ms() / 1000) as u32 - 200;
    let taker_pub = hex::decode("022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1a").unwrap();
    let secret_hash = &rand::random::<[u8; 20]>();
    let amount = BigDecimal::from_str("0.2").unwrap();

    let payment = coin
        .send_maker_payment(
            timelock,
            &[],
            &taker_pub,
            secret_hash,
            amount,
            &coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let payment_tx_hash = payment.tx_hash();
    let payment_tx_hex = payment.tx_hex();
    log!("Maker payment: "[payment_tx_hash]);

    let confirmations = 2;
    confirm_on_qtum_regtest(&coin, &payment_tx_hex, confirmations);

    let search_from_block = coin.current_block().wait().expect("!current_block") - 10;
    let found = coin
        .check_if_my_payment_sent(
            timelock,
            &[],
            &taker_pub,
            secret_hash,
            search_from_block,
            &coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    assert_eq!(found, Some(payment));
}

#[test]
fn test_search_for_swap_tx_spend_taker_spent() {
    let (_ctx, maker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let (_ctx, taker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 1.into());
    let search_from_block = maker_coin.current_block().wait().expect("!current_block");

    let timelock = (now_ms() / 1000) as u32 - 200;
    let maker_pub = maker_coin.my_public_key().unwrap();
    let taker_pub = taker_coin.my_public_key().unwrap();
    let secret = &rand::random::<[u8; 32]>();
    let secret_hash = &*dhash160(secret);
    let amount = BigDecimal::try_from(0.2).unwrap();

    let payment = maker_coin
        .send_maker_payment(
            timelock,
            &[],
            taker_pub,
            secret_hash,
            amount,
            &maker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let payment_tx_hash = payment.tx_hash();
    let payment_tx_hex = payment.tx_hex();
    log!("Maker payment: "[payment_tx_hash]);

    let confirmations = 1;
    confirm_on_qtum_regtest(&taker_coin, &payment_tx_hex, confirmations);

    let spend = taker_coin
        .send_taker_spends_maker_payment(
            &payment_tx_hex,
            timelock,
            maker_pub,
            secret,
            &[],
            &taker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let spend_tx_hash = spend.tx_hash();
    let spend_tx_hex = spend.tx_hex();
    log!("Taker spends tx: "[spend_tx_hash]);

    confirm_on_qtum_regtest(&taker_coin, &spend_tx_hex, confirmations);

    let actual = block_on(maker_coin.search_for_swap_tx_spend_my(
        timelock,
        maker_coin.my_public_key().unwrap(),
        taker_pub,
        secret_hash,
        &payment_tx_hex,
        search_from_block,
        &maker_coin.swap_contract_address(),
    ));
    let expected = Ok(Some(FoundSwapTxSpend::Spent(spend)));
    assert_eq!(actual, expected);
}

#[test]
fn test_search_for_swap_tx_spend_maker_refunded() {
    let (_ctx, maker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let search_from_block = maker_coin.current_block().wait().expect("!current_block");

    let timelock = (now_ms() / 1000) as u32 - 200;
    let taker_pub = hex::decode("022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1a").unwrap();
    let secret = &rand::random::<[u8; 32]>();
    let secret_hash = &*dhash160(secret);
    let amount = BigDecimal::try_from(0.2).unwrap();

    let payment = maker_coin
        .send_maker_payment(
            timelock,
            &[],
            &taker_pub,
            secret_hash,
            amount,
            &maker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let payment_tx_hash = payment.tx_hash();
    let payment_tx_hex = payment.tx_hex();
    log!("Maker payment: "[payment_tx_hash]);

    let confirmations = 1;
    confirm_on_qtum_regtest(&maker_coin, &payment_tx_hex, confirmations);

    let refund = maker_coin
        .send_maker_refunds_payment(
            &payment_tx_hex,
            timelock,
            &taker_pub,
            secret_hash,
            &[],
            &maker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let refund_tx_hash = refund.tx_hash();
    let refund_tx_hex = refund.tx_hex();
    log!("Maker refunds tx: "[refund_tx_hash]);

    confirm_on_qtum_regtest(&maker_coin, &refund_tx_hex, confirmations);

    let actual = block_on(maker_coin.search_for_swap_tx_spend_my(
        timelock,
        maker_coin.my_public_key().unwrap(),
        &taker_pub,
        secret_hash,
        &payment_tx_hex,
        search_from_block,
        &maker_coin.swap_contract_address(),
    ));
    let expected = Ok(Some(FoundSwapTxSpend::Refunded(refund)));
    assert_eq!(actual, expected);
}

#[test]
fn test_search_for_swap_tx_spend_not_spent() {
    let (_ctx, maker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let search_from_block = maker_coin.current_block().wait().expect("!current_block");

    let timelock = (now_ms() / 1000) as u32 - 200;
    let taker_pub = hex::decode("022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1a").unwrap();
    let secret = &rand::random::<[u8; 32]>();
    let secret_hash = &*dhash160(secret);
    let amount = BigDecimal::try_from(0.2).unwrap();

    let payment = maker_coin
        .send_maker_payment(
            timelock,
            &[],
            &taker_pub,
            secret_hash,
            amount,
            &maker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let payment_tx_hash = payment.tx_hash();
    let payment_tx_hex = payment.tx_hex();
    log!("Maker payment: "[payment_tx_hash]);

    let confirmations = 1;
    confirm_on_qtum_regtest(&maker_coin, &payment_tx_hex, confirmations);

    let actual = block_on(maker_coin.search_for_swap_tx_spend_my(
        timelock,
        maker_coin.my_public_key().unwrap(),
        &taker_pub,
        secret_hash,
        &payment_tx_hex,
        search_from_block,
        &maker_coin.swap_contract_address(),
    ));
    // maker payment hasn't been spent or refunded yet
    assert_eq!(actual, Ok(None));
}

#[test]
fn test_wait_for_tx_spend() {
    let (_ctx, maker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 10.into());
    let (_ctx, taker_coin, _priv_key) = generate_qrc20_coin_with_random_privkey("QICK", 20.into(), 1.into());
    let from_block = maker_coin.current_block().wait().expect("!current_block");

    let timelock = (now_ms() / 1000) as u32 - 200;
    let maker_pub = maker_coin.my_public_key().unwrap();
    let taker_pub = taker_coin.my_public_key().unwrap();
    let secret: [u8; 32] = rand::random();
    let secret_hash = &*dhash160(&secret);
    let amount = BigDecimal::try_from(0.2).unwrap();

    let payment = maker_coin
        .send_maker_payment(
            timelock,
            &[],
            taker_pub,
            secret_hash,
            amount,
            &maker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();
    let payment_tx_hash = payment.tx_hash();
    let payment_tx_hex = payment.tx_hex();
    log!("Maker payment: "[payment_tx_hash]);

    let confirmations = 1;
    confirm_on_qtum_regtest(&taker_coin, &payment_tx_hex, confirmations);

    // first try to check if the wait_for_tx_spend() returns an error correctly
    let wait_until = (now_ms() / 1000) + 5;
    let tx_err = maker_coin
        .wait_for_tx_spend(
            &payment_tx_hex,
            wait_until,
            from_block,
            &maker_coin.swap_contract_address(),
        )
        .wait()
        .expect_err("Expected 'Waited too long' error");

    let err = tx_err.get_plain_text_format();
    log!("error: "[err]);
    assert!(err.contains("Waited too long"));

    // also spends the maker payment and try to check if the wait_for_tx_spend() returns the correct tx
    let spend_tx: Arc<Mutex<Option<TransactionEnum>>> = Arc::new(Mutex::new(None));

    let maker_pub_c = maker_pub.to_vec();
    let payment_hex = payment_tx_hex.clone();
    let spend_tx_c = Arc::clone(&spend_tx);
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(5));

        let spend = taker_coin
            .send_taker_spends_maker_payment(
                &payment_hex,
                timelock,
                &maker_pub_c,
                &secret,
                &[],
                &taker_coin.swap_contract_address(),
            )
            .wait()
            .unwrap();
        *spend_tx_c.lock().unwrap() = Some(spend);
    });

    let wait_until = (now_ms() / 1000) + 120;
    let found = maker_coin
        .wait_for_tx_spend(
            &payment_tx_hex,
            wait_until,
            from_block,
            &maker_coin.swap_contract_address(),
        )
        .wait()
        .unwrap();

    let expected_spend = spend_tx.lock().unwrap().clone();
    assert_eq!(Some(found), expected_spend);
}

#[test]
fn test_check_balance_on_order_post_base_coin_locked() {
    let bob_priv_key = SecretKey::new(&mut rand::thread_rng());
    let alice_priv_key = SecretKey::new(&mut rand::thread_rng());
    let timeout = 30; // timeout if test takes more than 80 seconds to run

    // fill the Bob address by 0.05 Qtum
    let (_ctx, coin) = qrc20_coin_from_privkey("QICK", bob_priv_key.as_ref());
    let my_address = coin.my_address().expect("!my_address");
    fill_address(&coin, &my_address, BigDecimal::try_from(0.05).unwrap(), timeout);
    // fill the Bob address by 10 MYCOIN
    let (_ctx, coin) = utxo_coin_from_privkey("MYCOIN", bob_priv_key.as_ref());
    let my_address = coin.my_address().expect("!my_address");
    fill_address(&coin, &my_address, 10.into(), timeout);

    // fill the Alice address by 10 Qtum and 10 QICK
    let (_ctx, coin) = qrc20_coin_from_privkey("QICK", alice_priv_key.as_ref());
    let my_address = coin.my_address().expect("!my_address");
    fill_address(&coin, &my_address, 10.into(), timeout);
    fill_qrc20_address(&coin, 10.into(), timeout);
    // fill the Alice address by 10 MYCOIN
    let (_ctx, coin) = utxo_coin_from_privkey("MYCOIN", alice_priv_key.as_ref());
    let my_address = coin.my_address().expect("!my_address");
    fill_address(&coin, &my_address, 10.into(), timeout);

    let confpath = get_qtum_conf_path();
    let qick_contract_address = format!("{:#x}", get_qrc20_contract_address("QICK"));
    let coins = json!([
        {"coin":"MYCOIN","asset":"MYCOIN","required_confirmations":0,"txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"UTXO"}},
        {"coin":"QICK","required_confirmations":1,"pubtype": 120,"p2shtype": 50,"wiftype": 128,"segwit": true,"mm2": 1,"mature_confirmations": 500,"confpath": confpath,"network":"regtest",
         "protocol":{"type":"QRC20","protocol_data":{"platform":"QTUM","contract_address":qick_contract_address}}},
    ]);

    let mut mm_bob = MarketMakerIt::start(
        json! ({
            "gui": "nogui",
            "netid": 9998,
            "myipaddr": env::var ("BOB_TRADE_IP") .ok(),
            "rpcip": env::var ("BOB_TRADE_IP") .ok(),
            "canbind": env::var ("BOB_TRADE_PORT") .ok().map(|s| s.parse::<i64>().unwrap()),
            "passphrase": format!("0x{}", hex::encode(bob_priv_key.as_ref())),
            "coins": coins,
            "i_am_seed": true,
            "rpc_password": "pass",
        }),
        "pass".into(),
        None,
    )
    .unwrap();
    let (_dump_log, _dump_dashboard) = mm_dump(&mm_bob.log_path);
    log!({"Log path: {}", mm_bob.log_path.display()});
    block_on(mm_bob.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();
    block_on(enable_native(&mm_bob, "MYCOIN", &[]));
    block_on(enable_qrc20_native(&mm_bob, "QICK"));

    // start alice
    let mut mm_alice = MarketMakerIt::start(
        json! ({
            "gui": "nogui",
            "netid": 9998,
            "myipaddr": env::var ("BOB_TRADE_IP") .ok(),
            "rpcip": env::var ("BOB_TRADE_IP") .ok(),
            "canbind": env::var ("BOB_TRADE_PORT") .ok().map(|s| s.parse::<i64>().unwrap()),
            "passphrase": format!("0x{}", hex::encode(alice_priv_key.as_ref())),
            "coins": coins,
            "seednodes": [fomat!((mm_bob.ip))],
            "rpc_password": "pass",
        }),
        "pass".into(),
        None,
    )
    .unwrap();
    let (_dump_log, _dump_dashboard) = mm_dump(&mm_alice.log_path);
    log!({"Log path: {}", mm_alice.log_path.display()});
    block_on(mm_alice.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();
    block_on(enable_native(&mm_alice, "MYCOIN", &[]));
    block_on(enable_qrc20_native(&mm_alice, "QICK"));

    let rc = block_on(mm_alice.rpc(&json! ({
        "userpass": mm_alice.userpass,
        "method": "setprice",
        "base": "QICK",
        "rel": "MYCOIN",
        "price": 1,
        "volume": 1,
    })))
    .unwrap();
    assert!(rc.0.is_success(), "!sell: {}", rc.1);

    log!("Give Bob 2 seconds to import Alice order");
    thread::sleep(Duration::from_secs(2));

    // Buy QICK and thus lock ~ 0.05 Qtum
    let rc = block_on(mm_bob.rpc(&json! ({
        "userpass": mm_alice.userpass,
        "method": "buy",
        "base": "QICK",
        "rel": "MYCOIN",
        "price": 1,
        "volume": 1,
    })))
    .unwrap();
    assert!(rc.0.is_success(), "!buy: {}", rc.1);

    log!("Give swaps some time to start");
    thread::sleep(Duration::from_secs(4));

    // QRC20 balance is sufficient, but most of the balance is locked
    let rc = block_on(mm_bob.rpc(&json! ({
        "userpass": mm_bob.userpass,
        "method": "sell",
        "base": "MYCOIN",
        "rel": "QICK",
        "price": 1,
        "volume": 1,
    })))
    .unwrap();
    assert!(!rc.0.is_success(), "!sell success but should be error: {}", rc.1);
}

/// Test the following statements:
/// * `max_taker_vol` returns an expected volume. This expected volume is calculated according to the instructions described in the comments to the [`lp_swap::taker_swap::max_taker_vol`] function;
/// * If we issue a `sell` request it never fails;
/// * Our balance is sufficient to send `TakerFee` and `TakerPayment` with the expected volume;
/// * Zero left on QTUM balance.
///
/// Please note this function should be called before the Qtum balance is filled.
fn test_get_max_taker_vol_and_trade_with_dynamic_trade_fee(coin: QtumCoin, priv_key: &[u8]) {
    let coins = json! ([
        {"coin":"MYCOIN","asset":"MYCOIN","txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"UTXO"}},
        qtum_coin_conf_item(),
    ]);
    let mut mm = MarketMakerIt::start(
        json! ({
            "gui": "nogui",
            "netid": 9000u32,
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
    let (_alice_dump_log, _alice_dump_dashboard) = mm_dump(&mm.log_path);
    block_on(mm.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();

    log!([block_on(enable_native(&mm, "MYCOIN", &[]))]);
    log!([block_on(enable_native(&mm, "QTUM", &[]))]);

    let qtum_balance = coin.my_spendable_balance().wait().expect("!my_balance");
    let qtum_dex_fee_threshold = MmNumber::from("0.000728");

    // - `max_possible = balance - locked_amount`, where `locked_amount = 0`
    // - `max_trade_fee = trade_fee(balance)`
    // Please note if we pass the exact value, the `get_sender_trade_fee` will fail with 'Not sufficient balance: Couldn't collect enough value from utxos'.
    // So we should deduct trade fee from the output.
    let max_trade_fee = block_on(coin.get_sender_trade_fee(
        TradePreimageValue::UpperBound(qtum_balance.clone()),
        FeeApproxStage::TradePreimage,
    ))
    .expect("!get_sender_trade_fee");
    let max_trade_fee = max_trade_fee.amount.to_decimal();
    debug!("max_trade_fee: {}", max_trade_fee);

    // - `max_possible_2 = balance - locked_amount - max_trade_fee`, where `locked_amount = 0`
    let max_possible_2 = &qtum_balance - &max_trade_fee;
    // - `max_dex_fee = dex_fee(max_possible_2)`
    let net_cfg = net_config_or_panic(8762);
    let max_dex_fee = dex_fee_amount(
        net_cfg,
        "QTUM",
        "MYCOIN",
        &MmNumber::from(max_possible_2),
        &qtum_dex_fee_threshold,
    );
    debug!("max_dex_fee: {:?}", max_dex_fee.to_fraction());

    // - `max_fee_to_send_taker_fee = fee_to_send_taker_fee(max_dex_fee)`
    // `taker_fee` is sent using general withdraw, and the fee get be obtained from withdraw result
    let max_fee_to_send_taker_fee =
        block_on(coin.get_fee_to_send_taker_fee(max_dex_fee.to_decimal(), FeeApproxStage::TradePreimage))
            .expect("!get_fee_to_send_taker_fee");
    let max_fee_to_send_taker_fee = max_fee_to_send_taker_fee.amount.to_decimal();
    debug!("max_fee_to_send_taker_fee: {}", max_fee_to_send_taker_fee);

    // and then calculate `min_max_val = balance - locked_amount - max_trade_fee - max_fee_to_send_taker_fee - dex_fee(max_val)` using `max_taker_vol_from_available()`
    // where `available = balance - locked_amount - max_trade_fee - max_fee_to_send_taker_fee`
    let available = &qtum_balance - &max_trade_fee - &max_fee_to_send_taker_fee;
    debug!("total_available: {}", available);
    let min_tx_amount = qtum_dex_fee_threshold.clone();
    let expected_max_taker_vol =
        max_taker_vol_from_available(net_cfg, MmNumber::from(available), "QTUM", "MYCOIN", &min_tx_amount)
            .expect("max_taker_vol_from_available");
    let real_dex_fee = dex_fee_amount(
        net_cfg,
        "QTUM",
        "MYCOIN",
        &expected_max_taker_vol,
        &qtum_dex_fee_threshold,
    );
    debug!("real_max_dex_fee: {:?}", real_dex_fee.to_fraction());

    // check if the actual max_taker_vol equals to the expected
    let rc = block_on(mm.rpc(&json! ({
        "userpass": mm.userpass,
        "method": "max_taker_vol",
        "coin": "QTUM",
    })))
    .unwrap();
    assert!(rc.0.is_success(), "!max_taker_vol: {}", rc.1);
    let json: Json = json::from_str(&rc.1).unwrap();
    assert_eq!(
        json["result"],
        json::to_value(expected_max_taker_vol.to_fraction()).unwrap()
    );

    let rc = block_on(mm.rpc(&json! ({
        "userpass": mm.userpass,
        "method": "sell",
        "base": "QTUM",
        "rel": "MYCOIN",
        "price": 1u64,
        "volume": expected_max_taker_vol.to_fraction(),
    })))
    .unwrap();
    assert!(rc.0.is_success(), "!sell: {}", rc.1);

    block_on(mm.stop()).unwrap();

    let timelock = (now_ms() / 1000) as u32 - 200;
    let secret_hash = &[0; 20];

    let dex_fee_amount = dex_fee_amount(
        net_cfg,
        "QTUM",
        "MYCOIN",
        &expected_max_taker_vol,
        &qtum_dex_fee_threshold,
    );
    let dex_fee = DexFee::Standard(dex_fee_amount);
    let _taker_fee_tx = coin
        .send_taker_fee(&dex_fee, net_cfg.dex_fee_addr_raw_pubkey(), &[])
        .wait()
        .expect("!send_taker_fee");

    let _taker_payment_tx = coin
        .send_taker_payment(
            timelock,
            coin.my_public_key().unwrap().as_ref(),
            net_cfg.dex_fee_addr_raw_pubkey(),
            secret_hash,
            expected_max_taker_vol.to_decimal(),
            &None,
        )
        .wait()
        .expect("!send_taker_payment");

    let my_balance = coin.my_spendable_balance().wait().expect("!my_balance");
    assert_eq!(
        my_balance,
        BigDecimal::from(0u32),
        "NOT AN ERROR, but it would be better if the balance remained zero"
    );
}

/// Generate the Qtum coin with a random balance and start the `test_get_max_taker_vol_and_trade_with_dynamic_trade_fee` test.
#[test]
fn test_max_taker_vol_dynamic_trade_fee() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    // generate QTUM coin with the dynamic fee and fill the wallet by 2 Qtums
    let (_ctx, coin, priv_key) = generate_qtum_coin_with_random_privkey("QTUM", 2.into(), Some(0));
    let my_address = coin.my_address().expect("!my_address");
    let mut rng = rand::thread_rng();
    let mut qtum_balance = BigDecimal::from(2);
    let mut qtum_balance_steps = "2".to_owned();
    for _ in 0..4 {
        let amount = rng.gen_range(100000..10000000);
        let amount = big_decimal_from_sat(amount, 8);
        qtum_balance_steps = format!("{} + {}", qtum_balance_steps, amount);
        qtum_balance = &qtum_balance + &amount;
        fill_address(&coin, &my_address, amount, 30);
    }
    log!("QTUM balance "(qtum_balance)" = "(qtum_balance_steps));

    test_get_max_taker_vol_and_trade_with_dynamic_trade_fee(coin, &priv_key);
}

/// This is a special of a set of Qtum inputs where the `max_taker_payment` returns a volume such that
/// if the volume is passed into the `sell` request, the request will fail with `Not sufficient balance`.
/// This may be due to the `get_sender_trade_fee(balance)` called from `max_taker_payment` doesn't include the change output,
/// but the `get_sender_trade_fee(max_volume)` called from `sell` includes the change output.
/// To sum up, `get_sender_trade_fee(balance) < get_sender_trade_fee(max_volume)`, where `balance > max_volume`.
/// This test checks if the fee returned from `get_sender_trade_fee` should include the change output anyway.
#[test]
fn test_trade_preimage_fee_includes_change_output_anyway() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    // generate QTUM coin with the dynamic fee and fill the wallet by 2 Qtums
    let (_ctx, coin, priv_key) = generate_qtum_coin_with_random_privkey("QTUM", 2.into(), Some(0));
    let my_address = coin.my_address().expect("!my_address");
    let mut qtum_balance = BigDecimal::from_str("2.2839365").expect("!BigDecimal::from_str");
    let amounts = vec!["0.09968324", "0.06979112", "0.09229586", "0.02216628"];
    for amount in amounts {
        let amount = BigDecimal::from_str(amount).expect("!BigDecimal::from_str");
        qtum_balance = &qtum_balance + &amount;
        fill_address(&coin, &my_address, amount, 30);
    }

    test_get_max_taker_vol_and_trade_with_dynamic_trade_fee(coin, &priv_key);
}

#[test]
fn test_trade_preimage_dynamic_fee_not_sufficient_balance() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    // generate QTUM coin with the dynamic fee and fill the wallet by 0.5 Qtums
    let qtum_balance = MmNumber::from("0.5").to_decimal();
    let (_ctx, _coin, priv_key) = generate_qtum_coin_with_random_privkey("QTUM", qtum_balance.clone(), Some(0));

    let coins = json! ([
        {"coin":"MYCOIN","asset":"MYCOIN","txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"UTXO"}},
        qtum_coin_conf_item(),
    ]);
    let mut mm = MarketMakerIt::start(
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
    let (_alice_dump_log, _alice_dump_dashboard) = mm_dump(&mm.log_path);
    block_on(mm.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();

    log!([block_on(enable_native(&mm, "MYCOIN", &[]))]);
    log!([block_on(enable_native(&mm, "QTUM", &[]))]);

    // txfee > 0, amount = 0.5 => required = txfee + amount > 0.5,
    // but balance = 0.5
    // This RPC call should fail because [`QtumCoin::get_sender_trade_fee`] will try to generate a dummy transaction due to the dynamic tx fee,
    // and this operation must fail with the [`TradePreimageError::NotSufficientBalance`].
    let rc = block_on(mm.rpc(&json!({
        "userpass": mm.userpass,
        "mmrpc": "2.0",
        "method": "trade_preimage",
        "params": {
            "base": "QTUM",
            "rel": "MYCOIN",
            "swap_method": "setprice",
            "price": 1,
            "volume": qtum_balance,
        },
    })))
    .unwrap();
    assert!(!rc.0.is_success(), "trade_preimage success, but should fail: {}", rc.1);
    let actual: RpcErrorResponse<trade_preimage_error::NotSufficientBalance> = json::from_str(&rc.1).unwrap();
    assert_eq!(actual.error_type, "NotSufficientBalance");
    let data = actual.error_data.expect("Expected 'error_data'");
    assert_eq!(data.coin, "QTUM");
    assert_eq!(data.available, qtum_balance);
    assert!(data.required > qtum_balance);
}

/// If we try to deduct a transaction fee from `output = 0.00073`, the remaining value less than `dust = 0.000728`,
/// so we have to receive the `NotSufficientBalance` error.
#[test]
fn test_trade_preimage_deduct_fee_from_output_failed() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    // generate QTUM coin with the dynamic fee and fill the wallet by 0.00073 Qtums (that is little greater than dust 0.000728)
    let qtum_balance = MmNumber::from("0.00073").to_decimal();
    let (_ctx, _coin, priv_key) = generate_qtum_coin_with_random_privkey("QTUM", qtum_balance.clone(), Some(0));

    let coins = json! ([
        {"coin":"MYCOIN","asset":"MYCOIN","txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"UTXO"}},
        qtum_coin_conf_item(),
    ]);
    let mut mm = MarketMakerIt::start(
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
    let (_alice_dump_log, _alice_dump_dashboard) = mm_dump(&mm.log_path);
    block_on(mm.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();

    log!([block_on(enable_native(&mm, "MYCOIN", &[]))]);
    log!([block_on(enable_native(&mm, "QTUM", &[]))]);

    let rc = block_on(mm.rpc(&json!({
        "userpass": mm.userpass,
        "mmrpc": "2.0",
        "method": "trade_preimage",
        "params": {
            "base": "QTUM",
            "rel": "MYCOIN",
            "swap_method": "setprice",
            "price": 1,
            "max": true,
        },
    })))
    .unwrap();
    assert!(!rc.0.is_success(), "trade_preimage success, but should fail: {}", rc.1);
    let actual: RpcErrorResponse<trade_preimage_error::NotSufficientBalance> = json::from_str(&rc.1).unwrap();
    assert_eq!(actual.error_type, "NotSufficientBalance");
    let trade_preimage_error::NotSufficientBalance {
        coin: actual_coin,
        available: actual_available,
        required: actual_required,
        ..
    } = actual.error_data.expect("Expected NotSufficientBalance error data");
    assert_eq!(actual_coin, "QTUM");
    assert_eq!(actual_available, qtum_balance);
    assert!(actual_required > qtum_balance);
}

#[test]
fn test_segwit_native_balance() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    // generate QTUM coin with the dynamic fee and fill the wallet by 0.5 Qtums
    let (_ctx, _coin, priv_key) =
        generate_segwit_qtum_coin_with_random_privkey("QTUM", BigDecimal::try_from(0.5).unwrap(), Some(0));

    let coins = json!([segwit_qtum_coin_conf_item()]);
    let mut mm = MarketMakerIt::start(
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
    let (_alice_dump_log, _alice_dump_dashboard) = mm_dump(&mm.log_path);
    block_on(mm.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();

    let enable_res = block_on(enable_native(&mm, "QTUM", &[]));
    let balance = enable_res["balance"].as_str().unwrap();
    assert_eq!(balance, "0.5");

    let my_balance = block_on(mm.rpc(&json!({
        "userpass": mm.userpass,
        "method": "my_balance",
        "coin": "QTUM",
    })))
    .unwrap();
    let json: Json = json::from_str(&my_balance.1).unwrap();
    let my_balance = json["balance"].as_str().unwrap();
    assert_eq!(my_balance, "0.5");
    let my_unspendable_balance = json["unspendable_balance"].as_str().unwrap();
    assert_eq!(my_unspendable_balance, "0");
}

#[test]
fn test_withdraw_and_send_from_segwit() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    // generate QTUM coin with the dynamic fee and fill the wallet by 0.7 Qtums
    let (_ctx, _coin, priv_key) =
        generate_segwit_qtum_coin_with_random_privkey("QTUM", BigDecimal::try_from(0.7).unwrap(), Some(0));

    let coins = json!([segwit_qtum_coin_conf_item()]);
    let mut mm = MarketMakerIt::start(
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
    let (_alice_dump_log, _alice_dump_dashboard) = mm_dump(&mm.log_path);
    block_on(mm.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();

    log!([block_on(enable_native(&mm, "QTUM", &[]))]);

    // Send from Segwit Address to Segwit Address
    withdraw_and_send(&mm, "QTUM", "qcrt1q6pwxl4na4a363mgmrw8tjyppdcwuyfmat836dd", 0.2);

    // Send from Segwit Address to Legacy Address
    withdraw_and_send(&mm, "QTUM", "qVgbLqYPvKN5zH2eEJ6Jh8cjbUVx851yxV", 0.2);

    // Send from Segwit Address to P2WSH Address
    withdraw_and_send(
        &mm,
        "QTUM",
        "qcrt1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3q2uwvdw",
        0.2,
    );

    block_on(mm.stop()).unwrap();
}

#[test]
fn test_withdraw_and_send_legacy_to_segwit() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    // generate QTUM coin with the dynamic fee and fill the wallet by 0.7 Qtums
    let (_ctx, _coin, priv_key) =
        generate_qtum_coin_with_random_privkey("QTUM", BigDecimal::try_from(0.7).unwrap(), Some(0));

    let coins = json!([qtum_coin_conf_item()]);
    let mut mm = MarketMakerIt::start(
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
    let (_alice_dump_log, _alice_dump_dashboard) = mm_dump(&mm.log_path);
    block_on(mm.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();

    log!([block_on(enable_native(&mm, "QTUM", &[]))]);

    // Send from Legacy Address to Segwit Address
    withdraw_and_send(&mm, "QTUM", "qcrt1q6pwxl4na4a363mgmrw8tjyppdcwuyfmat836dd", 0.2);

    // Send from Legacy Address to P2WSH Address
    withdraw_and_send(
        &mm,
        "QTUM",
        "qcrt1qrp33g0q5c5txsp9arysrx4k6zdkfs4nce4xj0gdcccefvpysxf3q2uwvdw",
        0.2,
    );

    block_on(mm.stop()).unwrap();
}

#[test]
fn test_search_for_segwit_swap_tx_spend_native_was_refunded_maker() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    let timeout = (now_ms() / 1000) + 120; // timeout if test takes more than 120 seconds to run
    let (_ctx, coin, priv_key) = generate_segwit_qtum_coin_with_random_privkey("QTUM", 1000u64.into(), Some(0));
    let my_public_key = coin.my_public_key().unwrap();

    let time_lock = (now_ms() / 1000) as u32 - 3600;
    let tx = coin
        .send_maker_payment(time_lock, my_public_key, my_public_key, &[0; 20], 1u64.into(), &None)
        .wait()
        .unwrap();

    mine_qtum_block_for(&coin);
    coin.wait_for_confirmations(&tx.tx_hex(), 1, false, timeout, 1)
        .wait()
        .unwrap();

    let refund_tx = coin
        .send_maker_refunds_payment(&tx.tx_hex(), time_lock, my_public_key, &[0; 20], &priv_key, &None)
        .wait()
        .unwrap();

    mine_qtum_block_for(&coin);
    coin.wait_for_confirmations(&refund_tx.tx_hex(), 1, false, timeout, 1)
        .wait()
        .unwrap();

    let found = block_on(coin.search_for_swap_tx_spend_my(
        time_lock,
        coin.my_public_key().unwrap(),
        coin.my_public_key().unwrap(),
        &[0; 20],
        &tx.tx_hex(),
        0,
        &None,
    ))
    .unwrap()
    .unwrap();
    assert_eq!(FoundSwapTxSpend::Refunded(refund_tx), found);
}

#[test]
fn test_search_for_segwit_swap_tx_spend_native_was_refunded_taker() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    let timeout = (now_ms() / 1000) + 120; // timeout if test takes more than 120 seconds to run
    let (_ctx, coin, priv_key) = generate_segwit_qtum_coin_with_random_privkey("QTUM", 1000u64.into(), Some(0));
    let my_public_key = coin.my_public_key().unwrap();

    let time_lock = (now_ms() / 1000) as u32 - 3600;
    let tx = coin
        .send_taker_payment(time_lock, my_public_key, my_public_key, &[0; 20], 1u64.into(), &None)
        .wait()
        .unwrap();

    mine_qtum_block_for(&coin);
    coin.wait_for_confirmations(&tx.tx_hex(), 1, false, timeout, 1)
        .wait()
        .unwrap();

    let refund_tx = coin
        .send_taker_refunds_payment(&tx.tx_hex(), time_lock, my_public_key, &[0; 20], &priv_key, &None)
        .wait()
        .unwrap();

    mine_qtum_block_for(&coin);
    coin.wait_for_confirmations(&refund_tx.tx_hex(), 1, false, timeout, 1)
        .wait()
        .unwrap();

    let found = block_on(coin.search_for_swap_tx_spend_my(
        time_lock,
        coin.my_public_key().unwrap(),
        coin.my_public_key().unwrap(),
        &[0; 20],
        &tx.tx_hex(),
        0,
        &None,
    ))
    .unwrap()
    .unwrap();
    assert_eq!(FoundSwapTxSpend::Refunded(refund_tx), found);
}

pub async fn enable_native_segwit(mm: &MarketMakerIt, coin: &str) -> Json {
    let native = mm
        .rpc(&json! ({
            "userpass": mm.userpass,
            "method": "enable",
            "coin": coin,
            "address_format": {
                "format": "segwit",
            },
            "mm2": 1,
        }))
        .await
        .unwrap();
    assert_eq!(native.0, StatusCode::OK, "'enable' failed: {}", native.1);
    json::from_str(&native.1).unwrap()
}

#[test]
#[ignore]
fn segwit_address_in_the_orderbook() {
    wait_for_estimate_smart_fee(30).expect("!wait_for_estimate_smart_fee");
    // generate QTUM coin with the dynamic fee and fill the wallet by 0.5 Qtums
    let (_ctx, coin, priv_key) =
        generate_qtum_coin_with_random_privkey("QTUM", BigDecimal::try_from(0.5).unwrap(), Some(0));

    let coins = json! ([
        qtum_coin_conf_item(),
        {"coin":"MYCOIN","asset":"MYCOIN","txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"UTXO"}},
    ]);
    let mut mm = MarketMakerIt::start(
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
    let (_alice_dump_log, _alice_dump_dashboard) = mm_dump(&mm.log_path);
    block_on(mm.wait_for_log(22., |log| log.contains(">>>>>>>>> DEX stats "))).unwrap();

    let enable_qtum_res = block_on(enable_native_segwit(&mm, "QTUM"));
    let enable_qtum_res: EnableElectrumResponse = json::from_value(enable_qtum_res).unwrap();
    let segwit_addr = enable_qtum_res.address;

    fill_address(&coin, &segwit_addr, 1000.into(), 30);

    log!([block_on(enable_native(&mm, "MYCOIN", &[]))]);

    let rc = block_on(mm.rpc(&json! ({
        "userpass": mm.userpass,
        "method": "setprice",
        "base": "QTUM",
        "rel": "MYCOIN",
        "price": 1,
        "volume": "1",
    })))
    .unwrap();
    assert!(rc.0.is_success(), "!setprice: {}", rc.1);

    let orderbook = block_on(mm.rpc(&json! ({
        "userpass": mm.userpass,
        "method": "orderbook",
        "base": "QTUM",
        "rel": "MYCOIN",
    })))
    .unwrap();
    assert!(orderbook.0.is_success(), "!orderbook: {}", rc.1);

    let orderbook: OrderbookResponse = json::from_str(&orderbook.1).unwrap();
    assert_eq!(orderbook.asks[0].coin, "QTUM");
    assert_eq!(orderbook.asks[0].address, segwit_addr);
    block_on(mm.stop()).unwrap();
}

#[test]
fn test_trade_qrc20() { trade_base_rel(("QICK", "QORTY")); }

#[test]
fn trade_test_with_maker_segwit() { trade_base_rel(("QTUM", "MYCOIN")); }

#[test]
fn trade_test_with_taker_segwit() { trade_base_rel(("MYCOIN", "QTUM")); }

#[test]
#[ignore]
fn test_trade_qrc20_utxo() { trade_base_rel(("QICK", "MYCOIN")); }

#[test]
#[ignore]
fn test_trade_utxo_qrc20() { trade_base_rel(("MYCOIN", "QICK")); }

/// The payment of a swap that the QTUM node refuses because it would be the 26th transaction of one unconfirmed chain
/// is saved, waits, and is accepted as the same transaction after the next block; the swap goes through. `base` and
/// `rel` are QTUM and MYCOIN in either order: with QTUM as `base` the maker's payment is the refused one, with QTUM as
/// `rel` the taker's.
///
/// The test decides when a block comes, so it has a QTUM node of its own on `port`, cut off from the node that mines
/// every 2 s. The coin entry switches off the node's own look at the chain (`unconfirmed_chain_limit` 0), so the swap
/// starts and the refusal comes from the QTUM node.
fn refused_payment_is_sent_again_after_a_block((base, rel): (&str, &str), port: u16) {
    /// The transactions a QTUM node allows in one unconfirmed chain.
    const CHAIN_LIMIT: usize = 25;

    let maker_pays_qtum = base == "QTUM";
    // The taker's fee is sent before the taker's payment and takes the last place of the chain.
    let (role, unconfirmed) = if maker_pays_qtum {
        ("maker", CHAIN_LIMIT)
    } else {
        ("taker", CHAIN_LIMIT - 1)
    };

    // A container whose port is taken does not start, and the wait for its log line would not say why.
    if let Err(e) = TcpListener::bind(("127.0.0.1", port)) {
        panic!("the port {} for the QTUM node of this test cannot be used: {}", port, e);
    }
    let docker = Cli::default();
    let (_node, conf_path) = start_qtum_docker_node(&docker, port, &format!("qtum-regtest-{}", port));
    let mut qtum_conf = segwit_qtum_coin_conf_item();
    qtum_conf["confpath"] = json!(conf_path);
    qtum_conf["required_confirmations"] = 0.into();
    qtum_conf["unconfirmed_chain_limit"] = 0.into();
    // A fixed rate above the least one of the node: no block comes that the fee estimator could learn from.
    qtum_conf["txfee"] = 1_000_000.into();

    let qtum_key = *SecretKey::new(&mut rand::thread_rng()).as_ref();
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let params = UtxoActivationParams::from_legacy_req(&json!({"method": "enable"})).unwrap();
    let coin = build_with_own_address_imported(&ctx, "QTUM", &conf_path, || {
        block_on(qtum_coin_with_priv_key(&ctx, "QTUM", &qtum_conf, &params, &qtum_key))
    });
    let qtum = QtumDockerOps { ctx, coin };
    qtum.wait_ready(2);
    let coin = &qtum.coin;
    // One output, so that every later transaction of the wallet spends the change of the one before it.
    fill_address(coin, &coin.my_address().unwrap(), 10.into(), 30);

    let mycoin_key = *SecretKey::new(&mut rand::thread_rng()).as_ref();
    let (_mycoin_ctx, mycoin) = utxo_coin_from_privkey("MYCOIN", &mycoin_key);
    fill_address(&mycoin, &mycoin.my_address().unwrap(), 10.into(), 30);

    let coins = json!([
        {"coin":"MYCOIN","asset":"MYCOIN","required_confirmations":0,"txversion":4,"overwintered":1,"txfee":1000,"protocol":{"type":"UTXO"}},
        qtum_conf,
    ]);
    let (bob_key, alice_key) = if maker_pays_qtum {
        (qtum_key, mycoin_key)
    } else {
        (mycoin_key, qtum_key)
    };
    let mut mm_bob = MarketMakerIt::start(
        json!({
            "gui": "nogui",
            "netid": 9000,
            "dht": "on",  // Enable DHT without delay.
            "passphrase": format!("0x{}", hex::encode(bob_key)),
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
        json!({
            "gui": "nogui",
            "netid": 9000,
            "dht": "on",  // Enable DHT without delay.
            "passphrase": format!("0x{}", hex::encode(alice_key)),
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
    for mm in [&mm_bob, &mm_alice] {
        log!([block_on(enable_native(mm, "MYCOIN", &[]))]);
        log!([block_on(enable_native(mm, "QTUM", &[]))]);
    }

    let height = stop_blocks_of_qtum_peer(qtum.native_client());
    // The payee is no address of the node's wallet, so nothing but the swap adds to the chain.
    let payee = PublicKey::from_secret_key(&Secp256k1::new(), &SecretKey::new(&mut rand::thread_rng()));
    let payee_script = Builder::build_p2pkh(&dhash160(&payee.serialize()).into()).to_bytes();
    for _ in 0..unconfirmed {
        let output = TransactionOutput {
            value: 1_000_000,
            script_pubkey: payee_script.clone(),
        };
        send_outputs_from_my_address(coin.clone(), vec![output]).wait().unwrap();
    }

    let rc = block_on(mm_bob.rpc(&json!({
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
    let rc = block_on(mm_alice.rpc(&json!({
        "userpass": mm_alice.userpass,
        "method": "buy",
        "base": base,
        "rel": rel,
        "price": 1,
        "volume": "2",
    })))
    .unwrap();
    assert!(rc.0.is_success(), "!buy: {}", rc.1);
    let buy_json: Json = json::from_str(&rc.1).unwrap();
    let uuid = buy_json["result"]["uuid"].as_str().unwrap().to_owned();

    let payer = if maker_pays_qtum { &mut mm_bob } else { &mut mm_alice };
    let refused = format!("QTUM: the {} payment of swap", role);
    let refused_why = "was refused because too many of this wallet's transactions are waiting for a block";
    let accepted = "was sent again and accepted";
    block_on(payer.wait_for_log(180., |log| {
        log.lines()
            .any(|line| line.contains(&refused) && line.contains(refused_why))
    }))
    .unwrap();
    assert!(
        !payer.log_as_utf8().unwrap().contains(accepted),
        "sent again before a block"
    );
    let record = payer
        .folder
        .join("DB")
        .join(hex::encode(rmd160_from_priv(qtum_key).as_slice()))
        .join("SWAPS")
        .join("MY")
        .join(format!("{}.json", uuid));
    let record: Json = json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    let signed_payment = record["signed_payment"]
        .as_str()
        .expect("the refused payment is saved")
        .to_owned();
    assert_eq!(
        qtum.native_client().get_block_count().wait().unwrap(),
        height,
        "a block came that the test did not ask for"
    );

    mine_qtum_block_for(coin);
    assert_eq!(qtum.native_client().get_block_count().wait().unwrap(), height + 1);
    block_on(payer.wait_for_log(60., |log| {
        log.lines()
            .any(|line| line.contains(&refused) && line.contains(accepted))
    }))
    .unwrap();

    let finished = format!("[swap uuid={}] Finished", uuid);
    let deadline = now_ms() / 1000 + 600;
    while ![&mm_bob, &mm_alice]
        .iter()
        .all(|mm| mm.log_as_utf8().unwrap().contains(&finished))
    {
        assert!(now_ms() / 1000 < deadline, "the swap did not finish");
        // The rest of the swap can need confirmations, and this node has blocks only from here.
        mine_qtum_block_for(coin);
        thread::sleep(Duration::from_secs(2));
    }
    // Both coins opt in to watchers, so the taker records `WatcherMessageSent` after its payment.
    block_on(check_my_swap_status(
        &mm_alice,
        &uuid,
        &TAKER_SUCCESS_EVENTS,
        &TAKER_ERROR_EVENTS,
        &TAKER_COMPLETED_SWAP_EVENTS_WITH_WATCHERS,
        2.into(),
        2.into(),
    ));
    block_on(check_my_swap_status(
        &mm_bob,
        &uuid,
        &MAKER_SUCCESS_EVENTS,
        &MAKER_ERROR_EVENTS,
        &MAKER_COMPLETED_SWAP_EVENTS,
        2.into(),
        2.into(),
    ));

    // The accepted payment is the refused one, byte for byte.
    let (payer, sent_event) = if maker_pays_qtum {
        (&mm_bob, "MakerPaymentSent")
    } else {
        (&mm_alice, "TakerPaymentSent")
    };
    let status = block_on(payer.rpc(&json!({
        "userpass": payer.userpass,
        "method": "my_swap_status",
        "params": {"uuid": uuid},
    })))
    .unwrap();
    assert!(status.0.is_success(), "!my_swap_status: {}", status.1);
    let status: Json = json::from_str(&status.1).unwrap();
    let sent = status["result"]["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["event"]["type"] == sent_event)
        .expect("the payment is sent");
    assert_eq!(sent["event"]["data"]["tx_hex"], signed_payment.as_str());

    block_on(mm_bob.stop()).unwrap();
    block_on(mm_alice.stop()).unwrap();
}

#[test]
fn refused_maker_payment_is_sent_again_after_a_block() {
    refused_payment_is_sent_again_after_a_block(("QTUM", "MYCOIN"), 9310);
}

#[test]
fn refused_taker_payment_is_sent_again_after_a_block() {
    refused_payment_is_sent_again_after_a_block(("MYCOIN", "QTUM"), 9320);
}
