//! Conversions from the `miden.node.v2` messages to the `miden.node.v1` messages that have the same
//! fields.
//!
//! The conversions to the domain types are defined for the `miden.node.v1` messages only.
//!
//! Each conversion destructures the `miden.node.v2` message and builds the `miden.node.v1` message
//! with every field. A field that only one version has causes a compile error, so no field is
//! dropped.

use miden_client_core::rpc::domain::sync::SyncTarget;

use crate::generated::node::{v1, v2};

/// Implements `From<v2::$name>` for `v1::$name` with a copy of each field.
macro_rules! copy_fields {
    ($name:ident { $($field:ident),* $(,)? }) => {
        impl From<v2::$name> for v1::$name {
            fn from(value: v2::$name) -> Self {
                let v2::$name { $($field),* } = value;
                Self { $($field),* }
            }
        }
    };
}

copy_fields!(GetBlockByNumberResponse { block, proof });
copy_fields!(GetBlockHeaderByNumberResponse {
    block_header,
    mmr_path,
    chain_length,
    protocol_config,
});
copy_fields!(BlockSubscriptionResponse {
    block,
    committed_chain_tip,
    protocol_config
});
copy_fields!(ProofSubscriptionResponse { block_num, proof, proven_chain_tip });
copy_fields!(CommittedNote { note, inclusion_proof });
copy_fields!(BlockRange { block_from, block_to });
copy_fields!(EndpointLimits { parameters });
copy_fields!(MempoolStats {
    unbatched_transactions,
    proposed_batches,
    proven_batches,
    uncommitted_transactions,
});
copy_fields!(NetworkNoteSponsorship {
    note_id,
    fee_asset,
    reclaim_height,
    committed_block_num,
    last_error,
    last_attempt_block_num,
});

impl From<v2::BlockProducerStatus> for v1::BlockProducerStatus {
    fn from(value: v2::BlockProducerStatus) -> Self {
        let v2::BlockProducerStatus {
            version,
            status,
            chain_tip,
            mempool_stats,
        } = value;
        Self {
            version,
            status,
            chain_tip,
            mempool_stats: mempool_stats.map(Into::into),
        }
    }
}

impl From<v2::StatusResponse> for v1::StatusResponse {
    fn from(value: v2::StatusResponse) -> Self {
        let v2::StatusResponse {
            version,
            genesis_commitment,
            chain_tip,
            block_producer,
        } = value;
        Self {
            version,
            genesis_commitment,
            chain_tip,
            block_producer: block_producer.map(Into::into),
        }
    }
}

impl From<v2::NetworkNoteStatus> for v1::NetworkNoteStatus {
    fn from(status: v2::NetworkNoteStatus) -> Self {
        match status {
            v2::NetworkNoteStatus::Unspecified => Self::Unspecified,
            v2::NetworkNoteStatus::Pending => Self::Pending,
            v2::NetworkNoteStatus::NullifierInflight => Self::NullifierInflight,
            v2::NetworkNoteStatus::Discarded => Self::Discarded,
            v2::NetworkNoteStatus::NullifierCommitted => Self::NullifierCommitted,
        }
    }
}

impl From<v2::GetNetworkNoteStatusResponse> for v1::GetNetworkNoteStatusResponse {
    fn from(value: v2::GetNetworkNoteStatusResponse) -> Self {
        let v2::GetNetworkNoteStatusResponse {
            status,
            last_error,
            attempt_count,
            last_attempt_block_num,
            sponsorships,
        } = value;
        let status = v2::NetworkNoteStatus::try_from(status)
            .map_or(status, |status| v1::NetworkNoteStatus::from(status) as i32);
        Self {
            status,
            last_error,
            attempt_count,
            last_attempt_block_num,
            sponsorships: sponsorships.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<v2::GetLimitsResponse> for v1::GetLimitsResponse {
    fn from(value: v2::GetLimitsResponse) -> Self {
        let v2::GetLimitsResponse { endpoints } = value;
        Self {
            endpoints: endpoints
                .into_iter()
                .map(|(endpoint, limits)| (endpoint, limits.into()))
                .collect(),
        }
    }
}

impl From<v2::SyncChainMmrResponse> for v1::SyncChainMmrResponse {
    fn from(value: v2::SyncChainMmrResponse) -> Self {
        let v2::SyncChainMmrResponse {
            block_range,
            mmr_delta,
            block_header,
            block_signatures,
            protocol_config,
        } = value;
        Self {
            block_range: block_range.map(Into::into),
            mmr_delta,
            block_header,
            block_signatures,
            protocol_config,
        }
    }
}

impl From<SyncTarget> for v2::FinalityLevel {
    fn from(target: SyncTarget) -> Self {
        match target {
            SyncTarget::CommittedChainTip => Self::Committed,
            SyncTarget::ProvenChainTip => Self::Proven,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{v1, v2};

    #[test]
    fn network_note_statuses_convert_with_matching_names() {
        for status in [
            v2::NetworkNoteStatus::Unspecified,
            v2::NetworkNoteStatus::Pending,
            v2::NetworkNoteStatus::NullifierInflight,
            v2::NetworkNoteStatus::Discarded,
            v2::NetworkNoteStatus::NullifierCommitted,
        ] {
            let v1_status = v1::NetworkNoteStatus::from(status);
            assert_eq!(v1_status.as_str_name(), status.as_str_name());
        }

        // An unrecognized wire status crosses unchanged so decoding rejects it.
        let unknown = v1::GetNetworkNoteStatusResponse::from(v2::GetNetworkNoteStatusResponse {
            status: 99,
            ..Default::default()
        });
        assert_eq!(unknown.status, 99);
    }
}
