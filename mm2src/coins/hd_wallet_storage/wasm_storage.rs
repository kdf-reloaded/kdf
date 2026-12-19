use crate::hd_wallet_storage::{HDAccountStorageItem, HDWalletId, HDWalletStorageError, HDWalletStorageInternalOps,
                               HDWalletStorageResult};
use crate::CoinsContext;
use async_trait::async_trait;
use crypto::XPub;
use mm2_core::mm_ctx::MmArc;
use mm2_db::indexed_db::cursor_prelude::*;
use mm2_db::indexed_db::{DbIdentifier, DbInstance, DbLocked, DbTable, DbTransactionError, DbUpgrader, IndexedDb,
                         IndexedDbBuilder, InitDbError, InitDbResult, ItemId, OnUpgradeResult, SharedDb,
                         TableSignature, WeakDb};
use mm2_err_handle::prelude::*;

const DB_NAME: &str = "hd_wallet";
const DB_VERSION: u32 = 1;

/// A database of its own, so that the version of [`DB_NAME`] stays the one older builds open.
const SET_ASIDE_DB_NAME: &str = "hd_wallet_set_aside";
const SET_ASIDE_DB_VERSION: u32 = 1;

pub type HDWalletDbLocked<'a> = DbLocked<'a, HDWalletDb>;
pub type HDWalletSetAsideDbLocked<'a> = DbLocked<'a, HDWalletSetAsideDb>;

impl From<DbTransactionError> for HDWalletStorageError {
    fn from(e: DbTransactionError) -> Self {
        let desc = e.to_string();
        match e {
            DbTransactionError::NoSuchTable { .. }
            | DbTransactionError::ErrorCreatingTransaction(_)
            | DbTransactionError::ErrorOpeningTable { .. }
            | DbTransactionError::ErrorSerializingIndex { .. }
            | DbTransactionError::MultipleItemsByUniqueIndex { .. }
            | DbTransactionError::NoSuchIndex { .. }
            | DbTransactionError::InvalidIndex { .. }
            | DbTransactionError::UnexpectedState(_)
            | DbTransactionError::TransactionAborted => HDWalletStorageError::Internal(desc),
            DbTransactionError::ErrorDeserializingItem(_) => HDWalletStorageError::ErrorDeserializing(desc),
            DbTransactionError::ErrorSerializingItem(_) => HDWalletStorageError::ErrorSerializing(desc),
            DbTransactionError::ErrorGettingItems(_) => HDWalletStorageError::ErrorLoading(desc),
            DbTransactionError::ErrorUploadingItem(_) | DbTransactionError::ErrorDeletingItems(_) => {
                HDWalletStorageError::ErrorSaving(desc)
            },
        }
    }
}

impl From<CursorError> for HDWalletStorageError {
    fn from(e: CursorError) -> Self {
        let stringified_error = e.to_string();
        match e {
            // We don't expect that the `String` and `u32` types serialization to fail.
            CursorError::ErrorSerializingIndexFieldValue {..}
            // We don't expect that the `String` and `u32` types deserialization to fail.
            | CursorError::ErrorDeserializingIndexValue{..}
            | CursorError::ErrorOpeningCursor {..}
            | CursorError::AdvanceError {..}
            | CursorError::InvalidKeyRange {..}
            | CursorError::TypeMismatch{..}
            | CursorError::IncorrectNumberOfKeysPerIndex {..}
            | CursorError::UnexpectedState(..)
            | CursorError::IncorrectUsage{..} => HDWalletStorageError::Internal(stringified_error),
            CursorError::ErrorDeserializingItem{..} => HDWalletStorageError::ErrorDeserializing(stringified_error),
        }
    }
}

impl From<InitDbError> for HDWalletStorageError {
    fn from(e: InitDbError) -> Self { HDWalletStorageError::Internal(e.to_string()) }
}

/// The table has the following individually non-unique indexes: `coin`, `mm2_rmd160`, `hd_wallet_rmd160`, `account_id`,
/// one non-unique multi-index `wallet_id` that consists of `coin`, `mm2_rmd160`, `hd_wallet_rmd160`,
/// and one unique multi-index `wallet_account_id` that consists of these four indexes in a row.
/// See [`HDAccountTable::on_update_needed`].
#[derive(Deserialize, Serialize)]
pub struct HDAccountTable {
    /// [`HDWalletId::coin`].
    /// Non-unique index that is used to fetch/remove items from the storage.
    coin: String,
    /// [`HDWalletId::mm2_rmd160`].
    /// Non-unique index that is used to fetch/remove items from the storage.
    mm2_rmd160: String,
    /// [`HDWalletId::hd_wallet_rmd160`].
    /// Non-unique index that is used to fetch/remove items from the storage.
    hd_wallet_rmd160: String,
    /// HD Account ID.
    /// Non-unique index that is used to fetch/remove items from the storage.
    account_id: u32,
    account_xpub: XPub,
    /// The number of addresses that we know have been used by the user.
    external_addresses_number: u32,
    internal_addresses_number: u32,
}

impl TableSignature for HDAccountTable {
    fn table_name() -> &'static str { "hd_account" }

    fn on_upgrade_needed(upgrader: &DbUpgrader, old_version: u32, new_version: u32) -> OnUpgradeResult<()> {
        match (old_version, new_version) {
            (0, 1) => {
                let table = upgrader.create_table(Self::table_name())?;
                table.create_index("coin", false)?;
                table.create_index("mm2_rmd160", false)?;
                table.create_index("hd_wallet_rmd160", false)?;
                table.create_index("account_id", false)?;
                table.create_multi_index("wallet_id", &["coin", "mm2_rmd160", "hd_wallet_rmd160"], false)?;
                table.create_multi_index(
                    "wallet_account_id",
                    &["coin", "mm2_rmd160", "hd_wallet_rmd160", "account_id"],
                    true,
                )?;
            },
            _ => (),
        }
        Ok(())
    }
}

impl HDAccountTable {
    fn new(wallet_id: HDWalletId, account_info: HDAccountStorageItem) -> HDAccountTable {
        HDAccountTable {
            coin: wallet_id.coin,
            mm2_rmd160: wallet_id.mm2_rmd160,
            hd_wallet_rmd160: wallet_id.hd_wallet_rmd160,
            account_id: account_info.account_id,
            account_xpub: account_info.account_xpub,
            external_addresses_number: account_info.external_addresses_number,
            internal_addresses_number: account_info.internal_addresses_number,
        }
    }
}

impl From<HDAccountTable> for HDAccountStorageItem {
    fn from(account: HDAccountTable) -> Self {
        HDAccountStorageItem {
            account_id: account.account_id,
            account_xpub: account.account_xpub,
            external_addresses_number: account.external_addresses_number,
            internal_addresses_number: account.internal_addresses_number,
        }
    }
}

/// A row of the set-aside store: a row of [`HDAccountTable`] that the wallet's seed did not derive below the
/// configured derivation path. The same fields; at most one row per wallet, account index and account key, by the
/// unique multi-index `wallet_account_key` (`coin`, `mm2_rmd160`, `hd_wallet_rmd160`, `account_id`, `account_xpub`).
/// The non-unique multi-index `wallet_id` (`coin`, `mm2_rmd160`, `hd_wallet_rmd160`) fetches a wallet's rows.
#[derive(Deserialize, Serialize)]
#[serde(transparent)]
pub struct HDAccountSetAsideTable(HDAccountTable);

impl TableSignature for HDAccountSetAsideTable {
    fn table_name() -> &'static str { "hd_account_set_aside" }

    fn on_upgrade_needed(upgrader: &DbUpgrader, old_version: u32, new_version: u32) -> OnUpgradeResult<()> {
        match (old_version, new_version) {
            (0, 1) => {
                let table = upgrader.create_table(Self::table_name())?;
                table.create_multi_index("wallet_id", &["coin", "mm2_rmd160", "hd_wallet_rmd160"], false)?;
                table.create_multi_index(
                    "wallet_account_key",
                    &["coin", "mm2_rmd160", "hd_wallet_rmd160", "account_id", "account_xpub"],
                    true,
                )?;
            },
            _ => (),
        }
        Ok(())
    }
}

pub struct HDWalletDb {
    pub(crate) inner: IndexedDb,
}

#[async_trait]
impl DbInstance for HDWalletDb {
    fn db_name() -> &'static str { DB_NAME }

    async fn init(db_id: DbIdentifier) -> InitDbResult<Self> {
        let inner = IndexedDbBuilder::new(db_id)
            .with_version(DB_VERSION)
            .with_table::<HDAccountTable>()
            .build()
            .await?;
        Ok(HDWalletDb { inner })
    }
}

/// The set-aside store of the HD accounts (see [`HDAccountSetAsideTable`]). One instance per context, like
/// [`HDWalletDb`]: a database is open once per name in the process.
pub struct HDWalletSetAsideDb {
    inner: IndexedDb,
}

#[async_trait]
impl DbInstance for HDWalletSetAsideDb {
    fn db_name() -> &'static str { SET_ASIDE_DB_NAME }

    async fn init(db_id: DbIdentifier) -> InitDbResult<Self> {
        let inner = IndexedDbBuilder::new(db_id)
            .with_version(SET_ASIDE_DB_VERSION)
            .with_table::<HDAccountSetAsideTable>()
            .build()
            .await?;
        Ok(HDWalletSetAsideDb { inner })
    }
}

/// The wrapper over the [`CoinsContext::hd_wallet_db`] and [`CoinsContext::hd_wallet_set_aside_db`] weak pointers.
pub struct HDWalletIndexedDbStorage {
    db: WeakDb<HDWalletDb>,
    set_aside_db: WeakDb<HDWalletSetAsideDb>,
}

#[async_trait]
impl HDWalletStorageInternalOps for HDWalletIndexedDbStorage {
    async fn init(ctx: &MmArc) -> HDWalletStorageResult<Self>
    where
        Self: Sized,
    {
        let coins_ctx = CoinsContext::from_ctx(ctx).map_to_mm(HDWalletStorageError::Internal)?;
        let db = SharedDb::downgrade(&coins_ctx.hd_wallet_db);
        let set_aside_db = SharedDb::downgrade(&coins_ctx.hd_wallet_set_aside_db);
        Ok(HDWalletIndexedDbStorage { db, set_aside_db })
    }

    async fn load_accounts(&self, wallet_id: HDWalletId) -> HDWalletStorageResult<Vec<HDAccountStorageItem>> {
        let shared_db = self.get_shared_db()?;
        let locked_db = Self::lock_db(&shared_db).await?;

        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountTable>().await.map_mm_err()?;

        // Use the cursor to find items with by the specified `wallet_id`.
        let accounts = table
            .open_cursor("wallet_id")
            .await
            .map_mm_err()?
            .only("coin", wallet_id.coin)
            .map_mm_err()?
            .only("mm2_rmd160", wallet_id.mm2_rmd160)
            .map_mm_err()?
            .only("hd_wallet_rmd160", wallet_id.hd_wallet_rmd160)
            .map_mm_err()?
            .collect()
            .await
            .map_mm_err()?
            .into_iter()
            .map(|(_item_id, item)| HDAccountStorageItem::from(item))
            .collect();
        Ok(accounts)
    }

    async fn load_account(
        &self,
        wallet_id: HDWalletId,
        account_id: u32,
    ) -> HDWalletStorageResult<Option<HDAccountStorageItem>> {
        let shared_db = self.get_shared_db()?;
        let locked_db = Self::lock_db(&shared_db).await?;

        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountTable>().await.map_mm_err()?;

        let maybe_account = Self::find_account(&table, wallet_id, account_id).await?;
        match maybe_account {
            Some((_account_item_id, account_item)) => Ok(Some(HDAccountStorageItem::from(account_item))),
            None => Ok(None),
        }
    }

    async fn update_external_addresses_number(
        &self,
        wallet_id: HDWalletId,
        account_id: u32,
        new_external_addresses_number: u32,
    ) -> HDWalletStorageResult<()> {
        self.update_account(wallet_id, account_id, |account| {
            account.external_addresses_number = new_external_addresses_number;
        })
        .await
    }

    async fn update_internal_addresses_number(
        &self,
        wallet_id: HDWalletId,
        account_id: u32,
        new_internal_addresses_number: u32,
    ) -> HDWalletStorageResult<()> {
        self.update_account(wallet_id, account_id, |account| {
            account.internal_addresses_number = new_internal_addresses_number;
        })
        .await
    }

    async fn upload_new_account(
        &self,
        wallet_id: HDWalletId,
        account: HDAccountStorageItem,
    ) -> HDWalletStorageResult<()> {
        let shared_db = self.get_shared_db()?;
        let locked_db = Self::lock_db(&shared_db).await?;

        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountTable>().await.map_mm_err()?;

        let new_account = HDAccountTable::new(wallet_id, account);
        table
            .add_item(&new_account)
            .await
            .map(|_| ())
            .mm_err(HDWalletStorageError::from)
    }

    async fn remove_account(&self, wallet_id: HDWalletId, account_id: u32) -> HDWalletStorageResult<()> {
        let shared_db = self.get_shared_db()?;
        let locked_db = Self::lock_db(&shared_db).await?;

        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountTable>().await.map_mm_err()?;

        // An account the storage does not hold is not an error.
        if let Some((account_item_id, _account)) = Self::find_account(&table, wallet_id, account_id).await? {
            table.delete_item(account_item_id).await.map_mm_err()?;
        }
        Ok(())
    }

    async fn clear_accounts(&self, wallet_id: HDWalletId) -> HDWalletStorageResult<()> {
        let shared_db = self.get_shared_db()?;
        let locked_db = Self::lock_db(&shared_db).await?;

        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountTable>().await.map_mm_err()?;

        // Use the cursor to find item ids with by the specified `wallet_id`.
        let item_ids = table
            .open_cursor("wallet_id")
            .await
            .map_mm_err()?
            .only("coin", wallet_id.coin)
            .map_mm_err()?
            .only("mm2_rmd160", wallet_id.mm2_rmd160)
            .map_mm_err()?
            .only("hd_wallet_rmd160", wallet_id.hd_wallet_rmd160)
            .map_mm_err()?
            .collect()
            .await
            .map_mm_err()?
            .into_iter()
            .map(|(item_id, _item)| item_id);

        // Delete accounts by `item_ids`.
        for account_item_id in item_ids {
            table.delete_item(account_item_id).await.map_mm_err()?;
        }

        Ok(())
    }

    async fn load_set_aside_accounts(&self, wallet_id: HDWalletId) -> HDWalletStorageResult<Vec<HDAccountStorageItem>> {
        let shared_db = self.get_shared_set_aside_db()?;
        let locked_db = Self::lock_set_aside_db(&shared_db).await?;

        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountSetAsideTable>().await.map_mm_err()?;

        let accounts = table
            .open_cursor("wallet_id")
            .await
            .map_mm_err()?
            .only("coin", wallet_id.coin)
            .map_mm_err()?
            .only("mm2_rmd160", wallet_id.mm2_rmd160)
            .map_mm_err()?
            .only("hd_wallet_rmd160", wallet_id.hd_wallet_rmd160)
            .map_mm_err()?
            .collect()
            .await
            .map_mm_err()?
            .into_iter()
            .map(|(_item_id, item)| HDAccountStorageItem::from(item.0))
            .collect();
        Ok(accounts)
    }

    async fn set_aside_account(
        &self,
        wallet_id: HDWalletId,
        account: HDAccountStorageItem,
    ) -> HDWalletStorageResult<()> {
        // The write: a row with the same key is replaced, so that the newer counters win. It completes before the
        // delete below starts; an interruption between the two leaves the row in both stores, never in neither.
        {
            let shared_db = self.get_shared_set_aside_db()?;
            let locked_db = Self::lock_set_aside_db(&shared_db).await?;
            let transaction = locked_db.inner.transaction().await.map_mm_err()?;
            {
                let table = transaction.table::<HDAccountSetAsideTable>().await.map_mm_err()?;
                let row = HDAccountSetAsideTable(HDAccountTable::new(wallet_id.clone(), account.clone()));
                match Self::find_set_aside_account(&table, &wallet_id, &account).await? {
                    Some(item_id) => table.replace_item(item_id, &row).await.map_mm_err()?,
                    None => table.add_item(&row).await.map_mm_err()?,
                };
            }
            transaction.wait_for_complete().await.map_mm_err()?;
        }

        // The delete: the row of `hd_account` with that index and that key.
        let shared_db = self.get_shared_db()?;
        let locked_db = Self::lock_db(&shared_db).await?;
        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountTable>().await.map_mm_err()?;
        if let Some((item_id, stored)) = Self::find_account(&table, wallet_id, account.account_id).await? {
            if stored.account_xpub == account.account_xpub {
                table.delete_item(item_id).await.map_mm_err()?;
            }
        }
        Ok(())
    }

    async fn remove_set_aside_account(
        &self,
        wallet_id: HDWalletId,
        account: HDAccountStorageItem,
    ) -> HDWalletStorageResult<()> {
        let shared_db = self.get_shared_set_aside_db()?;
        let locked_db = Self::lock_set_aside_db(&shared_db).await?;
        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountSetAsideTable>().await.map_mm_err()?;
        if let Some(item_id) = Self::find_set_aside_account(&table, &wallet_id, &account).await? {
            table.delete_item(item_id).await.map_mm_err()?;
        }
        Ok(())
    }

    async fn bring_back_account(
        &self,
        wallet_id: HDWalletId,
        account: HDAccountStorageItem,
    ) -> HDWalletStorageResult<bool> {
        // The write. The unique multi-index `wallet_account_id` refuses a second row of an index; that refusal is a
        // skip. It completes before the delete below starts.
        {
            let shared_db = self.get_shared_db()?;
            let locked_db = Self::lock_db(&shared_db).await?;
            let transaction = locked_db.inner.transaction().await.map_mm_err()?;
            let added = {
                let table = transaction.table::<HDAccountTable>().await.map_mm_err()?;
                table
                    .add_item(&HDAccountTable::new(wallet_id.clone(), account.clone()))
                    .await
            };
            match added {
                Ok(_item_id) => transaction.wait_for_complete().await.map_mm_err()?,
                Err(refused) => {
                    // The failed request aborted that transaction; a new one tells whether the index was held.
                    drop(transaction);
                    let transaction = locked_db.inner.transaction().await.map_mm_err()?;
                    let table = transaction.table::<HDAccountTable>().await.map_mm_err()?;
                    let is_held = Self::find_account(&table, wallet_id.clone(), account.account_id)
                        .await?
                        .is_some();
                    if is_held {
                        return Ok(false);
                    }
                    return Err(refused).map_mm_err();
                },
            }
        }

        // The delete: the set-aside row with that index and that key.
        let shared_db = self.get_shared_set_aside_db()?;
        let locked_db = Self::lock_set_aside_db(&shared_db).await?;
        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountSetAsideTable>().await.map_mm_err()?;
        if let Some(item_id) = Self::find_set_aside_account(&table, &wallet_id, &account).await? {
            table.delete_item(item_id).await.map_mm_err()?;
        }
        Ok(true)
    }
}

impl HDWalletIndexedDbStorage {
    fn get_shared_db(&self) -> HDWalletStorageResult<SharedDb<HDWalletDb>> {
        self.db
            .upgrade()
            .or_mm_err(|| HDWalletStorageError::Internal("'HDWalletIndexedDbStorage::db' doesn't exist".to_owned()))
    }

    async fn lock_db(db: &SharedDb<HDWalletDb>) -> HDWalletStorageResult<HDWalletDbLocked<'_>> {
        db.get_or_initialize().await.mm_err(HDWalletStorageError::from)
    }

    fn get_shared_set_aside_db(&self) -> HDWalletStorageResult<SharedDb<HDWalletSetAsideDb>> {
        self.set_aside_db.upgrade().or_mm_err(|| {
            HDWalletStorageError::Internal("'HDWalletIndexedDbStorage::set_aside_db' doesn't exist".to_owned())
        })
    }

    async fn lock_set_aside_db(
        db: &SharedDb<HDWalletSetAsideDb>,
    ) -> HDWalletStorageResult<HDWalletSetAsideDbLocked<'_>> {
        db.get_or_initialize().await.mm_err(HDWalletStorageError::from)
    }

    /// The set-aside row of the wallet with the index and the key of `account`.
    async fn find_set_aside_account<'a>(
        table: &DbTable<'a, HDAccountSetAsideTable>,
        wallet_id: &HDWalletId,
        account: &HDAccountStorageItem,
    ) -> HDWalletStorageResult<Option<ItemId>> {
        let rows = table
            .open_cursor("wallet_account_key")
            .await
            .map_mm_err()?
            .only("coin", wallet_id.coin.clone())
            .map_mm_err()?
            .only("mm2_rmd160", wallet_id.mm2_rmd160.clone())
            .map_mm_err()?
            .only("hd_wallet_rmd160", wallet_id.hd_wallet_rmd160.clone())
            .map_mm_err()?
            .only("account_id", account.account_id)
            .map_mm_err()?
            .only("account_xpub", account.account_xpub.clone())
            .map_mm_err()?
            .collect()
            .await
            .map_mm_err()?;

        if rows.len() > 1 {
            let error = DbTransactionError::MultipleItemsByUniqueIndex {
                index: "wallet_account_key".to_owned(),
                got_items: rows.len(),
            };
            return MmError::err(HDWalletStorageError::ErrorLoading(error.to_string()));
        }
        Ok(rows.into_iter().next().map(|(item_id, _row)| item_id))
    }

    async fn find_account<'a>(
        table: &DbTable<'a, HDAccountTable>,
        wallet_id: HDWalletId,
        account_id: u32,
    ) -> HDWalletStorageResult<Option<(ItemId, HDAccountTable)>> {
        // Use the cursor to find an item with the specified `wallet_id` and `account_id`.
        let accounts = table
            .open_cursor("wallet_account_id")
            .await
            .map_mm_err()?
            .only("coin", wallet_id.coin)
            .map_mm_err()?
            .only("mm2_rmd160", wallet_id.mm2_rmd160)
            .map_mm_err()?
            .only("hd_wallet_rmd160", wallet_id.hd_wallet_rmd160)
            .map_mm_err()?
            .only("account_id", account_id)
            .map_mm_err()?
            .collect()
            .await
            .map_mm_err()?;

        if accounts.len() > 1 {
            let error = DbTransactionError::MultipleItemsByUniqueIndex {
                index: "wallet_account_id".to_owned(),
                got_items: accounts.len(),
            };
            return MmError::err(HDWalletStorageError::ErrorLoading(error.to_string()));
        }
        Ok(accounts.into_iter().next())
    }

    async fn update_account<F>(&self, wallet_id: HDWalletId, account_id: u32, f: F) -> HDWalletStorageResult<()>
    where
        F: FnOnce(&mut HDAccountTable),
    {
        let shared_db = self.get_shared_db()?;
        let locked_db = Self::lock_db(&shared_db).await?;

        let transaction = locked_db.inner.transaction().await.map_mm_err()?;
        let table = transaction.table::<HDAccountTable>().await.map_mm_err()?;

        let (account_item_id, mut account) = Self::find_account(&table, wallet_id.clone(), account_id)
            .await?
            .or_mm_err(|| HDWalletStorageError::HDAccountNotFound { wallet_id, account_id })?;

        // Apply `f` to `account` and upload the changes to the storage.
        f(&mut account);
        table
            .replace_item(account_item_id, &account)
            .await
            .map(|_| ())
            .mm_err(HDWalletStorageError::from)
    }
}

/// This function is used in `hd_wallet_storage::tests`.
#[cfg(test)]
pub(super) async fn get_all_storage_items(ctx: &MmArc) -> Vec<HDAccountStorageItem> {
    let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
    let db = coins_ctx.hd_wallet_db.get_or_initialize().await.unwrap();
    let transaction = db.inner.transaction().await.unwrap();
    let table = transaction.table::<HDAccountTable>().await.unwrap();
    table
        .get_all_items()
        .await
        .expect("Error getting items")
        .into_iter()
        .map(|(_item_id, item)| HDAccountStorageItem::from(item))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use primitives::hash::H160;
    use wasm_bindgen_test::*;

    /// An older build still opens `hd_wallet` at version 1 with its one table after this build used both stores: the
    /// set-aside rows live in a database of their own, and the version of `hd_wallet` is unchanged.
    #[wasm_bindgen_test]
    async fn test_an_older_build_still_opens_hd_wallet_at_version_1() {
        assert_eq!(DB_VERSION, 1);
        assert_ne!(HDWalletSetAsideDb::db_name(), HDWalletDb::db_name());

        let ctx = MmCtxBuilder::new().with_test_db_namespace().into_mm_arc();
        let storage = HDWalletIndexedDbStorage::init(&ctx).await.expect("!init");
        let rmd160 = H160::from("0000000000000000000000000000000000000001");
        let wallet_id = HDWalletId::new("DOC".to_owned(), &rmd160, &rmd160);
        let account = HDAccountStorageItem {
            account_id: 0,
            account_xpub: "xpub6DEHSksajpRPM59RPw7Eg6PKdU7E2ehxJWtYdrfQ6JFmMGBsrR6jA78ANCLgzKYm4s5UqQ4ydLEYPbh3TRVvn5oAZVtWfi4qJLMntpZ8uGJ".to_owned(),
            external_addresses_number: 1,
            internal_addresses_number: 0,
        };
        storage
            .upload_new_account(wallet_id.clone(), account.clone())
            .await
            .expect("!upload_new_account");
        storage
            .set_aside_account(wallet_id.clone(), account)
            .await
            .expect("!set_aside_account");
        assert!(storage
            .load_accounts(wallet_id)
            .await
            .expect("!load_accounts")
            .is_empty());

        // A database is open once per name in this process: this build closes its connections first.
        let db_id = DbIdentifier::new::<HDWalletDb>(ctx.db_namespace, *ctx.rmd160());
        drop(storage);
        drop(ctx);
        IndexedDbBuilder::new(db_id)
            .with_version(1)
            .with_table::<HDAccountTable>()
            .build()
            .await
            .expect("an older build opens hd_wallet at version 1");
    }
}
