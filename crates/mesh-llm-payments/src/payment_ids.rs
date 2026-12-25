//! The ids of the request a wallet payment belongs to.
//!
//! A host binding can show them to the operator's payment approver. They are
//! task-local rather than part of the wallet contract: only the adapter that
//! forwards a call to the host reads them, and a call made outside a scope
//! simply names none.

tokio::task_local! {
    /// The payment request id: the same for a request's deposit, its final
    /// invoice and any resubmission.
    pub static REQUEST_ID: String;
    /// The OpenAI exchange the request is serving, when the payer knows it.
    pub static EXCHANGE_ID: Option<String>;
}
