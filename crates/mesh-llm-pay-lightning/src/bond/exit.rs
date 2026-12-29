//! `bond_exit`: sweeps what has unlocked back, from what the chain shows
//! alone. A sweep waiting to confirm spends outputs the chain no longer
//! lists as unspent, so each run also finds those, among the transactions
//! waiting to confirm that spend from a bond's address, and spends them
//! again at a higher fee rate, which replaces that sweep. Nothing about a
//! sweep is kept: one the chain drops leaves its outputs unspent, for the
//! next `bond_exit`.
use super::{
    Bonds, MAX_FEE_DIVISOR, State, TARGET_BLOCKS, bonded, esplora, script, unlock_time, wallet,
};
use anyhow::{Result, ensure};
use mesh_llm_payments::service::PaymentService;
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// A sweep's size besides its inputs, at most: its version, lock time,
/// counts and one output, to the longest destination a segwit address
/// names.
const SWEEP_OVERHEAD_VBYTES: u64 = 63;
/// The most bond outputs one sweep spends, well inside what nodes relay;
/// the rest wait for the next `bond_exit`.
pub(super) const MAX_SWEEP_INPUTS: usize = 200;

/// Whether an output of `value_sat` is worth sweeping at 1 sat/vB, the
/// lowest rate, beside others: its own input costs at most a tenth of it.
pub(super) fn sweepable(value_sat: u64) -> bool {
    value_sat >= script::INPUT_VBYTES * MAX_FEE_DIVISOR
}

/// What bond_exit can sweep of `utxos`: neither dust nor a payment yet to
/// confirm. It counts only if a sweep of these outputs alone fits the fee
/// cap at 1 sat/vB.
pub(super) fn sweepable_sat(utxos: &[esplora::Utxo]) -> u64 {
    let outputs: Vec<_> = utxos
        .iter()
        .filter(|utxo| utxo.status.confirmed && sweepable(utxo.value))
        .map(|utxo| utxo.value)
        .collect();
    let sum = outputs
        .iter()
        .fold(0u64, |sum, value| sum.saturating_add(*value));
    let fee =
        (SWEEP_OVERHEAD_VBYTES + outputs.len() as u64 * script::INPUT_VBYTES) * MAX_FEE_DIVISOR;
    if sum >= fee { sum } else { 0 }
}

/// How many of `utxos` are payments worth sweeping that wait to confirm.
pub(super) fn unconfirmed(utxos: &[esplora::Utxo]) -> usize {
    utxos
        .iter()
        .filter(|utxo| !utxo.status.confirmed && sweepable(utxo.value))
        .count()
}

/// A bond output, with its bond's number.
#[derive(Clone, Copy, Debug)]
struct Swept {
    bond: usize,
    output: script::Prevout,
}

/// What `spent` holds.
fn swept_sat(spent: &[Swept]) -> u64 {
    spent
        .iter()
        .map(|swept| swept.output.value_sat)
        .fold(0, u64::saturating_add)
}

/// `items` as a list, comma separated.
fn join<T: ToString>(items: impl IntoIterator<Item = T>) -> String {
    items
        .into_iter()
        .map(|item| item.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// What the chain shows of the bonds whose locks have passed on it.
struct Found {
    /// Their confirmed outputs, unspent or spent only by `pending`.
    outputs: Vec<Swept>,
    /// The sweeps waiting to confirm that spend them, each once.
    pending: Vec<Waiting>,
    /// Why the first listing that failed did.
    failed: Option<String>,
    /// How many payments to them wait to confirm.
    unconfirmed: usize,
    /// The chain's median time past.
    past: u64,
}

/// A sweep waiting to confirm, and the bonds it takes back.
pub(super) type Waiting = (esplora::Pending, BTreeSet<usize>);

/// Adds `sweep`, which spends from bond `id`, to `waiting`: a sweep of
/// several bonds is listed at each address, with what it spends there.
fn add_waiting(waiting: &mut Vec<Waiting>, id: usize, sweep: esplora::Pending) {
    match waiting
        .iter_mut()
        .find(|(known, _)| known.txid == sweep.txid)
    {
        Some((known, bonds)) => {
            known.spends.extend(sweep.spends);
            bonds.insert(id);
        }
        None => waiting.push((sweep, BTreeSet::from([id]))),
    }
}

impl Bonds {
    /// Sweeps what has unlocked, replacing any sweep of it waiting to
    /// confirm: the sweep sent, and what to know.
    pub(super) async fn exit(
        &self,
        service: &PaymentService,
        address: Option<String>,
        fee_rate_sat_vb: Option<u64>,
    ) -> Result<Value> {
        // A copy: an exit records nothing, and two that race only build
        // sweeps of which the chain takes one.
        let state = self.state.lock().await.clone();
        // A key from another backup makes every address wrong, so the bonds
        // would look empty.
        if let Some((id, proof)) = state.newest_proof() {
            ensure!(
                proof.key == self.required_keypair()?.x_only_public_key().0,
                "bond-key is not bond {id}'s key; restore bond-key and bond.json from the same \
                 backup"
            );
        }
        let rate = match fee_rate_sat_vb {
            Some(rate) => {
                ensure!(rate > 0, "fee_rate_sat_vb must be at least 1");
                rate
            }
            // The current estimate, rounded to a whole sat/vB.
            None => (self.chain()?.fee_rate(TARGET_BLOCKS).await?.round() as u64).max(1),
        };
        let found = self.find(&state).await?;
        let spent = self.choose(&state, &found, rate).await?;
        let replaced: Vec<_> = found
            .pending
            .iter()
            .map(|(pending, _)| pending)
            .filter(|pending| {
                pending.spends.iter().any(|output| {
                    spent
                        .iter()
                        .any(|swept| swept.output.outpoint == output.outpoint)
                })
            })
            .collect();
        // Never where a sweep the server lists pays: the server could make
        // that up, and the sweep would carry its address.
        let to = match &address {
            Some(address) => address.clone(),
            None => async { wallet(service).await?.onchain_address().await }
                .await
                .map_err(|error| {
                    anyhow::anyhow!("the wallet gave no on-chain address ({error:#}); pass address")
                })?,
        };
        let destination = self.script_of(&to)?;
        // A replacement does not quietly move the funds elsewhere: a server
        // that lies about where the sweep pays can then only make this
        // refuse.
        if address.is_none() {
            for previous in &replaced {
                let Some(paid) = &previous.destination else {
                    anyhow::bail!(
                        "the chain server did not say where sweep {} pays; pass address",
                        previous.txid
                    );
                };
                if self.script_of(paid).ok() != Some(destination.clone()) {
                    anyhow::bail!(
                        "sweep {} pays {paid}, not the wallet's {to}; pass address to choose",
                        previous.txid
                    );
                }
            }
        }
        let keypair = self.required_keypair()?;
        let inputs = spent
            .iter()
            .map(|swept| {
                let bond = &state.bonds[swept.bond - 1];
                script::BondInput {
                    bond: swept.output,
                    lock: bond.lock,
                    node_id: &bond.node_id,
                }
            })
            .collect();
        let tx = script::spend_bond_tx(script::BondSpend {
            keypair: &keypair,
            inputs,
            destination,
            fee_rate_sat_vb: rate,
        })?;
        let total = swept_sat(&spent);
        let fee = total - tx.output[0].value.to_sat();
        // The outputs are chosen to fit, so only a destination longer than
        // estimated gets here.
        ensure!(
            fee.saturating_mul(MAX_FEE_DIVISOR) <= total,
            "a sweep at {rate} sat/vB pays {fee} of {total} sat, over a tenth; pass a lower \
             fee_rate_sat_vb"
        );
        // The highest rate the fee cap allows, as the outputs are chosen.
        let highest = highest_rate(&found.outputs, u64::MAX);
        replaces(&replaced, fee, rate, tx.vsize() as u64, highest)?;
        let txid = tx.compute_txid();
        let bonds: BTreeSet<_> = spent.iter().map(|swept| swept.bond).collect();
        let replaced: Vec<_> = replaced
            .iter()
            .map(|pending| pending.txid.to_string())
            .collect();
        if let Err(error) = self.chain()?.broadcast(&tx).await {
            anyhow::bail!("no chain server took sweep {txid}: {error:#}");
        }
        Ok(json!({
            "txid": txid.to_string(),
            "amount_sat": tx.output[0].value.to_sat(),
            "fee_sat": fee,
            "fee_rate_sat_vb": rate,
            "destination": to,
            "bond_ids": bonds,
            "replaced_txids": replaced,
            // Bonds whose outputs could not be listed are left out, not
            // swept; bond_exit sweeps them once the server answers.
            "incomplete": found.failed,
        }))
    }

    /// Every confirmed output of every bond whose lock has passed on the
    /// chain, unspent or spent by a sweep waiting to confirm, and those
    /// sweeps.
    async fn find(&self, state: &State) -> Result<Found> {
        let chain = self.chain()?;
        // The chain takes a sweep only once its median time past, about an
        // hour behind the clock, is beyond every lock it spends.
        let past = chain.median_time_past().await?;
        let mut found = Found {
            outputs: Vec::new(),
            pending: Vec::new(),
            failed: None,
            unconfirmed: 0,
            past,
        };
        for (index, bond) in state.bonds.iter().enumerate() {
            if past <= u64::from(bond.lock) {
                continue;
            }
            let id = index + 1;
            let address = self.address(bond)?.to_string();
            let mut outputs = Vec::new();
            match chain.utxos(&address).await {
                Ok(utxos) => {
                    found.unconfirmed += unconfirmed(&utxos);
                    for utxo in utxos.into_iter().filter(|utxo| utxo.status.confirmed) {
                        match utxo.txid.parse() {
                            Ok(txid) => outputs.push(script::Prevout {
                                outpoint: bitcoin::OutPoint::new(txid, utxo.vout),
                                value_sat: utxo.value,
                            }),
                            Err(error) => {
                                found.failed.get_or_insert(format!(
                                    "the server listed an unreadable output at bond {id}: {error}"
                                ));
                            }
                        }
                    }
                }
                // Dust may make a server refuse to list the address; the
                // proven output is still known, from its proof.
                Err(error) => {
                    found
                        .failed
                        .get_or_insert(format!("list bond {id}'s address: {error:#}"));
                    if let Some(evidence) = &bond.evidence {
                        let output = bonded(evidence)?;
                        // Already incomplete, as said above, if this fails.
                        if chain.unspent(&output.outpoint).await.unwrap_or(false) {
                            outputs.push(output);
                        }
                    }
                }
            }
            match chain.pending(&address).await {
                Ok(pending) => {
                    for sweep in pending {
                        outputs.extend(sweep.spends.iter().copied());
                        add_waiting(&mut found.pending, id, sweep);
                    }
                }
                Err(error) => {
                    found.failed.get_or_insert(format!(
                        "list the sweeps of bond {id} waiting to confirm: {error:#}"
                    ));
                }
            }
            for output in outputs {
                if !found
                    .outputs
                    .iter()
                    .any(|swept| swept.output.outpoint == output.outpoint)
                {
                    found.outputs.push(Swept { bond: id, output });
                }
            }
        }
        Ok(found)
    }

    /// The largest of `found`, as many as one sweep takes and its fee stays
    /// within a tenth of: dust sent to a bond's address waits for a lower
    /// fee rate rather than cost more than it is worth. With none, why.
    async fn choose(&self, state: &State, found: &Found, rate: u64) -> Result<Vec<Swept>> {
        let Found {
            outputs: found,
            failed,
            unconfirmed,
            past,
            ..
        } = found;
        let (unconfirmed, past) = (*unconfirmed, *past);
        let chosen = select(found, rate);
        if !chosen.is_empty() {
            return Ok(chosen);
        }
        // Why there is nothing to sweep, most telling first.
        if !found.is_empty() {
            let unlocked_sat = swept_sat(found);
            // The highest rate that sweeps any of it.
            let highest = highest_rate(found, rate);
            anyhow::bail!(if highest >= 1 {
                format!(
                    "nothing to sweep at {rate} sat/vB: fees would exceed a tenth of the \
                     {unlocked_sat} sat unlocked; pass a fee_rate_sat_vb of at most {highest}"
                )
            } else {
                format!(
                    "nothing to sweep: the {unlocked_sat} sat unlocked is dust, too little to \
                     sweep even at 1 sat/vB"
                )
            });
        }
        if let Some(failed) = failed {
            anyhow::bail!("nothing to sweep: {failed}");
        }
        if unconfirmed > 0 {
            anyhow::bail!(
                "nothing to sweep yet: {unconfirmed} payments to unlocked bonds wait to confirm"
            );
        }
        let now = self.now();
        for bond in state
            .bonds
            .iter()
            .filter(|bond| u64::from(bond.lock) < now && u64::from(bond.lock) >= past)
        {
            if self.may_hold(bond).await {
                anyhow::bail!(
                    "nothing to sweep yet: the chain's time, {past}, trails the clock by about an \
                     hour and is not yet past the lock, {} (Unix seconds)",
                    bond.lock
                );
            }
        }
        Err(match self.next_unlock(state, now).await {
            Some(lock) => anyhow::anyhow!(
                "nothing to sweep yet: the next bond that holds funds unlocks {}",
                unlock_time(lock, now)
            ),
            None => anyhow::anyhow!("nothing to sweep: no bond holds funds"),
        })
    }

    /// The next lock to pass among the bonds that hold anything, or may,
    /// as a server did not say.
    async fn next_unlock(&self, state: &State, now: u64) -> Option<u32> {
        let mut next = None;
        for bond in state
            .bonds
            .iter()
            .filter(|bond| u64::from(bond.lock) >= now)
        {
            if self.may_hold(bond).await && next.is_none_or(|next| bond.lock < next) {
                next = Some(bond.lock);
            }
        }
        next
    }

    /// Whether `bond`'s address holds anything, or may, as a server did not
    /// say.
    async fn may_hold(&self, bond: &super::Bond) -> bool {
        let listed = async { self.chain()?.utxos(&self.address(bond)?.to_string()).await };
        listed.await.map_or(true, |utxos| !utxos.is_empty())
    }

    /// The sweeps waiting to confirm that spend from `address`, bond `id`'s
    /// if its lock has passed, added to `waiting`; whether there are any,
    /// and why they could not be listed.
    pub(super) async fn waiting_at(
        &self,
        id: usize,
        address: Option<&String>,
        unlocked: bool,
        waiting: &mut Vec<Waiting>,
    ) -> (bool, Option<String>) {
        let Some(address) = address.filter(|_| unlocked) else {
            return (false, None);
        };
        let pending = async { self.chain()?.pending(address).await }.await;
        match pending {
            Ok(pending) => {
                let any = !pending.is_empty();
                for sweep in pending {
                    add_waiting(waiting, id, sweep);
                }
                (any, None)
            }
            Err(error) => (false, Some(format!("{error:#}"))),
        }
    }
}

/// The largest of `found`, as many as one sweep takes, if their sweep at
/// `rate` stays within the fee cap; otherwise none. Each pays its own fee
/// within a tenth of itself, so dust sent to a bond's address waits for a
/// lower rate rather than cost more than it is worth. As every output kept
/// pays at least its own input's share, leaving out more never brings the
/// rest within the cap.
fn select(found: &[Swept], rate: u64) -> Vec<Swept> {
    let floor = rate
        .saturating_mul(script::INPUT_VBYTES)
        .saturating_mul(MAX_FEE_DIVISOR);
    let mut chosen: Vec<_> = found
        .iter()
        .filter(|swept| swept.output.value_sat >= floor)
        .copied()
        .collect();
    chosen.sort_by_key(|swept| std::cmp::Reverse(swept.output.value_sat));
    chosen.truncate(MAX_SWEEP_INPUTS);
    let vbytes = SWEEP_OVERHEAD_VBYTES + chosen.len() as u64 * script::INPUT_VBYTES;
    if rate.saturating_mul(vbytes).saturating_mul(MAX_FEE_DIVISOR) <= swept_sat(&chosen) {
        chosen
    } else {
        Vec::new()
    }
}

/// The highest rate below `rate` that sweeps any of `found`, or 0. A lower
/// rate sweeps at least as much, so halving finds it, however absurd
/// `rate` is.
fn highest_rate(found: &[Swept], rate: u64) -> u64 {
    let (mut low, mut high) = (0, rate);
    while high - low > 1 {
        let middle = low + (high - low) / 2;
        if select(found, middle).is_empty() {
            high = middle;
        } else {
            low = middle;
        }
    }
    low
}

/// Whether a sweep paying `fee` at `rate`, of `vsize`, may replace the
/// sweeps in `replaced`: it must pay more than they all do, by its own size
/// at 1 sat/vB, and at a higher rate than each (BIP 125). The fee cap
/// allows at most `highest`.
fn replaces(
    replaced: &[&esplora::Pending],
    fee: u64,
    rate: u64,
    vsize: u64,
    highest: u64,
) -> Result<()> {
    if replaced.is_empty() {
        return Ok(());
    }
    // A lying server can claim any fee.
    let old_fee = replaced
        .iter()
        .fold(0u64, |sum, pending| sum.saturating_add(pending.fee_sat));
    let old_rate = replaced
        .iter()
        .map(|pending| pending.rate_sat_vb)
        .max()
        .unwrap_or(0);
    if fee >= old_fee.saturating_add(vsize) && rate > old_rate {
        return Ok(());
    }
    let least = old_rate
        .saturating_add(1)
        .max(old_fee.saturating_add(vsize).div_ceil(vsize));
    let txids = join(replaced.iter().map(|pending| pending.txid));
    anyhow::bail!(if least <= highest {
        format!(
            "sweep {txids} waits to confirm at {old_rate} sat/vB; pass a fee_rate_sat_vb from \
             {least} to {highest} to replace it"
        )
    } else {
        format!(
            "sweep {txids} waits to confirm at {old_rate} sat/vB, and the fee cap allows no \
             higher rate"
        )
    })
}

/// The sweeps waiting to confirm, as the status lists them.
pub(super) fn waiting_status(waiting: &[Waiting]) -> Vec<Value> {
    waiting
        .iter()
        .map(|(sweep, bonds)| {
            json!({
                "txid": sweep.txid.to_string(),
                "bond_ids": bonds,
                "destination": sweep.destination,
                "amount_sat": sweep.value_sat,
                "fee_sat": sweep.fee_sat,
                "fee_rate_sat_vb": sweep.rate_sat_vb,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;

    fn pending(byte: u8, fee_sat: u64, vsize: u64) -> esplora::Pending {
        esplora::Pending {
            txid: bitcoin::Txid::from_byte_array([byte; 32]),
            spends: Vec::new(),
            fee_sat,
            rate_sat_vb: fee_sat.div_ceil(vsize),
            value_sat: 50_000,
            destination: None,
        }
    }

    #[test]
    fn a_replacement_outbids_every_sweep_it_replaces() {
        let (one, two) = (pending(1, 400, 100), pending(2, 600, 100));
        // Above both rates, but not above both fees together and its own
        // size.
        let error = replaces(&[&one, &two], 900, 9, 100, 100).unwrap_err();
        assert!(error.to_string().contains("from 11 to 100"), "{error}");
        replaces(&[&one, &two], 1_100, 11, 100, 100).unwrap();
        // Not above the higher rate.
        let error = replaces(&[&one, &two], 1_200, 6, 200, 100).unwrap_err();
        assert!(error.to_string().contains("at 6 sat/vB"), "{error}");
        // The fee cap leaves no rate that replaces it.
        let error = replaces(&[&two], 650, 6, 100, 6).unwrap_err();
        assert!(
            error.to_string().contains("allows no higher rate"),
            "{error}"
        );
        replaces(&[], 1, 1, 100, 1).unwrap();
        // A lying server's fees overflow nothing.
        let absurd = pending(3, u64::MAX, 1);
        let error = replaces(&[&absurd, &absurd], 1_000, 10, 100, 100).unwrap_err();
        assert!(
            error.to_string().contains("allows no higher rate"),
            "{error}"
        );
    }

    #[test]
    fn the_highest_rate_that_sweeps_is_found_for_any_rate() {
        let found = [Swept {
            bond: 1,
            output: script::Prevout {
                outpoint: bitcoin::OutPoint::null(),
                value_sat: 50_000,
            },
        }];
        // 50,000 sat pays at most 5,000 for a sweep of 141 vB.
        assert_eq!(highest_rate(&found, u64::MAX), 35);
        assert_eq!(highest_rate(&found, 36), 35);
        assert_eq!(highest_rate(&found, 35), 34);
        assert_eq!(highest_rate(&found, 1), 0);
        assert_eq!(highest_rate(&[], 1_000), 0);
        // A sweep waiting at the highest rate has none left to replace it,
        // though at its actual 131 vB the cap would allow 38 sat/vB.
        let waiting = pending(1, 35 * 131, 131);
        let error = replaces(
            &[&waiting],
            35 * 131,
            35,
            131,
            highest_rate(&found, u64::MAX),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("allows no higher rate"),
            "{error}"
        );
    }

    #[test]
    fn dust_is_what_costs_more_than_a_tenth_of_itself_at_1_sat_vb() {
        assert!(!sweepable(779));
        assert!(sweepable(780));
    }
}
