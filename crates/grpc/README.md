# Miden Client gRPC

Default gRPC clients for the services that a Miden client uses: the node, the note transport service and the remote prover.

- `GrpcClient`, which implements the `NodeRpcClient` trait from `miden-client-core` and talks to a Miden node over gRPC. It rejects node responses that do not match the request
- `RpcMethod` and the `v1` and `v2` modules, with one type per endpoint of each node RPC API version, for callers that choose the API version of each call
- `RpcStreamMethod` and `GrpcClient::subscribe`, which open a server-streaming endpoint and validate each item of the stream
- `Endpoint`, the address of the node, with presets for the public networks
- The protobuf code generated from the node RPC API, and the conversions between its messages and the `miden-client-core` types
- The parsing of the typed errors that the node returns
- `note_transport::GrpcNoteTransportClient`, which implements the `NoteTransportClient` trait from `miden-client-core` and exchanges private notes with the note transport service
- `remote_prover::RemoteTransactionProver`, which sends a transaction witness to a remote prover and returns the proven transaction

On native targets, the clients use the `tonic` transport with TLS. On `wasm32` targets, they use `tonic-web-wasm-client`.

## Quick Start

Add to `Cargo.toml`:

```toml
miden-client-core = { version = "1.0.0-rc.1" }
miden-client-grpc = { version = "1.0.0-rc.1" }
```

To build for `wasm32`, turn off the default features:

```toml
miden-client-grpc = { version = "1.0.0-rc.1", default-features = false }
```

## Usage

```rust
use miden_client_core::rpc::NodeRpcClient;
use miden_client_grpc::{Endpoint, GrpcClient};

let client = GrpcClient::new(&Endpoint::testnet(), 10_000);
let (block_header, _) = client.get_block_header_by_number(None, false).await?;
```

`NodeRpcClient` uses `miden.node.v2` for code witnesses and `miden.node.v1` for the other endpoints. Use `GrpcClient::call` to select the API version for a call.

```rust
use miden_client_grpc::{Endpoint, GrpcClient, v1};

let client = GrpcClient::new(&Endpoint::testnet(), 10_000);
let response = client
    .call(v1::GetBlockHeaderByNumber {
        block_num: None,
        include_mmr_proof: true,
        include_protocol_config: false,
    })
    .await?;
```

The `v2` module has the endpoints of the `miden.node.v2` API. `SyncChainMmr` returns a checkpoint at the first validator configuration change or at the target. Verify each checkpoint before continuing from `checkpoint.block_to`. If the first request omitted the target, use the returned `chain_tip` as the target for the remaining calls.

```rust
use miden_client_core::rpc::domain::sync::SyncTarget;
use miden_client_grpc::{Endpoint, GrpcClient, v2};
use miden_protocol::block::BlockNumber;

let client = GrpcClient::new(&Endpoint::testnet(), 10_000);
let response = client
    .call(v2::SyncChainMmr {
        current_block_height: BlockNumber::GENESIS,
        upper_bound: SyncTarget::CommittedChainTip,
        target_block_num: Some(BlockNumber::from(100u32)),
    })
    .await?;
```

The `v2` sync and transaction-lookup endpoints (`SyncAccountVault`, `SyncAccountStorageMaps`, `SyncNotes`, `SyncNullifiers`, `SyncTransactions`, and `GetTransactionsById`) are server-streaming methods opened with `GrpcClient::subscribe`:

```rust
use futures::StreamExt;
use miden_client_grpc::{Endpoint, GrpcClient, v2};
use miden_protocol::block::BlockNumber;

let client = GrpcClient::new(&Endpoint::testnet(), 10_000);
let range = v2::SyncRange::new(None, BlockNumber::from(100u32));
let mut stream = client
    .subscribe(v2::SyncNullifiers::new(range, vec![0x1234]))
    .await?;
while let Some(update) = stream.next().await {
    let update = update?;
    println!("nullifier {} at block {}", update.nullifier.to_hex(), update.block_num);
}
```

A node that does not serve the `miden.node.v2` API answers these calls with an `Unimplemented` status.

## Features

| Feature | Description                                                                        |
|---------|------------------------------------------------------------------------------------|
| `std`   | Enables the native `tonic` transport with TLS and the `std` features of the Miden dependencies. On by default. Turn it off for `wasm32`. |

## License
This project is licensed under the MIT License. See the [LICENSE](../../LICENSE) file for details.
