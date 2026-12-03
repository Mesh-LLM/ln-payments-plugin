//! The bond output.
//!
//! A bond is a Taproot output with one script path,
//! `<lock> OP_CHECKLOCKTIMEVERIFY OP_DROP <bond key> OP_CHECKSIG`, so only the
//! bond key can spend it and only once the median time past passes `lock`.
//! Its internal key is the BIP 341 unspendable point tweaked by a hash of the
//! node key: the output commits to exactly one node, so one bond cannot back
//! several nodes. It holds in any mesh, so a change of mesh ID leaves it
//! valid.
use anyhow::{Context, Result};
use bitcoin::{
    OutPoint, ScriptBuf, XOnlyPublicKey, absolute,
    hashes::{Hash, sha256},
    key::Secp256k1,
    opcodes::all::{OP_CHECKSIG, OP_CLTV, OP_DROP},
    secp256k1::Scalar,
    taproot::{TaprootBuilder, TaprootSpendInfo},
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

/// The output being spent.
#[derive(Clone, Copy, Debug)]
pub struct Prevout {
    pub outpoint: OutPoint,
    pub value_sat: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bond::evidence::tests::{keypair, node};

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
}
