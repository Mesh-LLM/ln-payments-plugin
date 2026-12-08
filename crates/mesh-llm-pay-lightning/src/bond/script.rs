//! The bond output and the transaction that sweeps bonds back.
//!
//! A bond is a Taproot output with one script path,
//! `<lock> OP_CHECKLOCKTIMEVERIFY OP_DROP <bond key> OP_CHECKSIG`, so only the
//! bond key can spend it and only once the median time past passes `lock`.
//! Its internal key is the BIP 341 unspendable point tweaked by a hash of the
//! node key: the output commits to exactly one node, so one bond cannot back
//! several nodes. It holds in any mesh, so a change of mesh ID leaves it
//! valid.
use anyhow::{Context, Result, ensure};
use bitcoin::{
    Amount, OutPoint, ScriptBuf, Sequence, TapLeafHash, TapSighashType, Transaction, TxIn, TxOut,
    Witness, XOnlyPublicKey, absolute,
    hashes::{Hash, sha256},
    key::{Keypair, Secp256k1},
    opcodes::all::{OP_CHECKSIG, OP_CLTV, OP_DROP},
    secp256k1::{Message, Scalar},
    sighash::{Prevouts, SighashCache},
    taproot::{LeafVersion, TaprootBuilder, TaprootSpendInfo},
    transaction::Version,
};

/// BIP 341's provably unspendable point: nobody knows its discrete log, so
/// neither does anyone for the tweaked internal key.
const UNSPENDABLE: [u8; 32] = [
    0x50, 0x92, 0x9b, 0x74, 0xc1, 0xa0, 0x49, 0x54, 0xb7, 0x8b, 0x4b, 0x60, 0x35, 0xe9, 0x7a, 0x5e,
    0x07, 0x8a, 0x5a, 0x0f, 0x28, 0xec, 0x96, 0xd5, 0x47, 0xbf, 0xee, 0x9a, 0xce, 0x80, 0x3a, 0xc0,
];
const BINDING_TAG: &[u8] = b"mesh-llm/bitcoin-bond/v1";

/// The unspendable point tweaked by a tagged hash of the node ID.
fn internal_key(node_id: &str) -> Result<XOnlyPublicKey> {
    let node: [u8; 32] = hex::decode(node_id)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .context("node ID must be 32 bytes of hex")?;
    let tag = sha256::Hash::hash(BINDING_TAG);
    let binding = sha256::Hash::hash_byte_chunks([&tag[..], &tag[..], &node[..]]);
    let binding = Scalar::from_be_bytes(binding.to_byte_array())
        .map_err(|_| anyhow::anyhow!("binding outside the curve order"))?;
    let secp = Secp256k1::verification_only();
    let point = XOnlyPublicKey::from_slice(&UNSPENDABLE).expect("valid constant point");
    let (key, _) = point.add_tweak(&secp, &binding)?;
    Ok(key)
}

/// Unix seconds as a time-based lock; heights are refused.
fn lock_time(lock: u32) -> Result<absolute::LockTime> {
    absolute::LockTime::from_time(lock).context("bond lock must be a Unix time")
}

fn leaf(key: XOnlyPublicKey, lock: u32) -> Result<ScriptBuf> {
    Ok(ScriptBuf::builder()
        .push_lock_time(lock_time(lock)?)
        .push_opcode(OP_CLTV)
        .push_opcode(OP_DROP)
        .push_x_only_key(&key)
        .push_opcode(OP_CHECKSIG)
        .into_script())
}

fn spend_info(
    key: XOnlyPublicKey,
    lock: u32,
    node_id: &str,
) -> Result<(ScriptBuf, TaprootSpendInfo)> {
    let secp = Secp256k1::verification_only();
    let script = leaf(key, lock)?;
    let info = TaprootBuilder::new()
        .add_leaf(0, script.clone())?
        .finalize(&secp, internal_key(node_id)?)
        .map_err(|_| anyhow::anyhow!("bond script tree is incomplete"))?;
    Ok((script, info))
}

/// The output a bond with `key` and `lock` pays to for this node.
pub fn bond_script_pubkey(key: XOnlyPublicKey, lock: u32, node_id: &str) -> Result<ScriptBuf> {
    let (_, info) = spend_info(key, lock, node_id)?;
    Ok(ScriptBuf::new_p2tr_tweaked(info.output_key()))
}

/// What one more bond output adds to a sweep, at most.
pub const INPUT_VBYTES: u64 = 78;

/// The output being spent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prevout {
    pub outpoint: OutPoint,
    pub value_sat: u64,
}

/// One expired bond output a sweep spends.
pub struct BondInput<'a> {
    pub bond: Prevout,
    pub lock: u32,
    pub node_id: &'a str,
}

/// What expired bonds are spent for: all of them, to one destination.
pub struct BondSpend<'a> {
    pub keypair: &'a Keypair,
    pub inputs: Vec<BondInput<'a>>,
    /// Where the bonds are swept.
    pub destination: ScriptBuf,
    pub fee_rate_sat_vb: u64,
}

/// Spends expired bonds through their script paths into one output, the
/// fee taken from them. The transaction carries the latest of their locks,
/// so it is final only once the median time past passes every one.
pub fn spend_bond_tx(spend: BondSpend<'_>) -> Result<Transaction> {
    ensure!(!spend.inputs.is_empty(), "a sweep needs a bond output");
    let secp = Secp256k1::new();
    let key = spend.keypair.x_only_public_key().0;
    let mut paths = Vec::new();
    let mut spent = Vec::new();
    for input in &spend.inputs {
        let (script, info) = spend_info(key, input.lock, input.node_id)?;
        let control = info
            .control_block(&(script.clone(), LeafVersion::TapScript))
            .context("bond script missing from its tree")?;
        spent.push(TxOut {
            value: Amount::from_sat(input.bond.value_sat),
            script_pubkey: ScriptBuf::new_p2tr_tweaked(info.output_key()),
        });
        paths.push((script, control));
    }
    let sign = |tx: &mut Transaction| -> Result<()> {
        for (index, (script, control)) in paths.iter().enumerate() {
            let sighash = SighashCache::new(&*tx).taproot_script_spend_signature_hash(
                index,
                &Prevouts::All(&spent),
                TapLeafHash::from_script(script, LeafVersion::TapScript),
                TapSighashType::Default,
            )?;
            let message = Message::from_digest(sighash.to_byte_array());
            let signature = secp.sign_schnorr(&message, spend.keypair);
            tx.input[index].witness = Witness::from_slice(&[
                signature.as_ref().as_slice(),
                script.as_bytes(),
                &control.serialize(),
            ]);
        }
        Ok(())
    };
    let latest = spend
        .inputs
        .iter()
        .map(|input| input.lock)
        .max()
        .context("a sweep needs a bond output")?;
    let total: u64 = spend
        .inputs
        .iter()
        .map(|input| input.bond.value_sat)
        .fold(0, u64::saturating_add);
    let dust = spend.destination.minimal_non_dust().to_sat();
    let mut tx = Transaction {
        version: Version::TWO,
        lock_time: lock_time(latest)?,
        input: spend
            .inputs
            .iter()
            .map(|input| TxIn {
                previous_output: input.bond.outpoint,
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            })
            .collect(),
        output: vec![TxOut {
            value: Amount::from_sat(total),
            script_pubkey: spend.destination,
        }],
    };
    // Signatures have a fixed size, so the weight measured with the first
    // ones is the final one.
    sign(&mut tx)?;
    let fee = (tx.vsize() as u64).saturating_mul(spend.fee_rate_sat_vb);
    let value = total.saturating_sub(fee);
    ensure!(
        value >= dust,
        "{total} sat cannot pay a {fee} sat fee and leave a spendable output"
    );
    tx.output[0].value = Amount::from_sat(value);
    sign(&mut tx)?;
    Ok(tx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bond::evidence::tests::{keypair, node};
    use bitcoin::Txid;

    /// Bitcoin Core's own check of every input, which spend `spent`.
    fn consensus_check(tx: &Transaction, spent: &[TxOut]) -> Result<(), bitcoinconsensus::Error> {
        let utxos: Vec<_> = spent
            .iter()
            .map(|output| bitcoinconsensus::Utxo {
                script_pubkey: output.script_pubkey.as_bytes().as_ptr(),
                script_pubkey_len: output.script_pubkey.len() as u32,
                value: output.value.to_sat() as i64,
            })
            .collect();
        for (index, output) in spent.iter().enumerate() {
            bitcoinconsensus::verify_with_flags(
                output.script_pubkey.as_bytes(),
                output.value.to_sat(),
                &bitcoin::consensus::serialize(tx),
                Some(&utxos),
                index,
                bitcoinconsensus::VERIFY_ALL_PRE_TAPROOT | bitcoinconsensus::VERIFY_TAPROOT,
            )?;
        }
        Ok(())
    }

    #[test]
    fn the_bond_output_commits_to_node_key_and_lock() {
        let key = keypair().x_only_public_key().0;
        let base = bond_script_pubkey(key, 1_900_000_000, &node()).unwrap();
        assert!(base.is_p2tr());
        // Pinned, so a change to how the output is derived is noticed.
        assert_eq!(
            base.to_hex_string(),
            "512079d0d7d829f4132e4ed8eda78bb0ad1ba8f5b9c6391a55b37e2665a24398afb5"
        );
        for other in [
            bond_script_pubkey(key, 1_900_000_001, &node()).unwrap(),
            bond_script_pubkey(key, 1_900_000_000, &"cd".repeat(32)).unwrap(),
        ] {
            assert_ne!(base, other);
        }
        assert!(bond_script_pubkey(key, 800_000, &node()).is_err());
        assert!(bond_script_pubkey(key, 1_900_000_000, "short").is_err());
    }

    #[test]
    fn a_sweep_takes_its_fee_from_the_bond_and_waits_for_the_lock() {
        let keypair = keypair();
        let key = keypair.x_only_public_key().0;
        let home = ScriptBuf::new_p2tr(&Secp256k1::new(), key, None);
        let bond = Prevout {
            outpoint: OutPoint::new(Txid::all_zeros(), 1),
            value_sat: 60_000,
        };
        let node_id = node();
        let spend = |value_sat, fee_rate_sat_vb| {
            spend_bond_tx(BondSpend {
                keypair: &keypair,
                inputs: vec![BondInput {
                    bond: Prevout { value_sat, ..bond },
                    lock: 1_900_000_000,
                    node_id: &node_id,
                }],
                destination: home.clone(),
                fee_rate_sat_vb,
            })
        };
        let sweep = spend(60_000, 3).unwrap();
        assert_eq!(
            sweep.lock_time,
            absolute::LockTime::from_time(1_900_000_000).unwrap()
        );
        assert!(sweep.input[0].sequence.enables_absolute_lock_time());
        // Bitcoin Core's own check: the script path, the bond key's
        // signature, the lock and the sequence.
        let output = bond_script_pubkey(key, 1_900_000_000, &node()).unwrap();
        let spent = TxOut {
            value: Amount::from_sat(60_000),
            script_pubkey: output,
        };
        consensus_check(&sweep, std::slice::from_ref(&spent)).unwrap();
        // The check covers Taproot: a sweep signed for another amount fails.
        let other = TxOut {
            value: Amount::from_sat(60_001),
            ..spent.clone()
        };
        assert!(consensus_check(&sweep, &[other]).is_err());
        assert!(sweep.vsize() <= 131);
        assert_eq!(
            sweep.output[0].value.to_sat(),
            60_000 - 3 * sweep.vsize() as u64
        );
        assert!(
            spend(400, 2).is_err(),
            "an output that the fee would leave as dust is refused"
        );
    }

    #[test]
    fn one_sweep_spends_bonds_of_several_locks_and_nodes() {
        let keypair = keypair();
        let key = keypair.x_only_public_key().0;
        let home = ScriptBuf::new_p2tr(&Secp256k1::new(), key, None);
        let (first, second) = (node(), "cd".repeat(32));
        let bonds = [
            (1, 1_900_000_000, first.as_str(), 60_000),
            (2, 1_900_100_000, first.as_str(), 2_000),
            (3, 1_900_050_000, second.as_str(), 30_000),
        ];
        let sweep = |count: usize| {
            spend_bond_tx(BondSpend {
                keypair: &keypair,
                inputs: bonds[..count]
                    .iter()
                    .map(|(vout, lock, node_id, value_sat)| BondInput {
                        bond: Prevout {
                            outpoint: OutPoint::new(Txid::all_zeros(), *vout),
                            value_sat: *value_sat,
                        },
                        lock: *lock,
                        node_id,
                    })
                    .collect(),
                destination: home.clone(),
                fee_rate_sat_vb: 2,
            })
            .unwrap()
        };
        let all = sweep(3);
        // It waits for the latest lock, and Bitcoin Core accepts every input.
        assert_eq!(
            all.lock_time,
            absolute::LockTime::from_time(1_900_100_000).unwrap()
        );
        let spent: Vec<_> = bonds
            .iter()
            .map(|(_, lock, node_id, value_sat)| TxOut {
                value: Amount::from_sat(*value_sat),
                script_pubkey: bond_script_pubkey(key, *lock, node_id).unwrap(),
            })
            .collect();
        consensus_check(&all, &spent).unwrap();
        assert_eq!(
            all.output[0].value.to_sat(),
            92_000 - 2 * all.vsize() as u64
        );
        // Each further input adds at most `INPUT_VBYTES`.
        let one = sweep(1);
        let two = sweep(2);
        assert!(two.vsize() - one.vsize() <= INPUT_VBYTES as usize);
        assert!(all.vsize() - two.vsize() <= INPUT_VBYTES as usize);
    }

    #[test]
    fn a_lock_past_2038_is_a_five_byte_script_number() {
        let key = keypair().x_only_public_key().0;
        for lock in [2_200_000_000u32, u32::MAX] {
            let leaf = leaf(key, lock).unwrap();
            let Some(Ok(bitcoin::script::Instruction::PushBytes(push))) =
                leaf.instructions().next()
            else {
                panic!("the leaf starts with its lock");
            };
            let bytes = push.as_bytes();
            // Little-endian, with a zero byte so it stays positive.
            assert_eq!((bytes.len(), bytes[4]), (5, 0));
            let value = bytes
                .iter()
                .rev()
                .fold(0u64, |value, byte| value << 8 | u64::from(*byte));
            assert_eq!(value, u64::from(lock));
        }
    }
}
