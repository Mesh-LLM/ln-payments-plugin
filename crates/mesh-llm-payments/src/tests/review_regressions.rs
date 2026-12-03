use super::*;
use crate::control::ControlCommand;

fn automatic(service: &PaymentService) -> Result<()> {
    service.ledger.set_policy(&Policy {
        mode: ApprovalMode::Automatic,
        daily_budget_msat: Some(1000),
        ..Default::default()
    })
}

fn send(invoice: &Invoice) -> ControlCommand {
    ControlCommand::Send {
        invoice: invoice.bolt11.clone(),
        amount_msat: None,
        max_fee_msat: 100,
    }
}

#[tokio::test]
async fn declined_and_failed_sends_release_budget_without_manual_finish() -> Result<()> {
    for not_submitted in [true, false] {
        let dir = tempfile::tempdir()?;
        let wallet = Arc::new(MockWallet::default());
        wallet
            .reject_submission
            .store(not_submitted, Ordering::SeqCst);
        wallet
            .terminal_failure
            .store(!not_submitted, Ordering::SeqCst);
        let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
        automatic(&service)?;
        let invoice = invoice(1, 600);
        assert!(service.control(send(&invoice)).await.is_err());
        assert_eq!(
            service
                .ledger
                .charge_state(&invoice.payment_hash)?
                .as_deref(),
            Some("failed")
        );
        assert_eq!(service.ledger.requests()?[0].state, "failed");
        assert_eq!(service.ledger.available_budget(crate::now_ms())?, 1000);
        service.reconcile_pending().await?;
        assert!(service.control(send(&invoice)).await.is_err());
        assert_eq!(wallet.calls.load(Ordering::SeqCst), 1);
    }
    Ok(())
}

#[tokio::test]
async fn send_recovery_closes_success_and_failure_after_restart() -> Result<()> {
    for failed in [false, true] {
        let dir = tempfile::tempdir()?;
        let wallet = Arc::new(MockWallet::default());
        wallet.lose_response.store(true, Ordering::SeqCst);
        wallet.terminal_failure.store(failed, Ordering::SeqCst);
        let invoice = invoice(2, 600);
        {
            let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
            automatic(&service)?;
            assert!(service.control(send(&invoice)).await.is_err());
            assert_eq!(service.ledger.available_budget(crate::now_ms())?, 1000);
        }
        let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
        service.reconcile_pending().await?;
        assert_eq!(
            service.ledger.requests()?[0].state,
            if failed { "failed" } else { "completed" }
        );
        assert_eq!(
            service.ledger.available_budget(crate::now_ms())?,
            if failed { 1000 } else { 390 }
        );
        assert_eq!(wallet.calls.load(Ordering::SeqCst), 1);
    }
    Ok(())
}

#[tokio::test]
async fn unindexed_uncertain_payment_is_retried_but_never_released_before_expiry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let wallet = Arc::new(MockWallet::default());
    wallet.lose_response.store(true, Ordering::SeqCst);
    let invoice = invoice(3, 600);
    {
        let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
        automatic(&service)?;
        assert!(service.control(send(&invoice)).await.is_err());
    }
    wallet.hide_payments.store(true, Ordering::SeqCst);
    wallet.reject_submission.store(true, Ordering::SeqCst);
    let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
    assert!(service.reconcile_pending().await.is_err());
    assert!(service.control(send(&invoice)).await.is_err());
    // Both the recovery scan and the replayed send resubmit (idempotent per
    // payment hash); the rejection leaves the charge pending, not failed.
    assert_eq!(wallet.calls.load(Ordering::SeqCst), 3);
    assert_eq!(service.ledger.pending_charges()?.len(), 1);
    assert_eq!(service.ledger.available_budget(crate::now_ms())?, 1000);
    wallet.hide_payments.store(false, Ordering::SeqCst);
    service.reconcile_pending().await?;
    assert_eq!(service.ledger.available_budget(crate::now_ms())?, 390);
    Ok(())
}

#[tokio::test]
async fn prepared_output_payment_can_resume_without_resubmitting_started_payment() -> Result<()> {
    // Segment 1: the seller has delivered and is owed, so a never-submitted
    // output charge survives a restart and is paid exactly once.
    let dir = tempfile::tempdir()?;
    let wallet = Arc::new(MockWallet::default());
    let charge = charge("prepared", 1, 4, 600, 700);
    {
        let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
        automatic(&service)?;
        service.await_authorization(&terms("prepared", 700)).await?;
        service.ledger.prepare_charge(&charge)?;
    }
    let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
    service.reconcile_pending().await?;
    service.pay_charge(&charge).await?;
    assert_eq!(wallet.calls.load(Ordering::SeqCst), 1);
    assert_eq!(service.ledger.requests()?[0].spent_msat, 610);
    Ok(())
}

#[tokio::test]
async fn pending_input_payment_survives_reopen_and_is_reconciled_not_failed() -> Result<()> {
    // `pending` means submission may have reached the wallet: the startup
    // sweep must leave it alone and reconciliation must find the payment.
    let dir = tempfile::tempdir()?;
    let wallet = Arc::new(MockWallet::default());
    wallet.lose_response.store(true, Ordering::SeqCst);
    let charge = charge("inflight", 0, 6, 600, 700);
    {
        let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
        automatic(&service)?;
        service.await_authorization(&terms("inflight", 700)).await?;
        assert!(service.pay_charge(&charge).await.is_err());
        assert_eq!(
            service
                .ledger
                .charge_state(&charge.invoice.payment_hash)?
                .as_deref(),
            Some("pending")
        );
    }
    let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
    assert_eq!(
        service
            .ledger
            .charge_state(&charge.invoice.payment_hash)?
            .as_deref(),
        Some("pending")
    );
    service.reconcile_pending().await?;
    assert_eq!(wallet.calls.load(Ordering::SeqCst), 1);
    assert_eq!(service.ledger.requests()?[0].spent_msat, 610);
    Ok(())
}

#[tokio::test]
async fn prepared_wallet_send_survives_reopen() -> Result<()> {
    // An explicit `wallet send` is user intent, not inference; a crash between
    // preparing and submitting must not fail it behind the user's back.
    let dir = tempfile::tempdir()?;
    let wallet = Arc::new(MockWallet::default());
    let invoice = invoice(7, 100);
    let id = format!("send-{}", invoice.payment_hash);
    let charge = Charge {
        request_id: id.clone(),
        segment: 0,
        invoice: invoice.clone(),
        amount_msat: 100,
        max_total_msat: 200,
    };
    {
        let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
        automatic(&service)?;
        service.ledger.propose(&RequestTerms {
            exchange_id: None,
            id: id.clone(),
            peer: "wallet-send".into(),
            payee: Some(invoice.payee.clone()),
            model: "wallet-send".into(),
            pricing: Pricing {
                input_msat_per_million: 1,
                output_msat_per_million: 1,
                cache_discount_percent: 0,
            },
            max_output_tokens: 1,
            max_total_msat: 200,
            expires_at_ms: invoice.expires_at_ms,
        })?;
        service.approve(&id).await?;
        service.ledger.prepare_charge(&charge)?;
    }
    let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
    assert_eq!(
        service
            .ledger
            .charge_state(&invoice.payment_hash)?
            .as_deref(),
        Some("prepared")
    );
    let result = service.control(send(&invoice)).await?;
    assert_eq!(result["status"], "succeeded");
    assert_eq!(wallet.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn already_paid_invoice_creates_no_phantom_approval() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let wallet = Arc::new(MockWallet::default());
    let invoice = invoice(5, 100);
    wallet.pay(&invoice, 100, 200).await?;
    let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
    let result = service.control(send(&invoice)).await?;
    assert_eq!(result["status"], "succeeded");
    assert!(service.ledger.requests()?.is_empty());
    assert_eq!(wallet.calls.load(Ordering::SeqCst), 1);
    // The same applies to an invoice already paid for inference in this ledger.
    let charge = charge("inference", 0, 6, 100, 200);
    automatic(&service)?;
    service
        .await_authorization(&terms("inference", 300))
        .await?;
    service.pay_charge(&charge).await?;
    service.control(send(&charge.invoice)).await?;
    assert_eq!(service.ledger.requests()?.len(), 1);
    assert_eq!(wallet.calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn failed_inference_invoice_and_invalid_amount_create_no_send_reservations() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let wallet = Arc::new(MockWallet::default());
    wallet.reject_submission.store(true, Ordering::SeqCst);
    let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
    automatic(&service)?;
    service
        .await_authorization(&terms("inference", 300))
        .await?;
    let charge = charge("inference", 0, 9, 100, 200);
    assert!(service.pay_charge(&charge).await.is_err());
    assert!(service.control(send(&charge.invoice)).await.is_err());
    assert_eq!(service.ledger.requests()?.len(), 1);
    let result = service
        .control(ControlCommand::Send {
            invoice: invoice(10, 100).bolt11,
            amount_msat: Some(101),
            max_fee_msat: 100,
        })
        .await;
    assert!(result.is_err());
    assert_eq!(service.ledger.requests()?.len(), 1);
    assert_eq!(service.ledger.available_budget(crate::now_ms())?, 1000);
    assert_eq!(wallet.calls.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn already_paid_send_repairs_legacy_phantom_authorizations() -> Result<()> {
    for approved in [false, true] {
        let dir = tempfile::tempdir()?;
        let wallet = Arc::new(MockWallet::default());
        let invoice = invoice(11, 100);
        wallet.pay(&invoice, 100, 200).await?;
        let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
        let id = format!("send-{}", invoice.payment_hash);
        let mut request = terms(&id, 200);
        request.peer = "wallet-send".into();
        service.ledger.set_policy(&Policy {
            mode: ApprovalMode::Automatic,
            daily_budget_msat: Some(100_000),
            ..Default::default()
        })?;
        service.ledger.propose(&request)?;
        if approved {
            service.approve(&id).await?;
        }
        service.control(send(&invoice)).await?;
        assert_eq!(
            service.ledger.request_state(&id)?.as_deref(),
            Some(if approved { "completed" } else { "rejected" })
        );
        assert_eq!(service.ledger.available_budget(crate::now_ms())?, 100_000);
        assert_eq!(wallet.calls.load(Ordering::SeqCst), 1);
    }
    Ok(())
}

#[tokio::test]
async fn failed_charge_does_not_release_an_uncertain_sibling() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let wallet = Arc::new(MockWallet::default());
    let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
    automatic(&service)?;
    service
        .await_authorization(&terms("siblings", 1000))
        .await?;
    let pending = charge("siblings", 0, 7, 100, 200);
    service.ledger.prepare_charge(&pending)?;
    service
        .ledger
        .begin_submission(&pending.invoice.payment_hash)?;
    wallet.reject_submission.store(true, Ordering::SeqCst);
    assert!(
        service
            .pay_charge(&charge("siblings", 1, 8, 100, 200))
            .await
            .is_err()
    );
    assert_eq!(service.ledger.available_budget(crate::now_ms())?, 1000);
    assert_eq!(service.ledger.pending_charges()?.len(), 1);
    wallet.reject_submission.store(false, Ordering::SeqCst);
    wallet.pay(&pending.invoice, 100, 200).await?;
    service.reconcile_pending().await?;
    assert_eq!(service.ledger.available_budget(crate::now_ms())?, 890);
    assert_eq!(service.ledger.requests()?[0].state, "failed");
    Ok(())
}

#[tokio::test]
async fn fund_honors_fixed_amount_and_rejects_zero() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let wallet = Arc::new(MockWallet::default());
    let service = PaymentService::with_provider(dir.path(), wallet.clone())?;

    let amountless = service
        .control(ControlCommand::Fund { amount_msat: None })
        .await?;
    assert_eq!(amountless["amount_msat"], 1000);

    let fixed = service
        .control(ControlCommand::Fund {
            amount_msat: Some(10_000_000),
        })
        .await?;
    assert_eq!(fixed["amount_msat"], 10_000_000);

    assert!(
        service
            .control(ControlCommand::Fund {
                amount_msat: Some(0)
            })
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn manual_send_still_succeeds_after_automatic_daily_budget_is_spent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let wallet = Arc::new(MockWallet::default());
    let service = PaymentService::with_provider(dir.path(), wallet.clone())?;
    automatic(&service)?;
    // Exhaust the 1000 msat automatic daily inference budget.
    service
        .await_authorization(&terms("inference", 1000))
        .await?;
    service
        .pay_charge(&charge("inference", 0, 12, 990, 1100))
        .await?;
    assert_eq!(service.ledger.available_budget(crate::now_ms())?, 0);
    // Manual operator wallet send must still work (just like in free_only mode).
    let manual = invoice(13, 500);
    service.control(send(&manual)).await?;
    assert_eq!(wallet.calls.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn fund_rejects_amountless_when_wallet_declares_no_amountless_support() -> Result<()> {
    struct FixedAmountWallet(Arc<MockWallet>);
    #[async_trait::async_trait]
    impl WalletProvider for FixedAmountWallet {
        async fn balance(&self) -> Result<crate::wallet::Balance> {
            self.0.balance().await
        }
        async fn transactions(&self, limit: usize) -> Result<Vec<Transaction>> {
            self.0.transactions(limit).await
        }
        async fn create_invoice(
            &self,
            amount_msat: Option<u64>,
            expiry_secs: u32,
        ) -> Result<Invoice> {
            self.0.create_invoice(amount_msat, expiry_secs).await
        }
        async fn pay(
            &self,
            invoice: &Invoice,
            amount_msat: u64,
            max_total_msat: u64,
        ) -> Result<Transaction, PayError> {
            self.0.pay(invoice, amount_msat, max_total_msat).await
        }
        async fn lookup(&self, payment_hash: &str) -> Result<Option<Transaction>> {
            self.0.lookup(payment_hash).await
        }
        async fn wait_for_payment(&self, payment_hash: &str) -> Result<Transaction> {
            self.0.wait_for_payment(payment_hash).await
        }
        fn features(&self) -> mesh_llm_wallet::contract::WalletFeatures {
            mesh_llm_wallet::contract::WalletFeatures {
                amountless_invoices: false,
                onchain: false,
            }
        }
    }

    let dir = tempfile::tempdir()?;
    let inner = Arc::new(MockWallet::default());
    let service = PaymentService::with_provider(dir.path(), Arc::new(FixedAmountWallet(inner)))?;
    let err = service
        .control(ControlCommand::Fund { amount_msat: None })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("amountless"), "{err:#}");
    let fixed = service
        .control(ControlCommand::Fund {
            amount_msat: Some(5_000),
        })
        .await?;
    assert_eq!(fixed["amount_msat"], 5_000);
    Ok(())
}
