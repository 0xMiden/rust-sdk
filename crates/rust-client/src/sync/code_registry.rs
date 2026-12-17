//! Keeps the code registry of the store equal to the code registry of the chain.

use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use miden_protocol::assembly::mast::MastForest;
use miden_protocol::block::code_tree::{CodeTree, CodeTreeRoot};
use miden_protocol::block::{BlockHeader, BlockNumber};
use miden_protocol::code::ProcedureRoot;
use miden_tx::auth::TransactionAuthenticator;
use tracing::warn;

use crate::rpc::{GrpcError, RpcError};
use crate::{Client, ClientError};

// CODE REGISTRY SYNC
// ================================================================================================

impl<AUTH> Client<AUTH>
where
    AUTH: TransactionAuthenticator + Sync + 'static,
{
    /// Updates the code registry of the store to the code tree root of the chain tip.
    ///
    /// `chain_tip_header` is the authenticated header that the sync advances to, or `None` if the
    /// client is at the chain tip. The store rejects code that does not produce the code tree root
    /// of that header.
    pub(super) async fn sync_code_registry(
        &self,
        chain_tip_header: Option<&BlockHeader>,
    ) -> Result<(), ClientError> {
        let current_header = self.get_latest_block_header().await?;
        let target_header = chain_tip_header.unwrap_or(&current_header);
        let target_root = target_header.code_tree_root();

        let mut local_root = self.store.get_code_tree_root().await?;
        if local_root == target_root {
            return Ok(());
        }

        let genesis_root = self.seed_genesis_code(local_root).await?;
        if let Some(genesis_root) = genesis_root {
            local_root = genesis_root;
            if local_root == target_root {
                return Ok(());
            }
        }

        // The block that has the code registry of the store. The request includes the genesis block
        // if no known block has this registry.
        let block_from = if local_root == current_header.code_tree_root() {
            Some(current_header.block_num())
        } else {
            genesis_root.map(|_| BlockNumber::GENESIS)
        };

        let code = self.fetch_registered_code(block_from, target_header.block_num()).await?;
        self.store.insert_procedures(code, target_root).await?;

        Ok(())
    }

    /// Inserts the genesis code of the client into the code registry of the store, and returns the
    /// code tree root of the genesis block.
    ///
    /// Returns `None` and inserts no code if the registry with root `local_root` is not empty, if
    /// the client has no genesis code, or if this code does not produce the code tree root of the
    /// genesis block header.
    async fn seed_genesis_code(
        &self,
        local_root: CodeTreeRoot,
    ) -> Result<Option<CodeTreeRoot>, ClientError> {
        if self.genesis_code.is_empty() || local_root != <CodeTree>::default().root() {
            return Ok(None);
        }
        let Some((genesis_header, _)) =
            self.store.get_block_header_by_num(BlockNumber::GENESIS).await?
        else {
            return Ok(None);
        };

        let procedure_roots: BTreeSet<ProcedureRoot> = self
            .genesis_code
            .iter()
            .flat_map(|code| code.local_procedure_digests())
            .map(ProcedureRoot::from_raw)
            .collect();
        let genesis_root = genesis_header.code_tree_root();
        let code_produces_genesis_root = CodeTree::with_entries(procedure_roots)
            .is_ok_and(|code_tree| code_tree.root() == genesis_root);
        if !code_produces_genesis_root {
            warn!(
                "The genesis code of the client does not produce the code tree root of the \
                 genesis block. The client requests the genesis code from the node."
            );
            return Ok(None);
        }

        self.store.insert_procedures(self.genesis_code.clone(), genesis_root).await?;
        Ok(Some(genesis_root))
    }

    /// Returns the code that the blocks in `(block_from, block_to]` registered. `None` as
    /// `block_from` includes the genesis block.
    ///
    /// The node merges the code of a range into one patch. The node fails the request if this patch
    /// exceeds the limits of a block patch. This function then requests the two halves of the
    /// range. The code of one block is always in the limits.
    async fn fetch_registered_code(
        &self,
        block_from: Option<BlockNumber>,
        block_to: BlockNumber,
    ) -> Result<Vec<Arc<MastForest>>, ClientError> {
        let mut code = Vec::new();
        let mut ranges = vec![(block_from, block_to)];
        while let Some((block_from, block_to)) = ranges.pop() {
            match self.rpc_api.sync_code_registry(block_from, block_to).await {
                Ok(patch) => code.push(patch.mast().clone()),
                Err(err) => {
                    // TODO: split the range only on the error that reports a patch over the limits.
                    // The node reports an internal error for such a patch, and it has no error that
                    // identifies the cause.
                    let is_internal_error = matches!(
                        err,
                        RpcError::RequestError { error_kind: GrpcError::Internal, .. }
                    );
                    let Some(middle) =
                        split_block(block_from, block_to).filter(|_| is_internal_error)
                    else {
                        return Err(err.into());
                    };
                    ranges.push((Some(middle), block_to));
                    ranges.push((block_from, middle));
                },
            }
        }

        Ok(code)
    }
}

/// Returns the block that splits `(block_from, block_to]` into two ranges that each hold a block,
/// or `None` if the range holds less than two blocks. `None` as `block_from` includes the genesis
/// block.
fn split_block(block_from: Option<BlockNumber>, block_to: BlockNumber) -> Option<BlockNumber> {
    let first_block = block_from.map_or(0, |block_from| block_from.as_u32().saturating_add(1));
    let last_block = block_to.as_u32();

    (first_block < last_block)
        .then(|| BlockNumber::from(first_block + (last_block - first_block) / 2))
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_block_returns_two_ranges_that_each_hold_a_block() {
        let block = |num: u32| BlockNumber::from(num);

        // The range holds one block.
        assert_eq!(split_block(None, block(0)), None);
        assert_eq!(split_block(Some(block(4)), block(5)), None);

        // The range holds two blocks.
        assert_eq!(split_block(None, block(1)), Some(block(0)));
        assert_eq!(split_block(Some(block(4)), block(6)), Some(block(5)));

        assert_eq!(split_block(Some(block(0)), block(9)), Some(block(5)));
    }
}
