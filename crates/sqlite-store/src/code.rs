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
    /// Returns witnesses that prove the presence or absence of each procedure in `procedure_roots`
    /// against the code tree with root `code_tree_root`.
    pub(crate) fn query_code_witnesses(
        conn: &mut Connection,
        code_tree_root: CodeTreeRoot,
        procedure_roots: &[ProcedureRoot],
    ) -> Result<Vec<CodeWitness>, StoreError> {
        let tx = conn.transaction().into_store_error()?;
        let forest = ScopedCodeForest::new(SqliteForestBackend::new(&tx))?;
        forest.get_code_witnesses(code_tree_root, procedure_roots)
    }

    /// Returns the root of the code tree.
    pub(crate) fn query_code_tree_root(conn: &mut Connection) -> Result<CodeTreeRoot, StoreError> {
        let tx = conn.transaction().into_store_error()?;
        let forest = ScopedCodeForest::new(SqliteForestBackend::new(&tx))?;
        Ok(forest.code_tree_root())
    }

    /// Adds the procedures of the MAST forests to the code registry and to the code tree in the
    /// transaction `tx`, and verifies that the updated code tree root equals `expected_root`.
    pub(crate) fn write_procedures(
        tx: &Transaction<'_>,
        procedures: &[Arc<MastForest>],
        expected_root: CodeTreeRoot,
    ) -> Result<(), StoreError> {
        let procedure_roots: Vec<ProcedureRoot> = procedures
            .iter()
            .flat_map(|procedure| procedure.local_procedure_digests())
            .map(ProcedureRoot::from_raw)
            .collect();

        let mut code_smt_forest = ScopedCodeForest::new(SqliteForestBackend::new(tx))?;
        code_smt_forest.insert_procedure_roots(&procedure_roots, expected_root)?;

        if procedure_roots.is_empty() {
            return Ok(());
        }

        let mut procedure_exists = tx
            .prepare_cached("SELECT 1 FROM code_procedures WHERE procedure_root = ?1")
            .into_store_error()?;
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
            // Skip forests whose procedures are all already registered so `code_mast_forests` does
            // not accumulate unreferenced blobs.
            let mut new_roots = Vec::new();
            for procedure_root in mast.local_procedure_digests() {
                if !procedure_exists.exists([procedure_root.as_bytes()]).into_store_error()? {
                    new_roots.push(procedure_root);
                }
            }
            if new_roots.is_empty() {
                continue;
            }

            let commitment = mast.commitment();
            insert_forest
                .execute(params![commitment.as_bytes(), mast.to_bytes()])
                .into_store_error()?;
            for procedure_root in new_roots {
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
    use std::fmt::Write;
    use std::ops::Range;
    use std::string::String;
    use std::vec::Vec;

    use miden_client::assembly::CodeBuilder;
    use miden_client_core::store::Store;
    use miden_protocol::block::code_tree::CodeTree;
    use miden_protocol::crypto::merkle::MerkleError;
    use miden_protocol::{ProtocolLib, Word};
    use miden_standards::StandardsLib;

    use super::*;
    use crate::tests::create_test_store;

    /// Adds the procedures to the code registry and to the code tree in one transaction.
    async fn insert_procedures(
        store: &SqliteStore,
        procedures: Vec<Arc<MastForest>>,
        expected_root: CodeTreeRoot,
    ) -> Result<(), StoreError> {
        store
            .interact_with_connection(move |conn| {
                crate::with_write_tx(conn, |tx| {
                    SqliteStore::write_procedures(tx, &procedures, expected_root)
                })
            })
            .await
    }

    fn procedure_roots_of(procedure: &MastForest) -> BTreeSet<ProcedureRoot> {
        procedure.local_procedure_digests().map(ProcedureRoot::from_raw).collect()
    }

    fn code_tree_of(forests: &[&MastForest]) -> CodeTree {
        let roots: BTreeSet<ProcedureRoot> =
            forests.iter().flat_map(|forest| procedure_roots_of(forest)).collect();
        CodeTree::with_entries(roots).unwrap()
    }

    fn absent_procedure_root() -> ProcedureRoot {
        ProcedureRoot::from_raw(Word::from([1u32, 2, 3, 4]))
    }

    fn wrong_code_tree_root() -> CodeTreeRoot {
        CodeTreeRoot::from_raw(Word::from([9u32, 9, 9, 9]))
    }

    fn mast_forest_with_procs(range: Range<u64>) -> Arc<MastForest> {
        let mut source = String::new();
        for i in range {
            writeln!(&mut source, "@account_procedure\npub proc p_{i}\n    push.{i} drop\nend")
                .unwrap();
        }
        Arc::new(
            CodeBuilder::default()
                .compile_component_code("miden::testing::procs", &source)
                .unwrap()
                .mast_forest()
                .clone(),
        )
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

    /// Returns the version of the code tree. The store must hold no other forest lineage.
    async fn code_tree_version(store: &SqliteStore) -> u64 {
        store
            .interact_with_connection(|conn| {
                conn.query_row("SELECT version FROM forest_trees", [], |row| row.get(0))
                    .into_store_error()
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn added_procedures_can_be_read_back() {
        let store = create_test_store().await;
        let protocol = ProtocolLib::default().mast_forest().clone();
        let expected_root = code_tree_of(&[&protocol]).root();

        insert_procedures(&store, vec![protocol.clone()], expected_root).await.unwrap();

        for procedure_root in procedure_roots_of(&protocol) {
            let stored = store.get_procedure(procedure_root).await.unwrap().unwrap();
            assert_eq!(stored.commitment(), protocol.commitment());
        }
        assert!(store.get_procedure(absent_procedure_root()).await.unwrap().is_none());
    }

    /// The code tree must have the same root and witnesses as the protocol's code tree with the
    /// same procedures, because the block header commits to the root of the protocol's code tree.
    #[tokio::test]
    async fn code_tree_matches_protocol_code_tree() {
        let store = create_test_store().await;
        let protocol = ProtocolLib::default().mast_forest().clone();
        let standards = StandardsLib::default().mast_forest().clone();

        let protocol_root = code_tree_of(&[&protocol]).root();
        let code_tree = code_tree_of(&[&protocol, &standards]);
        insert_procedures(&store, vec![protocol.clone()], protocol_root).await.unwrap();
        insert_procedures(&store, vec![standards.clone()], code_tree.root())
            .await
            .unwrap();

        assert_eq!(store.get_code_tree_root().await.unwrap(), code_tree.root());

        let roots: BTreeSet<_> = procedure_roots_of(&protocol)
            .union(&procedure_roots_of(&standards))
            .copied()
            .collect();
        let present = *roots.first().unwrap();
        let requested = vec![present, absent_procedure_root(), present];
        let witnesses =
            store.get_code_witnesses(code_tree.root(), requested.clone()).await.unwrap();
        let expected: Vec<CodeWitness> =
            requested.iter().map(|root| code_tree.open(root)).collect();
        assert_eq!(witnesses, expected);
        assert!(store.get_code_witnesses(code_tree.root(), vec![]).await.unwrap().is_empty());

        let err = store.get_code_witnesses(protocol_root, vec![present]).await.unwrap_err();
        assert!(matches!(
            err,
            StoreError::MerkleStoreError(MerkleError::ConflictingRoots {
                expected_root,
                actual_root,
            }) if expected_root == protocol_root.as_word() && actual_root == code_tree.root().as_word()
        ));
    }

    /// A procedure that two forests share stays bound to the forest that the store added first.
    #[tokio::test]
    async fn shared_procedure_keeps_the_first_forest() {
        let protocol = ProtocolLib::default().mast_forest().clone();
        let standards = StandardsLib::default().mast_forest().clone();
        let shared_roots: Vec<ProcedureRoot> = procedure_roots_of(&protocol)
            .intersection(&procedure_roots_of(&standards))
            .copied()
            .collect();
        assert!(!shared_roots.is_empty(), "the forests must share a procedure");

        let combined_root = code_tree_of(&[&protocol, &standards]).root();
        for (first, second) in [(&protocol, &standards), (&standards, &protocol)] {
            let store = create_test_store().await;
            let first_root = code_tree_of(&[first]).root();
            insert_procedures(&store, vec![first.clone()], first_root).await.unwrap();
            insert_procedures(&store, vec![second.clone()], combined_root).await.unwrap();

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
        let root = code_tree_of(&[&protocol]).root();

        insert_procedures(&store, vec![protocol.clone()], root).await.unwrap();
        let counts = row_counts(&store).await;

        insert_procedures(&store, vec![protocol], root).await.unwrap();
        insert_procedures(&store, vec![], root).await.unwrap();

        assert_eq!(store.get_code_tree_root().await.unwrap(), root);
        assert_eq!(row_counts(&store).await, counts);
        assert!(matches!(
            insert_procedures(&store, vec![], wrong_code_tree_root()).await,
            Err(StoreError::MerkleStoreError(MerkleError::ConflictingRoots { .. }))
        ));
    }

    #[tokio::test]
    async fn overlapping_forest_without_new_procedures_creates_no_orphan() {
        let superset = mast_forest_with_procs(1..3);
        let subset = mast_forest_with_procs(1..2);
        assert_ne!(superset.commitment(), subset.commitment());
        let root = code_tree_of(&[&superset]).root();

        let store = create_test_store().await;
        insert_procedures(&store, vec![superset.clone()], root).await.unwrap();
        assert_eq!(row_counts(&store).await, (1, 2));

        insert_procedures(&store, vec![subset.clone()], root).await.unwrap();
        assert_eq!(row_counts(&store).await, (1, 2));
        for procedure_root in procedure_roots_of(&subset) {
            let stored = store.get_procedure(procedure_root).await.unwrap().unwrap();
            assert_eq!(stored.commitment(), superset.commitment());
        }

        // The same rule holds when both forests arrive in one insert call.
        let batch_store = create_test_store().await;
        insert_procedures(&batch_store, vec![superset.clone(), subset], root)
            .await
            .unwrap();
        assert_eq!(row_counts(&batch_store).await, (1, 2));
    }

    #[tokio::test]
    async fn mismatched_expected_root_rolls_back_registry_and_code_tree() {
        let store = create_test_store().await;
        let empty_root = store.get_code_tree_root().await.unwrap();
        let protocol = ProtocolLib::default().mast_forest().clone();

        // A single-chunk mismatch rolls back cleanly.
        let err = insert_procedures(&store, vec![protocol], wrong_code_tree_root())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            StoreError::MerkleStoreError(MerkleError::ConflictingRoots { .. })
        ));
        assert_eq!(store.get_code_tree_root().await.unwrap(), empty_root);
        assert_eq!(row_counts(&store).await, (0, 0));

        // A multi-chunk mismatch rolls back every chunk atomically.
        let large = mast_forest_with_procs(0..2_112);
        let large_tree = code_tree_of(&[&large]);
        let err = insert_procedures(&store, vec![large.clone()], wrong_code_tree_root())
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            StoreError::MerkleStoreError(MerkleError::ConflictingRoots { .. })
        ));
        assert_eq!(store.get_code_tree_root().await.unwrap(), empty_root);
        assert_eq!(row_counts(&store).await, (0, 0));

        // Applying the same multi-chunk batch with the expected root succeeds.
        insert_procedures(&store, vec![large.clone()], large_tree.root()).await.unwrap();
        assert_eq!(store.get_code_tree_root().await.unwrap(), large_tree.root());
        assert_eq!(row_counts(&store).await, (1, 2_112));

        // Each chunk creates one version of the code tree, and the first version is 0. Thus, a
        // version greater than 0 shows that the insert spanned more than one chunk.
        assert!(code_tree_version(&store).await > 0, "the insert must span more than one chunk");

        // A follow-up multi-chunk insert with already-stored procedures plus new ones updates the
        // tree without inserting an orphan forest.
        let extra = mast_forest_with_procs(2_112..2_120);
        let combined_tree = code_tree_of(&[&large, &extra]);
        insert_procedures(&store, vec![large.clone(), extra.clone()], combined_tree.root())
            .await
            .unwrap();
        assert_eq!(store.get_code_tree_root().await.unwrap(), combined_tree.root());
        assert_eq!(row_counts(&store).await, (2, 2_120));

        let large_root = *procedure_roots_of(&large).first().unwrap();
        let extra_root = *procedure_roots_of(&extra).first().unwrap();
        let query = vec![large_root, extra_root, absent_procedure_root()];
        let witnesses =
            store.get_code_witnesses(combined_tree.root(), query.clone()).await.unwrap();
        let expected: Vec<CodeWitness> =
            query.iter().map(|root| combined_tree.open(root)).collect();
        assert_eq!(witnesses, expected);
    }

    /// The code tree and the registry change together: a failed registry insert also discards the
    /// code tree update.
    #[tokio::test]
    async fn failed_registry_insert_rolls_back_the_code_tree() {
        let store = create_test_store().await;
        let empty_root = store.get_code_tree_root().await.unwrap();
        let protocol = ProtocolLib::default().mast_forest().clone();
        let expected_root = code_tree_of(&[&protocol]).root();

        // Drop the procedures table so the registry insert fails after the code tree update.
        store
            .interact_with_connection(|conn| {
                conn.execute_batch("DROP TABLE code_procedures").into_store_error()
            })
            .await
            .unwrap();

        assert!(insert_procedures(&store, vec![protocol], expected_root).await.is_err());
        assert_eq!(store.get_code_tree_root().await.unwrap(), empty_root);
    }

    #[tokio::test]
    async fn code_tree_and_account_forest_coexist_across_versions() {
        use miden_client_core::store::AccountUpdate;
        use miden_protocol::account::AccountId;
        use miden_protocol::asset::{Asset, AssetVault, FungibleAsset};
        use miden_protocol::testing::account_id::ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET;

        use crate::forest::{ScopedAccountForest, allocate_forest_revision};

        let store = create_test_store().await;

        // Advance the code tree lineage across several versions before any account forest write.
        let f1 = mast_forest_with_procs(1..2);
        let f2 = mast_forest_with_procs(2..3);
        let f3 = mast_forest_with_procs(3..4);
        insert_procedures(&store, vec![f1.clone()], code_tree_of(&[&f1]).root())
            .await
            .unwrap();
        insert_procedures(&store, vec![f2.clone()], code_tree_of(&[&f1, &f2]).root())
            .await
            .unwrap();
        let code_tree = code_tree_of(&[&f1, &f2, &f3]);
        insert_procedures(&store, vec![f3.clone()], code_tree.root()).await.unwrap();

        // Write an account lineage using the global revision counter (which starts at 1, below the
        // code tree lineage's version).
        let account_id = AccountId::try_from(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET).unwrap();
        let asset: Asset = FungibleAsset::new(account_id, 100).unwrap().into();
        let expected_vault_root = AssetVault::new(&[asset]).unwrap().root();
        store
            .interact_with_connection(move |conn| {
                crate::with_write_tx(conn, |tx| {
                    let mut account_forest =
                        ScopedAccountForest::new(SqliteForestBackend::new(tx))?;
                    let mut update = AccountUpdate::new();
                    update.full_state(account_id, [asset].into_iter(), core::iter::empty());
                    let revision = allocate_forest_revision(tx).into_store_error()?;
                    account_forest.apply(revision, update)
                })
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .get_vault_asset_witnesses(
                    account_id,
                    expected_vault_root,
                    BTreeSet::from([asset.id()]),
                )
                .await
                .unwrap()
                .len(),
            1
        );

        // Advance the code tree again, then update the existing account lineage at a lower version.
        let f4 = mast_forest_with_procs(4..5);
        let final_code_tree = code_tree_of(&[&f1, &f2, &f3, &f4]);
        insert_procedures(&store, vec![f4.clone()], final_code_tree.root())
            .await
            .unwrap();

        let updated_asset: Asset = FungibleAsset::new(account_id, 250).unwrap().into();
        let updated_vault_root = AssetVault::new(&[updated_asset]).unwrap().root();
        store
            .interact_with_connection(move |conn| {
                crate::with_write_tx(conn, |tx| {
                    let mut account_forest =
                        ScopedAccountForest::new(SqliteForestBackend::new(tx))?;
                    let mut update = AccountUpdate::new();
                    update.full_state(account_id, [updated_asset].into_iter(), core::iter::empty());
                    let revision = allocate_forest_revision(tx).into_store_error()?;
                    account_forest.apply(revision, update)
                })
            })
            .await
            .unwrap();

        let vault_witnesses = store
            .get_vault_asset_witnesses(
                account_id,
                updated_vault_root,
                BTreeSet::from([updated_asset.id()]),
            )
            .await
            .unwrap();
        assert_eq!(vault_witnesses.len(), 1);

        let root = *procedure_roots_of(&f4).first().unwrap();
        let code_witnesses =
            store.get_code_witnesses(final_code_tree.root(), vec![root]).await.unwrap();
        assert_eq!(code_witnesses, vec![final_code_tree.open(&root)]);
    }
}
