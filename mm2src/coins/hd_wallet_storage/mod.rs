use crate::hd_wallet::HDWalletCoinOps;
use async_trait::async_trait;
use common::log::{info, warn};
use crypto::{ChildNumber, CryptoCtx, CryptoCtxError, CryptoInitError, DerivationPath, Secp256k1ExtendedPublicKey, XPub};
use derive_more::Display;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
#[cfg(test)] use mocktopus::macros::*;
use primitives::hash::H160;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::fmt::Formatter;
use std::ops::Deref;
use std::str::FromStr;

#[cfg(not(target_arch = "wasm32"))] mod sqlite_storage;
#[cfg(target_arch = "wasm32")] mod wasm_storage;

#[cfg(test)] mod mock_storage;
#[cfg(test)] pub use mock_storage::HDWalletMockStorage;

cfg_wasm32! {
    use wasm_storage::HDWalletIndexedDbStorage as HDWalletStorageInstance;

    pub use wasm_storage::{HDWalletDb, HDWalletDbLocked, HDWalletSetAsideDb, HDWalletSetAsideDbLocked};
}

cfg_native! {
    use sqlite_storage::HDWalletSqliteStorage as HDWalletStorageInstance;
}

pub type HDWalletStorageResult<T> = MmResult<T, HDWalletStorageError>;
type HDWalletStorageBoxed = Box<dyn HDWalletStorageInternalOps + Send + Sync>;

#[derive(Debug, Display)]
pub enum HDWalletStorageError {
    #[display(fmt = "HD wallet not allowed")]
    HDWalletUnavailable,
    #[display(fmt = "HD account '{:?}':{} not found", wallet_id, account_id)]
    HDAccountNotFound { wallet_id: HDWalletId, account_id: u32 },
    #[display(fmt = "Error saving changes in HD wallet storage: {}", _0)]
    ErrorSaving(String),
    #[display(fmt = "Error loading from HD wallet storage: {}", _0)]
    ErrorLoading(String),
    #[display(fmt = "Error deserializing a swap: {}", _0)]
    ErrorDeserializing(String),
    #[display(fmt = "Error serializing a swap: {}", _0)]
    ErrorSerializing(String),
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
}

impl From<CryptoInitError> for HDWalletStorageError {
    fn from(e: CryptoInitError) -> Self { HDWalletStorageError::Internal(e.to_string()) }
}

impl From<CryptoCtxError> for HDWalletStorageError {
    fn from(e: CryptoCtxError) -> Self { HDWalletStorageError::Internal(e.to_string()) }
}

impl HDWalletStorageError {
    pub fn is_deserializing_err(&self) -> bool { matches!(self, HDWalletStorageError::ErrorDeserializing(_)) }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HDWalletId {
    coin: String,
    /// RIPEMD160(SHA256(x)) where x is a pubkey with which mm2 is launched.
    /// It's expected to be equal to [`MmCtx::rmd160`].
    /// This property allows us to store DB items that are unique to each user (passphrase).
    mm2_rmd160: String,
    /// RIPEMD160(SHA256(x)) where x is a pubkey extracted from a Hardware Wallet device or passphrase.
    /// This property allows us to store DB items that are unique to each Hardware Wallet device.
    /// Please note it can be equal to [`HDWalletId::mm2_rmd160`] if mm2 is launched with a HD private key derived from a passphrase.
    hd_wallet_rmd160: String,
}

impl HDWalletId {
    pub fn new(coin: String, mm2_rmd160: &H160, hd_wallet_rmd160: &H160) -> HDWalletId {
        HDWalletId {
            coin,
            mm2_rmd160: display_rmd160(mm2_rmd160),
            hd_wallet_rmd160: display_rmd160(hd_wallet_rmd160),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HDAccountStorageItem {
    pub account_id: u32,
    pub account_xpub: XPub,
    /// The number of addresses that we know have been used by the user.
    pub external_addresses_number: u32,
    pub internal_addresses_number: u32,
}

#[async_trait]
#[cfg_attr(test, mockable)]
pub trait HDWalletStorageInternalOps {
    async fn init(ctx: &MmArc) -> HDWalletStorageResult<Self>
    where
        Self: Sized;

    async fn load_accounts(&self, wallet_id: HDWalletId) -> HDWalletStorageResult<Vec<HDAccountStorageItem>>;

    async fn load_account(
        &self,
        wallet_id: HDWalletId,
        account_id: u32,
    ) -> HDWalletStorageResult<Option<HDAccountStorageItem>>;

    async fn update_external_addresses_number(
        &self,
        wallet_id: HDWalletId,
        account_id: u32,
        new_external_addresses_number: u32,
    ) -> HDWalletStorageResult<()>;

    async fn update_internal_addresses_number(
        &self,
        wallet_id: HDWalletId,
        account_id: u32,
        new_internal_addresses_number: u32,
    ) -> HDWalletStorageResult<()>;

    async fn upload_new_account(
        &self,
        wallet_id: HDWalletId,
        account: HDAccountStorageItem,
    ) -> HDWalletStorageResult<()>;

    /// Deletes the account `account_id` of the wallet. An account the storage does not hold is not an error.
    async fn remove_account(&self, wallet_id: HDWalletId, account_id: u32) -> HDWalletStorageResult<()>;

    async fn clear_accounts(&self, wallet_id: HDWalletId) -> HDWalletStorageResult<()>;

    /// The rows of the wallet in the set-aside store: stored accounts that the wallet's seed did not derive below the
    /// derivation path configured when they were set aside.
    async fn load_set_aside_accounts(&self, wallet_id: HDWalletId) -> HDWalletStorageResult<Vec<HDAccountStorageItem>>;

    /// Moves `account` from the account table to the set-aside store: writes it to the set-aside store, replacing the
    /// counters of a row with the same `account_id` and `account_xpub`, then deletes the row with that `account_id` and
    /// `account_xpub` from the account table. The write comes before the delete.
    async fn set_aside_account(
        &self,
        wallet_id: HDWalletId,
        account: HDAccountStorageItem,
    ) -> HDWalletStorageResult<()>;

    /// Moves `account` from the set-aside store back to the account table: writes it to the account table with its
    /// counters, then deletes it from the set-aside store. The write comes before the delete.
    ///
    /// Returns `false`, and leaves the set-aside row in place, when the account table already holds an account with
    /// that `account_id`.
    async fn bring_back_account(
        &self,
        wallet_id: HDWalletId,
        account: HDAccountStorageItem,
    ) -> HDWalletStorageResult<bool>;

    /// Deletes the set-aside row of the wallet with the `account_id` and the `account_xpub` of `account`. A row the
    /// store does not hold is not an error.
    async fn remove_set_aside_account(
        &self,
        wallet_id: HDWalletId,
        account: HDAccountStorageItem,
    ) -> HDWalletStorageResult<()>;
}

#[async_trait]
pub trait HDWalletCoinWithStorageOps: HDWalletCoinOps {
    fn hd_wallet_storage<'a>(&self, hd_wallet: &'a Self::HDWallet) -> &'a HDWalletCoinStorage;

    async fn load_all_accounts(&self, hd_wallet: &Self::HDWallet) -> HDWalletStorageResult<Vec<HDAccountStorageItem>> {
        let storage = self.hd_wallet_storage(hd_wallet);
        storage.load_all_accounts().await
    }

    async fn load_account(
        &self,
        hd_wallet: &Self::HDWallet,
        account_id: u32,
    ) -> HDWalletStorageResult<Option<HDAccountStorageItem>> {
        let storage = self.hd_wallet_storage(hd_wallet);
        storage.load_account(account_id).await
    }

    async fn update_external_addresses_number(
        &self,
        hd_wallet: &Self::HDWallet,
        account_id: u32,
        new_external_addresses_number: u32,
    ) -> HDWalletStorageResult<()> {
        let storage = self.hd_wallet_storage(hd_wallet);
        storage
            .update_external_addresses_number(account_id, new_external_addresses_number)
            .await
    }

    async fn update_internal_addresses_number(
        &self,
        hd_wallet: &Self::HDWallet,
        account_id: u32,
        new_internal_addresses_number: u32,
    ) -> HDWalletStorageResult<()> {
        let storage = self.hd_wallet_storage(hd_wallet);
        storage
            .update_internal_addresses_number(account_id, new_internal_addresses_number)
            .await
    }

    async fn upload_new_account(
        &self,
        hd_wallet: &Self::HDWallet,
        account_info: HDAccountStorageItem,
    ) -> HDWalletStorageResult<()> {
        let storage = self.hd_wallet_storage(hd_wallet);
        storage.upload_new_account(account_info).await
    }

    async fn remove_account(&self, hd_wallet: &Self::HDWallet, account_id: u32) -> HDWalletStorageResult<()> {
        let storage = self.hd_wallet_storage(hd_wallet);
        storage.remove_account(account_id).await
    }

    async fn clear_accounts(&self, hd_wallet: &Self::HDWallet) -> HDWalletStorageResult<()> {
        let storage = self.hd_wallet_storage(hd_wallet);
        storage.clear_accounts().await
    }
}

/// The wrapper over the [`HDWalletStorage::inner`] database implementation.
/// It's associated with a specific mm2 user, HD wallet and coin.
pub struct HDWalletCoinStorage {
    coin: String,
    /// RIPEMD160(SHA256(x)) where x is a pubkey with which mm2 is launched.
    /// It's expected to be equal to [`MmCtx::rmd160`].
    /// This property allows us to store DB items that are unique to each user (passphrase).
    mm2_rmd160: H160,
    /// RIPEMD160(SHA256(x)) where x is a pubkey extracted from a Hardware Wallet device or passphrase.
    /// This property allows us to store DB items that are unique to each Hardware Wallet device.
    /// Please note it can be equal to [`HDWalletId::mm2_rmd160`] if mm2 is launched with a HD private key derived from a passphrase.
    hd_wallet_rmd160: H160,
    inner: HDWalletStorageBoxed,
}

impl fmt::Debug for HDWalletCoinStorage {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("HDWalletCoinStorage")
            .field("coin", &self.coin)
            .field("mm2_rmd160", &self.mm2_rmd160)
            .field("hd_wallet_rmd160", &self.hd_wallet_rmd160)
            .finish()
    }
}

#[cfg(test)]
impl Default for HDWalletCoinStorage {
    fn default() -> Self {
        HDWalletCoinStorage {
            coin: String::default(),
            mm2_rmd160: H160::default(),
            hd_wallet_rmd160: H160::default(),
            inner: Box::new(HDWalletMockStorage),
        }
    }
}

/// The key policy of the coin whose accounts the storage holds. It names the digest that identifies the wallet in
/// the storage: a node may hold a software global-HD login and a hardware context together, and a coin's accounts
/// belong to the key source of that coin alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HDWalletStorageKeyPolicy {
    /// A coin of the software (context-key, global-HD) policy: the wallet is the software identity.
    Software,
    /// A coin of the Trezor policy: the wallet is the device identity.
    Hardware,
}

impl HDWalletStorageKeyPolicy {
    /// The digest that identifies the wallet of a coin of this policy, chosen from the two the node may hold.
    /// A missing digest is not replaced by the other one.
    fn select_wallet_rmd160(self, software: Option<H160>, hardware: Option<H160>) -> Option<H160> {
        match self {
            HDWalletStorageKeyPolicy::Software => software,
            HDWalletStorageKeyPolicy::Hardware => hardware,
        }
    }
}

impl HDWalletCoinStorage {
    /// Opens the storage of `coin`. The wallet is identified by the digest of the coin's own key policy: the
    /// software global-HD identity for [`HDWalletStorageKeyPolicy::Software`], the device identity for
    /// [`HDWalletStorageKeyPolicy::Hardware`] (CRD ch.05 R29). There is no fallback to the other digest.
    ///
    /// # Errors
    ///
    /// [`HDWalletStorageError::HDWalletUnavailable`] if the digest of the policy does not exist: no software
    /// global-HD login (Iguana mode), or no hardware context.
    pub async fn init(
        ctx: &MmArc,
        coin: String,
        key_policy: HDWalletStorageKeyPolicy,
    ) -> HDWalletStorageResult<HDWalletCoinStorage> {
        let crypto_ctx = CryptoCtx::from_ctx(ctx).mm_err(Into::into)?;
        Self::init_with_identities(
            ctx,
            coin,
            key_policy,
            crypto_ctx.global_hd_wallet_rmd160(),
            crypto_ctx.hw_wallet_rmd160(),
        )
        .await
    }

    /// Opens the storage of a coin of the Trezor policy for the device that `hw_ctx` identifies: the wallet is the
    /// device digest of `hw_ctx` (CRD ch.05 R51, R55), whatever the hardware slot holds now. A Trezor activation
    /// takes its hardware context once and opens its storage, records its device and reads its keys with that one
    /// context (CRD ch.05 R58a).
    pub async fn init_for_device(
        ctx: &MmArc,
        coin: String,
        hw_ctx: &crypto::HardwareWalletArc,
    ) -> HDWalletStorageResult<HDWalletCoinStorage> {
        Self::init_with_identities(
            ctx,
            coin,
            HDWalletStorageKeyPolicy::Hardware,
            None,
            Some(hw_ctx.rmd160()),
        )
        .await
    }

    /// [`HDWalletCoinStorage::init`] over the two digests the node holds.
    async fn init_with_identities(
        ctx: &MmArc,
        coin: String,
        key_policy: HDWalletStorageKeyPolicy,
        software_rmd160: Option<H160>,
        hardware_rmd160: Option<H160>,
    ) -> HDWalletStorageResult<HDWalletCoinStorage> {
        let hd_wallet_rmd160 = key_policy
            .select_wallet_rmd160(software_rmd160, hardware_rmd160)
            .or_mm_err(|| HDWalletStorageError::HDWalletUnavailable)?;
        let inner = Box::new(HDWalletStorageInstance::init(ctx).await?);
        Ok(HDWalletCoinStorage {
            coin,
            mm2_rmd160: *ctx.rmd160(),
            hd_wallet_rmd160,
            inner,
        })
    }

    #[cfg(test)]
    pub async fn init_with_rmd160(
        ctx: &MmArc,
        coin: String,
        mm2_rmd160: H160,
        hd_wallet_rmd160: H160,
    ) -> HDWalletStorageResult<HDWalletCoinStorage> {
        let inner = Box::new(HDWalletStorageInstance::init(ctx).await?);
        Ok(HDWalletCoinStorage {
            coin,
            mm2_rmd160,
            hd_wallet_rmd160,
            inner,
        })
    }

    /// Loads the stored accounts of a coin of the software policy (CRD ch.05 R55 (1)), in two steps.
    ///
    /// 1. Every stored row whose `account_xpub` differs from the extended public key the seed derives for that
    ///    `account_id` below `coin_path` is set aside: it is written to the set-aside store of the same login, then
    ///    deleted from the account table, and it is not loaded. Such a row belongs to another derivation path, or an
    ///    older build stored it for a Trezor-policy coin under the seed's identity; no path of the seed derives the
    ///    latter, so it never comes back.
    /// 2. Then every set-aside row whose `account_id` has no row in the account table, and whose key the seed derives
    ///    for that `account_id` below `coin_path`, is written back to the account table with its counters, deleted
    ///    from the set-aside store, and loaded.
    ///
    /// Step 2 is skipped for this load when a row left in the account table cannot be read the way the loaders read
    /// it: the loader then clears the account table, which must not take a row that step 2 brought back. The
    /// set-aside rows stay where they are and come back at the next load.
    ///
    /// A WARN names the rows set aside and an INFO the rows brought back, each with the ticker, the count, the
    /// account ids and the configured derivation path; neither carries a key, an address or a host. A row whose
    /// `account_xpub` cannot be read is left to the loader.
    ///
    /// A coin of the Trezor policy does not come here: its keys need the device.
    ///
    /// # Errors
    ///
    /// Any storage failure, a failed derivation or a failed move fails the load; no unchecked row is returned.
    pub async fn load_accounts_derived_from_seed(
        &self,
        master: &crypto::Secp256k1ExtendedPrivateKey,
        coin_path: &DerivationPath,
    ) -> HDWalletStorageResult<Vec<HDAccountStorageItem>> {
        let stored = self.load_all_accounts().await?;
        let mut accounts = Vec::with_capacity(stored.len());
        let mut not_of_the_path = Vec::new();
        for item in stored {
            if is_account_of_the_seed(master, coin_path, &item)? {
                accounts.push(item);
            } else {
                not_of_the_path.push(item);
            }
        }
        let mut set_aside_ids = Vec::with_capacity(not_of_the_path.len());
        for item in not_of_the_path {
            set_aside_ids.push(item.account_id);
            self.set_aside_account(item).await?;
        }
        if !set_aside_ids.is_empty() {
            warn!(
                "{}: set aside {} stored HD account(s), account ids {:?}, that the wallet's seed does not derive at the configured derivation path {}; they are kept and are loaded again when a derivation path that derives them is configured",
                self.coin,
                set_aside_ids.len(),
                set_aside_ids,
                coin_path
            );
        }

        // The loaders clear the account table when a row cannot be read; an account brought back now would go with it.
        if !accounts.iter().all(is_readable_as_the_loaders_read_it) {
            return Ok(accounts);
        }
        let mut held_ids: BTreeSet<u32> = accounts.iter().map(|item| item.account_id).collect();
        let held_keys: BTreeSet<(u32, String)> = accounts
            .iter()
            .map(|item| (item.account_id, item.account_xpub.clone()))
            .collect();
        let mut brought_back_ids = Vec::new();
        for item in self.load_set_aside_accounts().await? {
            if held_keys.contains(&(item.account_id, item.account_xpub.clone())) {
                // A stale copy of a stored account (a move back interrupted between its write and its delete). Kept, it
                // could come back with older counters once the stored row is gone.
                self.remove_set_aside_account(item).await?;
                continue;
            }
            // An index held by another key stays set aside.
            if held_ids.contains(&item.account_id) || !is_readable_as_the_loaders_read_it(&item) {
                continue;
            }
            if !is_account_of_the_seed(master, coin_path, &item)? {
                continue;
            }
            if self.bring_back_account(item.clone()).await? {
                held_ids.insert(item.account_id);
                brought_back_ids.push(item.account_id);
                accounts.push(item);
            }
        }
        if !brought_back_ids.is_empty() {
            info!(
                "{}: brought back {} stored HD account(s) of the configured derivation path {}, account ids {:?}",
                self.coin,
                brought_back_ids.len(),
                coin_path,
                brought_back_ids
            );
        }
        Ok(accounts)
    }

    pub fn wallet_id(&self) -> HDWalletId {
        HDWalletId::new(self.coin.clone(), &self.mm2_rmd160, &self.hd_wallet_rmd160)
    }

    pub async fn load_all_accounts(&self) -> HDWalletStorageResult<Vec<HDAccountStorageItem>> {
        let wallet_id = self.wallet_id();
        self.inner.load_accounts(wallet_id).await
    }

    async fn load_account(&self, account_id: u32) -> HDWalletStorageResult<Option<HDAccountStorageItem>> {
        let wallet_id = self.wallet_id();
        self.inner.load_account(wallet_id, account_id).await
    }

    async fn update_external_addresses_number(
        &self,
        account_id: u32,
        new_external_addresses_number: u32,
    ) -> HDWalletStorageResult<()> {
        let wallet_id = self.wallet_id();
        self.inner
            .update_external_addresses_number(wallet_id, account_id, new_external_addresses_number)
            .await
    }

    async fn update_internal_addresses_number(
        &self,
        account_id: u32,
        new_internal_addresses_number: u32,
    ) -> HDWalletStorageResult<()> {
        let wallet_id = self.wallet_id();
        self.inner
            .update_internal_addresses_number(wallet_id, account_id, new_internal_addresses_number)
            .await
    }

    async fn upload_new_account(&self, account_info: HDAccountStorageItem) -> HDWalletStorageResult<()> {
        let wallet_id = self.wallet_id();
        self.inner.upload_new_account(wallet_id, account_info).await
    }

    async fn remove_account(&self, account_id: u32) -> HDWalletStorageResult<()> {
        let wallet_id = self.wallet_id();
        self.inner.remove_account(wallet_id, account_id).await
    }

    pub async fn clear_accounts(&self) -> HDWalletStorageResult<()> {
        let wallet_id = self.wallet_id();
        self.inner.clear_accounts(wallet_id).await
    }

    async fn load_set_aside_accounts(&self) -> HDWalletStorageResult<Vec<HDAccountStorageItem>> {
        let wallet_id = self.wallet_id();
        self.inner.load_set_aside_accounts(wallet_id).await
    }

    async fn set_aside_account(&self, account: HDAccountStorageItem) -> HDWalletStorageResult<()> {
        let wallet_id = self.wallet_id();
        self.inner.set_aside_account(wallet_id, account).await
    }

    async fn bring_back_account(&self, account: HDAccountStorageItem) -> HDWalletStorageResult<bool> {
        let wallet_id = self.wallet_id();
        self.inner.bring_back_account(wallet_id, account).await
    }

    async fn remove_set_aside_account(&self, account: HDAccountStorageItem) -> HDWalletStorageResult<()> {
        let wallet_id = self.wallet_id();
        self.inner.remove_set_aside_account(wallet_id, account).await
    }
}

/// Whether the loaders read the stored row without an error, so that they do not clear the account table for it. They
/// take the hardened child `account_id` and parse `account_xpub`; the account path they build from it below the
/// coin's typed derivation path cannot fail once the child is valid.
fn is_readable_as_the_loaders_read_it(item: &HDAccountStorageItem) -> bool {
    ChildNumber::new(item.account_id, true).is_ok() && Secp256k1ExtendedPublicKey::from_str(&item.account_xpub).is_ok()
}

/// Whether the stored row holds the extended public key the seed derives for its account index (CRD ch.05 R55).
/// The expected key is the one the software derivation of R30 gives: the coin's derivation path plus the hardened
/// account index.
fn is_account_of_the_seed(
    master: &crypto::Secp256k1ExtendedPrivateKey,
    coin_path: &DerivationPath,
    item: &HDAccountStorageItem,
) -> HDWalletStorageResult<bool> {
    let stored = match Secp256k1ExtendedPublicKey::from_str(&item.account_xpub) {
        Ok(stored) => stored,
        // An unreadable row is the loader's own case (it clears the accounts), not a foreign key.
        Err(_) => return Ok(true),
    };
    let account_child = ChildNumber::new(item.account_id, true)
        .map_to_mm(|e| HDWalletStorageError::Internal(format!("Invalid stored account index: {}", e)))?;
    let mut account_path = coin_path.clone();
    account_path.push(account_child);
    let derived = crypto::derive_secp256k1_extended_pubkey(master.clone(), &account_path)
        .mm_err(|e| HDWalletStorageError::Internal(format!("BIP32 derivation error: {}", e)))?;
    Ok(derived.to_string(bip32::Prefix::XPUB) == stored.to_string(bip32::Prefix::XPUB))
}

fn display_rmd160(rmd160: &H160) -> String { hex::encode(rmd160.deref()) }

#[cfg(test)]
mod tests {
    use super::*;
    use itertools::Itertools;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use primitives::hash::H160;

    cfg_wasm32! {
        use crate::hd_wallet_storage::wasm_storage::get_all_storage_items;
        use wasm_bindgen_test::*;

        wasm_bindgen_test_configure!(run_in_browser);
    }

    cfg_native! {
        use crate::hd_wallet_storage::sqlite_storage::get_all_storage_items;
        use common::block_on;
        use db_common::sqlite::rusqlite::Connection;
        use std::sync::{Arc, Mutex};
    }

    #[cfg(target_arch = "wasm32")]
    fn mm_ctx_with_custom_db() -> MmArc { MmCtxBuilder::new().with_test_db_namespace().into_mm_arc() }

    #[cfg(not(target_arch = "wasm32"))]
    fn mm_ctx_with_custom_db() -> MmArc {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        let connection = Connection::open_in_memory().unwrap();
        let _ = ctx.sqlite_connection.pin(Arc::new(Mutex::new(connection)));
        ctx
    }

    async fn test_unique_wallets_impl() {
        let doc_user0_device0_account0 = HDAccountStorageItem {
            account_id: 0,
            account_xpub: "xpub6DEHSksajpRPM59RPw7Eg6PKdU7E2ehxJWtYdrfQ6JFmMGBsrR6jA78ANCLgzKYm4s5UqQ4ydLEYPbh3TRVvn5oAZVtWfi4qJLMntpZ8uGJ".to_owned(),
            external_addresses_number: 1,
            internal_addresses_number: 2,
        };
        let doc_user0_device0_account1 = HDAccountStorageItem {
            account_id: 1,
            account_xpub: "xpub6DEHSksajpRPQq2FdGT6JoieiQZUpTZ3WZn8fcuLJhFVmtCpXbuXxp5aPzaokwcLV2V9LE55Dwt8JYkpuMv7jXKwmyD28WbHYjBH2zhbW2p".to_owned(),
            external_addresses_number: 1,
            internal_addresses_number: 2,
        };
        let doc_user0_device1_account0 = HDAccountStorageItem {
            account_id: 0,
            account_xpub: "xpub6EuV33a2DXxAhoJTRTnr8qnysu81AA4YHpLY6o8NiGkEJ8KADJ35T64eJsStWsmRf1xXkEANVjXFXnaUKbRtFwuSPCLfDdZwYNZToh4LBCd".to_owned(),
            external_addresses_number: 3,
            internal_addresses_number: 4,
        };
        let doc_user1_device0_account0 = HDAccountStorageItem {
            account_id: 0,
            account_xpub: "xpub6CUGRUonZSQ4TWtTMmzXdrXDtypWKiKrhko4egpiMZbpiaQL2jkwSB1icqYh2cfDfVxdx4df189oLKnC5fSwqPfgyP3hooxujYzAu3fDVmz".to_owned(),
            external_addresses_number: 5,
            internal_addresses_number: 6,
        };
        let marty_user0_device0_account0 = HDAccountStorageItem {
            account_id: 0,
            account_xpub: "xpub6AHA9hZDN11k2ijHMeS5QqHx2KP9aMBRhTDqANMnwVtdyw2TDYRmF8PjpvwUFcL1Et8Hj59S3gTSMcUQ5gAqTz3Wd8EsMTmF3DChhqPQBnU".to_owned(),
            external_addresses_number: 7,
            internal_addresses_number: 8,
        };

        let ctx = mm_ctx_with_custom_db();
        let user0_rmd160 = H160::from("0000000000000000000000000000000000000000");
        let user1_rmd160 = H160::from("0000000000000000000000000000000000000001");
        let device0_rmd160 = H160::from("0000000000000000000000000000000000000020");
        let device1_rmd160 = H160::from("0000000000000000000000000000000000000030");

        let doc_user0_device0_db =
            HDWalletCoinStorage::init_with_rmd160(&ctx, "DOC".to_owned(), user0_rmd160, device0_rmd160)
                .await
                .expect("!HDWalletCoinStorage::new");
        let doc_user0_device1_db =
            HDWalletCoinStorage::init_with_rmd160(&ctx, "DOC".to_owned(), user0_rmd160, device1_rmd160)
                .await
                .expect("!HDWalletCoinStorage::new");
        let doc_user1_device0_db =
            HDWalletCoinStorage::init_with_rmd160(&ctx, "DOC".to_owned(), user1_rmd160, device0_rmd160)
                .await
                .expect("!HDWalletCoinStorage::new");
        let marty_user0_device0_db =
            HDWalletCoinStorage::init_with_rmd160(&ctx, "MARTY".to_owned(), user0_rmd160, device0_rmd160)
                .await
                .expect("!HDWalletCoinStorage::new");

        doc_user0_device0_db
            .upload_new_account(doc_user0_device0_account0.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC user=0 device=0 account=0");
        doc_user0_device0_db
            .upload_new_account(doc_user0_device0_account1.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC user=0 device=0 account=1");
        doc_user0_device1_db
            .upload_new_account(doc_user0_device1_account0.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC user=0 device=1 account=0");
        doc_user1_device0_db
            .upload_new_account(doc_user1_device0_account0.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC user=1 device=0 account=0");
        marty_user0_device0_db
            .upload_new_account(marty_user0_device0_account0.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: MARTY user=0 device=0 account=0");

        // All accounts must be in the only one database.
        // Rows in the database must differ by only `coin`, `mm2_rmd160`, `hd_wallet_rmd160` and `account_id` values.
        let all_accounts: Vec<_> = get_all_storage_items(&ctx)
            .await
            .into_iter()
            .sorted_by(|x, y| x.external_addresses_number.cmp(&y.external_addresses_number))
            .collect();
        assert_eq!(all_accounts, vec![
            doc_user0_device0_account0.clone(),
            doc_user0_device0_account1.clone(),
            doc_user0_device1_account0.clone(),
            doc_user1_device0_account0.clone(),
            marty_user0_device0_account0.clone()
        ]);

        let mut actual = doc_user0_device0_db
            .load_all_accounts()
            .await
            .expect("HDWalletCoinStorage::load_all_accounts: DOC user=0 device=0");
        actual.sort_by(|x, y| x.account_id.cmp(&y.account_id));
        assert_eq!(actual, vec![doc_user0_device0_account0, doc_user0_device0_account1]);

        let actual = doc_user0_device1_db
            .load_all_accounts()
            .await
            .expect("HDWalletCoinStorage::load_all_accounts: DOC user=0 device=1");
        assert_eq!(actual, vec![doc_user0_device1_account0]);

        let actual = doc_user1_device0_db
            .load_all_accounts()
            .await
            .expect("HDWalletCoinStorage::load_all_accounts: DOC user=1 device=0");
        assert_eq!(actual, vec![doc_user1_device0_account0]);

        let actual = marty_user0_device0_db
            .load_all_accounts()
            .await
            .expect("HDWalletCoinStorage::load_all_accounts: MARTY user=0 device=0");
        assert_eq!(actual, vec![marty_user0_device0_account0]);
    }

    async fn test_delete_accounts_impl() {
        let wallet0_account0 = HDAccountStorageItem {
            account_id: 0,
            account_xpub: "xpub6DEHSksajpRPM59RPw7Eg6PKdU7E2ehxJWtYdrfQ6JFmMGBsrR6jA78ANCLgzKYm4s5UqQ4ydLEYPbh3TRVvn5oAZVtWfi4qJLMntpZ8uGJ".to_owned(),
            external_addresses_number: 1,
            internal_addresses_number: 2,
        };
        let wallet0_account1 = HDAccountStorageItem {
            account_id: 1,
            account_xpub: "xpub6DEHSksajpRPQq2FdGT6JoieiQZUpTZ3WZn8fcuLJhFVmtCpXbuXxp5aPzaokwcLV2V9LE55Dwt8JYkpuMv7jXKwmyD28WbHYjBH2zhbW2p".to_owned(),
            external_addresses_number: 1,
            internal_addresses_number: 2,
        };
        let wallet1_account0 = HDAccountStorageItem {
            account_id: 0,
            account_xpub: "xpub6EuV33a2DXxAhoJTRTnr8qnysu81AA4YHpLY6o8NiGkEJ8KADJ35T64eJsStWsmRf1xXkEANVjXFXnaUKbRtFwuSPCLfDdZwYNZToh4LBCd".to_owned(),
            external_addresses_number: 3,
            internal_addresses_number: 4,
        };
        let wallet2_account0 = HDAccountStorageItem {
            account_id: 0,
            account_xpub: "xpub6CUGRUonZSQ4TWtTMmzXdrXDtypWKiKrhko4egpiMZbpiaQL2jkwSB1icqYh2cfDfVxdx4df189oLKnC5fSwqPfgyP3hooxujYzAu3fDVmz".to_owned(),
            external_addresses_number: 5,
            internal_addresses_number: 6,
        };

        let ctx = mm_ctx_with_custom_db();
        let user_rmd160 = H160::from("0000000000000000000000000000000000000000");
        let device0_rmd160 = H160::from("0000000000000000000000000000000000000010");
        let device1_rmd160 = H160::from("0000000000000000000000000000000000000020");
        let device2_rmd160 = H160::from("0000000000000000000000000000000000000030");

        let wallet0_db = HDWalletCoinStorage::init_with_rmd160(&ctx, "DOC".to_owned(), user_rmd160, device0_rmd160)
            .await
            .expect("!HDWalletCoinStorage::new");
        let wallet1_db = HDWalletCoinStorage::init_with_rmd160(&ctx, "DOC".to_owned(), user_rmd160, device1_rmd160)
            .await
            .expect("!HDWalletCoinStorage::new");
        let wallet2_db = HDWalletCoinStorage::init_with_rmd160(&ctx, "DOC".to_owned(), user_rmd160, device2_rmd160)
            .await
            .expect("!HDWalletCoinStorage::new");

        wallet0_db
            .upload_new_account(wallet0_account0.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC wallet=0 account=0");
        wallet0_db
            .upload_new_account(wallet0_account1.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC wallet=0 account=1");
        wallet1_db
            .upload_new_account(wallet1_account0.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC wallet=1 account=0");
        wallet2_db
            .upload_new_account(wallet2_account0.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC wallet=2 account=0");

        wallet0_db
            .clear_accounts()
            .await
            .expect("HDWalletCoinStorage::clear_accounts: DOC wallet=0");

        // All accounts must be in the only one database.
        // Rows in the database must differ by only `coin`, `mm2_rmd160`, `hd_wallet_rmd160` and `account_id` values.
        let all_accounts: Vec<_> = get_all_storage_items(&ctx)
            .await
            .into_iter()
            .sorted_by(|x, y| x.external_addresses_number.cmp(&y.external_addresses_number))
            .collect();
        assert_eq!(all_accounts, vec![wallet1_account0, wallet2_account0]);
    }

    async fn test_update_account_impl() {
        let mut account0 = HDAccountStorageItem {
            account_id: 0,
            account_xpub: "xpub6DEHSksajpRPM59RPw7Eg6PKdU7E2ehxJWtYdrfQ6JFmMGBsrR6jA78ANCLgzKYm4s5UqQ4ydLEYPbh3TRVvn5oAZVtWfi4qJLMntpZ8uGJ".to_owned(),
            external_addresses_number: 1,
            internal_addresses_number: 2,
        };
        let mut account1 = HDAccountStorageItem {
            account_id: 1,
            account_xpub: "xpub6DEHSksajpRPQq2FdGT6JoieiQZUpTZ3WZn8fcuLJhFVmtCpXbuXxp5aPzaokwcLV2V9LE55Dwt8JYkpuMv7jXKwmyD28WbHYjBH2zhbW2p".to_owned(),
            external_addresses_number: 3,
            internal_addresses_number: 4,
        };

        let ctx = mm_ctx_with_custom_db();
        let user_rmd160 = H160::from("0000000000000000000000000000000000000000");
        let device_rmd160 = H160::from("0000000000000000000000000000000000000010");

        let db = HDWalletCoinStorage::init_with_rmd160(&ctx, "DOC".to_owned(), user_rmd160, device_rmd160)
            .await
            .expect("!HDWalletCoinStorage::new");

        db.upload_new_account(account0.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC wallet=0 account=0");
        db.upload_new_account(account1.clone())
            .await
            .expect("!HDWalletCoinStorage::upload_new_account: DOC wallet=0 account=1");

        db.update_internal_addresses_number(0, 5)
            .await
            .expect("!HDWalletCoinStorage::update_internal_addresses_number");
        db.update_external_addresses_number(1, 10)
            .await
            .expect("!HDWalletCoinStorage::update_external_addresses_number");

        let actual: Vec<_> = db
            .load_all_accounts()
            .await
            .expect("!HDWalletCoinStorage::load_all_accounts")
            .into_iter()
            .sorted_by(|x, y| x.external_addresses_number.cmp(&y.external_addresses_number))
            .collect();

        account0.internal_addresses_number = 5;
        account1.external_addresses_number = 10;
        assert_eq!(actual, vec![account0, account1]);
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_unique_wallets() { test_unique_wallets_impl().await }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_unique_wallets() { block_on(test_unique_wallets_impl()) }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_delete_accounts() { test_delete_accounts_impl().await }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_delete_accounts() { block_on(test_delete_accounts_impl()) }

    /// CRD ch.05 R35c item 4: removing an account deletes that account of that wallet only, and an account the
    /// storage does not hold is not an error.
    async fn test_remove_account_impl() {
        let account = |account_id: u32, xpub: &str| HDAccountStorageItem {
            account_id,
            account_xpub: xpub.to_owned(),
            external_addresses_number: 1,
            internal_addresses_number: 2,
        };
        let wallet0_account0 = account(0, "xpub6DEHSksajpRPM59RPw7Eg6PKdU7E2ehxJWtYdrfQ6JFmMGBsrR6jA78ANCLgzKYm4s5UqQ4ydLEYPbh3TRVvn5oAZVtWfi4qJLMntpZ8uGJ");
        let wallet0_account1 = account(1, "xpub6DEHSksajpRPQq2FdGT6JoieiQZUpTZ3WZn8fcuLJhFVmtCpXbuXxp5aPzaokwcLV2V9LE55Dwt8JYkpuMv7jXKwmyD28WbHYjBH2zhbW2p");
        let wallet1_account1 = account(1, "xpub6EuV33a2DXxAhoJTRTnr8qnysu81AA4YHpLY6o8NiGkEJ8KADJ35T64eJsStWsmRf1xXkEANVjXFXnaUKbRtFwuSPCLfDdZwYNZToh4LBCd");

        let ctx = mm_ctx_with_custom_db();
        let user_rmd160 = H160::from("0000000000000000000000000000000000000000");
        let device0_rmd160 = H160::from("0000000000000000000000000000000000000010");
        let device1_rmd160 = H160::from("0000000000000000000000000000000000000020");
        let wallet0_db = HDWalletCoinStorage::init_with_rmd160(&ctx, "DOC".to_owned(), user_rmd160, device0_rmd160)
            .await
            .expect("!HDWalletCoinStorage::new");
        let wallet1_db = HDWalletCoinStorage::init_with_rmd160(&ctx, "DOC".to_owned(), user_rmd160, device1_rmd160)
            .await
            .expect("!HDWalletCoinStorage::new");
        for (db, item) in [
            (&wallet0_db, &wallet0_account0),
            (&wallet0_db, &wallet0_account1),
            (&wallet1_db, &wallet1_account1),
        ] {
            db.upload_new_account(item.clone())
                .await
                .expect("!HDWalletCoinStorage::upload_new_account");
        }

        wallet0_db
            .remove_account(1)
            .await
            .expect("!HDWalletCoinStorage::remove_account");
        wallet0_db
            .remove_account(7)
            .await
            .expect("an account the storage does not hold is not an error");

        let actual = wallet0_db.load_all_accounts().await.expect("!load_all_accounts");
        assert_eq!(actual, vec![wallet0_account0]);
        let actual = wallet1_db.load_all_accounts().await.expect("!load_all_accounts");
        assert_eq!(actual, vec![wallet1_account1], "another wallet's account 1 is kept");
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_update_account() { test_update_account_impl().await }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_update_account() { block_on(test_update_account_impl()) }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_remove_account() { test_remove_account_impl().await }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_remove_account() { block_on(test_remove_account_impl()) }

    const SOFTWARE_XPUB: &str = "xpub6DEHSksajpRPM59RPw7Eg6PKdU7E2ehxJWtYdrfQ6JFmMGBsrR6jA78ANCLgzKYm4s5UqQ4ydLEYPbh3TRVvn5oAZVtWfi4qJLMntpZ8uGJ";
    const DEVICE_XPUB: &str = "xpub6EuV33a2DXxAhoJTRTnr8qnysu81AA4YHpLY6o8NiGkEJ8KADJ35T64eJsStWsmRf1xXkEANVjXFXnaUKbRtFwuSPCLfDdZwYNZToh4LBCd";

    fn account_with_xpub(xpub: &str) -> HDAccountStorageItem {
        HDAccountStorageItem {
            account_id: 0,
            account_xpub: xpub.to_owned(),
            external_addresses_number: 1,
            internal_addresses_number: 0,
        }
    }

    /// CRD ch.05 R29, mixed mode: a node holds a software global-HD login and a hardware context together. The
    /// accounts of a Trezor-policy coin are stored under the DEVICE digest, those of a software coin under the
    /// software digest, and neither policy loads the other's accounts.
    async fn test_wallet_identity_follows_the_coin_key_policy_impl() {
        let ctx = mm_ctx_with_custom_db();
        let software_rmd160 = H160::from("0000000000000000000000000000000000000001");
        let device_rmd160 = H160::from("0000000000000000000000000000000000000002");
        let open = |policy: HDWalletStorageKeyPolicy| {
            HDWalletCoinStorage::init_with_identities(
                &ctx,
                "DOC".to_owned(),
                policy,
                Some(software_rmd160),
                Some(device_rmd160),
            )
        };

        // A Trezor-policy activation stores its account under the device digest.
        let trezor_db = open(HDWalletStorageKeyPolicy::Hardware)
            .await
            .expect("!init: Trezor policy");
        assert_eq!(trezor_db.hd_wallet_rmd160, device_rmd160);
        trezor_db
            .upload_new_account(account_with_xpub(DEVICE_XPUB))
            .await
            .expect("!upload_new_account: Trezor policy");

        // A later software activation of the same ticker loads none of those accounts.
        let software_db = open(HDWalletStorageKeyPolicy::Software)
            .await
            .expect("!init: software policy");
        assert_eq!(software_db.hd_wallet_rmd160, software_rmd160);
        assert!(software_db
            .load_all_accounts()
            .await
            .expect("!load_all_accounts")
            .is_empty());
        assert!(software_db.load_account(0).await.expect("!load_account").is_none());

        // The reverse: a software coin's accounts are not loaded by a Trezor-policy activation.
        software_db
            .upload_new_account(account_with_xpub(SOFTWARE_XPUB))
            .await
            .expect("!upload_new_account: software policy");
        let actual = open(HDWalletStorageKeyPolicy::Hardware)
            .await
            .expect("!init: Trezor policy")
            .load_all_accounts()
            .await
            .expect("!load_all_accounts");
        assert_eq!(actual, vec![account_with_xpub(DEVICE_XPUB)]);
        let actual = open(HDWalletStorageKeyPolicy::Software)
            .await
            .expect("!init: software policy")
            .load_all_accounts()
            .await
            .expect("!load_all_accounts");
        assert_eq!(actual, vec![account_with_xpub(SOFTWARE_XPUB)]);
    }

    /// CRD ch.05 R29: the digest of the coin's policy is the only one used. A missing digest is not replaced by the
    /// other one: the storage is unavailable.
    async fn test_wallet_identity_has_no_fallback_impl() {
        let ctx = mm_ctx_with_custom_db();
        let some_rmd160 = H160::from("0000000000000000000000000000000000000003");
        let open = |policy: HDWalletStorageKeyPolicy, software: Option<H160>, hardware: Option<H160>| {
            HDWalletCoinStorage::init_with_identities(&ctx, "DOC".to_owned(), policy, software, hardware)
        };

        // A Trezor-policy coin without a hardware context, under a software login.
        let error = open(HDWalletStorageKeyPolicy::Hardware, Some(some_rmd160), None)
            .await
            .expect_err("a Trezor-policy coin needs the device digest");
        assert!(matches!(error.into_inner(), HDWalletStorageError::HDWalletUnavailable));

        // A software coin without a software global-HD login (Iguana), beside a hardware context.
        let error = open(HDWalletStorageKeyPolicy::Software, None, Some(some_rmd160))
            .await
            .expect_err("a software coin needs the software digest");
        assert!(matches!(error.into_inner(), HDWalletStorageError::HDWalletUnavailable));
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_wallet_identity_follows_the_coin_key_policy() {
        test_wallet_identity_follows_the_coin_key_policy_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_wallet_identity_follows_the_coin_key_policy() {
        block_on(test_wallet_identity_follows_the_coin_key_policy_impl())
    }

    /// CRD ch.05 R58a: the storage of a Trezor activation is the device digest of the one context the activation
    /// took, not of whatever the hardware slot holds when the storage is opened.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn r58a_the_storage_follows_the_context_given_not_the_slot() {
        use primitives::hash::H264;

        block_on(async {
            let ctx = mm_ctx_with_custom_db();
            let crypto_ctx = CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "r58a passphrase").unwrap();
            let device_a = crypto_ctx.init_trezor_ctx_for_tests(
                H264::from_str("0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798").unwrap(),
                None,
            );
            // The slot is replaced by another device after the activation took its context.
            let device_b = crypto_ctx.init_trezor_ctx_for_tests(
                H264::from_str("03774ae7f858a9411e5ef4246b70c65aac5649980be5c17891bbec17895da008cb").unwrap(),
                None,
            );
            assert_ne!(device_a.rmd160(), device_b.rmd160());

            let storage = HDWalletCoinStorage::init_for_device(&ctx, "DOC".to_owned(), &device_a)
                .await
                .expect("!init_for_device");
            assert_eq!(storage.hd_wallet_rmd160, device_a.rmd160());
            assert_ne!(Some(storage.hd_wallet_rmd160), crypto_ctx.hw_wallet_rmd160());
        })
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_wallet_identity_has_no_fallback() { test_wallet_identity_has_no_fallback_impl().await }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_wallet_identity_has_no_fallback() { block_on(test_wallet_identity_has_no_fallback_impl()) }

    const FOREIGN_MNEMONIC: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";
    const SEED_MNEMONIC: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn master_of(mnemonic: &str) -> crypto::Secp256k1ExtendedPrivateKey {
        use crypto::KeyPairPolicy;

        let ctx = MmCtxBuilder::new().into_mm_arc();
        let crypto_ctx = CryptoCtx::init_with_global_hd_account(ctx, mnemonic).unwrap();
        match crypto_ctx.key_pair_policy() {
            KeyPairPolicy::GlobalHDAccount(global_hd) => global_hd.root_priv_key().clone(),
            KeyPairPolicy::Iguana => panic!("expected a global-HD login"),
        }
    }

    /// The extended public key the software derivation gives at `path`, as it is stored.
    fn xpub_at(master: &crypto::Secp256k1ExtendedPrivateKey, path: &str) -> String {
        crypto::derive_secp256k1_extended_pubkey(master.clone(), &DerivationPath::from_str(path).unwrap())
            .unwrap()
            .to_string(bip32::Prefix::XPUB)
    }

    fn row(account_id: u32, xpub: String, external_addresses_number: u32) -> HDAccountStorageItem {
        HDAccountStorageItem {
            account_id,
            account_xpub: xpub,
            external_addresses_number,
            internal_addresses_number: 0,
        }
    }

    async fn stored_rows(db: &HDWalletCoinStorage) -> Vec<HDAccountStorageItem> {
        let mut rows = db.load_all_accounts().await.expect("!load_all_accounts");
        rows.sort_by_key(|row| row.account_id);
        rows
    }

    async fn set_aside_rows(db: &HDWalletCoinStorage) -> Vec<HDAccountStorageItem> {
        let mut rows = db.load_set_aside_accounts().await.expect("!load_set_aside_accounts");
        rows.sort_by(|x, y| (x.account_id, &x.account_xpub).cmp(&(y.account_id, &y.account_xpub)));
        rows
    }

    async fn software_db(ctx: &MmArc) -> HDWalletCoinStorage {
        HDWalletCoinStorage::init_with_identities(
            ctx,
            "DOC".to_owned(),
            HDWalletStorageKeyPolicy::Software,
            Some(H160::from("0000000000000000000000000000000000000001")),
            None,
        )
        .await
        .expect("!init")
    }

    /// CRD ch.05 R55 (1): a software activation does not load a row the seed did not derive. The row is set aside,
    /// the account created for its index later is the only row of that index, and a second load changes nothing.
    async fn test_r55_a_foreign_row_is_set_aside_and_not_loaded_impl() {
        let master = master_of(SEED_MNEMONIC);
        let foreign_master = master_of(FOREIGN_MNEMONIC);
        let coin_path = DerivationPath::from_str("m/44'/141'").unwrap();
        let own_account_1 = row(1, xpub_at(&master, "m/44'/141'/1'"), 2);
        let foreign_account_0 = row(0, xpub_at(&foreign_master, "m/44'/141'/0'"), 3);

        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;
        db.upload_new_account(foreign_account_0.clone()).await.expect("!upload");
        db.upload_new_account(own_account_1.clone()).await.expect("!upload");

        // Only the seed's account is loaded; the foreign row is set aside.
        let loaded = db
            .load_accounts_derived_from_seed(&master, &coin_path)
            .await
            .expect("!load_accounts_derived_from_seed");
        assert_eq!(loaded, vec![own_account_1.clone()]);
        assert_eq!(stored_rows(&db).await, vec![own_account_1.clone()]);
        assert_eq!(set_aside_rows(&db).await, vec![foreign_account_0.clone()]);

        // The activation creates account 0 from the seed: exactly one row with account_id 0 remains.
        let seed_account_0 = row(0, xpub_at(&master, "m/44'/141'/0'"), 0);
        db.upload_new_account(seed_account_0.clone()).await.expect("!upload");
        let rows = stored_rows(&db).await;
        assert_eq!(rows, vec![seed_account_0.clone(), own_account_1.clone()]);
        assert_eq!(rows.iter().filter(|row| row.account_id == 0).count(), 1);

        // A second activation loads both, and removes nothing.
        let mut loaded = db
            .load_accounts_derived_from_seed(&master, &coin_path)
            .await
            .expect("!load_accounts_derived_from_seed");
        loaded.sort_by_key(|row| row.account_id);
        assert_eq!(loaded, vec![seed_account_0.clone(), own_account_1.clone()]);
        assert_eq!(stored_rows(&db).await, vec![seed_account_0, own_account_1]);
        assert_eq!(set_aside_rows(&db).await, vec![foreign_account_0]);
    }

    /// CRD ch.05 R55 (1): where every stored row is the seed's, nothing is removed.
    async fn test_r55_matching_rows_are_all_loaded_impl() {
        let master = master_of(SEED_MNEMONIC);
        let coin_path = DerivationPath::from_str("m/44'/141'").unwrap();
        let rows: Vec<_> = (0..3)
            .map(|id| row(id, xpub_at(&master, &format!("m/44'/141'/{}'", id)), id + 1))
            .collect();

        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;
        for item in &rows {
            db.upload_new_account(item.clone()).await.expect("!upload");
        }

        let mut loaded = db
            .load_accounts_derived_from_seed(&master, &coin_path)
            .await
            .expect("!load_accounts_derived_from_seed");
        loaded.sort_by_key(|row| row.account_id);
        assert_eq!(loaded, rows);
        assert_eq!(stored_rows(&db).await, rows);
    }

    /// CRD ch.05 R55 (1) through the UTXO loader: a coin of the software policy (the seed's master given) drops
    /// the foreign row; a coin of the Trezor policy (no master) loads its rows as stored, unchecked.
    async fn test_r55_the_utxo_loader_checks_software_coins_only_impl() {
        use crate::utxo::utxo_common::load_hd_accounts_from_storage;

        let master = master_of(SEED_MNEMONIC);
        let foreign_master = master_of(FOREIGN_MNEMONIC);
        let coin_path = crypto::HDPathToCoin::from_str("m/44'/141'").unwrap();

        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;
        db.upload_new_account(row(0, xpub_at(&foreign_master, "m/44'/141'/0'"), 3))
            .await
            .expect("!upload");
        db.upload_new_account(row(1, xpub_at(&master, "m/44'/141'/1'"), 2))
            .await
            .expect("!upload");

        // The Trezor-policy coin: unchecked, both rows are loaded and kept.
        let unchecked = load_hd_accounts_from_storage(&db, &coin_path, None)
            .await
            .expect("!load: Trezor policy");
        assert_eq!(unchecked.keys().cloned().collect::<Vec<_>>(), vec![0, 1]);
        assert_eq!(stored_rows(&db).await.len(), 2);

        // The software coin: the foreign account 0 is not loaded and is set aside.
        let checked = load_hd_accounts_from_storage(&db, &coin_path, Some(&master))
            .await
            .expect("!load: software policy");
        assert_eq!(checked.keys().cloned().collect::<Vec<_>>(), vec![1]);
        assert_eq!(
            stored_rows(&db)
                .await
                .iter()
                .map(|row| row.account_id)
                .collect::<Vec<_>>(),
            vec![1]
        );
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_r55_a_foreign_row_is_set_aside_and_not_loaded() {
        test_r55_a_foreign_row_is_set_aside_and_not_loaded_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_r55_a_foreign_row_is_set_aside_and_not_loaded() {
        block_on(test_r55_a_foreign_row_is_set_aside_and_not_loaded_impl())
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_r55_matching_rows_are_all_loaded() { test_r55_matching_rows_are_all_loaded_impl().await }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_r55_matching_rows_are_all_loaded() { block_on(test_r55_matching_rows_are_all_loaded_impl()) }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_r55_the_utxo_loader_checks_software_coins_only() {
        test_r55_the_utxo_loader_checks_software_coins_only_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_r55_the_utxo_loader_checks_software_coins_only() {
        block_on(test_r55_the_utxo_loader_checks_software_coins_only_impl())
    }

    /// The two derivation paths of the path-change tests: the one configured first, and the one configured next.
    const PATH_X: &str = "m/44'/141'";
    const PATH_Y: &str = "m/44'/1'";

    fn row_with_counters(
        master: &crypto::Secp256k1ExtendedPrivateKey,
        coin_path: &str,
        account_id: u32,
        external_addresses_number: u32,
        internal_addresses_number: u32,
    ) -> HDAccountStorageItem {
        HDAccountStorageItem {
            account_id,
            account_xpub: xpub_at(master, &format!("{}/{}'", coin_path, account_id)),
            external_addresses_number,
            internal_addresses_number,
        }
    }

    async fn load_at(
        db: &HDWalletCoinStorage,
        master: &crypto::Secp256k1ExtendedPrivateKey,
        coin_path: &str,
    ) -> Vec<HDAccountStorageItem> {
        let mut loaded = db
            .load_accounts_derived_from_seed(master, &DerivationPath::from_str(coin_path).unwrap())
            .await
            .expect("!load_accounts_derived_from_seed");
        loaded.sort_by_key(|row| row.account_id);
        loaded
    }

    /// A change of the derivation path X -> Y -> X -> Y: each return to a path brings back that path's accounts, the
    /// non-zero account index included, with their counters, and sets the other path's accounts aside in turn.
    async fn test_path_change_x_y_x_y_brings_back_each_path_impl() {
        let master = master_of(SEED_MNEMONIC);
        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;

        let x_0 = row_with_counters(&master, PATH_X, 0, 3, 1);
        let x_2 = row_with_counters(&master, PATH_X, 2, 5, 4);
        db.upload_new_account(x_0.clone()).await.expect("!upload");
        db.upload_new_account(x_2.clone()).await.expect("!upload");
        assert_eq!(load_at(&db, &master, PATH_X).await, vec![x_0.clone(), x_2.clone()]);
        assert!(set_aside_rows(&db).await.is_empty());

        // X -> Y: nothing of X is loaded, and both of X's accounts are kept aside.
        assert!(load_at(&db, &master, PATH_Y).await.is_empty());
        assert!(stored_rows(&db).await.is_empty());
        assert_eq!(set_aside_rows(&db).await, vec![x_0.clone(), x_2.clone()]);
        // The activation creates Y's account 0, and the wallet uses it.
        let mut y_0 = row_with_counters(&master, PATH_Y, 0, 0, 0);
        db.upload_new_account(y_0.clone()).await.expect("!upload");
        db.update_external_addresses_number(0, 7).await.expect("!update");
        db.update_internal_addresses_number(0, 2).await.expect("!update");
        y_0.external_addresses_number = 7;
        y_0.internal_addresses_number = 2;

        // Y -> X: X's accounts come back with their counters; Y's account is set aside with its counters.
        assert_eq!(load_at(&db, &master, PATH_X).await, vec![x_0.clone(), x_2.clone()]);
        assert_eq!(stored_rows(&db).await, vec![x_0.clone(), x_2.clone()]);
        assert_eq!(set_aside_rows(&db).await, vec![y_0.clone()]);
        // X's account 2 is used further before the next change.
        db.update_external_addresses_number(2, 9).await.expect("!update");
        let mut x_2_used = x_2.clone();
        x_2_used.external_addresses_number = 9;

        // X -> Y: Y's account comes back; X's accounts are set aside with their newest counters.
        assert_eq!(load_at(&db, &master, PATH_Y).await, vec![y_0.clone()]);
        assert_eq!(stored_rows(&db).await, vec![y_0]);
        assert_eq!(set_aside_rows(&db).await, vec![x_0, x_2_used]);
    }

    /// A new account at index 1 under Y works while X's account 1 is set aside. In one load under X, step (a) sets Y's
    /// account 1 aside before step (b) brings X's account 1 back.
    async fn test_path_change_a_new_account_at_a_set_aside_index_impl() {
        let master = master_of(SEED_MNEMONIC);
        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;

        let x_1 = row_with_counters(&master, PATH_X, 1, 4, 2);
        db.upload_new_account(x_1.clone()).await.expect("!upload");
        assert!(load_at(&db, &master, PATH_Y).await.is_empty());
        assert_eq!(set_aside_rows(&db).await, vec![x_1.clone()]);

        let y_1 = row_with_counters(&master, PATH_Y, 1, 6, 0);
        db.upload_new_account(y_1.clone())
            .await
            .expect("!upload: Y's account 1 beside X's set-aside account 1");
        assert_eq!(load_at(&db, &master, PATH_Y).await, vec![y_1.clone()]);
        assert_eq!(set_aside_rows(&db).await, vec![x_1.clone()]);

        assert_eq!(load_at(&db, &master, PATH_X).await, vec![x_1.clone()]);
        assert_eq!(stored_rows(&db).await, vec![x_1]);
        assert_eq!(set_aside_rows(&db).await, vec![y_1]);
    }

    /// CRD ch.05 R55 (1): a row an earlier build stored for a Trezor-policy coin under the software digest is set aside
    /// and never comes back, under any path, since the login's seed derives its key at none.
    async fn test_r55_a_device_row_never_comes_back_impl() {
        let master = master_of(SEED_MNEMONIC);
        let device_master = master_of(FOREIGN_MNEMONIC);
        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;

        let device_0 = row_with_counters(&device_master, PATH_X, 0, 2, 1);
        db.upload_new_account(device_0.clone()).await.expect("!upload");
        for path in [PATH_X, PATH_Y, PATH_X, PATH_Y] {
            assert!(
                load_at(&db, &master, path).await.is_empty(),
                "nothing is loaded at {}",
                path
            );
            assert!(stored_rows(&db).await.is_empty());
            assert_eq!(set_aside_rows(&db).await, vec![device_0.clone()]);
        }
    }

    /// A load of a coin of the Trezor policy (no seed master) ignores the set-aside store: it loads the account table
    /// as stored and moves nothing in either direction.
    async fn test_a_hardware_policy_load_ignores_the_set_aside_store_impl() {
        use crate::utxo::utxo_common::load_hd_accounts_from_storage;

        let master = master_of(SEED_MNEMONIC);
        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;

        let x_0 = row_with_counters(&master, PATH_X, 0, 1, 0);
        let y_1 = row_with_counters(&master, PATH_Y, 1, 2, 0);
        db.upload_new_account(x_0.clone()).await.expect("!upload");
        db.set_aside_account(y_1.clone()).await.expect("!set_aside_account");

        let path_y = crypto::HDPathToCoin::from_str(PATH_Y).unwrap();
        let loaded = load_hd_accounts_from_storage(&db, &path_y, None)
            .await
            .expect("!load: Trezor policy");
        assert_eq!(loaded.keys().cloned().collect::<Vec<_>>(), vec![0]);
        assert_eq!(stored_rows(&db).await, vec![x_0]);
        assert_eq!(set_aside_rows(&db).await, vec![y_1]);
    }

    /// The set-aside store holds one row per wallet, index and key: setting the same row aside again keeps one row with
    /// the newer counters; a row of the same index with another key is a row of its own.
    async fn test_set_aside_keeps_one_row_with_the_newer_counters_impl() {
        let master = master_of(SEED_MNEMONIC);
        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;

        let x_0_old = row_with_counters(&master, PATH_X, 0, 1, 1);
        let x_0_new = row_with_counters(&master, PATH_X, 0, 8, 3);
        let y_0 = row_with_counters(&master, PATH_Y, 0, 2, 0);
        db.set_aside_account(x_0_old).await.expect("!set_aside_account");
        // An interrupted move left the row in the account table too; setting it aside again replaces the counters.
        db.upload_new_account(x_0_new.clone()).await.expect("!upload");
        db.set_aside_account(x_0_new.clone()).await.expect("!set_aside_account");
        db.set_aside_account(y_0.clone()).await.expect("!set_aside_account");

        let mut expected = vec![x_0_new, y_0];
        expected.sort_by(|x, y| x.account_xpub.cmp(&y.account_xpub));
        assert_eq!(set_aside_rows(&db).await, expected);
        assert!(stored_rows(&db).await.is_empty());
    }

    /// A move back refuses an index that the account table already holds: it is a skip, not an error, and changes
    /// nothing in either store. On IndexedDB that is the refusal of the unique index `wallet_account_id`.
    async fn test_bring_back_skips_an_index_the_account_table_holds_impl() {
        let master = master_of(SEED_MNEMONIC);
        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;

        let x_0_stale = row_with_counters(&master, PATH_X, 0, 1, 0);
        let x_0 = row_with_counters(&master, PATH_X, 0, 4, 2);
        db.set_aside_account(x_0_stale.clone())
            .await
            .expect("!set_aside_account");
        db.upload_new_account(x_0.clone()).await.expect("!upload");

        let moved = db
            .bring_back_account(x_0_stale.clone())
            .await
            .expect("a held index is a skip, not an error");
        assert!(!moved);
        assert_eq!(stored_rows(&db).await, vec![x_0]);
        assert_eq!(set_aside_rows(&db).await, vec![x_0_stale]);
    }

    /// Step (b) deletes a set-aside row whose index and key the account table already holds: a stale copy, left by a
    /// move back interrupted between its write and its delete. The account table keeps its own counters. A set-aside
    /// row whose index is held by another key stays.
    async fn test_a_stale_set_aside_copy_of_a_held_account_is_deleted_impl() {
        let master = master_of(SEED_MNEMONIC);
        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;

        let x_0_stale = row_with_counters(&master, PATH_X, 0, 1, 0);
        let x_0 = row_with_counters(&master, PATH_X, 0, 4, 2);
        let y_0 = row_with_counters(&master, PATH_Y, 0, 3, 1);
        db.set_aside_account(x_0_stale).await.expect("!set_aside_account");
        db.set_aside_account(y_0.clone()).await.expect("!set_aside_account");
        db.upload_new_account(x_0.clone()).await.expect("!upload");

        assert_eq!(load_at(&db, &master, PATH_X).await, vec![x_0.clone()]);
        assert_eq!(stored_rows(&db).await, vec![x_0]);
        assert_eq!(set_aside_rows(&db).await, vec![y_0]);
    }

    /// The loaders clear the account table when a stored row cannot be read. A set-aside account that would come back
    /// survives that clear, since step (b) waits, and comes back at the next load.
    async fn test_an_unreadable_row_does_not_take_a_set_aside_account_impl() {
        use crate::utxo::utxo_common::load_hd_accounts_from_storage;

        let master = master_of(SEED_MNEMONIC);
        let path_x = crypto::HDPathToCoin::from_str(PATH_X).unwrap();
        let ctx = mm_ctx_with_custom_db();
        let db = software_db(&ctx).await;

        let x_1 = row_with_counters(&master, PATH_X, 1, 5, 3);
        db.set_aside_account(x_1.clone()).await.expect("!set_aside_account");
        db.upload_new_account(HDAccountStorageItem {
            account_id: 0,
            account_xpub: "an unreadable account key".to_owned(),
            external_addresses_number: 1,
            internal_addresses_number: 0,
        })
        .await
        .expect("!upload");

        let loaded = load_hd_accounts_from_storage(&db, &path_x, Some(&master))
            .await
            .expect("!load: the unreadable row is cleared");
        assert!(loaded.is_empty());
        assert!(stored_rows(&db).await.is_empty());
        assert_eq!(set_aside_rows(&db).await, vec![x_1.clone()]);

        let loaded = load_hd_accounts_from_storage(&db, &path_x, Some(&master))
            .await
            .expect("!load");
        assert_eq!(loaded.keys().cloned().collect::<Vec<_>>(), vec![1]);
        assert_eq!(stored_rows(&db).await, vec![x_1]);
        assert!(set_aside_rows(&db).await.is_empty());
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_path_change_x_y_x_y_brings_back_each_path() {
        test_path_change_x_y_x_y_brings_back_each_path_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_path_change_x_y_x_y_brings_back_each_path() {
        block_on(test_path_change_x_y_x_y_brings_back_each_path_impl())
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_path_change_a_new_account_at_a_set_aside_index() {
        test_path_change_a_new_account_at_a_set_aside_index_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_path_change_a_new_account_at_a_set_aside_index() {
        block_on(test_path_change_a_new_account_at_a_set_aside_index_impl())
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_r55_a_device_row_never_comes_back() { test_r55_a_device_row_never_comes_back_impl().await }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_r55_a_device_row_never_comes_back() { block_on(test_r55_a_device_row_never_comes_back_impl()) }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_a_hardware_policy_load_ignores_the_set_aside_store() {
        test_a_hardware_policy_load_ignores_the_set_aside_store_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_a_hardware_policy_load_ignores_the_set_aside_store() {
        block_on(test_a_hardware_policy_load_ignores_the_set_aside_store_impl())
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_set_aside_keeps_one_row_with_the_newer_counters() {
        test_set_aside_keeps_one_row_with_the_newer_counters_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_set_aside_keeps_one_row_with_the_newer_counters() {
        block_on(test_set_aside_keeps_one_row_with_the_newer_counters_impl())
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_bring_back_skips_an_index_the_account_table_holds() {
        test_bring_back_skips_an_index_the_account_table_holds_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_bring_back_skips_an_index_the_account_table_holds() {
        block_on(test_bring_back_skips_an_index_the_account_table_holds_impl())
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_a_stale_set_aside_copy_of_a_held_account_is_deleted() {
        test_a_stale_set_aside_copy_of_a_held_account_is_deleted_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_a_stale_set_aside_copy_of_a_held_account_is_deleted() {
        block_on(test_a_stale_set_aside_copy_of_a_held_account_is_deleted_impl())
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_an_unreadable_row_does_not_take_a_set_aside_account() {
        test_an_unreadable_row_does_not_take_a_set_aside_account_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_an_unreadable_row_does_not_take_a_set_aside_account() {
        block_on(test_an_unreadable_row_does_not_take_a_set_aside_account_impl())
    }

    /// Two coins of one login each use the set-aside store, one after the other, while both are active.
    async fn test_two_coins_of_one_login_use_the_set_aside_store_impl() {
        let master = master_of(SEED_MNEMONIC);
        let ctx = mm_ctx_with_custom_db();
        let open = |coin: &str| {
            HDWalletCoinStorage::init_with_identities(
                &ctx,
                coin.to_owned(),
                HDWalletStorageKeyPolicy::Software,
                Some(H160::from("0000000000000000000000000000000000000001")),
                None,
            )
        };
        let doc_db = open("DOC").await.expect("!init: DOC");
        let marty_db = open("MARTY").await.expect("!init: MARTY");

        let x_0 = row_with_counters(&master, PATH_X, 0, 1, 0);
        for db in [&doc_db, &marty_db] {
            db.upload_new_account(x_0.clone()).await.expect("!upload");
            assert!(load_at(db, &master, PATH_Y).await.is_empty());
            assert_eq!(set_aside_rows(db).await, vec![x_0.clone()]);
        }
        for db in [&doc_db, &marty_db] {
            assert_eq!(load_at(db, &master, PATH_X).await, vec![x_0.clone()]);
        }
    }

    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_two_coins_of_one_login_use_the_set_aside_store() {
        test_two_coins_of_one_login_use_the_set_aside_store_impl().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_two_coins_of_one_login_use_the_set_aside_store() {
        block_on(test_two_coins_of_one_login_use_the_set_aside_store_impl())
    }

    /// The set-aside store is per login: it opens under the context's database namespace and the login's digest, never
    /// under one name for every login. The two logins here share the namespace and differ only by the digest, and
    /// both storages use the same wallet id, so only the database identity can keep their rows apart.
    #[cfg(target_arch = "wasm32")]
    #[wasm_bindgen_test]
    async fn test_set_aside_rows_are_per_login() {
        use common::log::LogState;
        use mm2_core::DbNamespaceId;

        let namespace = DbNamespaceId::for_test();
        let login = |rmd160: H160| {
            let mut ctx = mm2_core::mm_ctx::MmCtx::with_log_state(LogState::in_memory());
            ctx.rmd160.pin(rmd160).unwrap();
            ctx.db_namespace = namespace;
            MmArc::new(ctx)
        };
        let first_login = login(H160::from("00000000000000000000000000000000000000a1"));
        let second_login = login(H160::from("00000000000000000000000000000000000000a2"));
        assert_ne!(first_login.rmd160(), second_login.rmd160());
        let wallet_digest = H160::from("0000000000000000000000000000000000000001");
        let first_db =
            HDWalletCoinStorage::init_with_rmd160(&first_login, "DOC".to_owned(), wallet_digest, wallet_digest)
                .await
                .expect("!init: first login");
        let second_db =
            HDWalletCoinStorage::init_with_rmd160(&second_login, "DOC".to_owned(), wallet_digest, wallet_digest)
                .await
                .expect("!init: second login");
        assert_eq!(first_db.wallet_id().mm2_rmd160, second_db.wallet_id().mm2_rmd160);

        let master = master_of(SEED_MNEMONIC);
        let x_0 = row_with_counters(&master, PATH_X, 0, 1, 0);
        let x_1 = row_with_counters(&master, PATH_X, 1, 2, 0);
        first_db
            .set_aside_account(x_0.clone())
            .await
            .expect("!set_aside_account");
        second_db
            .set_aside_account(x_1.clone())
            .await
            .expect("!set_aside_account");
        assert_eq!(set_aside_rows(&first_db).await, vec![x_0]);
        assert_eq!(set_aside_rows(&second_db).await, vec![x_1]);
    }

    /// An older build still opens the account table: its columns are unchanged and it has no index; the set-aside
    /// store is a table of its own, keyed by a unique index on the wallet id, the index and the key.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn test_the_account_table_shape_is_unchanged() {
        let ctx = mm_ctx_with_custom_db();
        block_on(software_db(&ctx));
        let conn = ctx.sqlite_connection();

        let columns = |table: &str| -> Vec<(String, String, bool, i64)> {
            let mut statement = conn.prepare(&format!("PRAGMA table_info({})", table)).unwrap();
            statement
                .query_map([], |row| Ok((row.get(1)?, row.get(2)?, row.get(3)?, row.get(5)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let expected: Vec<_> = [
            ("coin", "VARCHAR(255)"),
            ("mm2_rmd160", "VARCHAR(255)"),
            ("hd_wallet_rmd160", "VARCHAR(255)"),
            ("account_id", "INTEGER"),
            ("account_xpub", "VARCHAR(255)"),
            ("external_addresses_number", "INTEGER"),
            ("internal_addresses_number", "INTEGER"),
        ]
        .iter()
        .map(|(name, kind)| (name.to_string(), kind.to_string(), true, 0))
        .collect();
        assert_eq!(columns("hd_account"), expected);
        assert_eq!(columns("hd_account_set_aside"), expected);

        let indexes = |table: &str| -> Vec<(String, bool)> {
            let mut statement = conn.prepare(&format!("PRAGMA index_list({})", table)).unwrap();
            statement
                .query_map([], |row| Ok((row.get(1)?, row.get(2)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert!(indexes("hd_account").is_empty());
        assert_eq!(indexes("hd_account_set_aside"), vec![(
            "hd_account_set_aside_key".to_owned(),
            true
        )]);
        let mut statement = conn.prepare("PRAGMA index_info(hd_account_set_aside_key)").unwrap();
        let key_columns: Vec<String> = statement
            .query_map([], |row| row.get(2))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(key_columns, vec![
            "coin",
            "mm2_rmd160",
            "hd_wallet_rmd160",
            "account_id",
            "account_xpub"
        ]);
    }
}
