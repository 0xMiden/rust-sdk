use std::collections::BTreeSet;

use miden_client_core::errors::RpcError;
use miden_client_core::rpc::domain::transaction::TransactionRecord;
use miden_client_core::rpc::{RpcEndpoint, RpcStream};
use miden_protocol::block::BlockNumber;
use miden_protocol::transaction::TransactionId;

use crate::{GrpcClient, RpcStreamMethod, generated as proto};

/// Streams requested transactions committed at or before an explicit target block.
///
/// A completed stream omits any requested ID that the chain did not commit by `target_block_num`.
/// The number of transaction IDs must not exceed [`LimitsResponse::transaction_ids_limit`].
///
/// [`LimitsResponse::transaction_ids_limit`]: super::LimitsResponse::transaction_ids_limit
pub struct GetTransactionsById {
    /// The inclusive target block number for the lookup.
    target_block_num: BlockNumber,
    /// The requested transaction IDs.
    transaction_ids: BTreeSet<TransactionId>,
    /// Transaction IDs already seen in this stream.
    seen_transaction_ids: BTreeSet<TransactionId>,
}

impl GetTransactionsById {
    /// Returns a stream request for `transaction_ids` committed at or before `target_block_num`.
    pub fn new(target_block_num: BlockNumber, transaction_ids: Vec<TransactionId>) -> Self {
        Self {
            target_block_num,
            transaction_ids: transaction_ids.into_iter().collect(),
            seen_transaction_ids: BTreeSet::new(),
        }
    }

    /// Decodes one item of the `GetTransactionsById` stream.
    pub(crate) fn decode(
        response: proto::node::v2::GetTransactionsByIdResponse,
    ) -> Result<TransactionRecord, RpcError> {
        let transaction = response.transaction.ok_or(RpcError::ExpectedDataMissing(
            "GetTransactionsByIdResponse.transaction".to_string(),
        ))?;

        proto::node::v1::TransactionRecord::from(transaction).try_into()
    }
}

impl RpcStreamMethod for GetTransactionsById {
    type Item = TransactionRecord;

    async fn open(&self, client: &GrpcClient) -> Result<RpcStream<Self::Item>, RpcError> {
        let request = proto::node::v2::GetTransactionsByIdRequest {
            target_block_num: Some(self.target_block_num.as_u32()),
            transaction_ids: self.transaction_ids.iter().copied().map(Into::into).collect(),
        };

        client
            .open_v2_stream(
                RpcEndpoint::GetTransactionsById,
                move |mut rpc_api| {
                    let request = request.clone();
                    async move { rpc_api.v2.get_transactions_by_id(request).await }
                },
                Self::decode,
            )
            .await
    }

    fn validate(&mut self, item: &Self::Item) -> Result<(), RpcError> {
        let tx_id = item.transaction_header.id();
        if !self.transaction_ids.contains(&tx_id) {
            return Err(RpcError::InvalidResponse(format!(
                "node returned unrequested transaction {tx_id}"
            )));
        }

        if !self.seen_transaction_ids.insert(tx_id) {
            return Err(RpcError::InvalidResponse(format!(
                "node returned duplicate transaction {tx_id}"
            )));
        }

        if item.block_num > self.target_block_num {
            return Err(RpcError::InvalidResponse(format!(
                "node returned transaction {tx_id} at block {} above target block {}",
                item.block_num, self.target_block_num,
            )));
        }

        Ok(())
    }
}
