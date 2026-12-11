use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use miden_client_core::errors::RpcError;
use miden_client_core::rpc::NodeRpcClient;
use miden_client_core::rpc::domain::block::{SubscribedBlock, SubscribedProof};
use miden_client_core::rpc::domain::note::FetchedNote;
use miden_protocol::Word;
use miden_protocol::account::AccountId;
use miden_protocol::asset::AssetId;
use miden_protocol::block::{BlockBody, BlockHeader, BlockNumber, BlockSignatures, SignedBlock};
use miden_protocol::crypto::merkle::SparseMerklePath;
use miden_protocol::note::{
    NoteAttachments,
    NoteId,
    NoteInclusionProof,
    NoteMetadata,
    NoteTag,
    NoteType,
    PartialNoteMetadata,
};
use miden_protocol::protocol_config::ProtocolConfig;
use miden_protocol::testing::account_id::{ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2, ACCOUNT_ID_SENDER};
use miden_protocol::transaction::{OrderedTransactionHeaders, PublicTransactionLogs};
use miden_standards::note::StandardNote;
use miden_testing::MockChain;
use tokio::sync::Mutex;
use tonic::body::Body;
use tonic::codegen::{Service, http};
use tonic::server::{Grpc, UnaryService};
use tonic::{Request, Response, Status};
use tonic_prost::ProstCodec;

use super::{
    BlockHeaderResponse,
    BlockSubscription,
    GetBlockByNumber,
    GetBlockHeaderByNumber,
    GetNoteScriptByRoot,
    GetNotesById,
    ProofSubscription,
    Status as V2Status,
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

impl Service<http::Request<Body>> for MockV2Service {
    type Response = http::Response<Body>;
    type Error = std::convert::Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<Body>) -> Self::Future {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let path = req.uri().path().to_owned();
            state.paths.lock().await.push(path.clone());
            let metadata = tonic::metadata::MetadataMap::from_headers(req.headers().clone());
            state.headers.lock().await.push(metadata);

            match path.as_str() {
                "/miden.node.v2.NodeService/Status" => {
                    let mut grpc = Grpc::new(ProstCodec::<
                        proto::node::v2::StatusResponse,
                        proto::node::v2::StatusRequest,
                    >::default());
                    let response = grpc
                        .unary(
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
                        .await;
                    Ok(response)
                },
                "/miden.node.v2.NodeService/GetLimits" => {
                    let mut grpc = Grpc::new(ProstCodec::<
                        proto::node::v2::GetLimitsResponse,
                        proto::node::v2::GetLimitsRequest,
                    >::default());
                    let response = grpc
                        .unary(
                            UnaryFn(move |_req: Request<proto::node::v2::GetLimitsRequest>| {
                                let state = Arc::clone(&state);
                                async move {
                                    state.get_limits_calls.fetch_add(1, Ordering::SeqCst);
                                    let mut endpoints = std::collections::HashMap::new();
                                    endpoints.insert(
                                        "GetNotesById".into(),
                                        proto::node::v2::EndpointLimits {
                                            parameters: [("note_id".into(), state.note_ids_limit)]
                                                .into(),
                                        },
                                    );
                                    Ok(Response::new(proto::node::v2::GetLimitsResponse {
                                        endpoints,
                                    }))
                                }
                            }),
                            req,
                        )
                        .await;
                    Ok(response)
                },
                "/miden.node.v2.NodeService/GetNotesById" => {
                    let mut grpc = Grpc::new(ProstCodec::<
                        proto::node::v2::GetNotesByIdResponse,
                        proto::node::v2::GetNotesByIdRequest,
                    >::default());
                    let response = grpc
                        .unary(
                            UnaryFn(move |req: Request<proto::node::v2::GetNotesByIdRequest>| {
                                let state = Arc::clone(&state);
                                async move {
                                    state
                                        .note_id_chunks
                                        .lock()
                                        .await
                                        .push(req.into_inner().note_ids.len());
                                    Ok(Response::new(proto::node::v2::GetNotesByIdResponse {
                                        notes: Vec::new(),
                                    }))
                                }
                            }),
                            req,
                        )
                        .await;
                    Ok(response)
                },
                _ => Ok(Status::unimplemented(format!("unexpected path {path}")).into_http()),
            }
        })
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

    let paths = state.paths.lock().await;
    assert_eq!(
        paths.as_slice(),
        &["/miden.node.v2.NodeService/Status", "/miden.node.v2.NodeService/Status"]
    );

    let headers = state.headers.lock().await;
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
    assert!(state.note_id_chunks.lock().await.is_empty());

    let five: Vec<NoteId> = (1..=5).map(note_id).collect();
    client.call(GetNotesById { note_ids: &five }).await.unwrap();
    assert_eq!(state.get_limits_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.note_id_chunks.lock().await.as_slice(), &[2, 2, 1]);

    // A later call reuses the cached v2 limits.
    let three: Vec<NoteId> = (10..=12).map(note_id).collect();
    client.call(GetNotesById { note_ids: &three }).await.unwrap();
    assert_eq!(state.get_limits_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.note_id_chunks.lock().await.as_slice(), &[2, 2, 1, 2, 1]);

    server.abort();
}
