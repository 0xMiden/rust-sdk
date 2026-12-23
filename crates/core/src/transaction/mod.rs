//! Defines the transaction types shared by the client and the store implementations.

mod record;
pub use record::{
    ConsumerTransaction,
    DiscardCause,
    GuardedOutcome,
    GuardedTransactionRecord,
    TransactionDetails,
    TransactionRecord,
    TransactionStatus,
    TransactionStatusVariant,
};

mod store_update;
pub use store_update::{BatchStoreUpdate, TransactionStoreUpdate};

mod request;
pub use request::{
    ForeignAccount,
    InputNoteAuthentication,
    NoteArgs,
    PaymentNoteDescription,
    PswapTransactionData,
    RequestAuthArgs,
    RequestInputNote,
    RequestTransactionScript,
    SwapTransactionData,
    TransactionRequest,
    TransactionRequestBuilder,
    TransactionRequestError,
    build_fpi_script,
    collect_assets,
};
