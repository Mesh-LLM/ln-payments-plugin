# mesh-llm-pay-lightning

Standalone Lightning payments utility and its admission/settlement engine. Mesh
owns generic authenticated transport, admission hooks and authoritative terminal
usage; this utility owns pricing, policy, durable ledger, tickets, invoices and
reconciliation. A separately installed `wallet.v1` plugin owns provider-specific
wallet access. The host does not link this crate, the ledger, payment types or
wallet abstraction. Payment operations are not MCP tools.

Both peers install `pay-lightning`, communicating on `pay.ln.v1`. Their wallet
plugins may have different names; existing compatible wallet binaries need not
be rebuilt. `run(name, version, factory, config)` remains for in-process fixtures;
the installed executable uses `run_bound` and the host-owned wallet connection.

## Zero-config install

`mesh-llm plugins install <pay-lightning archive>` plus one installed `wallet.v1`
plugin (for example `Mesh-LLM/lexe-wallet`, unchanged) is the whole setup, as it
was when payments were built into mesh-llm:

- The package manifest asks the host for a `wallet.v1` binding named `wallet`,
  the exchange hook and peer-block permission. Installing is the consent; the
  host grants them without any `[[plugin]]` stanza.
- The host binds the single running wallet plugin on first use and stays with it.
  Two running wallet plugins are refused until the operator names one (below).
- With no settings the utility uses `~/.mesh-llm/payments/`: `payment.json`
  (created with non-spending defaults), the ledger, `wallet-provider.json` and
  `wallets/<wallet plugin>/` as the wallet's data directory — the same layout as
  built-in payments, so an existing wallet is found again. First wallet
  adoption is allowed (`allow_wallet_provisioning` defaults to `true`).
- `mesh-llm wallet balance|fund|send|transactions|policy|pricing|…` forward to
  this plugin's published `control` operation over the node's local API.

## Explicit operator binding (optional)

A `[[plugin]]` entry overrides any of the above: the three settings in
the host's initialize handshake (`settings_json`), and a named provider binding:

```toml
[[plugin]]
name = "pay-lightning"
settings = { config_path = "/absolute/payment/config.json", wallet_binding = "wallet", allow_wallet_provisioning = false }
allow_peer_blocks = true

[[plugin.operation_bindings]]
name = "wallet"
provider = "lexe-wallet"
profile = "default"
setup_operation = "wallet_open"
setup_input_json = '{"directory":"/absolute/existing/wallet-state"}'
operations = ["wallet_balance", "wallet_transactions", "wallet_create_invoice", "wallet_pay", "wallet_lookup", "wallet_wait_for_payment", "wallet_wait_for_arrival", "wallet_onchain_address", "wallet_pay_onchain"]
```

A named binding exclusively selects one provider and fixes the open payload; the
utility then cannot supply an open directory. The host alone launches and
supervises the wallet; killing the utility does not kill that wallet.

`config_path` points to a separate payment JSON file:

```json
{
  "data_dir": "/absolute/payment/ledger",
  "prices": {}, "buy_prices": {}, "buy_peers": [], "cap_msat": 0,
  "policy": {"mode": "free_only"}
}
```

The config `policy` is the first-run default: it is stored only when the ledger
has no policy yet. A policy an operator later sets with the `policy` control
command persists across plugin restarts, and editing the config file does not
override it; change it with the `policy` command. The plugin logs one line to
stderr at startup when the stored policy differs from the config. To stop
spending at any time:

```sh
mesh-llm plugins call pay-lightning control --input \
  '{"command":"policy","value":{"mode":"free_only"}}'
```

The utility pins `wallet_id`, `provider` and `network` in the ledger directory
before starting its engine. A changed identity or non-mainnet wallet is refused.
The pin's historical `plugin` field records the **provider binding name**. First
adoption without a ledger pin requires `allow_wallet_provisioning = true`, before
any setup is attempted; this also applies when adopting an already provisioned
wallet into a fresh ledger. Installing a package or inspecting `--manifest`
never opens a wallet. Do not copy or replace funded wallet state to change a pin.

Setup tolerates provider-startup ordering by retrying only requests that the host
reports were not dispatched, for a bounded 90-second window. A provider error or
uncertain setup fails closed. Repeated successful setup must be idempotent. A
provider restart invalidates the utility's handle; the utility then re-runs
setup once (re-checking the pinned wallet identity) and retries the refused
operation, including `wallet_pay`, because the host refused it before anything
reached the provider. A second refusal fails closed.

`prices` maps model IDs to `input_msat_per_million`, `output_msat_per_million` and
`cache_discount_percent`. Buying is decided by the ledger policy alone, as it was
for built-in payments: `policy.mode = "automatic"` with daily budget left
(`mesh-llm wallet policy --mode automatic --daily-budget-sats N`); the budget is
daily, not a per-request cap, and the admission's `max_total_msat` is that
budget. The static fields only narrow it: `buy_peers` (exact authenticated peer
IDs) restricts which sellers are paid, `buy_prices` (same shape as `prices`)
caps a seller's per-model rates, `cap_msat` when non-zero lowers the admission
cap. The handshake starts when a request selects a seller; a seller listed in
`buy_peers` is handshaken eagerly on peer-up. Unsolicited admissions are refused.
Defaults (`free_only`) never authorize spending. Optional absolute `timing_log`
and `error_log` paths belong inside isolated process-owned state.

The host must grant required metadata/admission access to `request_received`,
`backend_selected`, `exchange_finished`, header
`x-plugin-7061792d6c696768746e696e67-pay-terms`, a 30000 ms deadline and peer block
permission. See the host's exchange contract,
[`mesh/docs/plugins/openai-exchange-lifecycle.md`](https://github.com/Mesh-LLM/mesh-llm/blob/eba2a8ecf/mesh/docs/plugins/openai-exchange-lifecycle.md),
and the operator-bound operations section of
[`mesh/docs/plugins/README.md`](https://github.com/Mesh-LLM/mesh-llm/blob/eba2a8ecf/mesh/docs/plugins/README.md)
at the pinned mesh-llm revision.

## Admission, settlement and lifecycle

Cold clients pay a deposit. Warm tickets refill concurrently with inference,
without waiting for the final wallet payment. The three-unpaid-final limit still
bounds credit. An independent receipt sweep wakes admission even when a buyer's
`Paid` message is delayed. Persisted invoice receipts reconcile after restart.
Background receipt observation reserves at most eight invoices per sweep, with
one-second lookup timeouts and per-invoice exponential backoff from 250 ms to
60 seconds. Attempts are reserved before I/O so cancellation cannot hot-loop the
same first invoice. Expired unpaid final invoices remain debts and continue low-rate observation;
expiry is never payment or forgiveness. Expired unpaid deposit invoices are
retired from background sweeps once a post-expiry wallet lookup past the grace
window confirms no payment arrived. This bounds each sweep's wallet I/O, not
the ledger scan or total scheduler memory.

Uncertain payments are reconciled by hash, never blindly replayed by the adapter.
A request known not to have been dispatched is classified as not submitted;
transport ambiguity remains uncertain. Long-poll observations can be reissued
after the host's binding deadline; that does not retry a payment. One outstanding
ticket per buyer/model is supported; restart abandons interrupted work and drops
unconsumed tickets rather than replaying inference.

## Bitcoin bonds

In short, for a seller:

1. Lock a bond, by default 50,000 sat for 31 days: `mesh-llm plugins call pay-lightning control --input '{"command":"bond_lock","fund_from_wallet":false}'` records it and answers with the `address` and `amount_sat` to pay, from any wallet. Without `"fund_from_wallet": false`, a wallet that sends on-chain pays it at once, from the node's own funds. Run again, `bond_lock` locks nothing while that bond is in use. Its answer: `locked`, whether it locked a bond; `bond`, the one in use, with its `id`, `address`, `amount_sat`, `unlock_at_ms` (Unix milliseconds, like `created_at_ms` elsewhere), `state`, as in the table below, who pays it as `funding`, and whether it `meets_default_requirement`; the `txid` a wallet reported paying it, or `null`; `wallet_error`, the wallet's reason when it did not say it paid, or could not be asked, or `null`; `still_locked_ids`, the earlier bonds whose lock has not passed; and `back_up`, the files to back up, or `null` when it locked nothing.
2. Back up the files the answer lists as `back_up`, `bond-key` and `bond.json` in the payment state directory, whenever it lists them, with the node's key (`~/.mesh-llm/key`, or `MESH_LLM_NODE_KEY_PATH`): the bond key in it is the only way to get the funds back.
3. Wait for the payment to confirm. `{"command":"bond_status"}` shows each bond's `state`; once `proof.carried` is true, buyers can check the bond.
4. After the lock, run `{"command":"bond_exit"}` to sweep the funds back. The proof stays valid, so the node stays routable.

The CLI prints an answer's keys in alphabetical order, so `bond_status`'s `proof` and `warnings` can end up far down; piping it through `jq '{proof, warnings}'` shows just them.

| `state` | Meaning | What to do |
|---|---|---|
| `awaiting_payment` | Nothing has arrived yet | Pay it, unless its `funding` is `wallet`: then wait, or run `bond_lock` again to ask the wallet |
| `underpaid` | Less than the amount arrived, in one payment | Send the whole amount again as one payment; the smaller one comes back with the bond |
| `unconfirmed` | The payment is seen | Wait; if it does not confirm within a few hours, lock a new bond with `"new": true` |
| `confirmed` | The payment confirmed | Nothing: the plugin proves it on its next look |
| `published` | The proof the node publishes | Nothing |
| `superseded` | Older than the published bond, so it backs nothing | Run `bond_exit` once its lock passes |
| `other_node` | Locked to another node key | Lock a new bond; run `bond_exit` once this one's lock passes |
| `unlocked` | Its lock has passed and it holds funds | Run `bond_exit` |
| `sweeping` | A sweep waiting to confirm, listed under `sweeps`, takes its funds back | Wait; `bond_exit` with a higher `fee_rate_sat_vb` speeds it up |
| `empty` | Its lock has passed and it holds nothing | Nothing |
| `unknown` | No chain server listed its address | See `outputs_error`; try again later |

`pay-lightning` is the node's peer evidence verifier (namespace `bitcoin.bond.v1`, requires a mesh-llm host with `peer_evidence.v1`). On such a host a buyer relays, lists and routes inference only to sellers with a Bitcoin bond it accepts; pure clients need none. A buyer does not route to a seller without one, even when the two are directly connected.

A bond is a Taproot output that only the seller's bond key can spend, and only after a CLTV lock (Unix time). Its internal key is the BIP 341 unspendable point tweaked by a hash of the node key, so one bond backs exactly one node, in any mesh. The seller publishes the transaction that paid the bond, which output is the bond, and its block header and merkle branch in the merkleblock format of Bitcoin Core's `gettxoutproof` (BIP 37), which `verifytxoutproof` checks too. A buyer checks them without any chain access: the output script, the amount, the lock period from the block's time to the lock, and the header's proof of work (on mainnet, against a minimum difficulty). A proof stays accepted after its lock passes, even once the bond is spent: it shows the amount was locked for the period, so each identity costs that once.

The buyer's requirement is set in the config file under `bond.providers`, and `bond.network` names the Bitcoin network: `bitcoin` by default, or `testnet`, `testnet4`, `signet` or `regtest`. The default is at least 50,000 sat locked for at least 30 days; the lock period required must be between a day and five years less a day. A config file leaves out the bond settings until they are set, so their defaults come from the plugin. Mesh always filters while this plugin runs: a requirement can be lowered, but not turned off.

A seller locks a bond with:

```sh
mesh-llm plugins call pay-lightning control --input '{"command":"bond_lock"}'
```

`amount_sat` (default 50,000; at least 1,500, so sweeping the bond back at 1 sat/vB costs at most a tenth of it) and `lock_seconds` (in seconds; default 31 days, 2,678,400: the default requirement plus a day, so a bond that confirms late still meets it; at least a day) are optional, and `bond.amount_sat` and `bond.lock_seconds` in the config file change their defaults. A bond of more than 1,000,000 sat, or locked for more than a year, needs `"confirm": true`, so a typo cannot lock a fortune for years. A bond below the default requirement is locked all the same, and the answer shows `meets_default_requirement` false: nodes with the default requirement will not accept it. On a host that cannot carry peer evidence, `bond_lock` refuses, since the bond would back nothing. `bond_lock` makes sure the node has a bond: it locks one, numbered from 1, only while none is in use, that is bound to this node and proven or still locked. Each bond has the lock asked for, or the next second no other bond has, and so its own address. The plugin keeps every bond it has locked, so a payment to any of them stays recoverable, however late it arrives. A wallet that sends on-chain pays the new bond's address straight away, once, and does not fee-bump it. With a wallet that cannot, such as one over Nostr Wallet Connect, or with `"fund_from_wallet": false`, the plugin only reports the address and amount, and any wallet can pay it. On a node without a wallet plugin, pass `"fund_from_wallet": false`: without it, `bond_lock` waits 10 seconds for a wallet to open, then refuses. The address is a Taproot one (`bc1p…`), which some exchanges and older wallets cannot pay, and the amount must arrive as one payment of at least the bond's amount: not in parts, and not with the fee taken from the amount, as a "send max" or "subtract fee" mode does. Pay it as a transaction of its own with few inputs and outputs, not as part of a batched exchange withdrawal, or its proof may be too large to publish; a new bond adds to one still locked, and neither tops it up nor shortens its lock. The answer to `bond_lock` lists as `still_locked_ids` the earlier bonds whose lock has not passed, which lock their funds beside it if paid, as several may end up paid. So `bond_lock` is safe to repeat. While a bond is in use, it locks nothing, answering `locked` false with that bond and its `state`; for one the wallet pays and the chain shows unpaid, it asks the wallet again and reports what it paid as `txid`, or its reason as `wallet_error`. A bond the wallet pays is recorded as such before the wallet is asked, and the wallet pays a bond's payment ID only once, however often it is asked, so `bond_lock` asks it again; after a slow answer, a timeout or a restart, running it again never pays twice. The plugin never decides on its own that the wallet did not pay: whatever the wallet answers, the bond is locked and stays in use, and only you move on. With a `wallet_error`, run `bond_lock` again to ask the wallet again; the wallet pays from its on-chain balance, not Lightning, so fund that if the error persists, or pay the bond's address yourself, or lock another bond with `"new": true` (with `"fund_from_wallet": false` to pay it yourself). A repeated `bond_lock` checks the chain first, so once a payment of the whole amount shows, its `state` is `unconfirmed` or `confirmed`, and the wallet is not asked again. To lock another bond beside the one in use, as to lock more or for longer, to retry a payment, or to lock a smaller one on purpose, add `"new": true`. After a change of node key, the bonds of the old one are not in use, so `bond_lock` locks a new one. Pay a bond soon: its lock counts from the block that confirms the payment.

To retry a payment that does not confirm, or to lock more or for longer, lock a new bond with `"new": true`. A new bond locks its whole amount, not the difference, so until the older one's lock passes both are locked. A seller cannot see a buyer reject its proof, so if buyers ask for more, nothing in `bond_status` says so. The newest bond that a confirmed payment of at least its amount pays is the one proven and published, whatever it locks; payments are not added up. Until a newer bond is proven, the published proof stays, so a retry leaves no gap, and if both a payment and its retry confirm, both come back once their locks pass. A bond older than the published one is never proven, and its `state` is `superseded`, since its funds back nothing.

`bond_status` lists every bond with its `state` (`awaiting_payment`, `underpaid`, `unconfirmed`, `confirmed`, `published`, `superseded`, `other_node`, `unlocked`, `sweeping`, `empty`, or `unknown` when no server listed its address), its node, who pays it as `funding` (`operator` or `wallet`), its address, amount, what it holds as `received_sat`, when it was locked as `locked_at_ms` and when its lock passes as `unlock_at_ms`, both Unix milliseconds, whether that has passed as `unlocked`, whether it is `proven`, and the `outputs` the chain shows at its address, each with its `outpoint`, `value_sat` and whether it is `confirmed`; `address`, `received_sat` and `outputs` are `null` when they are unknown, and `outputs_error` says why. Beside them are the `network`, this node's `node_id`, the totals still locked and already unlocked, and the published `proof`, or `null`: its `bond_id`, the `txid` and `vout` of the bond output, its amount, `unlock_at_ms`, `locked_seconds`, how long it stays locked after the block that confirmed it, which is what buyers check, whether the host carries it for buyers as `carried`, and why not as `carry_error`. `unproven` is why the newest bond could not be proven, or `null`, and `state_directory` is the payment state directory. `requirement_of_providers` is what this node asks of other sellers, not what is asked of it. A payment that confirmed while its bond was locked proves the bond even once the lock has passed, as buyers measure the lock from the confirming block; one that confirms only after the lock passes locked nothing, so it is not proven. The lock is fixed when the bond is created, so a payment that confirms late locks for less. A payment of more than the bond's amount is locked whole, as `received_sat` shows. Anyone can send dust to a proven bond's address, which its proof shows; a server may refuse to list an address flooded with it, and `bond_status` then shows why as `outputs_error`, while the outputs stay on any block explorer. Mesh carries at most 2,048 bytes of evidence, which fits a payment with up to 18 segwit inputs and two outputs in any block the plugin accepts; a payment with more inputs may produce a proof too large to publish, and another payment of the bond's amount can then prove it.

`{"command":"bond_exit"}` sweeps every output of every bond whose lock has passed, the published bond's too, as its proof stays accepted after the sweep, in one transaction to the wallet's on-chain address, or to `address`, which a wallet without one needs, at the current fee estimate, rounded to a whole sat/vB, or at `fee_rate_sat_vb`. A sweep may pay at most a tenth of what it sweeps in fees, so it takes the largest outputs, up to 200, that keep its fee within that; the rest, such as dust sent to a bond's address, wait for a lower fee rate or the next `bond_exit`, and bonds still locked wait for their locks. A bond's lock passes on the chain about an hour after the clock, since the chain checks it against the median time of the last blocks. With nothing to sweep, `bond_exit` says why: that what has unlocked is too small to sweep at this fee rate, with the highest rate that sweeps it, or at any rate, as dust that stays where it is, that a payment to an unlocked bond waits to confirm, that a lock has passed but not yet on the chain, with the chain's time and the lock's, or when the next bond that holds funds unlocks.

The plugin keeps nothing about a sweep: each `bond_exit` works from what the chain shows. While a sweep waits to confirm, the chain no longer lists the outputs it spends as unspent, so `bond_exit` finds them among the transactions waiting to confirm that spend from a bond's address, and a new sweep spends them again, with whatever has arrived or unlocked since, which replaces the waiting one. A replacement must pay more than the sweep it replaces, by its own size at 1 sat/vB, and at a higher rate, so `bond_exit` at the same rate says which rate replaces it, or that the fee cap leaves none. Like any sweep, a replacement pays the wallet's address or `address`, never where the sweep it replaces pays, which only a chain server reports. Without `address`, a replacement that would pay another address than the sweep it replaces, as when the wallet hands out a new one, refuses and names both, so pass the one you want as `address`; a lying server can only make it refuse. A replacement must also outbid any transaction that spends the sweep it replaces, such as a fee bump from the wallet. A sweep the chain drops, or one a reorganisation undoes, leaves its outputs unspent, and the next `bond_exit` sweeps them again; nothing rebroadcasts it. `bond_exit` answers with the sweep's `txid`, the `amount_sat` it sends to `destination`, its `fee_sat` and `fee_rate_sat_vb`, the `bond_ids` it sweeps, the `replaced_txids` of the sweeps it replaces, and `incomplete`, why some address could not be listed, or `null`. A sweep no server took is an error, and as far as the plugin knows nothing was sent: if its fee was refused, run `bond_exit` again at a higher `fee_rate_sat_vb`, and if it went through after all, `bond_status` lists it under `sweeps`. With `bond-key` not the key the published bond was locked with, `bond_exit` refuses, since every address would be wrong. `bond_status` lists each sweep waiting to confirm under `sweeps`, with its `txid`, `bond_ids`, `destination`, `amount_sat`, `fee_sat` and `fee_rate_sat_vb`, and a bond whose waiting sweeps could not be listed has why as `sweeps_error`; `bond_exit` at a higher `fee_rate_sat_vb` speeds it up, and its bonds' `state` is `sweeping`. A server that refuses to list a flooded address leaves only the bond's proven output to sweep from it, while it is unspent; a bond not yet proven has nothing to sweep there until the server lists it again. When some address could not be listed, `bond_exit` sweeps what it found and says why as `incomplete`, as it may have left some out. A server lists at most 50 transactions waiting to confirm at an address, so a flood of payments waiting to confirm there can hide a sweep until they confirm. An unlocked bond whose confirmed outputs would cost more than a tenth of themselves to sweep even at 1 sat/vB, such as dust, is `empty`, and `unlocked_sat` counts only what `bond_exit` can sweep.

The seller's chain access goes through Esplora: mempool.space and blockstream.info by default, or the servers in `bond.esplora`. Buyers never use it. The plugin checks the proof it builds from a server's answers, block header included, before storing it, and asks again later if it does not hold. Everything else, such as what an address holds or which sweeps wait to confirm, it takes from the servers as they answer. The bond key is `bond-key` in the payment state directory, beside the bond state in `bond.json`. It alone can spend the bonds, so back it up with the rest of the payment state after every `bond_lock` that locks a bond, as `bond.json` gains the new bond's lock, and restore both files from the same backup: with bonds locked and `bond-key` missing, `bond_lock` refuses rather than make a new key, and `bond_status` lists the bonds without their addresses. `bond_status` lists in `warnings` `key_missing` or `key_unreadable` when bonds are recorded but `bond-key` is missing or unreadable, `key_without_bonds` when `bond-key` exists but `bond.json` records no bonds, in which case `bond_lock` needs `"confirm": true`, and `key_mismatch` when the key is not the one the published bond was locked with, as after restoring files from different backups. A bond backs only the node key it was locked to, so back up the node's identity too: on a new node key, a bond's `state` is `other_node`, and only a new bond backs the node, while the old one's funds come back once its lock passes. A `bond.json` that does not parse stops the plugin, rather than let it start without the bonds and erase them. The bond is bound to this node's key, which the plugin reads from the host's identity bundle (the `read_identity_bundle` grant in its manifest), asking again on each tick until it has it.

## Offline development and evidence boundaries

Run `just check`, `just test`, `just build`, `just package` from the repository
root. `package` stages the installable utility under `dist/`; the tests run with
`--all-features` so the `offline-mock` fixtures are included, in parallel; `just test`
raises the open-file soft limit to 4096 first, since macOS's default of 256 is too low for it. The opt-in
`offline-mock` binary uses signed synthetic invoices and an explicit shared file
network. It never contacts wallet services or moves funds. Its
`MESH_LLM_OFFLINE_WALLET_CHILD` mode serves only `wallet.v1` for legacy subprocess
adapter tests; the installed utility does not use that child adapter, and the
`wallet_child` module is compiled only with that feature.

Tests cover synthetic payment settlement/recovery and legacy child ownership,
plus the installed utility's host RPC setup, startup delay, SIGKILL and identity
pin reuse. Synthetic children are one backend under different names, not two
independently implemented real providers. These tests do not establish live
QUIC/inference performance, automatic install/binding, wallet setup UX, migration,
removal UX or cross-platform installed behavior. Remove `target/` and `dist/`
after validation.
