use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_objects::DecodeMessageExt;
use miden_protocol::account::AccountId;
use miden_protocol::block::BlockNumber;
use miden_protocol::block::account_tree::{AccountIdKey, AccountWitness};
use miden_protocol::crypto::merkle::smt::{PartialSmt, SmtLeaf};

use crate::validation::verify_block_num;
use crate::{GrpcClient, RpcMethod, generated as proto};

/// Fetches the witnesses of accounts against the account tree of a block.
///
/// A witness proves the state commitment of the account, or that the account is not in the tree.
pub struct GetAccountWitnesses<'a> {
    /// The block whose account tree the witnesses open.
    pub block_num: BlockNumber,
    /// The accounts to prove. The IDs must be distinct.
    pub account_ids: &'a [AccountId],
}

impl RpcMethod for GetAccountWitnesses<'_> {
    /// The witnesses, in the order of the requested IDs.
    type Output = Vec<AccountWitness>;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = proto::node::v2::GetAccountWitnessesRequest {
            account_ids: self.account_ids.iter().copied().map(Into::into).collect(),
            block_num: self.block_num.as_u32(),
        };
        let response = client
            .send_v2_with_retry(RpcEndpoint::GetAccountWitnesses, |mut api| {
                let request = request.clone();
                async move { api.v2.get_account_witnesses(request).await }
            })
            .await?
            .into_inner();
        verify_block_num(Some(self.block_num), response.block_num.into())?;

        let account_tree: PartialSmt = response
            .account_tree
            .ok_or_else(|| RpcError::ExpectedDataMissing("account_tree".into()))?
            .decode_and_verify()?;

        self.account_ids
            .iter()
            .map(|account_id| account_witness(&account_tree, *account_id))
            .collect()
    }

    fn validate(&self, witnesses: &Self::Output) -> Result<(), RpcError> {
        for (witness, account_id) in witnesses.iter().zip(self.account_ids) {
            if witness.id() != *account_id {
                return Err(RpcError::InvalidResponse(format!(
                    "node returned a witness for account {} but {account_id} was requested",
                    witness.id(),
                )));
            }
        }
        Ok(())
    }
}

/// Returns the witness of `account_id` from the opened part of an account tree.
///
/// The leaf of an account holds at most one entry. If the leaf holds another account, the witness
/// is for that account.
fn account_witness(
    account_tree: &PartialSmt,
    account_id: AccountId,
) -> Result<AccountWitness, RpcError> {
    let proof = account_tree.open(&AccountIdKey::new(account_id).as_word()).map_err(|err| {
        RpcError::InvalidResponse(format!("missing account witness for {account_id}: {err}"))
    })?;

    let witness_id = match proof.leaf() {
        SmtLeaf::Empty(_) => account_id,
        SmtLeaf::Single((key, _)) => AccountIdKey::try_from_word(*key)
            .map_err(|err| RpcError::InvalidResponse(format!("invalid account tree key: {err}")))?,
        SmtLeaf::Multiple(_) => {
            return Err(RpcError::InvalidResponse(format!(
                "account tree leaf of {account_id} holds more than one account"
            )));
        },
    };
    let commitment = proof.get(&AccountIdKey::new(witness_id).as_word()).ok_or_else(|| {
        RpcError::InvalidResponse(format!("account witness does not cover {witness_id}"))
    })?;
    let (path, _) = proof.into_parts();

    AccountWitness::new(witness_id, commitment, path)
        .map_err(|err| RpcError::InvalidResponse(format!("invalid account witness: {err}")))
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use miden_protocol::Word;
    use miden_protocol::account::AccountId;
    use miden_protocol::block::account_tree::AccountTree;
    use miden_protocol::crypto::merkle::smt::{PartialSmt, Smt};
    use miden_protocol::testing::account_id::{
        ACCOUNT_ID_PRIVATE_SENDER,
        ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET,
    };

    use super::account_witness;

    #[test]
    fn account_witness_opens_an_account_in_the_tree_and_an_account_that_is_not() {
        let tracked = AccountId::try_from(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET).unwrap();
        let missing = AccountId::try_from(ACCOUNT_ID_PRIVATE_SENDER).unwrap();
        let commitment = Word::from([1u32, 2, 3, 4]);
        let tree = AccountTree::<Smt>::with_entries([(tracked, commitment)]).unwrap();

        let partial_smt = PartialSmt::from_proofs(
            [tracked, missing].map(|account_id| tree.open(account_id).into_proof()),
        )
        .unwrap();

        assert_eq!(account_witness(&partial_smt, tracked).unwrap(), tree.open(tracked));
        assert_eq!(account_witness(&partial_smt, missing).unwrap(), tree.open(missing));
    }
}
