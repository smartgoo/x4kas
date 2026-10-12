//! Signing outside a send: messages, and offline signing (PSKB).

use super::*;

impl WalletRegistry {
    /// Sign a message with the key of one of the account's addresses; the signature as hex.
    pub async fn sign_message(
        &self,
        file: &str,
        account: &str,
        address: &str,
        message: &str,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    ) -> Result<String> {
        let (_, acc) = self.account(file, account)?;
        if acc.clone().as_derivation_capable().is_err() {
            bail!("this account can't sign messages");
        }
        let address = Address::try_from(address.trim()).map_err(|e| anyhow!("{e}"))?;
        let keydata = acc
            .prv_key_data(wallet_secret)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        let keys = acc
            .clone()
            .create_address_private_keys(&keydata, &payment_secret, &[&address])
            .map_err(|_| anyhow!("{address} isn't an address of this account"))?;
        let (_, key) = keys
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("{address} isn't an address of this account"))?;
        tracing::info!(file, "message signed");
        crate::wallet::message::sign(message, &key.secret_bytes())
    }

    // ---- offline signing (PSKB) ----

    /// The unsigned bundle of a reviewed send (a watch-only account's too), with its
    /// inputs and amount pinned as a send pins them.
    pub async fn pskb_create(
        &self,
        file: &str,
        draft: &SendDraft,
        reviewed: &SendPreview,
    ) -> Result<PskbDone> {
        let (handle, acc) = self.account(file, &draft.account)?;
        // Built as a send is: one at a time per account, so two never pick the same
        // UTXOs, and never spending a UTXO frozen since the review. No node needed
        // beyond the wallet's UTXOs (a watch-only account's bundle is signed elsewhere).
        let _sending = self.lock_sends(file, &acc).await;
        let pinned = self.check_reviewed(file, &acc, draft, reviewed)?;
        let (run, _) = self
            .regenerate(&handle, file, &acc, &pinned, reviewed, None)
            .await?;
        let bundle = crate::wallet::pskb::from_pending(&run.transactions)?;
        tracing::info!(file, transactions = run.transactions.len(), "PSKB created");
        let own = Self::own_addresses(&acc)?;
        Self::bundle_done(&bundle, handle.network, &own)
    }

    /// The account's addresses a bundle may spend or pay: both chains up to
    /// `PSKB_SIGN_DEPTH` or past the account's own index (deriving them only fills the
    /// SDK's address map; the account's indexes don't move).
    fn own_addresses(acc: &Arc<dyn Account>) -> Result<HashSet<Address>> {
        let mut own = HashSet::new();
        if let Ok(d) = acc.clone().as_derivation_capable() {
            let manager = d.derivation();
            for m in [
                manager.receive_address_manager(),
                manager.change_address_manager(),
            ] {
                let depth = (m.index() + 1).max(PSKB_SIGN_DEPTH);
                own.extend(m.get_range(0..depth).map_err(err)?);
            }
        } else {
            own.extend(acc.receive_address().ok());
            own.extend(acc.change_address().ok());
        }
        Ok(own)
    }

    fn summarize_bundle(
        bundle: &kaspa_wallet_pskt::bundle::Bundle,
        network: NetworkId,
        own: &HashSet<Address>,
    ) -> Result<crate::wallet::pskb::PskbSummary> {
        crate::wallet::pskb::summarize(bundle, Prefix::from(network), |a| own.contains(a))
    }

    fn bundle_done(
        bundle: &kaspa_wallet_pskt::bundle::Bundle,
        network: NetworkId,
        own: &HashSet<Address>,
    ) -> Result<PskbDone> {
        Ok(PskbDone::Bundle {
            text: crate::wallet::pskb::to_text(bundle)?,
            summary: Self::summarize_bundle(bundle, network, own)?,
        })
    }

    /// Read a bundle again for an account and refuse it unless it reads as `reviewed`,
    /// the summary the user confirmed. The bundle, the account's addresses (derived far
    /// enough for a signer to find the inputs' keys, `own_addresses`) and the summary.
    fn reread_reviewed(
        network: NetworkId,
        acc: &Arc<dyn Account>,
        text: &str,
        reviewed: &crate::wallet::pskb::PskbSummary,
    ) -> Result<(
        kaspa_wallet_pskt::bundle::Bundle,
        HashSet<Address>,
        crate::wallet::pskb::PskbSummary,
    )> {
        let bundle = crate::wallet::pskb::parse(text)?;
        let own = Self::own_addresses(acc)?;
        let summary = Self::summarize_bundle(&bundle, network, &own)?;
        if &summary != reviewed {
            bail!("the bundle isn't the one reviewed; read it again");
        }
        Ok((bundle, own, summary))
    }

    /// What a bundle does, read for an account (which outputs are its own).
    pub fn pskb_read(&self, file: &str, account: &str, text: &str) -> Result<PskbDone> {
        let (handle, acc) = self.account(file, account)?;
        let own = Self::own_addresses(&acc)?;
        let bundle = crate::wallet::pskb::parse(text)?;
        Ok(PskbDone::Bundle {
            // The text as given, so a reader can tell it apart from text edited since.
            text: text.trim().to_string(),
            summary: Self::summarize_bundle(&bundle, handle.network, &own)?,
        })
    }

    /// Sign a bundle with an account's keys (no node needed). `reviewed` is the summary
    /// the user saw ([`pskb_read`](Self::pskb_read) of the same text): nothing is signed
    /// unless the bundle still reads the same, and never a bundle whose earlier
    /// transactions pay outside the account or that spends inputs the account doesn't
    /// hold.
    pub async fn pskb_sign(
        &self,
        file: &str,
        account: &str,
        text: &str,
        reviewed: &crate::wallet::pskb::PskbSummary,
        wallet_secret: Secret,
        payment_secret: Option<Secret>,
    ) -> Result<PskbDone> {
        let (handle, acc) = self.account(file, account)?;
        let (bundle, own, summary) = Self::reread_reviewed(handle.network, &acc, text, reviewed)?;
        if let Some(why) = summary.refusal() {
            bail!("refusing to sign: {why}");
        }
        let signed = acc
            .clone()
            .pskb_sign(&bundle, wallet_secret, payment_secret, None)
            .await
            .map_err(|e| anyhow!("{e}"))?;
        tracing::info!(file, "PSKB signed");
        Self::bundle_done(&signed, handle.network, &own)
    }

    /// Submit a signed bundle's transactions, in order, stopping at the first that fails
    /// (a batch's later transactions spend the earlier ones' outputs). `reviewed` is the
    /// summary the user saw of the same text. The ids submitted come back even when a
    /// later one failed (`PskbDone::Broadcast::error`).
    pub async fn pskb_broadcast(
        self: &Arc<Self>,
        file: &str,
        account: &str,
        text: &str,
        reviewed: &crate::wallet::pskb::PskbSummary,
    ) -> Result<PskbDone> {
        let (_, acc) = self.account(file, account)?;
        let sending = self.lock_sends(file, &acc).await;
        let this = self.clone();
        let (file, account, text, reviewed) = (
            file.to_string(),
            account.to_string(),
            text.to_string(),
            reviewed.clone(),
        );
        Self::submit_holding(sending, "broadcast", async move {
            this.pskb_broadcast_locked(&file, &account, &text, &reviewed)
                .await
        })
        .await
    }

    /// `pskb_broadcast` with the account's send lock held.
    async fn pskb_broadcast_locked(
        &self,
        file: &str,
        account: &str,
        text: &str,
        reviewed: &crate::wallet::pskb::PskbSummary,
    ) -> Result<PskbDone> {
        use kaspa_wallet_core::account::pskb::{
            finalize_pskt_one_or_more_sig_and_redeem_script, pskt_to_pending_transaction,
        };
        use kaspa_wallet_pskt::prelude::{Creator, PSKT};

        let (handle, acc) = self.account(file, account)?;
        let rpc = handle.connected_rpc()?;
        let (bundle, _, summary) = Self::reread_reviewed(handle.network, &acc, text, reviewed)?;
        if !summary.is_signed() {
            bail!(
                "{} of {} inputs aren't signed yet",
                summary.inputs - summary.signed_inputs,
                summary.inputs
            );
        }
        let change = acc.change_address().map_err(err)?;
        let total = bundle.0.len();
        // Every transaction is finalized before any is submitted: one that can't be
        // finalized stops the broadcast with nothing out, not after a batch's first.
        let mut pending = Vec::with_capacity(total);
        for (i, inner) in bundle.iter().cloned().enumerate() {
            let pskt = PSKT::<Creator>::from(inner)
                .constructor()
                .updater()
                .signer()
                .finalizer();
            let finalized = finalize_pskt_one_or_more_sig_and_redeem_script(pskt)
                .map_err(|e| anyhow!("transaction {} of {total} can't be finalized: {e}", i + 1))?;
            pending.push(
                pskt_to_pending_transaction(
                    finalized,
                    handle.network,
                    change.clone(),
                    Some(acc.utxo_context().clone()),
                )
                .map_err(|e| anyhow!("transaction {} of {total}: {e}", i + 1))?,
            );
        }
        let mut txids = Vec::new();
        let mut error = None;
        for (i, tx) in pending.into_iter().enumerate() {
            let submitted = tx.try_submit(&rpc).await.map_err(err);
            match submitted {
                Ok(id) => txids.push(id.to_string()),
                Err(e) => {
                    error = Some(format!("transaction {} of {total}: {e:#}", i + 1));
                    break;
                }
            }
        }
        match &error {
            None => tracing::info!(file, transactions = txids.len(), "PSKB broadcast"),
            Some(e) => tracing::warn!(
                file,
                submitted = txids.len(),
                total,
                "PSKB broadcast stopped: {}",
                crate::format::redact_addresses(e)
            ),
        }
        let paid = summary
            .transactions
            .iter()
            .take(txids.len())
            .flat_map(|t| t.external_outputs())
            .filter_map(|o| o.address.clone())
            .collect();
        self.remember_paid(file, &handle, paid).await;
        self.refresh(file).await;
        if txids.is_empty()
            && let Some(e) = error
        {
            bail!("{e}");
        }
        Ok(PskbDone::Broadcast { txids, error })
    }
}
