use alloc::string::ToString;
use alloc::vec::Vec;

use miden_objects::DecodeMessageExt;
use miden_protocol::block::{BlockHeader, BlockNumber, BlockSignatures};
use miden_protocol::crypto::merkle::mmr::MmrDelta;
use miden_protocol::protocol_config::ProtocolConfig;

use crate::rpc::domain::MissingFieldHelper;
use crate::rpc::errors::RpcConversionError;
use crate::rpc::{RpcError, generated as proto};

// SYNC TARGET
// ================================================================================================

/// Finality level to sync the chain MMR to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncTarget {
    /// Sync up to the latest committed block (the chain tip).
    CommittedChainTip,
    /// Sync up to the latest proven block, which may be behind the committed tip.
    ProvenChainTip,
}

impl From<SyncTarget> for proto::rpc::FinalityLevel {
    fn from(target: SyncTarget) -> Self {
        match target {
            SyncTarget::CommittedChainTip => Self::Committed,
            SyncTarget::ProvenChainTip => Self::Proven,
        }
    }
}

// CHAIN MMR INFO
// ================================================================================================

/// Represents the result of a `SyncChainMmr` RPC call, with fields converted into domain types.
pub struct ChainMmrInfo {
    /// The block number from which the delta starts (inclusive).
    pub block_from: BlockNumber,
    /// The block number up to which the delta covers (inclusive).
    pub block_to: BlockNumber,
    /// The MMR delta for the requested block range.
    pub mmr_delta: MmrDelta,
    /// The block header at `block_to`.
    pub block_header: BlockHeader,
    /// The protocol configuration active at `block_to`. The node sends it when `block_from` is
    /// genesis, or when `block_from` and `block_to` commit to different configurations.
    pub protocol_config: Option<ProtocolConfig>,
    /// The validator signatures over `block_header`.
    pub block_signatures: BlockSignatures,
}

impl TryFrom<proto::rpc::SyncChainMmrResponse> for ChainMmrInfo {
    type Error = RpcError;

    fn try_from(value: proto::rpc::SyncChainMmrResponse) -> Result<Self, Self::Error> {
        chain_mmr_info_from_fields::<proto::rpc::SyncChainMmrResponse>(
            value.block_range,
            value.mmr_delta,
            value.block_header,
            value.block_signatures,
            value.protocol_config,
        )
    }
}

// CHAIN MMR CHECKPOINT
// ================================================================================================

/// Represents the result of a `SyncChainMmrV2` RPC call, with fields converted into domain types.
///
/// The checkpoint block is the first block in `(block_from, target_height]` that changes the
/// validator configuration. If no block in that range changes it, the checkpoint block is the block
/// at `target_height`.
pub struct ChainMmrCheckpoint {
    /// The block number from which the delta starts (inclusive).
    pub block_from: BlockNumber,
    /// The block number of the checkpoint block, up to which the delta covers (inclusive).
    pub block_to: BlockNumber,
    /// The MMR delta from `block_from` to the checkpoint block.
    pub mmr_delta: MmrDelta,
    /// The block header of the checkpoint block.
    pub block_header: BlockHeader,
    /// The protocol configuration active at the checkpoint block. The node sends it when
    /// `block_from` is genesis, or when `block_from` and the checkpoint block commit to different
    /// configurations.
    pub protocol_config: Option<ProtocolConfig>,
    /// The validator signatures over `block_header`. The validator configuration that the header of
    /// the parent block commits to produces them. The genesis block has no signatures.
    pub block_signatures: BlockSignatures,
    /// The sync target that the node pinned on the first call. The sync is complete when `block_to`
    /// is equal to it.
    pub target_height: BlockNumber,
}

impl ChainMmrCheckpoint {
    /// Returns `true` if the checkpoint block is the pinned sync target.
    pub fn is_sync_target(&self) -> bool {
        self.block_to == self.target_height
    }
}

impl TryFrom<proto::rpc::SyncChainMmrV2Response> for ChainMmrCheckpoint {
    type Error = RpcError;

    fn try_from(value: proto::rpc::SyncChainMmrV2Response) -> Result<Self, Self::Error> {
        let ChainMmrInfo {
            block_from,
            block_to,
            mmr_delta,
            block_header,
            protocol_config,
            block_signatures,
        } = chain_mmr_info_from_fields::<proto::rpc::SyncChainMmrV2Response>(
            value.block_range,
            value.mmr_delta,
            value.block_header,
            value.block_signatures,
            value.protocol_config,
        )?;

        Ok(Self {
            block_from,
            block_to,
            mmr_delta,
            block_header,
            protocol_config,
            block_signatures,
            target_height: value.target_height.into(),
        })
    }
}

// HELPERS
// ================================================================================================

/// Converts the fields that the `SyncChainMmr` and `SyncChainMmrV2` responses have in common.
///
/// `M` is the response message that holds the fields. A missing field error names it.
fn chain_mmr_info_from_fields<M: MissingFieldHelper>(
    block_range: Option<proto::rpc::BlockRange>,
    mmr_delta: Option<proto::primitives::MmrDelta>,
    block_header: Option<proto::blockchain::BlockHeader>,
    block_signatures: Vec<proto::primitives::Signature>,
    protocol_config: Option<proto::protocol_config::ProtocolConfig>,
) -> Result<ChainMmrInfo, RpcError> {
    let block_range = block_range.ok_or(M::missing_field(stringify!(block_range)))?;

    let mmr_delta: MmrDelta =
        mmr_delta.ok_or(M::missing_field(stringify!(mmr_delta)))?.decode_and_verify()?;

    let block_header: BlockHeader = block_header
        .ok_or(M::missing_field(stringify!(block_header)))?
        .decode_and_build_unchecked()?;

    let protocol_config: Option<ProtocolConfig> =
        protocol_config.map(DecodeMessageExt::decode_and_verify).transpose()?;

    // A configuration that does not match this header is unusable: the store keys a configuration
    // by its own commitment, so a lookup for this header would never find it.
    if let Some(config) = &protocol_config {
        let returned = config.to_commitment();
        let expected = block_header.protocol_config_commitment();
        if returned != expected {
            return Err(RpcError::InvalidResponse(format!(
                "node returned a protocol configuration with commitment {returned} for a block header that commits to {expected}"
            )));
        }
    }

    let signatures = block_signatures
        .into_iter()
        .map(DecodeMessageExt::decode_and_verify)
        .collect::<Result<Vec<_>, _>>()?;
    let block_signatures = BlockSignatures::new(signatures)
        .map_err(|err| RpcConversionError::InvalidField(err.to_string()))?;

    Ok(ChainMmrInfo {
        block_from: block_range.block_from.into(),
        block_to: block_range.block_to.into(),
        mmr_delta,
        block_header,
        protocol_config,
        block_signatures,
    })
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec::Vec;

    use miden_protocol::Word;
    use miden_protocol::asset::AssetId;
    use miden_protocol::block::{BlockHeader, FeeParameters};
    use miden_protocol::crypto::merkle::mmr::Forest;
    use miden_protocol::testing::account_id::{
        ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1,
        ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2,
    };

    use super::*;

    /// Returns the current protocol configuration for `faucet`.
    fn protocol_config_for(faucet: u128) -> ProtocolConfig {
        ProtocolConfig::current(AssetId::new_fungible(faucet.try_into().unwrap())).unwrap()
    }

    /// Builds a response whose header commits to `committed`, carrying `returned`.
    fn response(
        committed: &ProtocolConfig,
        returned: Option<&ProtocolConfig>,
    ) -> proto::rpc::SyncChainMmrResponse {
        let mock = BlockHeader::mock(0, None, None, &[]);
        let header = BlockHeader::new(
            Word::empty(),
            0.into(),
            Word::empty(),
            Word::empty(),
            Word::empty(),
            Word::empty(),
            Word::empty(),
            mock.validator_config().clone(),
            FeeParameters::new(0),
            committed.to_commitment(),
            None,
            0,
        );
        proto::rpc::SyncChainMmrResponse {
            block_range: Some(proto::rpc::BlockRange { block_from: 0, block_to: 0 }),
            mmr_delta: Some(
                MmrDelta {
                    forest: Forest::empty(),
                    data: Vec::new(),
                }
                .into(),
            ),
            block_header: Some((&header).into()),
            block_signatures: Vec::new(),
            protocol_config: returned.map(Into::into),
        }
    }

    #[test]
    fn a_protocol_config_must_match_the_header_it_arrives_with() {
        let committed = protocol_config_for(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1);
        let other = protocol_config_for(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2);
        assert_ne!(committed.to_commitment(), other.to_commitment());

        let matching = ChainMmrInfo::try_from(response(&committed, Some(&committed))).unwrap();
        assert_eq!(matching.protocol_config.unwrap(), committed);

        let absent = ChainMmrInfo::try_from(response(&committed, None)).unwrap();
        assert!(absent.protocol_config.is_none());

        // `InvalidResponse` covers every structural check, so the message has to name both
        // commitments for this test to prove which one rejected the response.
        let Err(RpcError::InvalidResponse(message)) =
            ChainMmrInfo::try_from(response(&committed, Some(&other)))
        else {
            panic!("a mismatched configuration must be rejected as an invalid response");
        };
        assert!(message.contains(&other.to_commitment().to_string()), "{message}");
        assert!(message.contains(&committed.to_commitment().to_string()), "{message}");
    }

    /// Builds a `SyncChainMmrV2` response with the fields of [`response`] and `target_height`.
    fn checkpoint_response(
        committed: &ProtocolConfig,
        returned: Option<&ProtocolConfig>,
        target_height: u32,
    ) -> proto::rpc::SyncChainMmrV2Response {
        let proto::rpc::SyncChainMmrResponse {
            block_range,
            mmr_delta,
            block_header,
            block_signatures,
            protocol_config,
        } = response(committed, returned);

        proto::rpc::SyncChainMmrV2Response {
            block_range,
            mmr_delta,
            block_header,
            block_signatures,
            protocol_config,
            target_height,
        }
    }

    #[test]
    fn a_checkpoint_keeps_the_pinned_sync_target() {
        let committed = protocol_config_for(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1);

        // The checkpoint block of the response is block 0.
        let below_target =
            ChainMmrCheckpoint::try_from(checkpoint_response(&committed, Some(&committed), 7))
                .unwrap();
        assert_eq!(below_target.block_to, BlockNumber::from(0u32));
        assert_eq!(below_target.target_height, BlockNumber::from(7u32));
        assert!(!below_target.is_sync_target());
        assert_eq!(below_target.protocol_config.unwrap(), committed);

        let at_target =
            ChainMmrCheckpoint::try_from(checkpoint_response(&committed, None, 0)).unwrap();
        assert!(at_target.is_sync_target());
        assert!(at_target.protocol_config.is_none());
    }

    /// The `SyncChainMmrV2` response goes through the same checks as the `SyncChainMmr` response.
    #[test]
    fn a_checkpoint_is_checked_like_a_chain_mmr_response() {
        let committed = protocol_config_for(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1);
        let other = protocol_config_for(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2);

        // A configuration that the checkpoint block header does not commit to is rejected.
        let result = ChainMmrCheckpoint::try_from(checkpoint_response(&committed, Some(&other), 0));
        assert!(matches!(result, Err(RpcError::InvalidResponse(_))));

        // A missing field error names the message of this endpoint.
        let mut without_header = checkpoint_response(&committed, None, 0);
        without_header.block_header = None;
        let Err(error) = ChainMmrCheckpoint::try_from(without_header) else {
            panic!("a response without a block header must be rejected");
        };
        let message = error.to_string();
        assert!(message.contains("block_header"), "{message}");
        assert!(message.contains("SyncChainMmrV2Response"), "{message}");
    }
}
