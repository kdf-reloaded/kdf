//! TRON blockchain support for KDF-RELOADED.
//!
//! TRON is an EVM-compatible blockchain with its own address format (Base58Check
//! with 0x41 prefix), protobuf-based transaction serialization, and a dual
//! bandwidth+energy fee model. TRC20 tokens reuse ERC20 ABI encoding.

pub mod activation;
pub mod address;
pub mod api;
pub(crate) mod balance;
pub(crate) mod broadcast;
pub(crate) mod contract_check;
pub mod fee;
pub(crate) mod gasfree;
pub(crate) mod hd;
pub mod history;
pub mod nodes;
pub mod proto;
pub mod sign;
pub mod swap;
pub mod tx_builder;
pub mod withdraw;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod contract_check_tests;
#[cfg(all(test, not(target_arch = "wasm32")))] mod hd_tests;
#[cfg(all(test, not(target_arch = "wasm32")))] mod history_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod node_client_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod rpc_refusal_tests;
#[cfg(all(test, not(target_arch = "wasm32")))] mod test_node;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod wallet_path_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod withdraw_fee_tests;

pub use activation::{parse_trc20_contract, tron_coin_from_conf_and_request, tron_coin_from_params,
                     tron_coin_from_params_with_global_hd, tron_required_confirmations, tron_swap_contracts,
                     TronCoinParams, TronSwapContracts};
pub use address::{TronAddress, TronAddressFormat};
pub use gasfree::binding::{gasfree_custody_address, GasFreeBinding, GaslessConfigError, TronGaslessProviderRequest,
                           TronTokenGaslessRequest};
pub use history::spawn_platform_history;

use serde::{Deserialize, Serialize};

/// Derive a Base58Check-encoded TRON address string from a hex-encoded
/// secp256k1 public key. Mirrors `eth::addr_from_pubkey_str` so callers
/// that only know the protocol family can produce a display-ready address.
pub fn addr_from_pubkey_str(pubkey: &str) -> Result<String, String> {
    let evm = crate::eth::addr_from_pubkey_str(pubkey)?;
    let evm = evm.strip_prefix("0x").unwrap_or(&evm);
    let bytes = hex::decode(evm).map_err(|e| e.to_string())?;
    if bytes.len() != 20 {
        return Err(format!("expected 20-byte EVM address, got {}", bytes.len()));
    }
    let mut arr = [0u8; 20];
    arr.copy_from_slice(&bytes);
    Ok(TronAddress::from_evm_address(arr.into()).to_base58())
}

/// TRX uses 6 decimal places (1 TRX = 1,000,000 SUN).
pub const TRX_DECIMALS: u8 = 6;

/// The cutoff of one node attempt of the TRON API client (CRD ch.21 R-N3), in seconds.
pub const TRON_API_TIMEOUT_SEC: u64 = 10;

/// TRON network variants.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub enum Network {
    /// TRON Mainnet
    Mainnet,
    /// TRON Shasta testnet
    Shasta,
    /// TRON Nile testnet
    Nile,
}

impl Default for Network {
    fn default() -> Self { Network::Mainnet }
}
