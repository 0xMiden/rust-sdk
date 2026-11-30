## Troubleshooting and transaction lifecycle

This guide helps you troubleshoot common issues and understand the end-to-end lifecycle of transactions and notes in the Miden client.

### Actionable error hints

#### `ClientError::MissingOutputRecipients`
- Cause: The MASM program emitted an output note whose recipient was not listed in `TransactionRequestBuilder::expected_output_recipients(...)`.
- Fix: Reconcile the MASM recipient data with the Rust note structs and update the expected recipients so that the expected recipients are part of the transaction outputs.

#### `TransactionRequestError::NoInputNotesNorAccountChange`
- Cause: The transaction neither consumes input notes nor mutates tracked account state.
- Fix: Add at least one authenticated/unauthenticated input note or include an explicit account state update in the request.

#### `TransactionRequestError::StorageSlotNotFound`
- Cause: The request referenced an account storage slot that does not exist, often because the ABI layout is incorrectly addressed (auth component is always the first component in the account component list).
- Fix: Verify the account ABI and component ordering, then adjust the slot index used in the transaction.

#### `TransactionExecutorError::ForeignAccountNotAnchoredInReference`
- Cause: The foreign account proof was generated against a different block than the request’s reference block.
- Fix: Re-fetch the foreign account proof anchored at the correct reference block and retry.

#### `TransactionExecutorError::TransactionProgramExecutionFailed`
- Cause: The MASM kernel failed during execution (e.g., failed assertion or constraint violation).
- Fix: Re-run with the debug mode, capture VM diagnostics and inspect the source manager output to understand why execution failed.

#### `ClientError::NoteNotFoundOnChain(Note ID)`/`RpcError::NoteNotFound(Note ID)`
- Cause: The note has not been found on chain, or the input ID is incorrect.
- Fix: Verify the note ID, ensure it has been committed, and run sync the client before retrying.

#### `RpcError::RequestError` with a `FutureBlock` endpoint error
- Cause: A sync request asked for a block that is ahead of the chain tip of the node that served it. This usually happens when a follower node is behind the network.
- Fix: Retry the request after a short delay. The node serves the block when it catches up.

#### `RpcError::RequestError` with the `Unimplemented` error kind for `sync_chain_mmr_v2`
- Cause: The node does not serve the `SyncChainMmrV2` endpoint. The client syncs the chain with this endpoint, so that it can verify each change of the validator set of the network.
- Fix: Connect to a node version that serves `SyncChainMmrV2`.

#### `ClientError::ChainValidationError` for a block header without valid validator signatures
- Cause: The validator set that the client trusts did not sign a block header that the node returned. A client version that syncs with `SyncChainMmr` reports this error for the chain tip after the network changes its validator set, because it cannot verify the change.
- Fix: Upgrade the client to a version that syncs with `SyncChainMmrV2`. If the client is up to date, the node returned a block that the trusted validator set did not sign. Connect to a node that you trust.

#### `ClientError::AccountNotAllowlisted(AccountId)`
- Cause: The network enforces an account allowlist, and the submitted transaction or batch would create an account that is not registered on it. Only account creation is gated; network accounts are exempt.
- Fix: Register the account with `Client::register_account` and the invitation code from the network operator before its first transaction. `Client::is_account_allowed` answers whether the network accepts the account.

#### `RpcError::RequestError` with `EndpointError::RegisterAccount(...)`
- Cause: The node rejected the registration: `InvitationNotFound` for an unknown code, `AlreadyRegistered` when the code is bound to a different account or the account is already registered, and `InvalidRequest` for an empty code or an unreadable account ID.
- Fix: Send the code exactly as received. An account that is already registered needs no action. Sync to receive the funding note the network may have paid it.

#### `ClientError::AccountAlreadyAllowed(AccountId)`
- Cause: `Client::register_account` found that the node already allows the account, because it is registered or because the network does not enforce an allowlist, and did not send the invitation code.
- Fix: No registration is needed. Keep the code for a different account.
