use std::collections::BTreeSet;

use miden_client_core::errors::RpcError;
use miden_client_core::rpc::domain::transaction::TransactionRecord;
use miden_client_core::rpc::{RpcEndpoint, RpcStream};
use miden_protocol::account::AccountId;
use miden_protocol::block::BlockNumber;

use super::SyncRange;
use crate::{GrpcClient, RpcStreamMethod, generated as proto};

/// Streams committed transaction records for a set of accounts in a block range.
///
/// Records arrive in block order and, within a block, in execution order. The number of account IDs
/// must not exceed [`LimitsResponse::account_ids_limit`].
///
/// [`LimitsResponse::account_ids_limit`]: super::LimitsResponse::account_ids_limit
pub struct SyncTransactions {
    /// The block range to scan.
    range: SyncRange,
    /// The accounts whose transactions to fetch.
    account_ids: BTreeSet<AccountId>,
    /// The `(block_num, transaction_index)` of the previous validated record.
    previous_position: Option<(BlockNumber, u32)>,
}

impl SyncTransactions {
    /// Returns a stream request for transactions of `account_ids` in `range`.
    pub fn new(range: SyncRange, account_ids: Vec<AccountId>) -> Self {
        Self {
            range,
            account_ids: account_ids.into_iter().collect(),
            previous_position: None,
        }
    }

    /// Decodes one item of the `SyncTransactions` stream.
    pub(crate) fn decode(
        response: proto::node::v2::SyncTransactionsResponse,
    ) -> Result<TransactionRecord, RpcError> {
        let transaction = response.transaction.ok_or(RpcError::ExpectedDataMissing(
            "SyncTransactionsResponse.transaction".to_string(),
        ))?;

        proto::node::v1::TransactionRecord::from(transaction).try_into()
    }
}

impl RpcStreamMethod for SyncTransactions {
    type Item = TransactionRecord;

    async fn open(&self, client: &GrpcClient) -> Result<RpcStream<Self::Item>, RpcError> {
        let request = proto::node::v2::SyncTransactionsRequest {
            range: Some(self.range.into()),
            account_ids: self.account_ids.iter().copied().map(Into::into).collect(),
        };

        client
            .open_v2_stream(
                RpcEndpoint::SyncTransactions,
                move |mut rpc_api| {
                    let request = request.clone();
                    async move { rpc_api.v2.sync_transactions(request).await }
                },
                Self::decode,
            )
            .await
    }

    fn validate(&mut self, item: &Self::Item) -> Result<(), RpcError> {
        let account_id = item.transaction_header.account_id();
        if !self.account_ids.contains(&account_id) {
            let list =
                self.account_ids.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
            return Err(RpcError::InvalidResponse(format!(
                "node returned transaction for account {account_id} but [{list}] were requested"
            )));
        }

        if !self.range.contains(item.block_num) {
            return Err(RpcError::InvalidResponse(format!(
                "node returned transaction {} at block {} outside requested range ({:?}, {}]",
                item.transaction_header.id(),
                item.block_num,
                self.range.from_block_exclusive,
                self.range.to_block_inclusive,
            )));
        }

        let position = (item.block_num, item.transaction_index);
        if let Some(previous) = self.previous_position
            && position <= previous
        {
            return Err(RpcError::InvalidResponse(format!(
                "node returned transaction {} at position {position:?} after {previous:?}",
                item.transaction_header.id(),
            )));
        }

        self.previous_position = Some(position);
        Ok(())
    }
}
