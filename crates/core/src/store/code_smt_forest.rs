use alloc::vec::Vec;

use miden_protocol::block::code_tree::{CodeTree, CodeTreeRoot, CodeWitness};
use miden_protocol::code::ProcedureRoot;
use miden_protocol::crypto::merkle::MerkleError;
use miden_protocol::crypto::merkle::smt::{
    Backend,
    BackendReader,
    FOREST_MIN_HISTORY_VERSIONS,
    ForestConfig,
    LargeSmtForest,
    LeafIndex,
    LineageId,
    SMT_DEPTH,
    Smt,
    SmtForestUpdateBatch,
    TreeId,
};
use miden_protocol::{Felt, Hasher, Word};

use super::StoreError;
use super::smt_forest::forest_error;

/// The value that marks a procedure root as present in the code tree. It is the same value that
/// [`CodeTree`] uses.
const PRESENT_VALUE: Word = Word::new([Felt::ONE, Felt::ZERO, Felt::ZERO, Felt::ZERO]);

/// Maximum number of procedure roots that one forest mutation batch applies.
///
/// Each mutation batch holds all updated inner nodes in memory until the backend applies it. The
/// forest also keeps the reverse mutations of the last applied batch in memory. Splitting large
/// inserts into chunks bounds peak memory.
const INSERT_CHUNK_SIZE: usize = 2_048;

/// Returns the lineage identifier of the code tree.
fn code_tree_lineage_id() -> LineageId {
    LineageId::new(Hasher::hash(b"miden-client:code-tree").as_bytes())
}

/// Builds a conflicting-roots error for the code tree.
fn conflicting_roots(expected_root: CodeTreeRoot, actual_root: CodeTreeRoot) -> StoreError {
    StoreError::MerkleStoreError(MerkleError::ConflictingRoots {
        expected_root: expected_root.as_word(),
        actual_root: actual_root.as_word(),
    })
}

// CODE SMT FOREST
// ================================================================================================

/// Persists the code tree in an SMT forest.
///
/// The code tree is one lineage of the forest. It has the same keys and values as a [`CodeTree`]:
/// each key is a procedure root and each value marks the root as present. Thus, its root and
/// witnesses are the same as those of a [`CodeTree`] with the same procedure roots.
///
/// The code tree only holds procedure roots. This type does not store the code of the procedures.
pub struct CodeSmtForest<B: BackendReader> {
    forest: LargeSmtForest<B>,
}

impl<B: BackendReader> CodeSmtForest<B> {
    /// Creates a forest over the provided backend, loading tree metadata from it.
    pub fn new(backend: B) -> Result<Self, StoreError> {
        // The forest keeps the reverse mutations of past versions in memory to open old trees. This
        // type opens only the latest tree, so it keeps the minimum number of past versions.
        let config = ForestConfig::default().with_max_history_versions(FOREST_MIN_HISTORY_VERSIONS);
        Ok(Self {
            forest: LargeSmtForest::with_config(backend, config).map_err(forest_error)?,
        })
    }

    // READERS
    // --------------------------------------------------------------------------------------------

    /// Returns the root of the code tree.
    ///
    /// If the code tree holds no procedure root, this is the root of the empty tree.
    pub fn code_tree_root(&self) -> CodeTreeRoot {
        match self.forest.latest_root(code_tree_lineage_id()) {
            Some(root) => CodeTreeRoot::from_raw(root),
            None => CodeTree::<Smt>::default().root(),
        }
    }

    /// Returns witnesses that prove the presence or absence of each procedure root against the code
    /// tree with root `expected_root`.
    ///
    /// Returns the witnesses in the same order as `procedure_roots`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::MerkleStoreError`] with [`MerkleError::ConflictingRoots`] if the code
    /// tree root does not equal `expected_root`.
    pub fn get_code_witnesses(
        &self,
        expected_root: CodeTreeRoot,
        procedure_roots: &[ProcedureRoot],
    ) -> Result<Vec<CodeWitness>, StoreError> {
        let actual_root = self.code_tree_root();
        if actual_root != expected_root {
            return Err(conflicting_roots(expected_root, actual_root));
        }

        let lineage = code_tree_lineage_id();
        let Some(version) = self.forest.latest_version(lineage) else {
            let empty_tree = CodeTree::<Smt>::default();
            return Ok(procedure_roots.iter().map(|root| empty_tree.open(root)).collect());
        };

        let tree = TreeId::new(lineage, version);
        procedure_roots
            .iter()
            .map(|procedure_root| {
                let proof =
                    self.forest.open(tree, procedure_root.as_word()).map_err(forest_error)?;
                Ok(CodeWitness::new(proof))
            })
            .collect()
    }
}

impl<B: Backend> CodeSmtForest<B> {
    // MUTATORS
    // --------------------------------------------------------------------------------------------

    /// Inserts `procedure_roots` into the code tree and verifies that the resulting root equals
    /// `expected_root`.
    ///
    /// A procedure root that is already in the code tree stays unchanged.
    ///
    /// This method splits large inputs into chunks of [`INSERT_CHUNK_SIZE`] roots to bound peak
    /// memory. It checks `expected_root` before it applies the final chunk. If a multi-chunk insert
    /// fails the root check, the backend already contains the earlier chunks. Callers must run this
    /// method inside a transaction that rolls back on error.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::MerkleStoreError`] with [`MerkleError::ConflictingRoots`] if the
    /// resulting code tree root does not equal `expected_root`.
    pub fn insert_procedure_roots(
        &mut self,
        procedure_roots: &[ProcedureRoot],
        expected_root: CodeTreeRoot,
    ) -> Result<(), StoreError> {
        let mut unique_roots = procedure_roots.to_vec();
        // Sort by SMT leaf position so each chunk touches a contiguous leaf range and reuses upper
        // subtrees across chunks.
        unique_roots.sort_unstable_by_key(|root| {
            (LeafIndex::<SMT_DEPTH>::from(root.as_word()).position(), *root)
        });
        unique_roots.dedup();

        if unique_roots.is_empty() {
            let actual_root = self.code_tree_root();
            if actual_root != expected_root {
                return Err(conflicting_roots(expected_root, actual_root));
            }
            return Ok(());
        }

        let lineage = code_tree_lineage_id();
        let mut chunks = unique_roots.chunks(INSERT_CHUNK_SIZE).peekable();
        while let Some(chunk) = chunks.next() {
            let mut batch = SmtForestUpdateBatch::empty();
            let operations = batch.operations(lineage);
            for procedure_root in chunk {
                operations.add_insert(procedure_root.as_word(), PRESENT_VALUE);
            }

            let new_version = self.forest.latest_version(lineage).map_or(0, |v| v + 1);
            let mutations =
                self.forest.compute_forest_mutations(new_version, batch).map_err(forest_error)?;

            if chunks.peek().is_none() {
                let actual_root =
                    mutations.roots().find(|root| root.lineage() == lineage).map_or_else(
                        || self.code_tree_root(),
                        |root| CodeTreeRoot::from_raw(root.root()),
                    );
                if actual_root != expected_root {
                    return Err(conflicting_roots(expected_root, actual_root));
                }
            }

            self.forest.apply_mutations(mutations).map_err(forest_error)?;
        }

        Ok(())
    }
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use miden_protocol::crypto::merkle::smt::ForestInMemoryBackend;
    use miden_protocol::{MastForest, ProtocolLib};
    use miden_standards::StandardsLib;

    use super::*;

    fn code_smt_forest() -> CodeSmtForest<ForestInMemoryBackend> {
        CodeSmtForest::new(ForestInMemoryBackend::new()).unwrap()
    }

    fn procedure_roots(procedures: &[&MastForest]) -> Vec<ProcedureRoot> {
        let mut roots: Vec<ProcedureRoot> = procedures
            .iter()
            .flat_map(|procedure| procedure.local_procedure_digests())
            .map(ProcedureRoot::from_raw)
            .collect();
        roots.sort();
        roots.dedup();
        roots
    }

    fn synthetic_procedure_root(index: u64) -> ProcedureRoot {
        ProcedureRoot::from_raw(Hasher::hash(&index.to_le_bytes()))
    }

    #[test]
    fn empty_forest_matches_empty_code_tree() {
        let code_smt_forest = code_smt_forest();
        let code_tree = CodeTree::<Smt>::default();
        let empty_root = code_tree.root();
        let absent_procedure_root = ProcedureRoot::from_raw(Word::from([1u32, 2, 3, 4]));
        let wrong_root = CodeTreeRoot::from_raw(Word::from([9u32, 9, 9, 9]));

        assert_eq!(code_smt_forest.code_tree_root(), empty_root);
        assert_eq!(
            code_smt_forest
                .get_code_witnesses(empty_root, &[absent_procedure_root])
                .unwrap(),
            vec![code_tree.open(&absent_procedure_root)]
        );
        assert!(code_smt_forest.get_code_witnesses(empty_root, &[]).unwrap().is_empty());
        assert!(matches!(
            code_smt_forest.get_code_witnesses(wrong_root, &[absent_procedure_root]),
            Err(StoreError::MerkleStoreError(MerkleError::ConflictingRoots {
                expected_root,
                actual_root,
            })) if expected_root == wrong_root.as_word() && actual_root == empty_root.as_word()
        ));
    }

    /// The forest must produce the same root and witnesses as the protocol's code tree, because the
    /// block header commits to the root of the protocol's code tree.
    #[test]
    fn inserted_procedure_roots_match_code_tree() {
        let protocol = ProtocolLib::default();
        let standards = StandardsLib::default();
        let mut code_smt_forest = code_smt_forest();

        let protocol_roots = procedure_roots(&[protocol.mast_forest()]);
        let protocol_tree = CodeTree::with_entries(protocol_roots.iter().copied()).unwrap();
        code_smt_forest
            .insert_procedure_roots(&protocol_roots, protocol_tree.root())
            .unwrap();

        let all_roots = procedure_roots(&[protocol.mast_forest(), standards.mast_forest()]);
        let code_tree = CodeTree::with_entries(all_roots.iter().copied()).unwrap();
        code_smt_forest
            .insert_procedure_roots(&procedure_roots(&[standards.mast_forest()]), code_tree.root())
            .unwrap();
        assert_eq!(code_smt_forest.code_tree_root(), code_tree.root());

        let present = all_roots[0];
        let absent = ProcedureRoot::from_raw(Word::from([1u32, 2, 3, 4]));
        let requested = [present, absent, present];
        let witnesses = code_smt_forest.get_code_witnesses(code_tree.root(), &requested).unwrap();
        let expected: Vec<CodeWitness> =
            requested.iter().map(|root| code_tree.open(root)).collect();
        assert_eq!(witnesses, expected);

        let wrong_root = protocol_tree.root();
        assert_ne!(wrong_root, code_tree.root());
        assert!(matches!(
            code_smt_forest.get_code_witnesses(wrong_root, &[present]),
            Err(StoreError::MerkleStoreError(MerkleError::ConflictingRoots {
                expected_root,
                actual_root,
            })) if expected_root == wrong_root.as_word() && actual_root == code_tree.root().as_word()
        ));
    }

    #[test]
    fn inserting_the_same_procedure_roots_twice_keeps_the_root() {
        let roots = procedure_roots(&[ProtocolLib::default().mast_forest()]);
        let expected_root = CodeTree::with_entries(roots.iter().copied()).unwrap().root();
        let wrong_root = CodeTreeRoot::from_raw(Word::from([9u32, 9, 9, 9]));
        let mut code_smt_forest = code_smt_forest();

        code_smt_forest.insert_procedure_roots(&roots, expected_root).unwrap();
        code_smt_forest.insert_procedure_roots(&roots, expected_root).unwrap();
        code_smt_forest.insert_procedure_roots(&[], expected_root).unwrap();

        assert_eq!(code_smt_forest.code_tree_root(), expected_root);
        assert!(matches!(
            code_smt_forest.insert_procedure_roots(&[], wrong_root),
            Err(StoreError::MerkleStoreError(MerkleError::ConflictingRoots { .. }))
        ));
    }

    #[test]
    fn mismatched_root_rejects_single_chunk_insert_without_modifying_forest() {
        let protocol = ProtocolLib::default();
        let standards = StandardsLib::default();
        let mut code_smt_forest = code_smt_forest();

        let protocol_roots = procedure_roots(&[protocol.mast_forest()]);
        let protocol_root = CodeTree::with_entries(protocol_roots.iter().copied()).unwrap().root();
        code_smt_forest.insert_procedure_roots(&protocol_roots, protocol_root).unwrap();

        let all_roots = procedure_roots(&[protocol.mast_forest(), standards.mast_forest()]);
        let combined_root = CodeTree::with_entries(all_roots.iter().copied()).unwrap().root();
        assert_ne!(combined_root, protocol_root);

        let err = code_smt_forest
            .insert_procedure_roots(&procedure_roots(&[standards.mast_forest()]), protocol_root)
            .unwrap_err();
        assert!(matches!(
            err,
            StoreError::MerkleStoreError(MerkleError::ConflictingRoots {
                expected_root,
                actual_root,
            }) if expected_root == protocol_root.as_word() && actual_root == combined_root.as_word()
        ));
        assert_eq!(code_smt_forest.code_tree_root(), protocol_root);
    }

    #[test]
    fn chunked_insert_matches_code_tree() {
        let mut roots: Vec<ProcedureRoot> =
            (0..(INSERT_CHUNK_SIZE as u64 + 64)).map(synthetic_procedure_root).collect();
        let first_tree = CodeTree::with_entries(roots.iter().copied()).unwrap();

        let mut code_smt_forest = code_smt_forest();
        code_smt_forest.insert_procedure_roots(&roots, first_tree.root()).unwrap();
        assert_eq!(code_smt_forest.code_tree_root(), first_tree.root());

        // A second multi-chunk insert mixes already-present roots with new roots.
        let extra_roots: Vec<ProcedureRoot> = ((roots.len() as u64)..(roots.len() as u64 + 32))
            .map(synthetic_procedure_root)
            .collect();
        roots.extend(extra_roots);
        let second_tree = CodeTree::with_entries(roots.iter().copied()).unwrap();
        code_smt_forest.insert_procedure_roots(&roots, second_tree.root()).unwrap();
        assert_eq!(code_smt_forest.code_tree_root(), second_tree.root());

        let query = [
            roots[0],
            roots[INSERT_CHUNK_SIZE],
            *roots.last().unwrap(),
            synthetic_procedure_root(u64::MAX),
        ];
        let witnesses = code_smt_forest.get_code_witnesses(second_tree.root(), &query).unwrap();
        let expected: Vec<CodeWitness> = query.iter().map(|root| second_tree.open(root)).collect();
        assert_eq!(witnesses, expected);
    }
}
