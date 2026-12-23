use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_objects::DecodeMessageExt;
use miden_protocol::account::AccountId;
use miden_protocol::asset::{AssetId, PartialVault};
use miden_protocol::block::BlockNumber;
use miden_protocol::crypto::merkle::smt::PartialSmt;

use crate::validation::verify_block_num;
use crate::{GrpcClient, RpcMethod, generated as proto};

/// Fetches proofs for assets of the vault of a public account at a block.
///
/// A proof also covers a requested asset that the vault does not hold.
pub struct GetAccountVaultWitnesses<'a> {
    /// The public account to read.
    pub account_id: AccountId,
    /// The block to read the account at.
    pub block_num: BlockNumber,
    /// The assets to prove. The IDs must be distinct.
    pub asset_ids: &'a [AssetId],
}

impl RpcMethod for GetAccountVaultWitnesses<'_> {
    /// The part of the vault that the proofs open.
    type Output = PartialVault;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = proto::node::v2::GetAccountVaultWitnessesRequest {
            account_id: Some(self.account_id.into()),
            block_num: self.block_num.as_u32(),
            asset_ids: self.asset_ids.iter().copied().map(Into::into).collect(),
        };
        let response = client
            .send_v2_with_retry(RpcEndpoint::GetAccountVaultWitnesses, |mut api| {
                let request = request.clone();
                async move { api.v2.get_account_vault_witnesses(request).await }
            })
            .await?
            .into_inner();
        verify_block_num(Some(self.block_num), response.block_num.into())?;

        let partial_smt: PartialSmt = response
            .vault
            .ok_or_else(|| RpcError::ExpectedDataMissing("vault".into()))?
            .decode_and_verify()?;

        // `PartialVault::try_from_parts` rejects an asset ID that the tree does not track.
        PartialVault::try_from_parts(partial_smt, self.asset_ids.iter().copied())
            .map_err(|err| RpcError::InvalidResponse(format!("invalid vault witnesses: {err}")))
    }

    fn validate(&self, _vault: &Self::Output) -> Result<(), RpcError> {
        Ok(())
    }
}
