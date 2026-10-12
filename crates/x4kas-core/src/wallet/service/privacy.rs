//! The privacy check of a send's preview.

use super::*;

impl WalletRegistry {
    /// What a send's transactions reveal: the addresses its inputs link, and how its
    /// change stands out in the final transaction.
    pub(super) async fn privacy_report(
        &self,
        file: &str,
        handle: &Handle,
        acc: &Arc<dyn Account>,
        draft: &SendDraft,
        run: &Generated,
    ) -> PrivacyReport {
        let prefix = Prefix::from(handle.network);
        let ours: HashSet<&Outpoint> = run.inputs.iter().collect();
        let mut input_addresses: BTreeSet<String> = BTreeSet::new();
        let mut input_version = None;
        for t in &run.transactions {
            for u in t.utxo_entries().values() {
                if ours.contains(&outpoint_of(u))
                    && let Some(a) = &u.utxo.address
                {
                    input_version.get_or_insert(a.version as u8);
                    input_addresses.insert(a.to_string());
                }
            }
        }
        let input_addresses: Vec<String> = input_addresses.into_iter().collect();
        let used: HashSet<String> = {
            let app = self.app.read().await;
            app.wallets
                .open
                .get(file)
                .map(|w| {
                    w.accounts
                        .iter()
                        .flat_map(|a| a.addresses.iter().filter(|r| r.used))
                        .map(|r| r.address.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        let change_address = acc.change_address().ok().map(|a| a.to_string());
        let outputs: Vec<(String, u64, u8)> = run
            .transactions
            .last()
            .map(|t| {
                t.transaction()
                    .outputs
                    .iter()
                    .filter_map(|o| {
                        kaspa_txscript::extract_script_pub_key_address(&o.script_public_key, prefix)
                            .ok()
                            .map(|a| (a.to_string(), o.value, a.version as u8))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let store = self
            .index
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade());
        let (already_linked, known) = match store {
            Some(store) => {
                let inputs = input_addresses.clone();
                let payments: Vec<String> = outputs
                    .iter()
                    .filter(|(a, ..)| Some(a) != change_address.as_ref())
                    .map(|(a, ..)| a.clone())
                    .collect();
                tokio::task::spawn_blocking(move || -> Result<(Option<bool>, HashSet<String>)> {
                    let ks = store.clusters();
                    let mut roots = HashSet::new();
                    let mut all_known = true;
                    for a in &inputs {
                        match store.lookup(a)? {
                            Some(id) => {
                                roots.insert(crate::index::cluster::root_of(ks, id)?);
                            }
                            None => all_known = false,
                        }
                    }
                    let mut known = HashSet::new();
                    for a in payments {
                        if store.lookup(&a)?.is_some() {
                            known.insert(a);
                        }
                    }
                    Ok((Some(all_known && roots.len() <= 1), known))
                })
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or((None, HashSet::new()))
            }
            None => (None, HashSet::new()),
        };
        let change = if matches!(draft.target, SendTarget::Consolidate) {
            None
        } else {
            let facts: Vec<OutputFacts> = outputs
                .into_iter()
                .map(|(address, amount, version)| {
                    let is_change = Some(&address) == change_address.as_ref();
                    // Ours: fresh unless used. A payment's: from the index when there is
                    // one; without, never treated as fresher than the change.
                    let fresh = if is_change {
                        !used.contains(&address)
                    } else {
                        already_linked.is_some() && !known.contains(&address)
                    };
                    OutputFacts {
                        address,
                        amount,
                        version,
                        fresh,
                        is_change,
                    }
                })
                .collect();
            change_exposure(input_version, &facts)
        };
        PrivacyReport {
            input_addresses: input_addresses.clone(),
            already_linked: (input_addresses.len() > 1)
                .then_some(already_linked)
                .flatten(),
            change,
        }
    }
}
