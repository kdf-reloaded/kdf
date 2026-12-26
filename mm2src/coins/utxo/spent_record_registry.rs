//! The registry of the recently-spent records that QTUM and its QRC20 tokens share (CRD ch.38 D38.6.4Q.4 status
//! note, items 1 to 5).
//!
//! One record per platform and address script. The registry owns none of them: it keeps a weak reference per key,
//! so a record lives as long as any instance holds it and ends with the last holder. The record's own lock is the
//! lock of the address.
//!
//! Lock order: the record's lock is a lock of the send path. It is never taken while the activation locks of the
//! instance, the build lock of the Electrum client registry or a map of either registry are held. The map here is a
//! plain mutex, touched only when an instance is built, and never held across an await.

use super::chain_room::{ChainPlaces, PendingChainPlaces};
use super::header_layout_fallback::HeaderReadPolicy;
use super::withdraw_expiry::WithdrawExpiry;
use super::RecentlySpentOutPoints;
use futures::lock::Mutex as AsyncMutex;
use keys::bytes::Bytes;
use std::sync::{Arc, Mutex, PoisonError, Weak};

type SharedRecord = Arc<AsyncMutex<RecentlySpentOutPoints>>;

/// The shared recently-spent records of a node, by weak reference.
#[derive(Default)]
pub struct SpentRecordRegistry {
    records: Mutex<Vec<(SpentRecordKey, Weak<AsyncMutex<RecentlySpentOutPoints>>)>>,
    /// The ledgers of the places reserved in the chain of unconfirmed transactions of each key (`chain_room`), kept
    /// the same way as the records.
    chain_places: Mutex<Vec<(SpentRecordKey, Weak<ChainPlaces>)>>,
}

/// The platform (a token's `protocol.protocol_data.platform`, QTUM's own ticker) and the script of the address the
/// record is bound to.
#[derive(Clone, Debug, PartialEq)]
struct SpentRecordKey {
    platform: String,
    script: Bytes,
}

impl SpentRecordRegistry {
    /// The live record of the key, or a new one bound to `script` whose block window (CRD ch.38 R38.5B.10 item 5) is
    /// read with `policy`, the header read policy of `platform`'s chain. A live record keeps the policy it was made
    /// with. The entries nobody holds are dropped.
    pub(crate) fn get_or_insert(&self, platform: &str, script: Bytes, policy: HeaderReadPolicy) -> SharedRecord {
        let key = SpentRecordKey {
            platform: platform.to_owned(),
            script,
        };
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        records.retain(|(_, record)| record.strong_count() > 0);
        if let Some(record) = records
            .iter()
            .find(|(known, _)| known == &key)
            .and_then(|(_, record)| record.upgrade())
        {
            return record;
        }
        let mut record = RecentlySpentOutPoints::new(key.script.clone());
        record.withdraw_expiry = WithdrawExpiry::shared(policy);
        let record = Arc::new(AsyncMutex::new(record));
        records.push((key, Arc::downgrade(&record)));
        record
    }

    /// The live ledger of reserved chain places of the key, or a new one that takes the start-up entries of
    /// `pending`. The entries nobody holds are dropped.
    pub(crate) fn chain_places(
        &self,
        platform: &str,
        script: Bytes,
        pending: &Arc<PendingChainPlaces>,
    ) -> Arc<ChainPlaces> {
        let key = SpentRecordKey {
            platform: platform.to_owned(),
            script,
        };
        let mut ledgers = self.chain_places.lock().unwrap_or_else(PoisonError::into_inner);
        ledgers.retain(|(_, ledger)| ledger.strong_count() > 0);
        if let Some(ledger) = ledgers
            .iter()
            .find(|(known, _)| known == &key)
            .and_then(|(_, ledger)| ledger.upgrade())
        {
            return ledger;
        }
        let ledger = Arc::new(ChainPlaces::with_pending(pending.clone()));
        ledgers.push((key, Arc::downgrade(&ledger)));
        ledger
    }

    /// How many records are alive; the entries nobody holds are dropped first.
    #[cfg(test)]
    pub(crate) fn live_records(&self) -> usize {
        let mut records = self.records.lock().unwrap_or_else(PoisonError::into_inner);
        records.retain(|(_, record)| record.strong_count() > 0);
        records.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(byte: u8) -> Bytes { Bytes::from(vec![byte; 25]) }

    #[test]
    fn one_record_per_platform_and_script() {
        let registry = SpentRecordRegistry::default();
        let qtum = registry.get_or_insert("QTUM", script(1), HeaderReadPolicy::standard());
        let token = registry.get_or_insert("QTUM", script(1), HeaderReadPolicy::standard());
        assert!(Arc::ptr_eq(&qtum, &token), "same platform and script: one record");

        let other_address = registry.get_or_insert("QTUM", script(2), HeaderReadPolicy::standard());
        assert!(!Arc::ptr_eq(&qtum, &other_address), "another script: another record");

        let other_platform = registry.get_or_insert("tQTUM", script(1), HeaderReadPolicy::standard());
        assert!(!Arc::ptr_eq(&qtum, &other_platform), "another platform: another record");

        let empty = registry.get_or_insert("QTUM", Bytes::new(), HeaderReadPolicy::standard());
        assert!(
            !Arc::ptr_eq(&qtum, &empty),
            "the empty (Trezor) script keeps its own record"
        );
        assert_eq!(registry.live_records(), 4);
    }

    /// D38.6.4Q.4 status note, item 1, under an HD login: QTUM's enabled address and the tokens' internal-key address are
    /// different scripts, so two records; a QTUM activated with `priv_key_policy` `IguanaPrivKey` builds its record
    /// for the internal-key address too, so it shares the tokens' record. (The builder gives every instance the script
    /// of the address it activates; this pins what the registry does with those scripts.)
    #[test]
    fn hd_enabled_address_and_internal_key_address_get_two_records_and_an_iguana_qtum_shares_the_tokens() {
        let registry = SpentRecordRegistry::default();
        let (hd_enabled_address, internal_key_address) = (script(10), script(20));
        let qtum_hd = registry.get_or_insert("QTUM", hd_enabled_address, HeaderReadPolicy::standard());
        let token_a = registry.get_or_insert("QTUM", internal_key_address.clone(), HeaderReadPolicy::standard());
        let token_b = registry.get_or_insert("QTUM", internal_key_address.clone(), HeaderReadPolicy::standard());
        let qtum_iguana = registry.get_or_insert("QTUM", internal_key_address, HeaderReadPolicy::standard());
        assert!(!Arc::ptr_eq(&qtum_hd, &token_a));
        assert!(Arc::ptr_eq(&token_a, &token_b));
        assert!(Arc::ptr_eq(&token_a, &qtum_iguana));
        assert_eq!(registry.live_records(), 2);
    }

    /// QTUM and its tokens on one address share one ledger of reserved chain places; another address or another
    /// platform has its own.
    #[test]
    fn one_ledger_of_chain_places_per_platform_and_script() {
        let registry = SpentRecordRegistry::default();
        let pending = Arc::new(PendingChainPlaces::default());
        let qtum = registry.chain_places("QTUM", script(1), &pending);
        let token = registry.chain_places("QTUM", script(1), &pending);
        assert!(Arc::ptr_eq(&qtum, &token));
        assert!(!Arc::ptr_eq(&qtum, &registry.chain_places("QTUM", script(2), &pending)));
        assert!(!Arc::ptr_eq(
            &qtum,
            &registry.chain_places("tQTUM", script(1), &pending)
        ));
        qtum.reserve([7; 16], "QTUM", 2);
        assert_eq!(
            token.reserved(),
            2,
            "a place reserved through QTUM is one of the token too"
        );
    }

    /// A new record reads its block window with the platform's policy it was made with; an instance that joins the live
    /// record later does not replace it (CRD ch.38 R38.5B.10 item 5).
    #[test]
    fn a_live_record_keeps_the_platform_policy_it_was_made_with() {
        use chain::header_layouts;

        let registry = SpentRecordRegistry::default();
        let first = registry.get_or_insert("QTUM", script(1), HeaderReadPolicy::with_layout(header_layouts::QTUM));
        let joined = registry.get_or_insert(
            "QTUM",
            script(1),
            HeaderReadPolicy::with_layout(header_layouts::RIECOIN),
        );
        assert!(Arc::ptr_eq(&first, &joined));
        // A token's entry that pins another layout does not change what the record reads with.
        let params = crate::UtxoActivationParams::from_legacy_req(&serde_json::json!({ "method": "enable" })).unwrap();
        let token_entry = serde_json::json!({"coin": "TKN", "protocol": {"type": "QRC20", "header_layout": "riecoin"}});
        let token_conf = crate::utxo::utxo_builder::UtxoConfBuilder::new(&token_entry, &params, "TKN")
            .build()
            .unwrap();
        let record = common::block_on(joined.lock());
        assert_eq!(
            record.withdraw_expiry.read_policy(&token_conf).layout(),
            header_layouts::QTUM
        );
    }

    #[test]
    fn the_last_holder_ends_the_record() {
        let registry = SpentRecordRegistry::default();
        let first = registry.get_or_insert("QTUM", script(1), HeaderReadPolicy::standard());
        let second = registry.get_or_insert("QTUM", script(1), HeaderReadPolicy::standard());
        drop(first);
        assert_eq!(registry.live_records(), 1, "one holder is left");
        drop(second);
        assert_eq!(registry.live_records(), 0, "the last holder ended the record");
        // Enabling again starts empty and bound to the script.
        let fresh = registry.get_or_insert("QTUM", script(1), HeaderReadPolicy::standard());
        assert_eq!(registry.live_records(), 1);
        drop(fresh);
    }
}
