#![allow(clippy::result_large_err)]

#[cfg(all(test, not(target_arch = "wasm32")))]
mod bch_deferred_daemon_read_tests;
mod bch_with_tokens_activation;
mod context;
mod erc20_token_activation;
mod eth_with_tokens_activation;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod evm_hd_p1_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod evm_hd_p2_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod evm_hd_p3_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod evm_hd_p4_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod evm_test_support;
mod init_platform_coin_with_tokens;
mod init_token;
mod l2;
#[cfg(not(target_arch = "wasm32"))] mod lightning_activation;
mod platform_coin_with_tokens;
mod prelude;
mod sia_activation;
mod slp_token_activation;
mod solana_compat_activation;
mod solana_with_tokens_activation;
mod spl_token_activation;
mod standalone_coin;
mod tendermint_token_activation;
mod tendermint_with_tokens_activation;
mod token;
mod utxo_activation;
mod z_coin_activation;

pub use erc20_token_activation::enable_evm_token;
pub use eth_with_tokens_activation::evm_swap_contract_members_strict;
pub use init_platform_coin_with_tokens::{cancel_init_platform_coin_with_tokens, init_platform_coin_with_tokens,
                                         init_platform_coin_with_tokens_status,
                                         init_platform_coin_with_tokens_user_action};
pub use init_token::{cancel_init_token, init_token, init_token_status, init_token_user_action};
pub use l2::enable_l2;
pub use l2::{cancel_l2_activation, init_l2, init_l2_status, init_l2_user_action};
pub use platform_coin_with_tokens::enable_platform_coin_with_tokens;
pub use solana_compat_activation::{activate_solana_token, activate_solana_with_assets, enable_solana_token,
                                   enable_solana_with_assets, SolanaCompatPlatformRequest, SolanaCompatTokenRequest};
pub use solana_with_tokens_activation::enable_solana_with_tokens;
pub use spl_token_activation::enable_spl;
pub use standalone_coin::{cancel_init_standalone_coin, init_standalone_coin, init_standalone_coin_status,
                          init_standalone_coin_user_action};
pub use tendermint_token_activation::enable_tendermint_token;
pub use token::enable_token;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod activation_serialization_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod solana_compat_activation_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod solana_config_forms_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod solana_mint_check_tests;
#[cfg(test)] mod tests;
