use alloc::sync::Arc;
use alloc::vec::Vec;

use miden_protocol::assembly::mast::MastForest;
use miden_protocol::block::BlockHeader;
use miden_protocol::protocol_config::ProtocolConfig;
use miden_protocol::transaction::TransactionKernel;
use miden_protocol::{CoreLibrary, ProtocolLib};
use miden_standards::StandardsLib;
use miden_standards::account::components::StandardAccountComponent;

// GENESIS CONFIG
// ================================================================================================

/// The genesis data that a client starts with.
///
/// All of the data is optional. The client requests from the node the data that this configuration
/// does not hold.
///
/// The client trusts this data, and it does not compare it with the data of the node. Data that
/// does not match the chain causes these failures:
///
/// - The build of the client fails if the genesis block header is not the genesis block header of
///   the store, or if it does not commit to the protocol configuration.
/// - The node rejects the requests of a client that has a different genesis block.
/// - The store rejects a sync if the code does not produce the code tree root of the synced block.
#[derive(Clone, Default)]
pub struct GenesisConfig {
    /// The genesis block header.
    pub(super) block_header: Option<BlockHeader>,
    /// The protocol configuration that the genesis block header commits to.
    pub(super) protocol_config: Option<ProtocolConfig>,
    /// The code that the genesis block registered.
    pub(super) code: Vec<Arc<MastForest>>,
}

impl GenesisConfig {
    /// Creates a configuration with no genesis data.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the genesis block header, which is stored when the client is built.
    ///
    /// The first sync requests the protocol configuration from the node if this configuration does
    /// not hold it. The sync fails if the node has a different genesis block.
    #[must_use]
    pub fn with_block_header(mut self, block_header: BlockHeader) -> Self {
        self.block_header = Some(block_header);
        self
    }

    /// Sets the protocol configuration that the genesis block header commits to, which is stored
    /// when the client is built.
    ///
    /// The configuration must also hold the genesis block header.
    #[must_use]
    pub fn with_protocol_config(mut self, protocol_config: ProtocolConfig) -> Self {
        self.protocol_config = Some(protocol_config);
        self
    }

    /// Adds code that the genesis block registered.
    ///
    /// The first sync inserts the code of this configuration into an empty code registry. The
    /// client then does not request the genesis code from the node. The code must produce the code
    /// tree root of the genesis block header. The sync fails if it does not.
    #[must_use]
    pub fn with_code(mut self, code: impl IntoIterator<Item = Arc<MastForest>>) -> Self {
        self.code.extend(code);
        self
    }

    /// Adds the code that a node registers in the genesis block of each chain: the transaction
    /// kernel, the libraries that the client is built with, and the standard account components.
    ///
    /// A node also registers the code of the public genesis accounts. Add this code with
    /// [`with_code()`](Self::with_code) if these accounts use other code.
    #[must_use]
    pub fn with_standard_code(self) -> Self {
        let libraries = [
            TransactionKernel::package(),
            CoreLibrary::default().package(),
            ProtocolLib::default().package(),
            StandardsLib::default().package(),
            Arc::new(miden_agglayer::agglayer_package()),
            miden_usdcx::UsdcxLibrary::default().package(),
        ];
        let components = StandardAccountComponent::all_codes()
            .iter()
            .map(|code| code.as_package().mast_forest().clone());

        self.with_code(
            libraries.iter().map(|library| library.mast_forest().clone()).chain(components),
        )
    }
}
