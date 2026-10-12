//! Replace by fee: an outgoing transaction still in the mempool rebuilt at a higher
//! fee rate.

use super::*;

impl WalletRegistry {
    /// Replace an outgoing transaction still in the mempool with one paying `fee_rate`:
    /// the same inputs and payments, the change smaller by the extra fee. Without
    /// `secrets` only the fees are worked out: `(old fees, new fees, txid)`, the txid set
    /// once submitted, and the payments it keeps (shown to the user with the fees). With
    /// them, `expected` is the quote the user was shown: nothing is signed unless the
    /// replacement still pays exactly those fees and payments. A transaction
    /// whose outputs another mempool transaction spends (a batch's earlier one) isn't
    /// replaced, since the node would drop that one with it.
    pub async fn speed_up(
        self: &Arc<Self>,
        file: &str,
        account: &str,
        txid: &str,
        fee_rate: f64,
        secrets: Option<(Secret, Option<Secret>)>,
        expected: Option<SpeedUpQuote>,
    ) -> Result<(SpeedUpQuote, Option<String>)> {
        if !fee_rate.is_finite() || !(1.0..=MAX_FEE_RATE).contains(&fee_rate) {
            bail!("the fee rate must be between 1 and {MAX_FEE_RATE} sompi/gram");
        }
        if secrets.is_some() && expected.is_none() {
            bail!("work out the replacement's fees before signing it");
        }
        let (_, acc) = self.account(file, account)?;
        let sending = self.lock_sends(file, &acc).await;
        let this = self.clone();
        let (file, account, txid) = (file.to_string(), account.to_string(), txid.to_string());
        Self::submit_holding(sending, "replacement", async move {
            this.speed_up_locked(&file, &account, &txid, fee_rate, secrets, expected)
                .await
        })
        .await
    }

    /// `speed_up` with the account's send lock held.
    ///
    /// The replacement is built from the wallet's own record of the transaction, never
    /// from the node's copy: a node could answer the mempool lookup with a transaction
    /// spending the account's coins somewhere else, and the user would sign it. The
    /// node's copy must match the record (inputs, outputs, payload), and its only say is
    /// whether the transaction still waits in the mempool.
    async fn speed_up_locked(
        &self,
        file: &str,
        account: &str,
        txid: &str,
        fee_rate: f64,
        secrets: Option<(Secret, Option<Secret>)>,
        expected: Option<SpeedUpQuote>,
    ) -> Result<(SpeedUpQuote, Option<String>)> {
        let (handle, acc) = self.account(file, account)?;
        let api = handle.connected_rpc()?;
        let id = kaspa_consensus_core::tx::TransactionId::from_str(txid.trim())
            .map_err(|e| anyhow!("{txid}: {e}"))?;
        let (tx, old_fees) = own_outgoing(&handle, &acc, &id).await?;
        let entry = api.get_mempool_entry(id, false, false).await.map_err(|_| {
            anyhow!("the transaction isn't in the node's mempool (already accepted, or dropped)")
        })?;
        if !same_transaction(&entry.transaction, &tx) {
            bail!(
                "the node's copy of the transaction differs from the wallet's record of it: \
                 not replacing it (is the node trustworthy?)"
            );
        }
        let prefix = Prefix::from(handle.network);
        // Anything in the mempool spending this transaction's outputs goes with it.
        let output_addresses: Vec<Address> = tx
            .outputs
            .iter()
            .filter_map(|o| {
                kaspa_txscript::extract_script_pub_key_address(&o.script_public_key, prefix).ok()
            })
            .collect();
        let children = api
            .get_mempool_entries_by_addresses(output_addresses, true, false)
            .await
            .map_err(|e| anyhow!("couldn't check the mempool for its children: {e}"))?;
        if children
            .iter()
            .flat_map(|e| e.sending.iter().chain(&e.receiving))
            .flat_map(|e| &e.transaction.inputs)
            .any(|i| i.previous_outpoint.transaction_id == id)
        {
            bail!(
                "a transaction in the mempool spends this one's outputs (a batch's next step): \
                 replacing it would drop that one too, so a batch can't be sped up from here \
                 until its earlier transactions are accepted"
            );
        }
        // The account's addresses, the change chain apart.
        let (addresses, change): (Vec<Address>, HashSet<String>) = {
            let app = self.app.read().await;
            let view = app
                .wallets
                .open
                .get(file)
                .and_then(|w| w.account(&acc.id().to_string()))
                .ok_or_else(|| anyhow!("no such account in this wallet"))?;
            (
                view.addresses
                    .iter()
                    .filter_map(|r| Address::try_from(r.address.as_str()).ok())
                    .collect(),
                view.addresses
                    .iter()
                    .filter(|r| r.chain == Chain::Change)
                    .map(|r| r.address.clone())
                    .collect(),
            )
        };
        let wanted: HashSet<(String, u32)> = tx
            .inputs
            .iter()
            .map(|i| {
                (
                    i.previous_outpoint.transaction_id.to_string(),
                    i.previous_outpoint.index,
                )
            })
            .collect();
        let entries: Vec<UtxoEntryReference> = api
            .get_utxos_by_addresses(addresses)
            .await
            .map_err(err)?
            .into_iter()
            .map(UtxoEntryReference::from)
            .filter(|u| {
                wanted.contains(&(
                    u.utxo.outpoint.transaction_id().to_string(),
                    u.utxo.outpoint.index(),
                ))
            })
            .collect();
        if entries.len() != wanted.len() {
            // Inputs the node's UTXO set lacks: a batch's earlier transactions' outputs,
            // still in the mempool, or coins spent or not the account's.
            let found: HashSet<(String, u32)> = entries
                .iter()
                .map(|u| {
                    (
                        u.utxo.outpoint.transaction_id().to_string(),
                        u.utxo.outpoint.index(),
                    )
                })
                .collect();
            let parents: HashSet<kaspa_consensus_core::tx::TransactionId> = tx
                .inputs
                .iter()
                .filter(|i| {
                    !found.contains(&(
                        i.previous_outpoint.transaction_id.to_string(),
                        i.previous_outpoint.index,
                    ))
                })
                .map(|i| i.previous_outpoint.transaction_id)
                .collect();
            let mut in_mempool = false;
            for parent in parents {
                if api.get_mempool_entry(parent, false, false).await.is_ok() {
                    in_mempool = true;
                    break;
                }
            }
            if in_mempool {
                bail!(
                    "the transaction spends outputs of a transaction still in the mempool (a \
                     batch's earlier step), so it can't be replaced from here until that one \
                     is accepted"
                );
            }
            bail!(
                "not every input of the transaction is in the node's UTXO set for this account \
                 (spent, or not the account's): it can't be replaced from here"
            );
        }
        let mut payments = Vec::new();
        let mut change_address = None;
        for o in &tx.outputs {
            let address =
                kaspa_txscript::extract_script_pub_key_address(&o.script_public_key, prefix)
                    .map_err(|e| anyhow!("an output: {e}"))?;
            if change.contains(&address.to_string()) && change_address.is_none() {
                change_address = Some(address);
            } else {
                payments.push(PaymentOutput::new(address, o.value));
            }
        }
        let shown_payments: Vec<(String, u64)> = payments
            .iter()
            .map(|p| (p.address.to_string(), p.amount))
            .collect();
        let destination = if payments.is_empty() {
            PaymentDestination::Change
        } else {
            PaymentOutputs { outputs: payments }.into()
        };
        let fees = fees_for(&destination, 0)?;
        let change_address = match change_address {
            Some(a) => a,
            None => acc.change_address().map_err(err)?,
        };
        let signer = match &secrets {
            Some((wallet_secret, payment_secret)) => {
                let keydata = acc
                    .prv_key_data(wallet_secret.clone())
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
                Some(
                    Arc::new(Signer::new(acc.clone(), keydata, payment_secret.clone()))
                        as Arc<dyn kaspa_wallet_core::tx::SignerT>,
                )
            }
            None => None,
        };
        let settings = GeneratorSettings::try_new_with_iterator(
            handle.network,
            Box::new(entries.into_iter()),
            None,
            change_address,
            acc.sig_op_count(),
            acc.minimum_signatures(),
            destination,
            Some(fee_rate),
            fees,
            (!tx.payload.is_empty()).then(|| tx.payload.clone()),
            None,
        )
        .map_err(err)?;
        let generator = Generator::try_new(settings, signer, None).map_err(err)?;
        let mut stream = generator.stream();
        let mut generated = Vec::new();
        while let Some(t) = stream.try_next().await.map_err(err)? {
            generated.push(t);
        }
        let [replacement] = generated.as_slice() else {
            bail!("at this fee rate the replacement needs more than one transaction");
        };
        let new_fees = replacement.fees();
        if new_fees <= old_fees {
            bail!(
                "at {fee_rate} sompi/gram the fees ({}) aren't above the original's ({}): pick a higher rate",
                crate::format::format_sompi_exact(new_fees as i64),
                crate::format::format_sompi_exact(old_fees as i64)
            );
        }
        let quote = SpeedUpQuote {
            old_fees,
            new_fees,
            payments: shown_payments,
        };
        if secrets.is_none() {
            return Ok((quote, None));
        }
        match &expected {
            Some(e) if e.new_fees != quote.new_fees => bail!(
                "the replacement's fees changed since they were shown ({} KAS now); review them again",
                crate::format::format_sompi_exact(new_fees as i64)
            ),
            Some(e) if e.payments != quote.payments => {
                bail!("the replacement's payments changed since they were shown; review them again")
            }
            Some(_) => {}
            None => bail!("work out the replacement's fees before signing it"),
        }
        replacement.try_sign().map_err(err)?;
        let response = api
            .submit_transaction_replacement(replacement.rpc_transaction())
            .await
            .map_err(|e| anyhow!("the node refused the replacement: {e}"))?;
        tracing::info!(file, "transaction replaced");
        // The SDK still counts the replaced transaction as outgoing: scan the account
        // again so its balance follows the node.
        if let Err(e) = acc.clone().scan(None, None).await {
            tracing::debug!("rescan after a replacement: {e}");
        }
        self.refresh(file).await;
        Ok((quote, Some(response.transaction_id.to_string())))
    }
}

/// The wallet's own record of an outgoing transaction of the account: the transaction
/// and the fees it paid. A speed-up rebuilds from this, never from the node's copy.
async fn own_outgoing(
    handle: &Handle,
    acc: &Arc<dyn Account>,
    id: &kaspa_consensus_core::tx::TransactionId,
) -> Result<(kaspa_consensus_core::tx::Transaction, u64)> {
    let store = handle
        .wallet
        .store()
        .as_transaction_record_store()
        .map_err(err)?;
    let record = store
        .load_single(&Binding::Account(*acc.id()), &handle.network, id)
        .await
        .map_err(|_| anyhow!("the wallet has no record of sending this transaction"))?;
    let (tx, fees) = match record.transaction_data() {
        TransactionData::Outgoing {
            transaction, fees, ..
        }
        | TransactionData::TransferOutgoing {
            transaction, fees, ..
        } => (transaction.clone(), *fees),
        _ => bail!("only a transaction this account sent can be sped up"),
    };
    if tx.id() != *id {
        bail!("the wallet's record of this transaction is damaged (its id doesn't match)");
    }
    Ok((tx, fees))
}

/// Whether the node's copy of a transaction spends and pays exactly what the wallet's
/// record does.
fn same_transaction(
    node: &kaspa_rpc_core::RpcTransaction,
    own: &kaspa_consensus_core::tx::Transaction,
) -> bool {
    node.inputs.len() == own.inputs.len()
        && node.outputs.len() == own.outputs.len()
        && node.payload == own.payload
        && node.inputs.iter().zip(&own.inputs).all(|(n, o)| {
            n.previous_outpoint.transaction_id == o.previous_outpoint.transaction_id
                && n.previous_outpoint.index == o.previous_outpoint.index
        })
        && node
            .outputs
            .iter()
            .zip(&own.outputs)
            .all(|(n, o)| n.value == o.value && n.script_public_key == o.script_public_key)
}
