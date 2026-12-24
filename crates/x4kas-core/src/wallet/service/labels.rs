//! Wallet labels (addresses, transactions, outputs), BIP329 and the history export.

use super::*;

impl WalletRegistry {
    /// Set (or with an empty `label`, remove) a wallet label.
    pub async fn set_label(
        &self,
        file: &str,
        kind: LabelKind,
        key: &str,
        label: &str,
    ) -> Result<()> {
        let path = WalletMeta::path(&self.folder, file);
        let (key, label) = (key.to_string(), label.to_string());
        tokio::task::spawn_blocking(move || {
            WalletMeta::update_file(&path, |m| m.labels.set(kind, &key, &label))
        })
        .await??;
        self.refresh(file).await;
        Ok(())
    }

    /// The wallet's labels as a BIP329 file: its labels, frozen outputs and accounts.
    pub async fn export_bip329(&self, file: &str) -> Result<String> {
        let handle = self.handle(file)?;
        let meta = WalletMeta::load(&WalletMeta::path(&self.folder, file))?;
        let coins = CoinFile::load(&CoinFile::path(&self.folder, file))?;
        let mut frozen = Vec::new();
        let mut accounts = Vec::new();
        for acc in handle.wallet.active_accounts().collect() {
            frozen.extend(coins.frozen(&acc.id().to_string())?);
            let view = account_view(&acc);
            let name = view.display_name();
            for x in view.xpub {
                accounts.push((x, name.clone()));
            }
        }
        crate::wallet::bip329::export(&meta.labels, &frozen, &accounts)
    }

    /// Apply a BIP329 file: its labels, and freezes for the outputs it marks unspendable
    /// that are UTXOs of an account here. Returns a line saying what it did.
    pub async fn import_bip329(&self, file: &str, text: &str) -> Result<String> {
        let import = crate::wallet::bip329::parse(text)?;
        let path = WalletMeta::path(&self.folder, file);
        let labels = import.labels.clone();
        tokio::task::spawn_blocking(move || {
            WalletMeta::update_file(&path, |m| {
                for (kind, key, label) in &labels {
                    m.labels.set(*kind, key, label);
                }
            })
        })
        .await??;
        // Freeze each output under the account that holds it.
        let owners: HashMap<Outpoint, String> = {
            let app = self.app.read().await;
            app.wallets
                .open
                .get(file)
                .map(|w| {
                    w.accounts
                        .iter()
                        .flat_map(|a| a.utxos.iter().map(|u| (u.outpoint.clone(), a.id.clone())))
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut by_account: BTreeMap<String, Vec<Outpoint>> = BTreeMap::new();
        let mut unknown = 0;
        for o in &import.frozen {
            match owners.get(o) {
                Some(a) => by_account.entry(a.clone()).or_default().push(o.clone()),
                None => unknown += 1,
            }
        }
        let mut frozen = 0;
        for (account, outpoints) in by_account {
            frozen += outpoints.len();
            self.set_frozen(file, &account, outpoints, true).await?;
        }
        self.refresh(file).await;
        tracing::info!(
            file,
            labels = import.labels.len(),
            frozen,
            "BIP329 labels imported"
        );
        let mut line = format!(
            "Imported {} label{}",
            import.labels.len(),
            if import.labels.len() == 1 { "" } else { "s" }
        );
        if frozen > 0 {
            line.push_str(&format!(", froze {frozen} UTXOs"));
        }
        if unknown > 0 {
            line.push_str(&format!(
                ", {unknown} unspendable outputs aren't UTXOs here"
            ));
        }
        if import.skipped > 0 {
            line.push_str(&format!(", skipped {} other records", import.skipped));
        }
        Ok(line)
    }

    /// An account's whole history as CSV (for accounting): time, transaction, kind,
    /// amounts in sompi and KAS, fees, addresses and the wallet's label.
    pub async fn history_csv(&self, file: &str, account: &str) -> Result<String> {
        let (handle, acc) = self.account(file, account)?;
        let store = handle
            .wallet
            .store()
            .as_transaction_record_store()
            .map_err(err)?;
        let binding = Binding::Account(*acc.id());
        let total = store
            .load_range(&binding, &handle.network, None, 0..0)
            .await
            .map_err(err)?
            .total as usize;
        let range = store
            .load_range(&binding, &handle.network, None, 0..total)
            .await
            .map_err(err)?;
        let meta = WalletMeta::load(&WalletMeta::path(&self.folder, file)).unwrap_or_default();
        let daa = handle.wallet.current_daa_score();
        let prefix = Prefix::from(handle.network);
        let mut rows: Vec<HistoryRow> = range
            .transactions
            .iter()
            .map(|r| history_row(r, daa, prefix))
            .collect();
        rows.sort_by(|a, b| {
            a.time_ms
                .cmp(&b.time_ms)
                .then(a.block_daa_score.cmp(&b.block_daa_score))
        });
        let field = crate::index::export::csv_field;
        let mut out = String::from(
            "time_utc,txid,kind,value_sompi,value_kas,fees_sompi,fees_kas,daa_score,addresses,label\n",
        );
        for r in rows {
            let label = meta
                .labels
                .get(LabelKind::Transaction, &r.txid)
                .unwrap_or("");
            let sign = if r.kind.is_incoming() { "" } else { "-" };
            out.push_str(&format!(
                "{},{},{},{sign}{},{sign}{},{},{},{},{},{}\n",
                r.time_ms.map(crate::format::format_utc).unwrap_or_default(),
                r.txid,
                field(r.kind.label()),
                r.value,
                crate::format::format_sompi_exact(r.value as i64),
                r.fees.map(|f| f.to_string()).unwrap_or_default(),
                r.fees
                    .map(|f| crate::format::format_sompi_exact(f as i64))
                    .unwrap_or_default(),
                r.block_daa_score,
                field(&r.addresses.join(" ")),
                field(label),
            ));
        }
        Ok(out)
    }
}
