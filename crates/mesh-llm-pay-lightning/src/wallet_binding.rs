//! Wallet semantics over an operator-fixed host binding; never replay payments.
use anyhow::{Result, ensure};
use async_trait::async_trait;
use mesh_llm_payments::payment_ids::{EXCHANGE_ID, REQUEST_ID};
use mesh_llm_plugin::{
    PluginContext,
    operation_approval::{self, BoundOperationRequestV2},
    operation_binding::{self, BoundOperationRequest, BoundOperationResponse},
};
use mesh_llm_wallet::{
    contract::*,
    invoice::Invoice,
    provider::*,
    provisioning::{WalletFactory, WalletPin},
};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct BoundWalletFactory {
    pub context: PluginContext<'static>,
    pub binding: String,
    pub allow_provisioning: bool,
}

#[async_trait]
impl WalletFactory for BoundWalletFactory {
    fn is_provisioned(&self, directory: &Path) -> bool {
        matches!(WalletPin::load(directory), Ok(Some(_)))
    }
    async fn open(&self, directory: &Path) -> Result<Arc<dyn WalletProvider>> {
        let transport: Arc<dyn BindingTransport> = Arc::new(self.context.clone());
        BoundWallet::open(transport, &self.binding, directory, self.allow_provisioning)
            .await
            .map(|wallet| Arc::new(wallet) as Arc<dyn WalletProvider>)
    }
}

/// The host's operation-binding methods.
#[async_trait]
trait BindingTransport: Send + Sync {
    async fn bound_operation(
        &self,
        request: BoundOperationRequest,
    ) -> Result<BoundOperationResponse>;
    /// Whether the host asks approvers, and so accepts the call that names the
    /// request an operation is for.
    fn takes_payment_ids(&self) -> bool;
    async fn bound_operation_v2(
        &self,
        request: BoundOperationRequestV2,
    ) -> Result<BoundOperationResponse>;
}

#[async_trait]
impl BindingTransport for PluginContext<'static> {
    async fn bound_operation(
        &self,
        request: BoundOperationRequest,
    ) -> Result<BoundOperationResponse> {
        self.request_host(operation_binding::METHOD, request).await
    }

    fn takes_payment_ids(&self) -> bool {
        self.host_supports(operation_approval::CAPABILITY)
    }

    async fn bound_operation_v2(
        &self,
        request: BoundOperationRequestV2,
    ) -> Result<BoundOperationResponse> {
        self.request_host(operation_approval::METHOD, request).await
    }
}

/// Send one bound call by the method this host takes.
async fn dispatch(
    transport: &dyn BindingTransport,
    request: BoundOperationRequest,
) -> Result<BoundOperationResponse> {
    if !transport.takes_payment_ids() {
        return transport.bound_operation(request).await;
    }
    transport
        .bound_operation_v2(BoundOperationRequestV2 {
            request,
            request_id: REQUEST_ID.try_with(Clone::clone).ok(),
            exchange_id: EXCHANGE_ID.try_with(Clone::clone).ok().flatten(),
        })
        .await
}

/// The host refused an operation because an approver did not allow it.
#[derive(Debug)]
pub(crate) struct ApprovalRefused(pub(crate) String);
impl std::fmt::Display for ApprovalRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ApprovalRefused {}

/// Only the host's own refusal carries this prefix on a call it did not
/// dispatch; a provider's error with the same words is not one.
fn approval_refusal(response: &BoundOperationResponse) -> bool {
    matches!(response, BoundOperationResponse::NotDispatched { reason }
        if reason.starts_with(operation_approval::REFUSAL_PREFIX))
}

/// Run the binding's setup operation, then verify or write the wallet pin.
/// Returns the handle the host issued for the provider's current process.
async fn open_handle(
    transport: &dyn BindingTransport,
    binding: &str,
    directory: &Path,
    allow_provisioning: bool,
) -> Result<(String, WalletFeatures)> {
    let pinned = WalletPin::load(directory)?;
    ensure!(
        pinned.is_some() || allow_provisioning,
        "first wallet adoption requires explicit approval"
    );
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(90);
    let response = loop {
        let response = dispatch(
            transport,
            BoundOperationRequest {
                binding: binding.to_owned(),
                handle: None,
                operation: String::new(),
                // The wallet plugin's state lives under the ledger directory,
                // one subdirectory per wallet plugin (`wallets/<plugin>`): the
                // host appends the bound provider's name. Same layout as
                // built-in payments, so an existing wallet is found again.
                input_json: serde_json::json!({ "directory": directory.join("wallets") })
                    .to_string(),
            },
        )
        .await?;
        if matches!(response, BoundOperationResponse::NotDispatched { .. })
            && !approval_refusal(&response)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            continue;
        }
        break response;
    };
    let (handle, output) = decode(response)?;
    let opened: OpenResponse = serde_json::from_str(&output)?;
    ensure!(
        opened.identity.network == "mainnet",
        "wallet is not mainnet"
    );
    ensure!(
        pinned
            .as_ref()
            .is_none_or(|old| old.wallet_id == opened.identity.wallet_id
                && old.provider == opened.identity.provider
                && old.network == opened.identity.network),
        "wallet identity changed"
    );
    WalletPin {
        plugin: binding.to_owned(),
        wallet_id: opened.identity.wallet_id,
        provider: opened.identity.provider,
        network: opened.identity.network,
    }
    .store(directory)?;
    Ok((handle, opened.features))
}

/// Host refusals that mean the provider must be set up again: it restarted
/// (its generation changed) or has not finished starting. The host refuses
/// these before dispatching anything, so setting up again and retrying the
/// operation cannot repeat work on the provider.
fn setup_required(reason: &str) -> bool {
    matches!(
        reason,
        "handle requires setup and identity revalidation" | "provider not initialized"
    )
}

/// Initial backoff before reissuing a fast uncertain long-poll observation.
const UNCERTAIN_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(250);
/// Upper bound on backoff between consecutive fast uncertain long-poll retries.
const UNCERTAIN_RETRY_CAP: std::time::Duration = std::time::Duration::from_secs(5);
/// Maximum consecutive fast uncertain long-poll retries before returning an error.
const MAX_UNCERTAIN_RETRIES: u32 = 12;
/// Minimum round-trip duration for an `Uncertain` response to be treated as
/// the host's ~30 s bound-operation deadline rather than a fast transport or
/// unavailable-wallet error. Healthy long-polls that hit the host deadline
/// reset the retry counter and reissue immediately.
const HOST_DEADLINE_RESET_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(15);

struct BoundWallet {
    transport: Arc<dyn BindingTransport>,
    binding: String,
    directory: PathBuf,
    state: std::sync::Mutex<BoundState>,
    /// Serializes setups. After a provider restart every in-flight call is
    /// refused at once; only one of them should run the setup and pin check.
    open_lock: tokio::sync::Mutex<()>,
    uncertain_retry_base: std::time::Duration,
    uncertain_deadline_threshold: std::time::Duration,
}
/// What the last setup bound to, under one lock so a reader never mixes the
/// handle of one setup with the features of another.
#[derive(Clone)]
struct BoundState {
    /// Handle for the provider process the setup bound to.
    handle: String,
    /// Capabilities that process reported in its `wallet_open`.
    features: WalletFeatures,
}
#[derive(Debug)]
struct NotDispatched(String);
impl std::fmt::Display for NotDispatched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NotDispatched {}
fn decode(response: BoundOperationResponse) -> Result<(String, String)> {
    match response {
        BoundOperationResponse::Responded {
            handle,
            output_json,
            is_error,
        } => {
            if is_error {
                return Err(anyhow::Error::new(WalletCallError(WalletError::decode(
                    &output_json,
                ))));
            }
            Ok((handle, output_json))
        }
        BoundOperationResponse::NotDispatched { reason }
            if reason.starts_with(operation_approval::REFUSAL_PREFIX) =>
        {
            Err(ApprovalRefused(reason).into())
        }
        BoundOperationResponse::NotDispatched { reason } => Err(NotDispatched(reason).into()),
        BoundOperationResponse::Uncertain { reason } => {
            anyhow::bail!("uncertain wallet operation: {reason}")
        }
    }
}
impl BoundWallet {
    async fn open(
        transport: Arc<dyn BindingTransport>,
        binding: &str,
        directory: &Path,
        allow_provisioning: bool,
    ) -> Result<Self> {
        let (handle, features) =
            open_handle(&*transport, binding, directory, allow_provisioning).await?;
        Ok(Self {
            transport,
            binding: binding.to_owned(),
            directory: directory.to_owned(),
            state: std::sync::Mutex::new(BoundState { handle, features }),
            open_lock: tokio::sync::Mutex::new(()),
            uncertain_retry_base: UNCERTAIN_RETRY_BASE,
            uncertain_deadline_threshold: HOST_DEADLINE_RESET_THRESHOLD,
        })
    }
    fn current_handle(&self) -> String {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .handle
            .clone()
    }
    /// Set up the restarted provider again and re-verify the pinned identity,
    /// unless another call already replaced `stale` while this one waited.
    async fn reopen(&self, stale: &str) -> Result<()> {
        let _guard = self.open_lock.lock().await;
        if self.current_handle() != stale {
            return Ok(());
        }
        let (handle, features) =
            open_handle(&*self.transport, &self.binding, &self.directory, false).await?;
        *self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = BoundState { handle, features };
        Ok(())
    }
    async fn call<T: Serialize, R: DeserializeOwned>(
        &self,
        operation: &str,
        input: &T,
    ) -> Result<R> {
        let input_json = serde_json::to_string(input)?;
        let mut reopened = false;
        let mut uncertain_retries = 0u32;
        loop {
            let BoundState { handle, features } = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            // A provider without on-chain support may not serve these at all,
            // and its unknown-operation error would read as uncertain.
            if !features.onchain && matches!(operation, ops::ONCHAIN_ADDRESS | ops::PAY_ONCHAIN) {
                return Err(
                    NotDispatched("the wallet does not support on-chain payments".into()).into(),
                );
            }
            let call_started = tokio::time::Instant::now();
            let response = dispatch(
                &*self.transport,
                BoundOperationRequest {
                    binding: self.binding.clone(),
                    handle: Some(handle.clone()),
                    operation: operation.into(),
                    input_json: input_json.clone(),
                },
            )
            .await?;
            match response {
                // Only long-poll observations are reissued. A round trip that
                // lasted roughly the host's 30 s binding deadline is a healthy
                // idle wait and reissues immediately; fast uncertain errors
                // back off exponentially and stop at MAX_UNCERTAIN_RETRIES so
                // an unavailable wallet cannot spin or flood host RPCs. Never
                // retry money-moving calls.
                BoundOperationResponse::Uncertain { reason }
                    if matches!(operation, ops::WAIT_FOR_PAYMENT | ops::WAIT_FOR_ARRIVAL) =>
                {
                    if call_started.elapsed() >= self.uncertain_deadline_threshold {
                        uncertain_retries = 0;
                        continue;
                    }
                    if uncertain_retries >= MAX_UNCERTAIN_RETRIES {
                        anyhow::bail!(
                            "uncertain wallet operation after {uncertain_retries} retries: {reason}"
                        );
                    }
                    let delay = self
                        .uncertain_retry_base
                        .saturating_mul(1u32 << uncertain_retries.min(5))
                        .min(UNCERTAIN_RETRY_CAP);
                    uncertain_retries += 1;
                    tokio::time::sleep(delay).await;
                    continue;
                }
                // The provider restarted and the host refused before dispatching
                // anything, so nothing reached it: set up once more and retry the
                // same operation, `pay` included. A second refusal is reported.
                BoundOperationResponse::NotDispatched { reason }
                    if !reopened && setup_required(&reason) =>
                {
                    reopened = true;
                    if let Err(error) = self.reopen(&handle).await {
                        return Err(NotDispatched(format!("wallet setup failed: {error:#}")).into());
                    }
                }
                response => {
                    let (_, output) = decode(response)?;
                    return Ok(serde_json::from_str(&output)?);
                }
            }
        }
    }
}
#[derive(Debug)]
struct WalletCallError(WalletError);
impl std::fmt::Display for WalletCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}
impl std::error::Error for WalletCallError {}

#[async_trait]
impl WalletProvider for BoundWallet {
    async fn balance(&self) -> Result<Balance> {
        self.call(ops::BALANCE, &Empty {}).await
    }
    async fn transactions(&self, limit: usize) -> Result<Vec<Transaction>> {
        self.call(ops::TRANSACTIONS, &TransactionsRequest { limit })
            .await
    }
    async fn create_invoice(&self, amount_msat: Option<u64>, expiry_secs: u32) -> Result<Invoice> {
        self.call(
            ops::CREATE_INVOICE,
            &CreateInvoiceRequest {
                amount_msat,
                expiry_secs,
            },
        )
        .await
    }
    async fn pay(
        &self,
        invoice: &Invoice,
        amount_msat: u64,
        max_total_msat: u64,
    ) -> Result<Transaction, PayError> {
        self.call(
            ops::PAY,
            &PayRequest {
                invoice: invoice.clone(),
                amount_msat,
                max_total_msat,
            },
        )
        .await
        .map_err(pay_error)
    }
    async fn lookup(&self, payment_hash: &str) -> Result<Option<Transaction>> {
        let reply: LookupResponse = self
            .call(
                ops::LOOKUP,
                &PaymentHashRequest {
                    payment_hash: payment_hash.into(),
                },
            )
            .await?;
        Ok(reply.transaction)
    }
    async fn wait_for_payment(&self, payment_hash: &str) -> Result<Transaction> {
        self.call(
            ops::WAIT_FOR_PAYMENT,
            &PaymentHashRequest {
                payment_hash: payment_hash.into(),
            },
        )
        .await
    }
    async fn wait_for_arrival(&self, payment_hash: &str) -> Result<Transaction> {
        self.call(
            ops::WAIT_FOR_ARRIVAL,
            &PaymentHashRequest {
                payment_hash: payment_hash.into(),
            },
        )
        .await
    }
    fn features(&self) -> WalletFeatures {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .features
            .clone()
    }
    async fn onchain_address(&self) -> Result<String> {
        let reply: OnchainAddressResponse = self.call(ops::ONCHAIN_ADDRESS, &Empty {}).await?;
        Ok(reply.address)
    }
    async fn pay_onchain(
        &self,
        payment_id: &str,
        address: &str,
        amount_sat: u64,
    ) -> Result<OnchainPayment, PayError> {
        self.call(
            ops::PAY_ONCHAIN,
            &PayOnchainRequest {
                payment_id: payment_id.into(),
                address: address.into(),
                amount_sat,
            },
        )
        .await
        .map_err(pay_error)
    }
}

/// Keeps a structured wallet error's "did money possibly move?" answer; a
/// call the host refused before dispatch submitted nothing.
fn pay_error(error: anyhow::Error) -> PayError {
    if let Some(structured) = error.downcast_ref::<WalletCallError>() {
        structured.0.clone().into_pay_error()
    } else if error.is::<NotDispatched>() || error.is::<ApprovalRefused>() {
        PayError::NotSubmitted(error)
    } else {
        PayError::Uncertain(error)
    }
}

/// Defers access to the host connection until initialization has completed.
pub(crate) struct InitializedWalletFactory {
    pub context: Arc<std::sync::OnceLock<PluginContext<'static>>>,
    pub binding: String,
    pub allow_provisioning: bool,
}

#[async_trait]
impl WalletFactory for InitializedWalletFactory {
    fn is_provisioned(&self, directory: &Path) -> bool {
        matches!(WalletPin::load(directory), Ok(Some(_)))
    }

    async fn open(&self, directory: &Path) -> Result<Arc<dyn WalletProvider>> {
        BoundWalletFactory {
            context: self
                .context
                .get()
                .ok_or_else(|| anyhow::anyhow!("host connection not initialized"))?
                .owned(),
            binding: self.binding.clone(),
            allow_provisioning: self.allow_provisioning,
        }
        .open(directory)
        .await
    }
}

#[cfg(test)]
mod tests {
    //! The fake host mirrors `operation_bindings.rs`: a handle is valid only
    //! for the provider generation its setup bound to, and a refused call is
    //! never dispatched to the provider.
    use super::*;
    use mesh_llm_wallet::provider::{PaymentStatus, Transaction};
    use serde_json::json;
    use std::sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    };

    #[derive(Default)]
    struct FakeHost {
        provider_generation: AtomicU64,
        bound: Mutex<Option<(String, u64)>>,
        setups: AtomicU64,
        dispatched: Mutex<Vec<String>>,
        /// Setup responses to answer with this identity instead of the usual.
        identity_override: Mutex<Option<String>>,
        /// Refuse every handle, including freshly issued ones.
        refuse_handles: std::sync::atomic::AtomicBool,
        /// Return `Uncertain` for the next N non-setup calls before answering.
        uncertain_remaining: AtomicU64,
        /// Optional delay before returning `Uncertain` (simulates host deadline).
        uncertain_delay: Mutex<Option<std::time::Duration>>,
        /// Optional features override returned from `wallet_open`.
        features_override: Mutex<Option<WalletFeatures>>,
        /// The host lists `operation_approval.v1`.
        approvals: std::sync::atomic::AtomicBool,
        /// Refuse `wallet_pay` with this reason, or answer it as a provider
        /// error with this message.
        pay_refusal: Mutex<Option<String>>,
        pay_provider_error: Mutex<Option<String>>,
        /// Every call as the host received it: method and parameters.
        received: Mutex<Vec<(&'static str, serde_json::Value)>>,
    }

    impl FakeHost {
        fn restart_provider(&self) {
            self.provider_generation.fetch_add(1, Ordering::SeqCst);
        }
        fn dispatched(&self) -> Vec<String> {
            self.dispatched.lock().unwrap().clone()
        }
        fn transaction() -> Transaction {
            Transaction {
                id: "t1".into(),
                payment_hash: None,
                inbound: false,
                amount_msat: 1000,
                fee_msat: 0,
                status: PaymentStatus::Succeeded,
                claiming: false,
                status_msg: None,
                created_at_ms: 1,
                settled_at_ms: Some(2),
                preimage: None,
            }
        }
    }

    #[async_trait]
    impl BindingTransport for FakeHost {
        async fn bound_operation(
            &self,
            request: BoundOperationRequest,
        ) -> Result<BoundOperationResponse> {
            self.received.lock().unwrap().push((
                operation_binding::METHOD,
                serde_json::to_value(&request).unwrap(),
            ));
            self.answer(request).await
        }

        fn takes_payment_ids(&self) -> bool {
            self.approvals.load(Ordering::SeqCst)
        }

        async fn bound_operation_v2(
            &self,
            request: BoundOperationRequestV2,
        ) -> Result<BoundOperationResponse> {
            self.received.lock().unwrap().push((
                operation_approval::METHOD,
                serde_json::to_value(&request).unwrap(),
            ));
            self.answer(request.request).await
        }
    }

    impl FakeHost {
        async fn answer(&self, request: BoundOperationRequest) -> Result<BoundOperationResponse> {
            let generation = self.provider_generation.load(Ordering::SeqCst);
            let Some(handle) = request.handle else {
                let handle = format!("handle-{}", self.setups.fetch_add(1, Ordering::SeqCst));
                *self.bound.lock().unwrap() = Some((handle.clone(), generation));
                let wallet_id = self
                    .identity_override
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| "wallet-1".into());
                let features = self.features_override.lock().unwrap().clone();
                let mut payload = json!({
                    "identity": {"wallet_id": wallet_id, "provider": "fake", "network": "mainnet"},
                    "created": false,
                });
                if let Some(features) = features {
                    payload["features"] = serde_json::to_value(features).unwrap();
                }
                return Ok(BoundOperationResponse::Responded {
                    handle,
                    output_json: payload.to_string(),
                    is_error: false,
                });
            };
            let valid = self
                .bound
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|(bound, target)| *bound == handle && *target == generation);
            if !valid || self.refuse_handles.load(Ordering::SeqCst) {
                return Ok(BoundOperationResponse::NotDispatched {
                    reason: "handle requires setup and identity revalidation".into(),
                });
            }
            if request.operation == ops::PAY {
                if let Some(reason) = self.pay_refusal.lock().unwrap().clone() {
                    return Ok(BoundOperationResponse::NotDispatched { reason });
                }
                if let Some(message) = self.pay_provider_error.lock().unwrap().clone() {
                    return Ok(BoundOperationResponse::Responded {
                        handle,
                        output_json: json!({"message": message, "kind": "not_submitted"})
                            .to_string(),
                        is_error: true,
                    });
                }
            }
            self.dispatched
                .lock()
                .unwrap()
                .push(request.operation.clone());
            let remaining = self.uncertain_remaining.load(Ordering::SeqCst);
            if remaining > 0 {
                self.uncertain_remaining.fetch_sub(1, Ordering::SeqCst);
                let delay = *self.uncertain_delay.lock().unwrap();
                if let Some(delay) = delay {
                    tokio::time::sleep(delay).await;
                }
                return Ok(BoundOperationResponse::Uncertain {
                    reason: "wallet unavailable".into(),
                });
            }
            let output = match request.operation.as_str() {
                ops::BALANCE => json!({"spendable_msat": 5000}),
                ops::PAY | ops::WAIT_FOR_PAYMENT | ops::WAIT_FOR_ARRIVAL => {
                    serde_json::to_value(Self::transaction()).unwrap()
                }
                ops::PAY_ONCHAIN => json!({}),
                other => panic!("unexpected operation {other}"),
            };
            Ok(BoundOperationResponse::Responded {
                handle,
                output_json: output.to_string(),
                is_error: false,
            })
        }
    }

    fn invoice() -> Invoice {
        crate::tests::invoice(1, 1000)
    }

    #[tokio::test]
    async fn a_host_without_approvals_gets_the_unchanged_call() {
        let host = Arc::new(FakeHost::default());
        let (wallet, _directory) = opened(&host).await;
        REQUEST_ID
            .scope("request-1".into(), wallet.pay(&invoice(), 1000, 1100))
            .await
            .unwrap();
        for (method, params) in host.received.lock().unwrap().iter() {
            assert_eq!(*method, operation_binding::METHOD);
            assert!(params.get("request_id").is_none());
            assert!(params.get("request").is_none());
        }
    }

    #[tokio::test]
    async fn a_host_with_approvals_is_told_which_request_a_payment_is_for() {
        let host = Arc::new(FakeHost::default());
        host.approvals.store(true, Ordering::SeqCst);
        let (wallet, _directory) = opened(&host).await;
        let invoice = invoice();
        // A deposit: no exchange yet. Then a final that knows its exchange,
        // and a call outside any payment.
        REQUEST_ID
            .scope("request-1".into(), wallet.pay(&invoice, 1000, 1100))
            .await
            .unwrap();
        EXCHANGE_ID
            .scope(
                Some("exchange-1".into()),
                REQUEST_ID.scope("request-1".into(), wallet.pay(&invoice, 1000, 1100)),
            )
            .await
            .unwrap();
        wallet.balance().await.unwrap();
        let received = host.received.lock().unwrap().clone();
        assert!(
            received
                .iter()
                .all(|(method, _)| *method == operation_approval::METHOD)
        );
        let ids: Vec<_> = received
            .iter()
            .skip(1)
            .map(|(_, params)| {
                (
                    params["request"]["operation"].as_str().unwrap(),
                    params["request_id"].as_str(),
                    params["exchange_id"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            ids,
            [
                (ops::PAY, Some("request-1"), None),
                (ops::PAY, Some("request-1"), Some("exchange-1")),
                (ops::BALANCE, None, None),
            ]
        );
    }

    #[tokio::test]
    async fn only_the_hosts_own_refusal_counts_as_an_approval_refusal() {
        let refused_by = |error: &PayError| match error {
            PayError::NotSubmitted(error) => error.downcast_ref::<ApprovalRefused>().is_some(),
            _ => panic!("expected a payment that was not submitted: {error:?}"),
        };
        let reason = format!("{}over the limit", operation_approval::REFUSAL_PREFIX);

        let host = Arc::new(FakeHost::default());
        let (wallet, _directory) = opened(&host).await;
        *host.pay_refusal.lock().unwrap() = Some(reason.clone());
        let error = wallet.pay(&invoice(), 1000, 1100).await.unwrap_err();
        assert!(refused_by(&error));

        *host.pay_refusal.lock().unwrap() = Some("provider not ready".into());
        let error = wallet.pay(&invoice(), 1000, 1100).await.unwrap_err();
        assert!(!refused_by(&error));

        *host.pay_refusal.lock().unwrap() = None;
        *host.pay_provider_error.lock().unwrap() = Some(reason);
        let error = wallet.pay(&invoice(), 1000, 1100).await.unwrap_err();
        assert!(!refused_by(&error));
    }

    async fn opened(host: &Arc<FakeHost>) -> (BoundWallet, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let transport: Arc<dyn BindingTransport> = host.clone();
        let wallet = BoundWallet::open(transport, "wallet", directory.path(), true)
            .await
            .unwrap();
        (wallet, directory)
    }

    #[tokio::test]
    async fn on_chain_calls_reach_only_a_provider_that_reported_support() {
        let host = Arc::new(FakeHost::default());
        let (wallet, _directory) = opened(&host).await;
        assert!(!wallet.features().onchain);
        assert!(wallet.onchain_address().await.is_err());
        let refused = wallet
            .pay_onchain(&"00".repeat(32), "bc1qexample", 1000)
            .await;
        assert!(matches!(refused, Err(PayError::NotSubmitted(_))));
        assert!(host.dispatched().is_empty(), "nothing reached the provider");

        // The provider restarts with on-chain support, which the next setup
        // picks up.
        *host.features_override.lock().unwrap() = Some(WalletFeatures {
            onchain: true,
            ..WalletFeatures::default()
        });
        host.restart_provider();
        wallet.balance().await.unwrap();
        assert!(wallet.features().onchain);
        wallet
            .pay_onchain(&"00".repeat(32), "bc1qexample", 1000)
            .await
            .unwrap();
        assert_eq!(host.dispatched(), vec![ops::BALANCE, ops::PAY_ONCHAIN]);

        // It restarts without support while a send is underway: the setup the
        // refused send runs stops the retry from reaching it.
        *host.features_override.lock().unwrap() = None;
        host.restart_provider();
        let refused = wallet
            .pay_onchain(&"00".repeat(32), "bc1qexample", 1000)
            .await;
        assert!(matches!(refused, Err(PayError::NotSubmitted(_))));
        assert_eq!(host.dispatched(), vec![ops::BALANCE, ops::PAY_ONCHAIN]);
    }

    #[tokio::test]
    async fn a_restarted_provider_is_set_up_again_and_the_call_retried() {
        let host = Arc::new(FakeHost::default());
        let (wallet, _directory) = opened(&host).await;
        assert_eq!(wallet.current_handle(), "handle-0");

        host.restart_provider();
        let balance = wallet.balance().await.unwrap();

        assert_eq!(balance.spendable_msat, 5000);
        assert_eq!(wallet.current_handle(), "handle-1");
        assert_eq!(host.setups.load(Ordering::SeqCst), 2);
        assert_eq!(host.dispatched(), vec![ops::BALANCE]);
    }

    #[tokio::test]
    async fn a_pay_refused_before_dispatch_is_submitted_once_after_setup() {
        let host = Arc::new(FakeHost::default());
        let (wallet, _directory) = opened(&host).await;
        let invoice = crate::tests::invoice(1, 1000);

        host.restart_provider();
        let payment = wallet.pay(&invoice, 1000, 1100).await.unwrap();

        assert_eq!(payment.status, PaymentStatus::Succeeded);
        assert_eq!(host.dispatched(), vec![ops::PAY]);
    }

    #[tokio::test]
    async fn concurrent_refusals_share_one_setup() {
        let host = Arc::new(FakeHost::default());
        let (wallet, _directory) = opened(&host).await;
        let wallet = Arc::new(wallet);

        host.restart_provider();
        let calls: Vec<_> = (0..8)
            .map(|_| {
                let wallet = wallet.clone();
                tokio::spawn(async move { wallet.balance().await.map(|b| b.spendable_msat) })
            })
            .collect();
        for call in calls {
            assert_eq!(call.await.unwrap().unwrap(), 5000);
        }

        assert_eq!(host.setups.load(Ordering::SeqCst), 2);
        assert_eq!(host.dispatched().len(), 8);
    }

    #[tokio::test]
    async fn a_second_refusal_is_reported_as_not_submitted() {
        let host = Arc::new(FakeHost::default());
        let (wallet, _directory) = opened(&host).await;
        let invoice = crate::tests::invoice(2, 1000);

        host.refuse_handles.store(true, Ordering::SeqCst);
        let error = wallet.pay(&invoice, 1000, 1100).await.unwrap_err();

        assert!(matches!(error, PayError::NotSubmitted(_)), "{error:?}");
        assert_eq!(host.setups.load(Ordering::SeqCst), 2);
        assert!(host.dispatched().is_empty());
    }

    #[tokio::test]
    async fn a_provider_that_comes_back_as_another_wallet_is_refused() {
        let host = Arc::new(FakeHost::default());
        let (wallet, _directory) = opened(&host).await;

        host.restart_provider();
        *host.identity_override.lock().unwrap() = Some("wallet-2".into());
        let error = wallet.balance().await.unwrap_err();

        assert!(
            error.to_string().contains("wallet identity changed"),
            "{error:#}"
        );
        assert!(host.dispatched().is_empty());
        // The stale handle is kept, so later calls fail the same way instead
        // of using the rejected wallet.
        assert_eq!(wallet.current_handle(), "handle-0");
    }

    #[tokio::test]
    async fn uncertain_long_poll_backs_off_and_recovers_or_stops_at_retry_bound() {
        let host = Arc::new(FakeHost::default());
        let (mut wallet, _directory) = opened(&host).await;
        wallet.uncertain_retry_base = std::time::Duration::from_millis(2);

        // Transient uncertain responses recover after backing off.
        host.uncertain_remaining.store(3, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let tx = wallet.wait_for_payment("hash-1").await.unwrap();
        assert_eq!(tx.status, PaymentStatus::Succeeded);
        assert_eq!(host.dispatched().len(), 4);
        // Backoff: 2ms + 4ms + 8ms = 14ms minimum.
        assert!(started.elapsed() >= std::time::Duration::from_millis(10));

        // Persistent uncertain responses terminate at MAX_UNCERTAIN_RETRIES
        // instead of spinning indefinitely.
        host.dispatched.lock().unwrap().clear();
        host.uncertain_remaining.store(100, Ordering::SeqCst);
        let error = wallet.wait_for_payment("hash-2").await.unwrap_err();
        assert!(error.to_string().contains("retries"), "{error:#}");
        assert_eq!(
            host.dispatched().len(),
            (MAX_UNCERTAIN_RETRIES + 1) as usize
        );

        // Slow Uncertain responses (representing the host's ~30 s long-poll
        // deadline) reset the retry counter and keep waiting beyond the cap.
        host.dispatched.lock().unwrap().clear();
        wallet.uncertain_deadline_threshold = std::time::Duration::from_millis(5);
        *host.uncertain_delay.lock().unwrap() = Some(std::time::Duration::from_millis(8));
        host.uncertain_remaining
            .store(u64::from(MAX_UNCERTAIN_RETRIES) + 3, Ordering::SeqCst);
        let tx = wallet.wait_for_payment("hash-3").await.unwrap();
        assert_eq!(tx.status, PaymentStatus::Succeeded);
        assert_eq!(
            host.dispatched().len(),
            (MAX_UNCERTAIN_RETRIES + 4) as usize
        );
    }

    #[tokio::test]
    async fn bound_wallet_retains_open_features() {
        let host = Arc::new(FakeHost::default());
        *host.features_override.lock().unwrap() = Some(WalletFeatures {
            amountless_invoices: false,
            onchain: false,
        });
        let (wallet, _directory) = opened(&host).await;
        assert!(!wallet.features().amountless_invoices);
    }
}
