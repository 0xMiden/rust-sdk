use miden_protocol::block::BlockNumber;

use crate::generated as proto;

/// A block range with an exclusive start and an inclusive target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncRange {
    /// The last block the caller already has. `None` includes the genesis block.
    pub from_block_exclusive: Option<BlockNumber>,
    /// The target block to sync up to, inclusive.
    pub to_block_inclusive: BlockNumber,
}

impl SyncRange {
    /// Returns a range covering `(from_block_exclusive, to_block_inclusive]`.
    pub const fn new(
        from_block_exclusive: Option<BlockNumber>,
        to_block_inclusive: BlockNumber,
    ) -> Self {
        Self { from_block_exclusive, to_block_inclusive }
    }

    /// Returns `true` if `block_num` lies inside `(from_block_exclusive, to_block_inclusive]`.
    pub(crate) fn contains(self, block_num: BlockNumber) -> bool {
        block_num <= self.to_block_inclusive
            && self.from_block_exclusive.is_none_or(|from| block_num > from)
    }
}

impl From<SyncRange> for proto::node::v2::SyncRange {
    fn from(range: SyncRange) -> Self {
        Self {
            from_block_exclusive: range.from_block_exclusive.as_ref().map(BlockNumber::as_u32),
            to_block_inclusive: range.to_block_inclusive.as_u32(),
        }
    }
}
