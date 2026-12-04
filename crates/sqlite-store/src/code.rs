//! Persists the code registry and the code tree.
//!
//! The code registry holds the MAST forests in the `code_mast_forests` table and the procedure
//! roots of each forest in the `code_procedures` table.

use std::sync::Arc;
use std::vec::Vec;

use miden_client_core::errors::StoreError;
use miden_protocol::MastForest;
use miden_protocol::block::code_tree::{CodeTreeRoot, CodeWitness};
use miden_protocol::code::ProcedureRoot;
use miden_protocol::utils::serde::{Deserializable, Serializable};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::SqliteStore;
use crate::forest::{ScopedCodeForest, SqliteForestBackend};
use crate::sql_error::SqlResultExt;

impl SqliteStore {
    /// Returns a witness that proves the presence or absence of the procedure in the code tree.
    pub(crate) fn query_procedure_witness(
        conn: &mut Connection,
        procedure_root: ProcedureRoot,
    ) -> Result<CodeWitness, StoreError> {
        let tx = conn.transaction().into_store_error()?;
        let forest = ScopedCodeForest::new(SqliteForestBackend::new(&tx))?;
        forest.get_procedure_witness(procedure_root)
    }

    /// Returns the root of the code tree.
    pub(crate) fn query_code_tree_root(conn: &mut Connection) -> Result<CodeTreeRoot, StoreError> {
        let tx = conn.transaction().into_store_error()?;
        let forest = ScopedCodeForest::new(SqliteForestBackend::new(&tx))?;
        Ok(forest.code_tree_root())
    }

    /// Adds the procedures of the MAST forests to the code registry and to the code tree, in the
    /// transaction `tx`.
    pub(crate) fn write_procedures(
        tx: &Transaction<'_>,
        procedures: &[Arc<MastForest>],
    ) -> Result<(), StoreError> {
        let procedure_roots: Vec<ProcedureRoot> = procedures
            .iter()
            .flat_map(|procedure| procedure.local_procedure_digests())
            .map(ProcedureRoot::from_raw)
            .collect();
        if procedure_roots.is_empty() {
            return Ok(());
        }

        let mut code_smt_forest = ScopedCodeForest::new(SqliteForestBackend::new(tx))?;
        code_smt_forest.insert_procedure_roots(&procedure_roots)?;

        let mut insert_forest = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO code_mast_forests (commitment, mast) VALUES (?1, ?2)",
            )
            .into_store_error()?;
        let mut insert_procedure = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO code_procedures (procedure_root, commitment) \
                 VALUES (?1, ?2)",
            )
            .into_store_error()?;
        for mast in procedures {
            let mut procedure_roots = mast.local_procedure_digests().peekable();
            if procedure_roots.peek().is_none() {
                continue;
            }

            let commitment = mast.commitment();
            insert_forest
                .execute(params![commitment.as_bytes(), mast.to_bytes()])
                .into_store_error()?;
            for procedure_root in procedure_roots {
                insert_procedure
                    .execute(params![procedure_root.as_bytes(), commitment.as_bytes()])
                    .into_store_error()?;
            }
        }
        Ok(())
    }

    /// Returns the MAST forest that holds the procedure.
    pub(crate) fn query_procedure(
        conn: &Connection,
        procedure_root: ProcedureRoot,
    ) -> Result<Option<Arc<MastForest>>, StoreError> {
        const QUERY: &str = "SELECT f.mast FROM code_procedures p \
             JOIN code_mast_forests f ON f.commitment = p.commitment \
             WHERE p.procedure_root = ?1";

        let mast: Option<Vec<u8>> = conn
            .prepare_cached(QUERY)
            .into_store_error()?
            .query_row([procedure_root.as_word().as_bytes()], |row| row.get(0))
            .optional()
            .into_store_error()?;
        let Some(mast) = mast else {
            return Ok(None);
        };

        Ok(Some(Arc::new(MastForest::read_from_bytes(&mast)?)))
    }
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::vec::Vec;

    use miden_client_core::store::Store;
    use miden_protocol::block::code_tree::CodeTree;
    use miden_protocol::{ProtocolLib, Word};
    use miden_standards::StandardsLib;

    use super::*;
    use crate::tests::create_test_store;

    fn procedure_roots_of(procedure: &MastForest) -> BTreeSet<ProcedureRoot> {
        procedure.local_procedure_digests().map(ProcedureRoot::from_raw).collect()
    }

    fn absent_procedure_root() -> ProcedureRoot {
        ProcedureRoot::from_raw(Word::from([1u32, 2, 3, 4]))
    }

    async fn row_counts(store: &SqliteStore) -> (u64, u64) {
        store
            .interact_with_connection(|conn| {
                let count = |table: &str| -> Result<u64, StoreError> {
                    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| row.get(0))
                        .into_store_error()
                };
                Ok((count("code_mast_forests")?, count("code_procedures")?))
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn added_procedures_can_be_read_back() {
        let store = create_test_store().await;
        let protocol = ProtocolLib::default().mast_forest().clone();

        store.insert_procedures(vec![protocol.clone()]).await.unwrap();

        for procedure_root in procedure_roots_of(&protocol) {
            let stored = store.get_procedure(procedure_root).await.unwrap().unwrap();
            assert_eq!(stored.commitment(), protocol.commitment());
        }
        assert!(store.get_procedure(absent_procedure_root()).await.unwrap().is_none());
    }

    /// The code tree must have the same root and witnesses as the protocol's code tree with the
    /// same procedures, since both are checked against the block header.
    #[tokio::test]
    async fn code_tree_matches_protocol_code_tree() {
        let store = create_test_store().await;
        let protocol = ProtocolLib::default().mast_forest().clone();
        let standards = StandardsLib::default().mast_forest().clone();

        store.insert_procedures(vec![protocol.clone()]).await.unwrap();
        store.insert_procedures(vec![standards.clone()]).await.unwrap();

        let roots: BTreeSet<_> = procedure_roots_of(&protocol)
            .union(&procedure_roots_of(&standards))
            .copied()
            .collect();
        let code_tree = CodeTree::with_entries(roots.iter().copied()).unwrap();
        assert_eq!(store.get_code_tree_root().await.unwrap(), code_tree.root());

        let present = *roots.first().unwrap();
        for procedure_root in [present, absent_procedure_root()] {
            let witness = store.get_procedure_witness(procedure_root).await.unwrap();
            assert_eq!(witness, code_tree.open(&procedure_root));
        }
    }

    /// A procedure that two forests share stays bound to the forest that was added first.
    #[tokio::test]
    async fn shared_procedure_keeps_the_first_forest() {
        let protocol = ProtocolLib::default().mast_forest().clone();
        let standards = StandardsLib::default().mast_forest().clone();
        let shared_roots: Vec<ProcedureRoot> = procedure_roots_of(&protocol)
            .intersection(&procedure_roots_of(&standards))
            .copied()
            .collect();
        assert!(!shared_roots.is_empty(), "the forests must share a procedure");

        for (first, second) in [(&protocol, &standards), (&standards, &protocol)] {
            let store = create_test_store().await;
            store.insert_procedures(vec![first.clone()]).await.unwrap();
            store.insert_procedures(vec![second.clone()]).await.unwrap();

            for procedure_root in &shared_roots {
                let stored = store.get_procedure(*procedure_root).await.unwrap().unwrap();
                assert_eq!(stored.commitment(), first.commitment());
            }
        }
    }

    #[tokio::test]
    async fn adding_the_same_procedure_twice_changes_nothing() {
        let store = create_test_store().await;
        let protocol = ProtocolLib::default().mast_forest().clone();

        store.insert_procedures(vec![protocol.clone()]).await.unwrap();
        let root = store.get_code_tree_root().await.unwrap();
        let counts = row_counts(&store).await;

        store.insert_procedures(vec![protocol]).await.unwrap();

        assert_eq!(store.get_code_tree_root().await.unwrap(), root);
        assert_eq!(row_counts(&store).await, counts);
    }

    /// The code tree and the registry change together: a failed registry insert also discards the
    /// code tree update.
    #[tokio::test]
    async fn failed_registry_insert_rolls_back_the_code_tree() {
        let store = create_test_store().await;
        let empty_root = store.get_code_tree_root().await.unwrap();
        let protocol = ProtocolLib::default().mast_forest().clone();

        // Drop the procedures table, so that the registry insert of `insert_procedures` fails after
        // the code tree update
        store
            .interact_with_connection(|conn| {
                conn.execute_batch("DROP TABLE code_procedures").into_store_error()
            })
            .await
            .unwrap();

        // Add a forest and check that it fails
        assert!(store.insert_procedures(vec![protocol]).await.is_err());

        // Check that the code tree did not change
        assert_eq!(store.get_code_tree_root().await.unwrap(), empty_root);
    }
}
