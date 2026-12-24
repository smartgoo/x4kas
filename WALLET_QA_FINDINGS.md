# Wallet tab QA, 2026-10-12 (testnet-10, hands-on GUI session + code review)

**Status (same day):** every finding below is fixed in the working tree and verified in the rebuilt GUI on
testnet-10, except the two noted as *by design* under 15 and 17 (ISO UTC times everywhere; the receive
address on show listed in the addresses table, now marked ● and named "Receive addresses").

Session: debug build at c65960a, `--url ws://148.113.225.217:19112 --network testnet-10`, wallet `test`
(Key 1: Account 0, Account 1, plus "Savings" created during the session). Window at 1237×949, 1512×940 and 1200×750.
Transactions made: 1234.5678 (acct 0 → 1), Max sweep (acct 1 → 0), two outputs 100 + 50 (acct 0 → 1),
2000 with Low fee + 0.5 priority fee + payload (acct 0 → Savings). Freeze/unfreeze, consolidation attempt,
wrong-password send, lock/unlock, new account.

## Blockers / bugs

1. **Estimates die after any form reset (New send, account switch, consolidation start/cancel).**
   `SendForm::default()` resets `generation` to 0 (gui/wallet.rs:229), but the controller's
   `EstimateGenerations.latest` (core wallet/commands.rs:451) is per wallet file and only grows, so every
   estimate from the fresh form is dropped silently until the counter climbs past the old value. Observed: after
   the 2000-KAS send, no account in the wallet could preview anything (plain send, Max, consolidation) for
   several minutes; typing six distinct amounts in a row finally got one through. On testnet all fee levels
   resolve to the same rate, so toggling the fee level produces no new draft and can't unstick it.
   Fix: keep the generation in `WalletTab` (never reset), or reset the controller's `latest` when a new form
   starts; and log a dropped estimate at debug.

2. **Send status is per wallet, shown on every account, and "New send" doesn't clear it.** `app.wallets.send`
   is keyed by file (core wallet/state.rs:556); the `Sent`/`Failed` arms match before the draft arms
   (gui/wallet.rs:2717–2765), and "New send" only does `self.send = SendForm::default()`. Observed: account 1's
   Send view and its consolidation banner showed account 0's "Sent 2000 KAS" with no Review button; "New send"
   wiped a freshly typed draft (and a consolidation in progress) yet the status stayed.
   Fix: key status by (file, account); make "New send" clear the status; never let a `Sent` status hide a new
   draft's preview.

3. **Index writer panicked, status bar still says "Analyzer synced".** 22:05:03 log: `attempt to add with
   overflow` in `AddrStats::apply` (core index/records.rs:443, `self.received += received`) from
   `IndexWriter::put_tx` (writer.rs:667). The chain stream logged "a chain stream sink has stopped" and then
   "chain pipeline live: synced to the tip" at 22:12, with nothing being written. Use saturating/checked adds
   (testnet balances exceed u64 sompi sums) and surface a dead writer as an Analyzer error.

4. **Wrong password on Confirm send closes the dialog.** The error lands in the Preview card as
   "The send failed: Unable to decrypt" (technical wording), the preview is gone, and there is no Review button
   to try again without editing the form. Keep the dialog open, say "Wrong password", re-focus the field.

5. **Hero balance says "spendable" while everything is frozen.** Account 1 with both UTXOs frozen: hero
   "150 KAS spendable", Frozen: 150 KAS; sidebar also 150. Spendable should exclude frozen (or the label should
   say "mature").

6. **History table overflows at the default width.** At 1237 px the Address column collapses to "k...f",
   the Label column is cut to "Lab" and the "Speed up…" button is off-card; at 1512 px it fits. The UTXO table
   overflows even at 1512 px: State, Age and Label are off-screen, so frozen rows look identical to spendable
   ones. The app's minimum is 1200 px, so both tables need column fitting (shorter outpoint, no label chip for
   the account's own address).

## UX problems

7. **No thousands separators** anywhere in the Wallet tab (sidebar, header Total, hero, preview, confirmation,
   tables). The tab's `kas()` (gui/wallet.rs:107) wraps `format_sompi_exact` instead of grouping like
   `format_kas`; USD *is* grouped ("≈ $199,994.82" next to "5123456"), which makes it worse. Also ungrouped:
   mass "2036 grams", DAA scores.

8. **Unit and USD on non-mainnet.** Everything reads "KAS" and shows USD on testnet-10. Show TKAS (and the
   network's unit generally), and hide USD figures, the "Amounts in USD" toggle and the USD columns off mainnet.
   The To field's hint reads "kaspa:…" while the network needs "kaspatest:".

9. **The page is account-scoped but the header names only the wallet.** "Wallet: test" (gui/wallet.rs:1050)
   plus the right-aligned "Total" (the wallet's) sits over an account's hero balance, Send form and History.
   Suggested: "Wallet: test | Account: Savings (#2)" and relabel the right figure "Wallet total". A named
   account loses its index in the sidebar ("Savings" next to "Account 0", "Account 1").

10. **No wallet-level overview.** Nothing lists holdings per account or activity across accounts; the sidebar's
    bare numbers are the only cross-account view. `OpenWalletView.accounts[].balance/utxos` already carry what a
    per-account table needs; a merged activity feed needs one History request per account or a new
    `WalletCommand::WalletHistory`.

11. **Transfers between accounts are a first-class task with no support.** The user has to open the other
    account's Receive view (which resets the half-typed Send form, `send_for`) and copy the address, then the
    preview warns "⚠ The destination is an address of this wallet (Account 1)". Offer an account picker in the
    To field and treat the result as a transfer (one toast instead of two, no warning). History already labels
    the incoming side "From another account" but the outgoing side just "Sent".

12. **Confirm send omits what it signs.** No fee level/rate, no priority fee, no payload (the 2000-KAS send
    with "qa payload test" and 0.5 KAS priority fee showed none of them). The To row packs "this wallet:
    Account 1", the amount, the USD and the full address into one line; the privacy bullets hang under the ⚠
    line as if part of the warning. The dialog doesn't re-center after a window resize.

13. **Send form survives a lock.** After Lock → Unlock, the destination and amount were still filled in.
    Clear it on lock (the form is sensitive state).

14. **Copy affordances.** On Receive, "Copy address" / "Copy" is a label; only the icon copies. The Overview's
    Receive card shows a copy icon after the address and another "Copy" with icon below it.

15. **Receive view lists the current address under "Earlier receive addresses"** with Balance "—" (should be
    0, or the row shouldn't be there). Addresses view also shows "—" for a used address with 0 balance.
    "New change address" is exposed to end users.

16. **Unlock with a wrong password** says "Couldn't open `test`: Unable to decrypt this wallet" both in the
    dialog (good) and as a toast (duplicate; the toast is clipped at the right edge), empties the field and
    drops focus, and disables Unlock until something is typed.

17. **Minor wording/format.** "Inputs: 1 UTXOs"; "Mass: 2036 grams"; time as "2026-10-12T22:11:37Z"
    (ISO, UTC) everywhere; History's "USD" column is today's rate, not the value at the time; "Speed up…" shows
    on long-accepted rows (the dialog then says it isn't in the mempool); the unencrypted-ws banner's × wraps
    onto its own line at 1200 px and pushes the view strip down; Settings › Address Labels lists mainnet
    labels on a testnet session and its table cuts through its last row; Max on an account with everything
    frozen still shows "everything, minus the fees".

## From the code review (not reproduced live)

- "Amounts in USD" reinterprets typed numbers without converting them (gui/wallet.rs:2462).
- Tables have no empty state (History, UTXOs, Addresses show only "0 of 0 …").
- Enter does nothing on the wizard's Name and Verify steps; failed Unlock doesn't re-focus the field.
- Fee "Priority" level vs Advanced "Priority fee" field: two meanings of one word; the custom-rate and
  priority-fee errors appear in the Preview card, not beside the field.
- "New account…", "Find used accounts…" and "Lock" live only in ⋯ menus.
- Disabled controls (Max with several outputs, coin-control radios without a selection) give no reason on hover.

## Worked well

Sends (single, multi-output, Max, with payload/priority fee), Enter submits confirmations, toasts for both sides
of a transfer, balances update promptly, new account creation, freeze/unfreeze bookkeeping in the footer, the
address-group check line in Confirm send, the Advanced fold's summary ("priority fee 0.5, a payload"), the Speed
up dialog's clear "not in the mempool" message, the Add wallet wizard's first step, lock/unlock.
