use std::fmt::Write;

use anyhow::{Context, Result};
use miden_client::account::AccountType;
use miden_client::auth::FALCON512_EIDOS_SCHEME_ID;
use miden_client::rpc::{GrpcError, RpcError};
use miden_protocol::block::{BlockCodePatch, BlockNumber};
use tracing::info;

use crate::ClientConfig;
use crate::tests::fpi::deploy_foreign_account;

// CODE REGISTRY TESTS
// ================================================================================================

/// The number of procedures in the custom component of each account that the test deploys.
const PROCEDURES_PER_ACCOUNT: usize = 240;

/// The node merges the code of a requested range into one patch, and it fails the request if the
/// patch exceeds the limits of a block patch. The node reports an internal error for such a range,
/// and it returns the same range in two parts.
///
/// The client splits a range on this error. This test fails if the node reports a different error.
pub async fn test_node_rejects_a_code_registry_range_over_the_patch_limits(
    client_config: ClientConfig,
) -> Result<()> {
    let mut client = client_config.into_client().await?;

    let genesis_code = client.test_rpc_api().sync_code_registry(None, BlockNumber::GENESIS).await?;
    let num_genesis_procedures = genesis_code.created_procedures().len();

    // Register procedures until the genesis block and the later blocks together hold more
    // procedures than one patch can hold. The procedures are unique, so that each deployment
    // registers new code.
    let num_accounts = BlockCodePatch::MAX_ROOTS.saturating_sub(num_genesis_procedures)
        / PROCEDURES_PER_ACCOUNT
        + 1;
    let salt = u64::from(rand::random::<u32>()) << 16;
    for account_index in 0..num_accounts {
        let mut code = String::new();
        for procedure_index in 0..PROCEDURES_PER_ACCOUNT {
            let value =
                salt + u64::try_from(account_index * PROCEDURES_PER_ACCOUNT + procedure_index)?;
            writeln!(
                code,
                "@account_procedure\npub proc procedure_{procedure_index}\n    push.{value} drop\nend"
            )?;
        }
        deploy_foreign_account(&mut client, AccountType::Public, code, FALCON512_EIDOS_SCHEME_ID)
            .await
            .with_context(|| format!("failed to deploy account {account_index}"))?;
        info!(account_index, num_accounts, "Deployed account");
    }
    client.sync_state().await?;
    let chain_tip = client.get_sync_height().await?;

    let error =
        client.test_rpc_api().sync_code_registry(None, chain_tip).await.expect_err(
            "the node should reject a range with more procedures than a patch can hold",
        );
    info!(num_genesis_procedures, num_accounts, %chain_tip, ?error, "Node rejected the range");
    assert!(
        matches!(error, RpcError::RequestError { error_kind: GrpcError::Internal, .. }),
        "unexpected error: {error:?}"
    );

    // The node returns the same range in two parts.
    let later_code = client
        .test_rpc_api()
        .sync_code_registry(Some(BlockNumber::GENESIS), chain_tip)
        .await?;
    assert!(
        num_genesis_procedures + later_code.created_procedures().len() > BlockCodePatch::MAX_ROOTS
    );

    Ok(())
}
