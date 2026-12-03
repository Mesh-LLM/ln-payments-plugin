//! A bond's published proof and its verification.
//!
//! The proof carries the bond transaction and, in the merkleblock format of
//! Bitcoin Core's `gettxoutproof` (BIP 37), its block header and merkle
//! branch, so verifying needs no chain access: the output cannot be spent
//! before its lock. A bond stays accepted once its lock has passed, even
//! after it is spent: it shows the amount was locked for the period, which
//! is what each identity costs.
//!
//! Nothing checks that the header is on the best chain. A forger can mine
//! one header at the mainnet difficulty floor over a tree of made-up bonds
//! and back many identities with it, for a fraction of a block reward. That
//! risk is accepted; limiting the identities one header backs, or requiring
//! later headers on top of it, would tighten it.
use super::script;
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bitcoin::{Network, Transaction, XOnlyPublicKey, consensus, merkle_tree::MerkleBlock};
use serde::{Deserialize, Serialize};

pub const VERSION: u8 = 1;
/// Mesh refuses larger evidence.
pub const MAX_BYTES: usize = 2048;
/// The least difficulty a mainnet header must show: well below today's,
/// so a difficulty drop cannot reject real bonds, yet mining one header at
/// it costs on the order of a block reward.
const MAINNET_MIN_DIFFICULTY: f64 = 3.0e13;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub v: u8,
    pub network: Network,
    /// The bond key, x-only, hex.
    pub key: XOnlyPublicKey,
    /// The CLTV lock, Unix seconds.
    pub lock: u32,
    /// The transaction that funded the bond, without witness data, base64.
    pub tx: String,
    /// The bond's output in `tx`.
    pub vout: u32,
    /// The block header and the transaction's merkle branch, as a BIP 37
    /// merkleblock matching only `tx`, as `gettxoutproof` gives it, base64.
    pub block: String,
}

/// What a provider's bond needs for this node to route to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Requirement {
    pub minimum_amount_sat: u64,
    /// Between the block that confirmed the bond and its lock.
    pub minimum_lock_seconds: u64,
}

impl Default for Requirement {
    fn default() -> Self {
        Self {
            minimum_amount_sat: 50_000,
            minimum_lock_seconds: 30 * 24 * 60 * 60,
        }
    }
}

impl Evidence {
    /// The proof for output `vout` of `tx`, confirmed in the block `block`
    /// shows; `verify` checks it.
    pub fn new(
        network: Network,
        key: XOnlyPublicKey,
        lock: u32,
        tx: &Transaction,
        vout: u32,
        block: &MerkleBlock,
    ) -> Result<Self> {
        ensure!(
            (vout as usize) < tx.output.len(),
            "the bond transaction has no output {vout}"
        );
        let mut stripped = tx.clone();
        for input in &mut stripped.input {
            input.witness.clear();
        }
        let evidence = Self {
            v: VERSION,
            network,
            key,
            lock,
            tx: BASE64.encode(consensus::serialize(&stripped)),
            vout,
            block: BASE64.encode(consensus::serialize(block)),
        };
        ensure!(
            serde_json::to_vec(&evidence)?.len() <= MAX_BYTES,
            "bond proof exceeds Mesh's evidence limit: its payment has too many inputs or outputs"
        );
        Ok(evidence)
    }

    /// The block header and merkle branch it carries.
    pub fn merkle_block(&self) -> Result<MerkleBlock> {
        consensus::deserialize(&BASE64.decode(&self.block).context("invalid merkleblock")?)
            .context("invalid merkleblock")
    }
}

/// Whether `evidence` proves a bond of `node_id` that meets `requirement`.
pub fn verify(
    evidence: &Evidence,
    node_id: &str,
    network: Network,
    requirement: &Requirement,
) -> Result<()> {
    ensure!(evidence.network == network, "bond is on another network");
    let tx_bytes = BASE64
        .decode(&evidence.tx)
        .context("invalid bond transaction")?;
    let tx: Transaction = consensus::deserialize(&tx_bytes).context("invalid bond transaction")?;
    // With an input, the transaction is longer than 64 bytes, so it cannot
    // pass for an inner merkle node.
    ensure!(!tx.input.is_empty(), "bond transaction has no inputs");
    let output = tx
        .output
        .get(evidence.vout as usize)
        .context("bond transaction lacks the bond's output")?;
    ensure!(
        output.script_pubkey == script::bond_script_pubkey(evidence.key, evidence.lock, node_id)?,
        "bond does not belong to this node"
    );
    let amount_sat = output.value.to_sat();
    ensure!(
        amount_sat >= requirement.minimum_amount_sat,
        "bond of {amount_sat} sat is below the minimum"
    );
    let block = evidence.merkle_block()?;
    let header = block.header;
    header
        .validate_pow(header.target())
        .map_err(|_| anyhow!("block header lacks its proof of work"))?;
    if network == Network::Bitcoin {
        ensure!(
            header.difficulty_float() >= MAINNET_MIN_DIFFICULTY,
            "block header difficulty is too low"
        );
    }
    // The branch must lead to the header's merkle root, and match the bond
    // transaction alone.
    let (mut matches, mut indexes) = (Vec::new(), Vec::new());
    block
        .extract_matches(&mut matches, &mut indexes)
        .map_err(|error| anyhow!("bond transaction is not in the block: {error}"))?;
    ensure!(
        matches == [tx.compute_txid()],
        "bond transaction is not in the block"
    );
    ensure!(
        u64::from(evidence.lock.saturating_sub(header.time)) >= requirement.minimum_lock_seconds,
        "bond lock period is below the minimum"
    );
    Ok(())
}

/// How long `evidence`'s bond stays locked after the block that confirmed
/// it, as buyers measure it.
pub fn locked_seconds(evidence: &Evidence) -> Result<u64> {
    Ok(u64::from(
        evidence
            .lock
            .saturating_sub(evidence.merkle_block()?.header.time),
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use bitcoin::{
        Amount, BlockHash, CompactTarget, OutPoint, ScriptBuf, Sequence, TxIn, TxMerkleNode, TxOut,
        Txid, Witness, absolute,
        block::{Header, Version},
        hashes::Hash,
        key::{Keypair, Secp256k1},
        merkle_tree,
    };

    pub(crate) const LOCK: u32 = 1_900_000_000;
    pub(crate) fn node() -> String {
        "ab".repeat(32)
    }
    pub(crate) fn keypair() -> Keypair {
        Keypair::from_seckey_slice(&Secp256k1::new(), &[7; 32]).unwrap()
    }

    /// A wallet's payment of `value_sat` to `to`, as output 1 after its
    /// change, from `inputs` Taproot inputs. `seed` keeps payments apart.
    pub(crate) fn payment(to: ScriptBuf, value_sat: u64, inputs: u8, seed: u8) -> Transaction {
        let change = ScriptBuf::new_p2tr(&Secp256k1::new(), keypair().x_only_public_key().0, None);
        Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: (0..inputs)
                .map(|index| TxIn {
                    previous_output: OutPoint::new(
                        Txid::from_byte_array([seed; 32]),
                        u32::from(index),
                    ),
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::from_slice(&[[0u8; 64]]),
                })
                .collect(),
            output: vec![
                TxOut {
                    value: Amount::from_sat(12_345),
                    script_pubkey: change,
                },
                TxOut {
                    value: Amount::from_sat(value_sat),
                    script_pubkey: to,
                },
            ],
        }
    }

    /// A confirmed bond of 60,000 sat, paid by a one-input wallet payment
    /// in a regtest block beside one other transaction.
    pub(crate) fn confirmed(lock: u32, header_time: u32) -> (Transaction, Evidence) {
        let key = keypair().x_only_public_key().0;
        let spk = script::bond_script_pubkey(key, lock, &node()).unwrap();
        let tx = payment(spk, 60_000, 1, 1);
        let block = mine(tx.compute_txid(), header_time);
        let evidence = Evidence::new(Network::Regtest, key, lock, &tx, 1, &block).unwrap();
        (tx, evidence)
    }

    /// A regtest block holding `txid` second, after one other transaction,
    /// as a merkleblock matching `txid`.
    pub(crate) fn mine(txid: Txid, time: u32) -> MerkleBlock {
        mine_among(&[Txid::from_byte_array([9; 32]), txid], txid, time)
    }

    /// A regtest block of `txids` as a merkleblock matching `matched`.
    fn mine_among(txids: &[Txid], matched: Txid, time: u32) -> MerkleBlock {
        let root =
            merkle_tree::calculate_root(txids.iter().map(|txid| txid.to_raw_hash())).unwrap();
        let mut header = Header {
            version: Version::TWO,
            prev_blockhash: BlockHash::all_zeros(),
            merkle_root: TxMerkleNode::from_raw_hash(root),
            time,
            bits: CompactTarget::from_consensus(0x207f_ffff),
            nonce: 0,
        };
        while header.validate_pow(header.target()).is_err() {
            header.nonce += 1;
        }
        MerkleBlock::from_header_txids_with_predicate(&header, txids, |txid| *txid == matched)
    }

    fn requirement() -> Requirement {
        Requirement {
            minimum_amount_sat: 50_000,
            minimum_lock_seconds: 86_400,
        }
    }

    fn check(evidence: &Evidence) -> Result<()> {
        verify(evidence, &node(), Network::Regtest, &requirement())
    }

    #[test]
    fn a_confirmed_bond_is_accepted_and_fits_mesh_limits() {
        let (_, evidence) = confirmed(LOCK, LOCK - 30 * 86_400);
        check(&evidence).unwrap();
        // A payment with 18 inputs on mainnet fits beside the branch of a
        // block of 16,384 transactions; more inputs may not.
        let key = keypair().x_only_public_key().0;
        let spk = script::bond_script_pubkey(key, LOCK, &node()).unwrap();
        let mut stripped = payment(spk, 60_000, 18, 1);
        stripped
            .input
            .iter_mut()
            .for_each(|input| input.witness.clear());
        let txids: Vec<_> = (0..16_384u32)
            .map(|index| {
                let mut bytes = [0u8; 32];
                bytes[..4].copy_from_slice(&index.to_le_bytes());
                Txid::from_byte_array(bytes)
            })
            .collect();
        let large = mine_among(&txids, txids[12_345], LOCK - 30 * 86_400);
        let deep = Evidence {
            network: Network::Bitcoin,
            tx: BASE64.encode(consensus::serialize(&stripped)),
            block: BASE64.encode(consensus::serialize(&large)),
            ..evidence.clone()
        };
        let size = serde_json::to_vec(&deep).unwrap().len();
        assert!(size <= MAX_BYTES, "{size} bytes");
        let change = Evidence {
            vout: 0,
            ..evidence
        };
        assert!(check(&change).unwrap_err().to_string().contains("belong"));
    }

    #[test]
    fn a_bond_bound_elsewhere_or_too_small_or_short_is_rejected() {
        let (_, evidence) = confirmed(LOCK, LOCK - 30 * 86_400);
        let reject = |node: &str, network, requirement: Requirement| {
            verify(&evidence, node, network, &requirement)
                .unwrap_err()
                .to_string()
        };
        assert!(reject(&"cd".repeat(32), Network::Regtest, requirement()).contains("belong"));
        assert!(reject(&node(), Network::Signet, requirement()).contains("network"));
        let large = Requirement {
            minimum_amount_sat: 200_000,
            ..requirement()
        };
        assert!(reject(&node(), Network::Regtest, large).contains("minimum"));
        let long = Requirement {
            minimum_lock_seconds: 60 * 86_400,
            ..requirement()
        };
        assert!(reject(&node(), Network::Regtest, long).contains("lock period"));
        let missing = Evidence {
            vout: 2,
            ..evidence.clone()
        };
        assert!(check(&missing).unwrap_err().to_string().contains("lacks"));
    }

    #[test]
    fn a_forged_inclusion_or_header_is_rejected() {
        let (tx, evidence) = confirmed(LOCK, LOCK - 30 * 86_400);
        let block = |evidence: &Evidence| evidence.merkle_block().unwrap();
        let with_block = |block: &MerkleBlock| Evidence {
            block: BASE64.encode(consensus::serialize(block)),
            ..evidence.clone()
        };
        // A branch that leads elsewhere, and one that matches another
        // transaction of the block.
        let mut wrong_branch = block(&evidence);
        wrong_branch.txn = merkle_tree::PartialMerkleTree::from_txids(
            &[Txid::from_byte_array([8; 32]), tx.compute_txid()],
            &[false, true],
        );
        let error = check(&with_block(&wrong_branch)).unwrap_err().to_string();
        assert!(error.contains("not in the block"), "{error}");
        let other = mine(Txid::from_byte_array([9; 32]), LOCK - 30 * 86_400);
        let error = check(&with_block(&other)).unwrap_err().to_string();
        assert!(error.contains("not in the block"), "{error}");
        // Framed as segwit, a transaction may have no inputs, and then be
        // as long as an inner merkle node.
        let mut bytes = consensus::serialize(&tx.version);
        bytes.extend([0, 1, 0]);
        bytes.extend(consensus::serialize(&tx.output));
        bytes.extend(consensus::serialize(&tx.lock_time));
        let empty: Transaction = consensus::deserialize(&bytes).unwrap();
        let inputless = Evidence {
            tx: BASE64.encode(&bytes),
            ..with_block(&mine(empty.compute_txid(), LOCK - 30 * 86_400))
        };
        let error = check(&inputless).unwrap_err().to_string();
        assert!(error.contains("no inputs"), "{error}");
        let mut header = block(&evidence).header;
        // Regtest's target accepts about half of all hashes: find a nonce that fails it.
        while header.validate_pow(header.target()).is_ok() {
            header.nonce += 1;
        }
        let unmined = with_block(&MerkleBlock {
            header,
            ..block(&evidence)
        });
        assert!(
            check(&unmined)
                .unwrap_err()
                .to_string()
                .contains("proof of work")
        );
        // The same proof claimed on mainnet fails mainnet's difficulty floor.
        let mainnet = Evidence {
            network: Network::Bitcoin,
            ..evidence
        };
        let error = verify(&mainnet, &node(), Network::Bitcoin, &requirement())
            .unwrap_err()
            .to_string();
        assert!(error.contains("difficulty"), "{error}");
    }

    #[test]
    fn a_real_mainnet_header_meets_the_difficulty_floor() {
        // Block 800,000.
        let header: Header = consensus::deserialize(
            &hex::decode(
                "00601d3455bb9fbd966b3ea2dc42d0c22722e4c0c1729fad17210100000000000000000055087f\
                 ab0c8f3f89f8bcfd4df26c504d81b0a88e04907161838c0c53001af09135edbd64943805175e95\
                 5e06",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            header.block_hash().to_string(),
            "00000000000000000002a7c4c1e48d76c5a37902165a270156b7a8d72728a054"
        );
        let (_, evidence) = confirmed(LOCK, LOCK - 30 * 86_400);
        let mut block = evidence.merkle_block().unwrap();
        block.header = header;
        let mainnet = Evidence {
            network: Network::Bitcoin,
            block: BASE64.encode(consensus::serialize(&block)),
            ..evidence
        };
        // Its proof of work and difficulty pass, so only the made-up branch
        // fails.
        let error = verify(&mainnet, &node(), Network::Bitcoin, &requirement())
            .unwrap_err()
            .to_string();
        assert!(error.contains("not in the block"), "{error}");
    }
}
