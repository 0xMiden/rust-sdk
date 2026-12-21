#![allow(clippy::items_after_statements)]

use std::collections::BTreeSet;
use std::vec::Vec;

use miden_client_core::errors::StoreError;
use miden_client_core::sync::{
    NoteTagRecord,
    NoteTagSource,
    PublicAccountUpdate,
    StateSyncUpdate,
    TransactionUpdates,
};
use miden_protocol::account::AccountId;
use miden_protocol::address::Address;
use miden_protocol::block::BlockNumber;
use miden_protocol::note::NoteTag;
use miden_protocol::utils::serde::Deserializable;
use rusqlite::{Connection, Transaction, params};

use super::SqliteStore;
use crate::forest::{ScopedAccountForest, SqliteForestBackend};
use crate::note::apply_note_updates_tx;
use crate::settings::protocol_config_key;
use crate::sql_error::SqlResultExt;
use crate::transaction::{remove_transaction_account_updates, upsert_transaction_record};
use crate::{insert_sql, proto, subst, with_write_tx};

impl SqliteStore {
    pub(crate) fn get_note_tags(conn: &mut Connection) -> Result<Vec<NoteTagRecord>, StoreError> {
        const QUERY: &str = "SELECT tag, source FROM tags";

        conn.prepare_cached(QUERY)
            .into_store_error()?
            .query_map([], |row| Ok((row.get("tag")?, row.get("source")?)))
            .expect("no binding parameters used in query")
            .map(|result| {
                let (tag, source): (Vec<u8>, Vec<u8>) = result.into_store_error()?;
                let tag = <[u8; 4]>::try_from(tag.as_slice()).map_err(|_| {
                    StoreError::ParsingError(format!(
                        "stored note tag has {} bytes, not 4",
                        tag.len()
                    ))
                })?;
                Ok(NoteTagRecord {
                    tag: NoteTag::from(u32::from_le_bytes(tag)),
                    source: proto::decode_unchecked(&source)?,
                })
            })
            .collect::<Result<Vec<NoteTagRecord>, _>>()
    }

    /// Returns the note tags of the native accounts, derived from their addresses. Two addresses of
    /// one account with the same tag give one record.
    pub(crate) fn get_account_note_tags(
        conn: &mut Connection,
    ) -> Result<Vec<NoteTagRecord>, StoreError> {
        const QUERY: &str = "SELECT addresses.address, addresses.account_id FROM addresses \
             JOIN latest_account_headers ON latest_account_headers.id = addresses.account_id \
             WHERE latest_account_headers.watched = FALSE";

        let tags = conn
            .prepare_cached(QUERY)
            .into_store_error()?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("no binding parameters used in query")
            .map(|result| {
                let (address, account_id): (Vec<u8>, Vec<u8>) = result.into_store_error()?;
                let address = Address::read_from_bytes(&address)?;
                let account_id = AccountId::read_from_bytes(&account_id)?;
                Ok((address.to_note_tag(), account_id))
            })
            .collect::<Result<BTreeSet<(NoteTag, AccountId)>, StoreError>>()?;

        Ok(tags
            .into_iter()
            .map(|(tag, account_id)| NoteTagRecord::with_account_source(tag, account_id))
            .collect())
    }

    /// Returns the stored tags and the account tags as one set.
    pub(crate) fn get_unique_note_tags(
        conn: &mut Connection,
    ) -> Result<BTreeSet<NoteTag>, StoreError> {
        let mut tags: BTreeSet<NoteTag> =
            Self::get_note_tags(conn)?.into_iter().map(|record| record.tag).collect();
        tags.extend(Self::get_account_note_tags(conn)?.into_iter().map(|record| record.tag));
        Ok(tags)
    }

    pub(super) fn add_note_tag(
        conn: &mut Connection,
        tag: NoteTagRecord,
    ) -> Result<bool, StoreError> {
        with_write_tx(conn, |tx| add_note_tag_tx(tx, &tag))
    }

    pub(super) fn remove_note_tag(
        conn: &mut Connection,
        tag: NoteTagRecord,
    ) -> Result<usize, StoreError> {
        with_write_tx(conn, |tx| remove_note_tag_tx(tx, tag))
    }

    pub(super) fn get_sync_height(conn: &mut Connection) -> Result<BlockNumber, StoreError> {
        query_sync_height(conn)
    }

    pub(super) fn apply_state_sync(
        conn: &mut Connection,
        state_sync_update: StateSyncUpdate,
    ) -> Result<(), StoreError> {
        let (
            block_num,
            partial_blockchain_updates,
            note_updates,
            transaction_updates,
            account_updates,
            protocol_config,
            code_registry_update,
        ) = state_sync_update.into_parts();

        with_write_tx(conn, |db_tx| {
            let mut smt_forest = ScopedAccountForest::new(SqliteForestBackend::new(db_tx))?;
            // Insert the chain anchor (block number and peaks) only if moving forward.
            let new_peaks_bytes = proto::encode_mmr_peaks(&partial_blockchain_updates.new_peaks);
            const CHAIN_ANCHOR_QUERY: &str = "\
                INSERT INTO chain_anchors (block_num, peaks) \
                SELECT ?1, ?2 \
                WHERE ?1 > (SELECT MAX(block_num) FROM chain_anchors)";
            db_tx
                .execute(CHAIN_ANCHOR_QUERY, params![block_num.as_u32(), new_peaks_bytes])
                .into_store_error()?;

            for (block_header, is_relevant) in
                partial_blockchain_updates.block_headers_to_store(block_num)
            {
                Self::insert_block_header_tx(db_tx, block_header, *is_relevant)?;
            }

            // Insert new authentication nodes (inner nodes of the PartialBlockchain)
            Self::insert_partial_blockchain_nodes_tx(
                db_tx,
                partial_blockchain_updates.new_authentication_nodes(),
            )?;

            // Update notes
            apply_note_updates_tx(db_tx, &note_updates)?;

            // Remove tags of input notes whose inclusion settled in this sync (committed, consumed
            // during catch-up, or invalidated): their tag no longer drives note sync. Metadata-less
            // records are skipped; their tag (if any) cannot be reconstructed.
            let tags_to_remove = note_updates
                .input_notes()
                .iter()
                .filter_map(|note_update| {
                    let note = note_update.inner();
                    if note.is_inclusion_pending() {
                        None
                    } else {
                        Some(NoteTagRecord {
                            tag: note.metadata()?.tag(),
                            source: NoteTagSource::Note(note.details_commitment()),
                        })
                    }
                })
                .collect::<Vec<_>>();

            for tag in tags_to_remove {
                remove_note_tag_tx(db_tx, tag)?;
            }

            Self::apply_transaction_updates(db_tx, &mut smt_forest, &transaction_updates)?;

            // Update public accounts on the db that have been updated onchain
            for update in account_updates.updated_public_accounts() {
                match update {
                    PublicAccountUpdate::Full(account) => {
                        Self::update_account_state(db_tx, &mut smt_forest, account)?;
                    },
                    PublicAccountUpdate::Patch { new_header, patch } => {
                        Self::apply_sync_account_patch(db_tx, &mut smt_forest, new_header, patch)?;
                    },
                }
            }

            for (account_id, digest) in account_updates.mismatched_private_accounts() {
                Self::lock_account_on_unexpected_commitment(db_tx, account_id, digest)?;
            }

            // Writes only land for accounts registered for witness prefetching; the rest are
            // no-ops, so the sync does not have to know which ones those are.
            for (account_id, witness) in account_updates.account_witnesses() {
                Self::update_account_witness_tx(db_tx, *account_id, witness)?;
            }

            if let Some(config) = &protocol_config {
                Self::set_client_config(
                    db_tx,
                    &protocol_config_key(config.to_commitment()),
                    config,
                )?;
            }

            if let Some(code_registry_update) = &code_registry_update {
                Self::write_procedures(
                    db_tx,
                    code_registry_update.code(),
                    code_registry_update.code_tree_root(),
                )?;
            }

            Ok(())
        })
    }

    /// Writes the transaction updates of a sync and the account changes that follow from them.
    pub(crate) fn apply_transaction_updates(
        db_tx: &Transaction<'_>,
        smt_forest: &mut ScopedAccountForest<'_, '_>,
        transaction_updates: &TransactionUpdates,
    ) -> Result<(), StoreError> {
        for transaction_record in transaction_updates
            .committed_transactions()
            .chain(transaction_updates.discarded_transactions())
            .chain(transaction_updates.stale_transactions())
        {
            upsert_transaction_record(db_tx, transaction_record)?;
        }

        Self::undo_account_state(db_tx, smt_forest, transaction_updates.undone_account_states())?;

        // Run this after the undo, so that each change finds the initial state of its transaction.
        for transaction_id in transaction_updates.reapplied_transactions() {
            let transaction = transaction_updates
                .committed_transactions()
                .find(|transaction| transaction.id == *transaction_id)
                .ok_or_else(|| {
                    StoreError::DatabaseError(format!(
                        "transaction {transaction_id} is marked for re-application but is not \
                         committed in this sync"
                    ))
                })?;
            Self::reapply_transaction_account_update(db_tx, smt_forest, transaction)?;
        }

        // A final transaction needs no saved account change.
        remove_transaction_account_updates(
            db_tx,
            transaction_updates
                .committed_transactions()
                .chain(transaction_updates.discarded_transactions())
                .map(|transaction| transaction.id),
        )
    }
}

/// Inserts the tag record, relying on the `(tag, source)` primary key for idempotency across
/// concurrent connections. Returns whether a new row was inserted.
///
/// Returns [`StoreError::AccountNoteTagNotStorable`] for a record with an account source. The store
/// derives these records from the addresses of the native accounts. No operation removes a stored
/// copy, so the client would track its tag forever.
pub(super) fn add_note_tag_tx(
    tx: &Transaction<'_>,
    tag: &NoteTagRecord,
) -> Result<bool, StoreError> {
    if let NoteTagSource::Account(account_id) = tag.source {
        return Err(StoreError::AccountNoteTagNotStorable(account_id));
    }

    const QUERY: &str = insert_sql!(tags { tag, source } | IGNORE);
    let inserted = tx
        .execute(QUERY, params![tag.tag.as_u32().to_le_bytes(), proto::encode(&tag.source)])
        .into_store_error()?;

    Ok(inserted > 0)
}

pub(super) fn remove_note_tag_tx(
    tx: &Transaction<'_>,
    tag: NoteTagRecord,
) -> Result<usize, StoreError> {
    const QUERY: &str = "DELETE FROM tags WHERE tag = ? AND source = ?";
    let removed_tags = tx
        .execute(QUERY, params![tag.tag.as_u32().to_le_bytes(), proto::encode(&tag.source)])
        .into_store_error()?;

    Ok(removed_tags)
}

/// Reads the sync height, which is the highest block number in the `chain_anchors` table.
///
/// The initial migration seeds the table, so an empty table is corruption and returns a
/// [`StoreError::QueryError`].
pub(crate) fn query_sync_height(conn: &Connection) -> Result<BlockNumber, StoreError> {
    const QUERY: &str = "SELECT block_num FROM chain_anchors ORDER BY block_num DESC LIMIT 1";
    conn.query_row(QUERY, [], |row| row.get::<_, u32>("block_num"))
        .into_store_error()
        .map(BlockNumber::from)
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use crate::SqliteStore;
    use crate::db_management::migration::SqliteMigrator;

    /// An empty chain anchors table is only reachable through corruption (the initial migration
    /// seeds it); it must surface as an error, not a panic.
    #[test]
    fn get_sync_height_errors_when_chain_anchors_are_missing() {
        let mut conn = Connection::open_in_memory().unwrap();
        SqliteMigrator::client().apply(&mut conn).unwrap();
        conn.execute("DELETE FROM chain_anchors", []).unwrap();

        let err = SqliteStore::get_sync_height(&mut conn).unwrap_err();
        assert!(matches!(err, miden_client_core::errors::StoreError::QueryError(_)));
    }
}
