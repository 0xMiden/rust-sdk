use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_objects::DecodeMessageExt;
use miden_protocol::Word;
use miden_protocol::account::{AccountHeader, AccountId, AccountStorageHeader};
use miden_protocol::block::BlockNumber;

use crate::generated::node::v2::get_account_infos_request::AccountQuery;
use crate::generated::node::v2::get_account_infos_response::account_info;
use crate::validation::verify_block_num;
use crate::{GrpcClient, RpcMethod, generated as proto};

/// Fetches the headers of public accounts at a block.
pub struct GetAccountInfos<'a> {
    /// The block to read the accounts at.
    pub block_num: BlockNumber,
    /// The public accounts to read, each with the account commitment that the caller holds. The IDs
    /// must be distinct.
    pub accounts: &'a [(AccountId, Option<Word>)],
}

/// The state of one account in the response of [`GetAccountInfos`].
#[derive(Debug, Clone)]
pub enum AccountInfo {
    /// The headers of the account.
    Headers(AccountHeaders),
    /// The account has the commitment that the request holds for it.
    Unchanged,
    /// The account does not exist at the block.
    NotFound,
}

/// The headers of a public account.
#[derive(Debug, Clone)]
pub struct AccountHeaders {
    /// The account header.
    pub account_header: AccountHeader,
    /// The header of the account storage.
    pub storage_header: AccountStorageHeader,
    /// The procedure roots of the account code. The authentication procedure is first. The order is
    /// the order that the code commitment covers.
    pub procedure_roots: Vec<Word>,
}

impl RpcMethod for GetAccountInfos<'_> {
    /// The state of each account, in the order of the request.
    type Output = Vec<AccountInfo>;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = proto::node::v2::GetAccountInfosRequest {
            block_num: self.block_num.as_u32(),
            accounts: self
                .accounts
                .iter()
                .map(|(account_id, known_commitment)| AccountQuery {
                    account_id: Some((*account_id).into()),
                    known_commitment: known_commitment.map(Into::into),
                })
                .collect(),
        };
        let response = client
            .send_v2_with_retry(RpcEndpoint::GetAccountInfos, |mut api| {
                let request = request.clone();
                async move { api.v2.get_account_infos(request).await }
            })
            .await?
            .into_inner();
        verify_block_num(Some(self.block_num), response.block_num.into())?;

        if response.accounts.len() != self.accounts.len() {
            return Err(RpcError::InvalidResponse(format!(
                "node returned {} account infos but {} were requested",
                response.accounts.len(),
                self.accounts.len(),
            )));
        }

        response
            .accounts
            .into_iter()
            .zip(self.accounts)
            .map(|(info, (account_id, _))| {
                let returned_id: AccountId = info
                    .account_id
                    .ok_or_else(|| RpcError::ExpectedDataMissing("AccountInfo.account_id".into()))?
                    .decode_and_verify()?;
                if returned_id != *account_id {
                    return Err(RpcError::InvalidResponse(format!(
                        "node returned the info of account {returned_id} but {account_id} was \
                         requested"
                    )));
                }

                match info
                    .result
                    .ok_or_else(|| RpcError::ExpectedDataMissing("AccountInfo.result".into()))?
                {
                    account_info::Result::Headers(headers) => {
                        Ok(AccountInfo::Headers(headers.try_into()?))
                    },
                    account_info::Result::Unchanged(()) => Ok(AccountInfo::Unchanged),
                    account_info::Result::NotFound(()) => Ok(AccountInfo::NotFound),
                }
            })
            .collect()
    }

    fn validate(&self, infos: &Self::Output) -> Result<(), RpcError> {
        for (info, (account_id, known_commitment)) in infos.iter().zip(self.accounts) {
            match info {
                AccountInfo::Headers(headers) if headers.account_header.id() != *account_id => {
                    return Err(RpcError::InvalidResponse(format!(
                        "node returned the header of account {} but {account_id} was requested",
                        headers.account_header.id(),
                    )));
                },
                AccountInfo::Unchanged if known_commitment.is_none() => {
                    return Err(RpcError::InvalidResponse(format!(
                        "node reported account {account_id} as unchanged but the request holds no \
                         commitment for it"
                    )));
                },
                _ => {},
            }
        }
        Ok(())
    }
}

impl TryFrom<proto::node::v2::AccountHeaders> for AccountHeaders {
    type Error = RpcError;

    fn try_from(headers: proto::node::v2::AccountHeaders) -> Result<Self, Self::Error> {
        let account_header: AccountHeader = headers
            .account_header
            .ok_or_else(|| RpcError::ExpectedDataMissing("AccountHeaders.account_header".into()))?
            .decode_and_verify()?;
        let storage_header: AccountStorageHeader = headers
            .storage_header
            .ok_or_else(|| RpcError::ExpectedDataMissing("AccountHeaders.storage_header".into()))?
            .decode_and_verify()?;
        let procedure_roots = headers
            .procedure_roots
            .into_iter()
            .map(Word::try_from)
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            account_header,
            storage_header,
            procedure_roots,
        })
    }
}
