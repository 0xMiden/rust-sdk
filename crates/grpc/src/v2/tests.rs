use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use futures::StreamExt;
use miden_client_core::errors::node::{
    EndpointError,
    GetTransactionsByIdError,
    SyncAccountVaultError,
    SyncNullifiersError,
};
use miden_client_core::errors::{GrpcError, RpcError};
use miden_client_core::rpc::domain::block::{SubscribedBlock, SubscribedProof};
use miden_client_core::rpc::domain::note::{CommittedNote, FetchedNote};
use miden_client_core::rpc::domain::nullifier::NullifierUpdate;
use miden_client_core::rpc::domain::transaction::TransactionRecord;
use miden_client_core::rpc::{NodeRpcClient, RpcEndpoint};
use miden_protocol::account::{AccountId, StorageMapKey, StorageSlotName};
use miden_protocol::asset::{Asset, AssetId, FungibleAsset};
use miden_protocol::block::code_tree::{CodeTree, PartialCodeTree};
use miden_protocol::block::{
    BlockBody,
    BlockCodePatch,
    BlockHeader,
    BlockNumber,
    BlockSignatures,
    SignedBlock,
};
use miden_protocol::code::ProcedureRoot;
use miden_protocol::crypto::merkle::{MerklePath, SparseMerklePath};
use miden_protocol::note::{
    NoteAttachments,
    NoteDetailsCommitment,
    NoteId,
    NoteInclusionProof,
    NoteMetadata,
    NoteTag,
    NoteType,
    Nullifier,
    PartialNoteMetadata,
};
use miden_protocol::protocol_config::ProtocolConfig;
use miden_protocol::testing::account_id::{
    ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1,
    ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2,
    ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE,
    ACCOUNT_ID_SENDER,
};
use miden_protocol::transaction::{
    InputNotes,
    OrderedTransactionHeaders,
    PublicTransactionLogs,
    TransactionCodePatch,
    TransactionHeader,
    TransactionId,
};
use miden_protocol::{Felt, Word};
use miden_standards::note::StandardNote;
use miden_testing::MockChain;
use tonic::body::Body;
use tonic::codegen::{Service, http};
use tonic::server::{Grpc, ServerStreamingService, UnaryService};
use tonic::{Code, Request, Response, Status};
use tonic_prost::ProstCodec;

use super::{
    AccountVaultUpdate,
    BlockHeaderResponse,
    BlockSubscription,
    GetBlockByNumber,
    GetBlockHeaderByNumber,
    GetCodeWitnesses,
    GetNoteScriptByRoot,
    GetNotesById,
    GetTransactionsById,
    NoteBlockStart,
    ProofSubscription,
    Status as V2Status,
    StorageMapChange,
    StorageMapUpdate,
    SyncAccountStorageMaps,
    SyncAccountVault,
    SyncNoteRecord,
    SyncNotes,
    SyncNotesItem,
    SyncNullifiers,
    SyncRange,
    SyncTransactions,
};
use crate::{Endpoint, GrpcClient, RpcMethod, RpcStreamMethod, generated as proto};

// FIXTURES
// ================================================================================================

fn test_account_id() -> AccountId {
    AccountId::try_from(ACCOUNT_ID_SENDER).expect("test sender ID is well formed")
}

fn note_id(n: u32) -> NoteId {
    NoteId::from_raw(Word::from([n, 0, 0, 0]))
}

fn block_header(block_num: u32) -> BlockHeader {
    BlockHeader::mock(block_num, None, None, &[])
}

fn signed_block(block_num: u32) -> SignedBlock {
    let body = BlockBody::new_unchecked(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![OrderedTransactionHeaders::new_unchecked(Vec::new())],
        PublicTransactionLogs::default(),
        BlockCodePatch::default(),
    );
    let signatures = BlockSignatures::new(Vec::new()).expect("no signatures is a valid set");

    SignedBlock::new_unchecked(block_header(block_num), body, signatures)
}

fn inclusion_proof() -> NoteInclusionProof {
    let path =
        SparseMerklePath::from_parts(0, Vec::new()).expect("empty SparseMerklePath is valid");
    NoteInclusionProof::new(BlockNumber::GENESIS, 0, path)
        .expect("zero index is well below the per-block notes ceiling")
}

fn note_metadata(tag: NoteTag) -> NoteMetadata {
    NoteMetadata::new(
        PartialNoteMetadata::new(test_account_id(), NoteType::Public).with_tag(tag),
        &NoteAttachments::empty(),
    )
}

fn fetched_notes(ids: &[NoteId]) -> Vec<FetchedNote> {
    ids.iter()
        .map(|id| {
            FetchedNote::Private(
                *id,
                note_metadata(NoteTag::new(0)),
                NoteAttachments::empty(),
                inclusion_proof(),
            )
        })
        .collect()
}

fn is_invalid_response(result: Result<(), RpcError>) -> bool {
    result.is_err_and(|err| matches!(err, RpcError::InvalidResponse(_)))
}

// MOCK V2 SERVER
// ================================================================================================

#[derive(Default)]
struct MockState {
    paths: Mutex<Vec<String>>,
    headers: Mutex<Vec<tonic::metadata::MetadataMap>>,
    get_limits_calls: AtomicUsize,
    note_id_chunks: Mutex<Vec<usize>>,
    note_ids_limit: u32,
}

#[derive(Clone)]
struct MockV2Service {
    state: Arc<MockState>,
}

struct UnaryFn<F>(F);

impl<Req, Resp, Fut, F> UnaryService<Req> for UnaryFn<F>
where
    F: FnMut(Request<Req>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Response<Resp>, Status>> + Send + 'static,
{
    type Response = Resp;
    type Future = Pin<Box<dyn Future<Output = Result<Response<Resp>, Status>> + Send>>;

    fn call(&mut self, request: Request<Req>) -> Self::Future {
        Box::pin((self.0)(request))
    }
}

type VecItemStream<T> = futures::stream::Iter<std::vec::IntoIter<Result<T, Status>>>;

struct StreamFn<F>(F);

impl<Req, Resp, Fut, F> ServerStreamingService<Req> for StreamFn<F>
where
    Resp: Send + 'static,
    F: FnMut(Request<Req>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<Response<VecItemStream<Resp>>, Status>> + Send + 'static,
{
    type Response = Resp;
    type ResponseStream = VecItemStream<Resp>;
    type Future =
        Pin<Box<dyn Future<Output = Result<Response<Self::ResponseStream>, Status>> + Send>>;

    fn call(&mut self, request: Request<Req>) -> Self::Future {
        Box::pin((self.0)(request))
    }
}

impl MockV2Service {
    async fn handle_status(req: http::Request<Body>) -> http::Response<Body> {
        let mut grpc = Grpc::new(ProstCodec::<
            proto::node::v2::StatusResponse,
            proto::node::v2::StatusRequest,
        >::default());
        grpc.unary(
            UnaryFn(|_req: Request<proto::node::v2::StatusRequest>| async {
                Ok(Response::new(proto::node::v2::StatusResponse {
                    version: "test".into(),
                    genesis_commitment: None,
                    chain_tip: 1,
                    block_producer: None,
                }))
            }),
            req,
        )
        .await
    }

    async fn handle_get_limits(
        state: Arc<MockState>,
        req: http::Request<Body>,
    ) -> http::Response<Body> {
        let mut grpc = Grpc::new(ProstCodec::<
            proto::node::v2::GetLimitsResponse,
            proto::node::v2::GetLimitsRequest,
        >::default());
        grpc.unary(
            UnaryFn(move |_req: Request<proto::node::v2::GetLimitsRequest>| {
                let state = Arc::clone(&state);
                async move {
                    state.get_limits_calls.fetch_add(1, Ordering::SeqCst);
                    let mut endpoints = std::collections::HashMap::new();
                    for (endpoint, param, value) in [
                        ("GetNotesById", "note_id", state.note_ids_limit),
                        ("SyncNotes", "note_tag", 1000),
                        ("SyncNullifiers", "nullifier_prefix", 1000),
                        ("SyncTransactions", "account_id", 1000),
                        ("GetTransactionsById", "transaction_id", 1000),
                        ("GetCodeWitnesses", "procedure_root", 2),
                    ] {
                        endpoints.insert(
                            endpoint.into(),
                            proto::node::v2::EndpointLimits {
                                parameters: [(param.into(), value)].into(),
                            },
                        );
                    }
                    Ok(Response::new(proto::node::v2::GetLimitsResponse { endpoints }))
                }
            }),
            req,
        )
        .await
    }

    async fn handle_get_notes_by_id(
        state: Arc<MockState>,
        req: http::Request<Body>,
    ) -> http::Response<Body> {
        let mut grpc = Grpc::new(ProstCodec::<
            proto::node::v2::GetNotesByIdResponse,
            proto::node::v2::GetNotesByIdRequest,
        >::default());
        grpc.unary(
            UnaryFn(move |req: Request<proto::node::v2::GetNotesByIdRequest>| {
                let state = Arc::clone(&state);
                async move {
                    state.note_id_chunks.lock().unwrap().push(req.into_inner().note_ids.len());
                    Ok(Response::new(proto::node::v2::GetNotesByIdResponse { notes: Vec::new() }))
                }
            }),
            req,
        )
        .await
    }

    async fn handle_sync_nullifiers(req: http::Request<Body>) -> http::Response<Body> {
        let mut grpc = Grpc::new(ProstCodec::<
            proto::node::v2::SyncNullifiersResponse,
            proto::node::v2::SyncNullifiersRequest,
        >::default());
        grpc.server_streaming(
            StreamFn(|req: Request<proto::node::v2::SyncNullifiersRequest>| async move {
                let req = req.into_inner();
                if req.range.as_ref().is_some_and(|r| r.to_block_inclusive > 100) {
                    return Err(Status::with_details(
                        Code::InvalidArgument,
                        "target above tip",
                        vec![3u8].into(),
                    ));
                }
                let update = nullifier_update(0xabcd, 5);
                let stream: VecItemStream<proto::node::v2::SyncNullifiersResponse> =
                    futures::stream::iter(vec![Ok(proto::node::v2::SyncNullifiersResponse {
                        nullifier: Some(update.nullifier.as_word().into()),
                        last_updated_at: update.block_num.as_u32(),
                    })]);
                Ok(Response::new(stream))
            }),
            req,
        )
        .await
    }

    async fn handle_stream_error<Req, Resp>(
        req: http::Request<Body>,
        code: u8,
        message: String,
    ) -> http::Response<Body>
    where
        Req: prost::Message + Default + Send + 'static,
        Resp: prost::Message + Default + Send + 'static,
    {
        let mut grpc = Grpc::new(ProstCodec::<Resp, Req>::default());
        grpc.server_streaming(
            StreamFn(move |_req: Request<Req>| {
                let message = message.clone();
                async move {
                    Err::<Response<VecItemStream<Resp>>, _>(Status::with_details(
                        Code::InvalidArgument,
                        message,
                        vec![code].into(),
                    ))
                }
            }),
            req,
        )
        .await
    }
}

impl Service<http::Request<Body>> for MockV2Service {
    type Response = http::Response<Body>;
    type Error = std::convert::Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<Body>) -> Self::Future {
        let state = Arc::clone(&self.state);
        let path = req.uri().path().to_owned();
        state.paths.lock().unwrap().push(path.clone());
        let metadata = tonic::metadata::MetadataMap::from_headers(req.headers().clone());
        state.headers.lock().unwrap().push(metadata);

        match path.as_str() {
            "/miden.node.v2.NodeService/Status" => {
                Box::pin(async move { Ok(Self::handle_status(req).await) })
            },
            "/miden.node.v2.NodeService/GetLimits" => {
                Box::pin(async move { Ok(Self::handle_get_limits(state, req).await) })
            },
            "/miden.node.v2.NodeService/GetNotesById" => {
                Box::pin(async move { Ok(Self::handle_get_notes_by_id(state, req).await) })
            },
            "/miden.node.v2.NodeService/SyncNullifiers" => {
                Box::pin(async move { Ok(Self::handle_sync_nullifiers(req).await) })
            },
            "/miden.node.v2.NodeService/SyncAccountVault" => Box::pin(async move {
                Ok(Self::handle_stream_error::<
                    proto::node::v2::SyncAccountVaultRequest,
                    proto::node::v2::SyncAccountVaultResponse,
                >(req, 4, "pruned".to_owned())
                .await)
            }),
            "/miden.node.v2.NodeService/GetTransactionsById" => Box::pin(async move {
                Ok(Self::handle_stream_error::<
                    proto::node::v2::GetTransactionsByIdRequest,
                    proto::node::v2::GetTransactionsByIdResponse,
                >(req, 3, "target above tip".to_owned())
                .await)
            }),
            _ => Box::pin(async move {
                Ok(Status::unimplemented(format!("unexpected path {path}")).into_http())
            }),
        }
    }
}

async fn start_mock_v2_server(
    note_ids_limit: u32,
) -> (Endpoint, Arc<MockState>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = Endpoint::new(
        "http".into(),
        "127.0.0.1".into(),
        Some(listener.local_addr().unwrap().port()),
    );
    let state = Arc::new(MockState { note_ids_limit, ..Default::default() });
    let service = MockV2Service { state: Arc::clone(&state) };

    let handle = tokio::spawn(async move {
        let incoming = futures::stream::unfold(listener, |listener| async move {
            let socket = listener.accept().await.map(|(socket, _)| socket);
            Some((socket, listener))
        });
        tonic::transport::Server::builder()
            .serve_with_incoming(service, incoming)
            .await
            .unwrap();
    });

    (endpoint, state, handle)
}

// VALIDATION TESTS
// ================================================================================================

#[test]
fn get_block_by_number_verifies_block_num() {
    let response = (signed_block(5), None);
    let method = |block_num: u32| GetBlockByNumber {
        block_num: block_num.into(),
        include_proof: false,
    };

    method(5).validate(&response).expect("the requested block must be accepted");
    assert!(is_invalid_response(method(6).validate(&response)));
}

#[test]
fn get_block_header_by_number_verifies_block_num() {
    let response = BlockHeaderResponse {
        block_header: block_header(5),
        mmr_proof: None,
        protocol_config: None,
    };
    let method = |block_num: Option<u32>| GetBlockHeaderByNumber {
        block_num: block_num.map(BlockNumber::from),
        include_mmr_proof: false,
        include_protocol_config: false,
    };

    method(None)
        .validate(&response)
        .expect("a chain tip request must accept a header for any block");
    method(Some(5))
        .validate(&response)
        .expect("a header for the requested block must be accepted");
    assert!(is_invalid_response(method(Some(6)).validate(&response)));
}

#[test]
fn get_notes_by_id_verifies_note_ids() {
    let response = fetched_notes(&[note_id(1)]);

    GetNotesById { note_ids: &[note_id(1)] }
        .validate(&response)
        .expect("the requested note must be accepted");
    GetNotesById { note_ids: &[note_id(1), note_id(2)] }
        .validate(&response)
        .expect("a subset of the requested notes must be accepted");

    assert!(is_invalid_response(
        GetNotesById { note_ids: &[note_id(2)] }.validate(&response)
    ));
    assert!(is_invalid_response(GetNotesById { note_ids: &[] }.validate(&response)));
}

#[test]
fn get_note_script_by_root_verifies_script_root() {
    let script = StandardNote::P2ID.script();
    let method = GetNoteScriptByRoot { root: Word::from(script.root()) };

    method.validate(&None).expect("an unregistered root must pass through");
    method
        .validate(&Some(script))
        .expect("a script with the requested root must be accepted");
    assert!(is_invalid_response(method.validate(&Some(StandardNote::SWAP.script()))));
}

#[test]
fn block_subscription_validates_each_block() {
    let mut chain = MockChain::new();
    chain.prove_next_block().unwrap();
    chain.prove_next_block().unwrap();
    let config = chain.protocol_config().clone();
    let item = |block_num: usize, protocol_config: Option<&ProtocolConfig>| {
        let (header, body, signatures, _proof) =
            chain.proven_blocks()[block_num].clone().into_parts();
        SubscribedBlock {
            block: SignedBlock::new_unchecked(header, body, signatures),
            committed_chain_tip: 2u32.into(),
            protocol_config: protocol_config.cloned(),
        }
    };
    let validate = |block_from: u32, items: &[SubscribedBlock]| {
        let mut method = BlockSubscription::new(block_from.into());
        items.iter().try_for_each(|item| method.validate(item))
    };

    validate(0, &[item(0, Some(&config)), item(1, None), item(2, None)])
        .expect("consecutive blocks with the configuration on the first block must be accepted");

    assert!(is_invalid_response(validate(1, &[item(0, Some(&config))])));
    assert!(is_invalid_response(validate(0, &[item(0, Some(&config)), item(2, None)])));
    let other_config = ProtocolConfig::current(AssetId::new_fungible(
        ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2.try_into().unwrap(),
    ))
    .unwrap();
    assert!(is_invalid_response(validate(0, &[item(0, Some(&other_config))])));
    assert!(matches!(validate(0, &[item(0, None)]), Err(RpcError::ExpectedDataMissing(_))));
}

#[test]
fn proof_subscription_validates_each_proof() {
    let mut chain = MockChain::new();
    chain.prove_next_block().unwrap();
    chain.prove_next_block().unwrap();
    let item = |block_num: usize| {
        let (header, _body, _signatures, proof) =
            chain.proven_blocks()[block_num].clone().into_parts();
        SubscribedProof {
            block_num: header.block_num(),
            proof,
            proven_chain_tip: 2u32.into(),
        }
    };
    let validate = |block_from: u32, items: &[SubscribedProof]| {
        let mut method = ProofSubscription::new(block_from.into());
        items.iter().try_for_each(|item| method.validate(item))
    };

    validate(0, &[item(0), item(1), item(2)]).expect("consecutive proofs must be accepted");
    assert!(is_invalid_response(validate(1, &[item(0)])));
    assert!(is_invalid_response(validate(0, &[item(0), item(2)])));
    let stale_tip = SubscribedProof { proven_chain_tip: 1u32.into(), ..item(2) };
    assert!(is_invalid_response(validate(2, &[stale_tip])));
}

// TRANSPORT AND LIMITS TESTS
// ================================================================================================

#[tokio::test]
async fn v2_requests_send_headers_and_updated_genesis_commitment() {
    let (endpoint, state, server) = start_mock_v2_server(2).await;
    let client = GrpcClient::new(&endpoint, 5_000).with_bearer_auth("secret-token".into());

    client.call(V2Status).await.unwrap();

    let commitment = Word::from([1u32, 2, 3, 4]);
    client.set_genesis_commitment(commitment).await.unwrap();

    client.call(V2Status).await.unwrap();

    let paths = state.paths.lock().unwrap();
    assert_eq!(
        paths.as_slice(),
        &["/miden.node.v2.NodeService/Status", "/miden.node.v2.NodeService/Status"]
    );

    let headers = state.headers.lock().unwrap();
    assert_eq!(headers[0].get("accept").unwrap().to_str().unwrap(), "application/vnd.miden");
    assert_eq!(headers[0].get("authorization").unwrap(), "Bearer secret-token");
    assert_eq!(
        headers[1].get("accept").unwrap().to_str().unwrap(),
        format!("application/vnd.miden; genesis={}", commitment.to_hex())
    );
    assert_eq!(headers[1].get("authorization").unwrap(), "Bearer secret-token");

    server.abort();
}

#[tokio::test]
async fn get_notes_by_id_caches_v2_limits_and_chunks_requests() {
    let (endpoint, state, server) = start_mock_v2_server(2).await;
    let client = GrpcClient::new(&endpoint, 5_000);

    // An empty list sends no requests and does not fetch limits.
    let empty = client.call(GetNotesById { note_ids: &[] }).await.unwrap();
    assert!(empty.is_empty());
    assert_eq!(state.get_limits_calls.load(Ordering::SeqCst), 0);
    assert!(state.note_id_chunks.lock().unwrap().is_empty());

    let five: Vec<NoteId> = (1..=5).map(note_id).collect();
    client.call(GetNotesById { note_ids: &five }).await.unwrap();
    assert_eq!(state.get_limits_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.note_id_chunks.lock().unwrap().as_slice(), &[2, 2, 1]);

    // A later call reuses the cached v2 limits.
    let three: Vec<NoteId> = (10..=12).map(note_id).collect();
    client.call(GetNotesById { note_ids: &three }).await.unwrap();
    assert_eq!(state.get_limits_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.note_id_chunks.lock().unwrap().as_slice(), &[2, 2, 1, 2, 1]);

    server.abort();
}

// STREAMING SYNC AND TRANSACTION LOOKUP TESTS
// ================================================================================================

fn other_account_id() -> AccountId {
    AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE)
        .expect("test account ID is well formed")
}

fn faucet_account_id(raw: u128) -> AccountId {
    AccountId::try_from(raw).expect("test faucet ID is well formed")
}

fn nullifier_update(prefix: u16, block_num: u32) -> NullifierUpdate {
    let nullifier = Nullifier::from_raw(Word::new([
        Felt::ZERO,
        Felt::ZERO,
        Felt::ZERO,
        Felt::new_unchecked(u64::from(prefix) << 48),
    ]));
    NullifierUpdate { nullifier, block_num: block_num.into() }
}

fn inclusion_proof_at(block_num: u32) -> NoteInclusionProof {
    let path =
        SparseMerklePath::from_parts(0, Vec::new()).expect("empty SparseMerklePath is valid");
    NoteInclusionProof::new(block_num.into(), 0, path)
        .expect("zero index is well below the per-block notes ceiling")
}

fn transaction_record(
    account_id: AccountId,
    block_num: u32,
    transaction_index: u32,
    nonce_seed: u32,
) -> TransactionRecord {
    TransactionRecord::new(
        block_num.into(),
        transaction_index,
        TransactionHeader::new(
            account_id,
            Word::from([nonce_seed, 0, 0, 0]),
            Word::from([nonce_seed, 1, 0, 0]),
            InputNotes::new_unchecked(vec![]),
            vec![],
            Word::empty(),
            TransactionCodePatch::default().commitment(),
        )
        .unwrap(),
        vec![],
        vec![],
        vec![],
    )
}

#[test]
fn sync_range_contains_respects_exclusive_start_and_inclusive_target() {
    let from_genesis = SyncRange::new(None, BlockNumber::from(3u32));
    assert!(from_genesis.contains(BlockNumber::GENESIS));
    assert!(from_genesis.contains(BlockNumber::from(3u32)));
    assert!(!from_genesis.contains(BlockNumber::from(4u32)));

    let window = SyncRange::new(Some(BlockNumber::from(2u32)), BlockNumber::from(5u32));
    assert!(!window.contains(BlockNumber::from(2u32)));
    assert!(window.contains(BlockNumber::from(3u32)));
    assert!(window.contains(BlockNumber::from(5u32)));
    assert!(!window.contains(BlockNumber::from(6u32)));

    let empty = SyncRange::new(Some(BlockNumber::from(5u32)), BlockNumber::from(5u32));
    assert!(!empty.contains(BlockNumber::from(5u32)));
}

#[test]
fn sync_account_vault_decodes_and_validates_stream() {
    let asset = Asset::from(
        FungibleAsset::new(faucet_account_id(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1), 100).unwrap(),
    );
    let other_asset = Asset::from(
        FungibleAsset::new(faucet_account_id(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2), 50).unwrap(),
    );

    let decoded = SyncAccountVault::decode(proto::node::v2::SyncAccountVaultResponse {
        vault_key: Some(Word::from(asset.id()).into()),
        asset: Some(asset.into()),
        last_updated_at: 3,
    })
    .unwrap();
    assert_eq!(
        decoded,
        AccountVaultUpdate {
            asset_id: asset.id(),
            asset: Some(asset),
            last_updated_at: BlockNumber::from(3u32),
        }
    );

    let removal = SyncAccountVault::decode(proto::node::v2::SyncAccountVaultResponse {
        vault_key: Some(Word::from(asset.id()).into()),
        asset: None,
        last_updated_at: 4,
    })
    .unwrap();
    assert!(removal.asset.is_none());

    // Mismatched vault key and asset ID.
    let mismatch = SyncAccountVault::decode(proto::node::v2::SyncAccountVaultResponse {
        vault_key: Some(Word::from(asset.id()).into()),
        asset: Some(other_asset.into()),
        last_updated_at: 3,
    });
    assert!(matches!(mismatch, Err(RpcError::InvalidResponse(_))));

    // Missing vault key.
    let missing = SyncAccountVault::decode(proto::node::v2::SyncAccountVaultResponse {
        vault_key: None,
        asset: None,
        last_updated_at: 3,
    });
    assert!(matches!(missing, Err(RpcError::ExpectedDataMissing(_))));

    let range = SyncRange::new(Some(BlockNumber::from(2u32)), BlockNumber::from(5u32));
    let mut method = SyncAccountVault::new(range, other_account_id());
    method.validate(&decoded).unwrap();
    method.validate(&decoded).unwrap();
    method.validate(&removal).unwrap();

    // Non-monotonic block order is rejected.
    assert!(is_invalid_response(method.validate(&decoded)));
    // Out-of-range blocks are rejected.
    let below = AccountVaultUpdate {
        last_updated_at: BlockNumber::from(2u32),
        ..decoded.clone()
    };
    assert!(is_invalid_response(
        SyncAccountVault::new(range, other_account_id()).validate(&below)
    ));
    let above = AccountVaultUpdate {
        last_updated_at: BlockNumber::from(6u32),
        ..decoded
    };
    assert!(is_invalid_response(
        SyncAccountVault::new(range, other_account_id()).validate(&above)
    ));
}

#[test]
fn sync_account_storage_maps_decodes_and_validates_stream() {
    let slot_name = StorageSlotName::new("miden::test::map").unwrap();
    let key = StorageMapKey::new(Word::from([1u32, 2, 3, 4]));
    let value = Word::from([5u32, 6, 7, 8]);

    let entry = SyncAccountStorageMaps::decode(proto::node::v2::SyncAccountStorageMapsResponse {
        slot_name: slot_name.to_string(),
        last_updated_at: 3,
        change: Some(proto::node::v2::sync_account_storage_maps_response::Change::EntryUpdate(
            proto::node::v2::sync_account_storage_maps_response::EntryUpdate {
                key: Some(key.as_word().into()),
                value: Some(value.into()),
            },
        )),
    })
    .unwrap();
    assert_eq!(
        entry,
        StorageMapUpdate {
            slot_name: slot_name.clone(),
            last_updated_at: BlockNumber::from(3u32),
            change: StorageMapChange::EntryUpdate { key, value },
        }
    );

    let removed = SyncAccountStorageMaps::decode(proto::node::v2::SyncAccountStorageMapsResponse {
        slot_name: slot_name.to_string(),
        last_updated_at: 4,
        change: Some(proto::node::v2::sync_account_storage_maps_response::Change::MapRemoved(
            proto::node::v2::sync_account_storage_maps_response::MapRemoved {},
        )),
    })
    .unwrap();
    assert_eq!(removed.change, StorageMapChange::MapRemoved);

    let missing_change =
        SyncAccountStorageMaps::decode(proto::node::v2::SyncAccountStorageMapsResponse {
            slot_name: slot_name.to_string(),
            last_updated_at: 3,
            change: None,
        });
    assert!(matches!(missing_change, Err(RpcError::ExpectedDataMissing(_))));

    let range = SyncRange::new(Some(BlockNumber::from(2u32)), BlockNumber::from(5u32));
    let mut method = SyncAccountStorageMaps::new(range, other_account_id());
    method.validate(&entry).unwrap();
    method.validate(&removed).unwrap();
    assert!(is_invalid_response(method.validate(&entry)));

    let below = StorageMapUpdate {
        last_updated_at: BlockNumber::from(2u32),
        ..entry
    };
    assert!(is_invalid_response(
        SyncAccountStorageMaps::new(range, other_account_id()).validate(&below)
    ));
}

#[test]
fn sync_notes_decodes_and_validates_frames() {
    let tag = NoteTag::new(42);
    let other_tag = NoteTag::new(99);
    let metadata = note_metadata(tag);
    let details_commitment = NoteDetailsCommitment::from_raw(Word::from([7u32, 0, 0, 0]));
    let expected_id = NoteId::new(details_commitment, &metadata);
    let proof = inclusion_proof_at(3);

    let proto_record = proto::node::v2::NoteSyncRecord {
        metadata: Some(proto::node::v2::NoteSyncMetadata {
            sender: Some(metadata.sender().into()),
            note_type: proto::note::NoteType::from(metadata.note_type()).into(),
            tag: metadata.tag().into(),
            attachments: Vec::new(),
            version: proto::note::NoteVersion::V1 as i32,
        }),
        inclusion_proof: Some((&expected_id, &proof).into()),
        details_commitment: Some(details_commitment.as_word().into()),
    };

    let decoded = SyncNotes::decode(proto::node::v2::SyncNotesResponse {
        item: Some(proto::node::v2::sync_notes_response::Item::Note(proto_record.clone())),
    })
    .unwrap();
    assert!(matches!(decoded, SyncNotesItem::Note(ref rec) if *rec.note.note_id() == expected_id));

    // A mismatched details commitment cannot reproduce the note ID in the inclusion proof.
    let mut bad_record = proto_record;
    bad_record.details_commitment = Some(Word::from([8u32, 0, 0, 0]).into());
    let mismatch = SyncNotes::decode(proto::node::v2::SyncNotesResponse {
        item: Some(proto::node::v2::sync_notes_response::Item::Note(bad_record)),
    });
    assert!(matches!(mismatch, Err(RpcError::InvalidResponse(_))));

    let block_item = |block_num: u32| {
        SyncNotesItem::Block(NoteBlockStart {
            block_header: block_header(block_num),
            mmr_path: MerklePath::new(Vec::new()),
        })
    };
    let note_item = |block_num: u32, note_tag: NoteTag| {
        let meta = note_metadata(note_tag);
        let id = NoteId::new(details_commitment, &meta);
        SyncNotesItem::Note(SyncNoteRecord {
            note: CommittedNote::new(id, meta, inclusion_proof_at(block_num)),
            details_commitment,
        })
    };

    let range = SyncRange::new(Some(BlockNumber::from(2u32)), BlockNumber::from(5u32));
    let tags = BTreeSet::from([tag]);

    let mut method = SyncNotes::new(range, tags.clone());
    method.validate(&block_item(3)).unwrap();
    method.validate(&note_item(3, tag)).unwrap();
    method.validate(&block_item(5)).unwrap();
    method.validate(&note_item(5, tag)).unwrap();

    // A note before any block frame is rejected.
    assert!(is_invalid_response(
        SyncNotes::new(range, tags.clone()).validate(&note_item(3, tag))
    ));
    // A repeated or out-of-order block frame is rejected.
    let mut dup_block = SyncNotes::new(range, tags.clone());
    dup_block.validate(&block_item(3)).unwrap();
    assert!(is_invalid_response(dup_block.validate(&block_item(3))));
    // A note belonging to another block is rejected.
    let mut wrong_note_block = SyncNotes::new(range, tags.clone());
    wrong_note_block.validate(&block_item(3)).unwrap();
    assert!(is_invalid_response(wrong_note_block.validate(&note_item(4, tag))));
    // An unrequested tag is rejected.
    let mut wrong_tag = SyncNotes::new(range, tags.clone());
    wrong_tag.validate(&block_item(3)).unwrap();
    assert!(is_invalid_response(wrong_tag.validate(&note_item(3, other_tag))));
    // A block outside the range is rejected.
    assert!(is_invalid_response(SyncNotes::new(range, tags).validate(&block_item(2))));
}

#[test]
fn sync_nullifiers_validates_prefix_and_range() {
    let range = SyncRange::new(Some(BlockNumber::from(10u32)), BlockNumber::from(20u32));
    let mut method = SyncNullifiers::new(range, vec![0xabcd]);

    method.validate(&nullifier_update(0xabcd, 11)).unwrap();
    method.validate(&nullifier_update(0xabcd, 20)).unwrap();

    assert!(is_invalid_response(method.validate(&nullifier_update(0x1234, 15))));
    assert!(is_invalid_response(method.validate(&nullifier_update(0xabcd, 10))));
    assert!(is_invalid_response(method.validate(&nullifier_update(0xabcd, 21))));
}

#[test]
fn sync_transactions_validates_accounts_range_and_order() {
    let requested = test_account_id();
    let other = other_account_id();
    let range = SyncRange::new(Some(BlockNumber::from(2u32)), BlockNumber::from(5u32));

    let mut method = SyncTransactions::new(range, vec![requested]);
    let tx_3_0 = transaction_record(requested, 3, 0, 1);
    let tx_3_1 = transaction_record(requested, 3, 1, 2);
    let tx_5_0 = transaction_record(requested, 5, 0, 3);
    method.validate(&tx_3_0).unwrap();
    method.validate(&tx_3_1).unwrap();
    method.validate(&tx_5_0).unwrap();

    // Non-increasing position is rejected.
    assert!(is_invalid_response(method.validate(&tx_5_0)));
    assert!(is_invalid_response(method.validate(&tx_3_1)));

    // Wrong account is rejected.
    let wrong_account = transaction_record(other, 3, 0, 4);
    assert!(is_invalid_response(
        SyncTransactions::new(range, vec![requested]).validate(&wrong_account)
    ));

    // Out-of-range block is rejected.
    let below = transaction_record(requested, 2, 0, 5);
    assert!(is_invalid_response(
        SyncTransactions::new(range, vec![requested]).validate(&below)
    ));
    let above = transaction_record(requested, 6, 0, 6);
    assert!(is_invalid_response(
        SyncTransactions::new(range, vec![requested]).validate(&above)
    ));
}

#[test]
fn get_transactions_by_id_validates_ids_duplicates_and_target() {
    let account = test_account_id();
    let tx_a = transaction_record(account, 3, 0, 1);
    let tx_b = transaction_record(account, 5, 0, 2);
    let tx_unrequested = transaction_record(account, 4, 0, 3);
    let tx_above_target = transaction_record(account, 6, 0, 4);

    let id_a = tx_a.transaction_header.id();
    let id_b = tx_b.transaction_header.id();
    let id_above = tx_above_target.transaction_header.id();

    let target = BlockNumber::from(5u32);
    let mut method = GetTransactionsById::new(target, vec![id_a, id_b, id_above]);

    method.validate(&tx_a).unwrap();
    method.validate(&tx_b).unwrap();

    // Duplicate transaction ID is rejected.
    assert!(is_invalid_response(method.validate(&tx_a)));
    // Unrequested transaction ID is rejected.
    assert!(is_invalid_response(method.validate(&tx_unrequested)));
    // Transaction committed above the target block is rejected.
    assert!(is_invalid_response(method.validate(&tx_above_target)));
}

#[tokio::test]
async fn v2_streaming_endpoints_decode_items_and_parse_v2_error_codes() {
    let (endpoint, _state, server) = start_mock_v2_server(100).await;
    let client = GrpcClient::new(&endpoint, 5_000);

    // Valid SyncNullifiers stream yields the validated update.
    let mut stream = client
        .subscribe(SyncNullifiers::new(
            SyncRange::new(None, BlockNumber::from(10u32)),
            vec![0xabcd],
        ))
        .await
        .unwrap();
    let item = stream.next().await.unwrap().unwrap();
    assert_eq!(item, nullifier_update(0xabcd, 5));
    assert!(stream.next().await.is_none());

    // Error code 3 on v2 SyncNullifiers parses as FutureBlock (not v1's DeserializationFailed).
    let err = client
        .subscribe(SyncNullifiers::new(
            SyncRange::new(None, BlockNumber::from(200u32)),
            vec![0xabcd],
        ))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(
            err,
            RpcError::RequestError {
                endpoint: RpcEndpoint::SyncNullifiers,
                error_kind: GrpcError::InvalidArgument,
                endpoint_error: Some(EndpointError::SyncNullifiers(
                    SyncNullifiersError::FutureBlock
                )),
                ..
            }
        ),
        "got {err:?}"
    );

    // Error code 4 on v2 SyncAccountVault parses as HistoryUnavailable.
    let err = client
        .subscribe(SyncAccountVault::new(
            SyncRange::new(None, BlockNumber::from(10u32)),
            other_account_id(),
        ))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(
            err,
            RpcError::RequestError {
                endpoint: RpcEndpoint::SyncAccountVault,
                error_kind: GrpcError::InvalidArgument,
                endpoint_error: Some(EndpointError::SyncAccountVault(
                    SyncAccountVaultError::HistoryUnavailable
                )),
                ..
            }
        ),
        "got {err:?}"
    );

    // Error code 3 on v2 GetTransactionsById parses as FutureTarget.
    let err = client
        .subscribe(GetTransactionsById::new(
            BlockNumber::from(200u32),
            vec![TransactionId::from_raw(Word::from([1u32; 4]))],
        ))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(
            err,
            RpcError::RequestError {
                endpoint: RpcEndpoint::GetTransactionsById,
                error_kind: GrpcError::InvalidArgument,
                endpoint_error: Some(EndpointError::GetTransactionsById(
                    GetTransactionsByIdError::FutureTarget
                )),
                ..
            }
        ),
        "got {err:?}"
    );

    server.abort();
}

#[test]
fn code_witnesses_must_cover_each_request_at_the_given_root() {
    let present = ProcedureRoot::mock(0);
    let absent = ProcedureRoot::mock(1);
    let untracked = ProcedureRoot::mock(2);
    let tree = CodeTree::with_entries([present, untracked]).unwrap();
    let partial =
        PartialCodeTree::with_witnesses([tree.open(&present), tree.open(&absent)]).unwrap();
    let request = GetCodeWitnesses {
        code_tree_root: tree.root(),
        procedure_roots: &[present, absent],
    };
    request.validate(&partial).unwrap();

    let incomplete = GetCodeWitnesses {
        procedure_roots: &[present, untracked],
        ..request
    };
    assert!(matches!(incomplete.validate(&partial), Err(RpcError::InvalidResponse(_))));

    let wrong_root = GetCodeWitnesses {
        code_tree_root: CodeTree::with_entries([present]).unwrap().root(),
        ..request
    };
    assert!(matches!(wrong_root.validate(&partial), Err(RpcError::InvalidResponse(_))));
}
