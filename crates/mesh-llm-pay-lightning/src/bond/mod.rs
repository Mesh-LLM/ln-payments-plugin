//! Bitcoin bonds. A seller locks bitcoin in an output that only its bond key
//! can spend, and only after a CLTV lock, bound to this node. It
//! publishes a proof of that output as peer evidence, and Mesh routes a
//! buyer only to sellers whose proof this plugin accepts.
pub mod evidence;
mod script;

use anyhow::{Context, Result, ensure};
use bitcoin::Network;
use evidence::{Evidence, Requirement};
use mesh_llm_plugin::peer_evidence::{
    PeerEvidenceVerificationRequest, PeerEvidenceVerificationResult,
};
use serde::{Deserialize, Serialize};

pub const NAMESPACE: &str = "bitcoin.bond.v1";
pub const VERIFIER_HANDLER: &str = "verify_peer_evidence";

/// How long a verdict on a proof stands before Mesh asks again: the longest
/// a host keeps one. The verdict depends only on the proof and this
/// plugin's configuration, which cannot change before the plugin restarts,
/// and a restart discards every verdict; new evidence is checked at once.
const VERDICT_SECONDS: u64 = 365 * 24 * 60 * 60;
const MAX_LOCK_SECONDS: u64 = 5 * 365 * 24 * 60 * 60;
/// Added to the lock a seller asks for, so a bond that confirms late, or in
/// a block whose time runs ahead, still meets the same requirement.
const CONFIRMATION_BUFFER_SECONDS: u64 = 24 * 60 * 60;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub network: Network,
    /// What another provider's bond needs for this node to route to it.
    pub providers: Requirement,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            network: Network::Bitcoin,
            providers: Requirement::default(),
        }
    }
}

impl Config {
    /// Whether nothing is set, so the config file can leave it out and
    /// follow the code's defaults.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.providers.minimum_amount_sat > 0,
            "a provider bond requirement needs a positive amount"
        );
        // A shorter lock would cost no time; a longer one no seller could
        // lock for.
        ensure!(
            (86_400..=MAX_LOCK_SECONDS - CONFIRMATION_BUFFER_SECONDS)
                .contains(&self.providers.minimum_lock_seconds),
            "a provider bond requirement must lock for between a day and five years \
             less a day"
        );
        Ok(())
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl Config {
    /// Decides another provider's bond from configuration alone.
    pub fn verify_peer(
        &self,
        request: &PeerEvidenceVerificationRequest,
    ) -> PeerEvidenceVerificationResult {
        // A bond holds in any mesh, so the mesh ID does not matter.
        let verdict = match request.evidence.get("v") {
            // A later version may add fields, which the strict parse refuses.
            Some(v) if *v != evidence::VERSION => {
                Err(anyhow::anyhow!("unsupported bond proof version"))
            }
            _ => serde_json::from_value::<Evidence>(request.evidence.clone())
                .context("malformed bond proof")
                .and_then(|evidence| {
                    evidence::verify(&evidence, &request.node_id, self.network, &self.providers)
                }),
        };
        PeerEvidenceVerificationResult {
            accepted: verdict.is_ok(),
            valid_until: now() + VERDICT_SECONDS,
            reason: verdict.err().map(|error| format!("{error:#}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn request(evidence: Value, mesh_id: &str, node_id: String) -> PeerEvidenceVerificationRequest {
        PeerEvidenceVerificationRequest {
            mesh_id: mesh_id.into(),
            node_id,
            evidence,
        }
    }

    #[test]
    fn the_verifier_accepts_a_bond_past_its_lock_and_answers_with_a_deadline() {
        let verifier = Config {
            network: Network::Regtest,
            providers: Requirement {
                minimum_amount_sat: 1,
                minimum_lock_seconds: 0,
            },
        };
        let lock = u32::try_from(now() - 86_400).unwrap();
        let (_, proof) = evidence::tests::confirmed(lock, lock - 7 * 86_400);
        let node = evidence::tests::node;
        let proof = serde_json::to_value(&proof).unwrap();
        // On the wire, the key is hex.
        assert_eq!(
            proof["key"],
            json!(evidence::tests::keypair().x_only_public_key().0.to_string())
        );
        let accepted = verifier.verify_peer(&request(proof.clone(), "mesh-a", node()));
        assert!(accepted.accepted, "{:?}", accepted.reason);
        assert!(accepted.valid_until >= now() + VERDICT_SECONDS - 60);
        // The bond holds in any mesh, so a change of mesh ID leaves it valid.
        assert!(
            verifier
                .verify_peer(&request(proof.clone(), "mesh-b", node()))
                .accepted
        );

        let elsewhere = verifier.verify_peer(&request(proof.clone(), "mesh-a", "cd".repeat(32)));
        assert!(!elsewhere.accepted);
        assert!(elsewhere.valid_until >= now() + VERDICT_SECONDS - 60);
        let malformed = verifier.verify_peer(&request(json!({"bond": 1}), "mesh-a", node()));
        assert!(malformed.reason.unwrap().contains("malformed"));
        let mut newer = proof.clone();
        newer["v"] = json!(2);
        newer["extension"] = json!(true);
        let newer = verifier.verify_peer(&request(newer, "mesh-a", node()));
        assert_eq!(
            newer.reason.as_deref(),
            Some("unsupported bond proof version")
        );
    }

    #[test]
    fn a_provider_requirement_locks_for_a_day_to_five_years_less_a_day() {
        let with = |minimum_lock_seconds| {
            Config {
                providers: Requirement {
                    minimum_lock_seconds,
                    ..Requirement::default()
                },
                ..Config::default()
            }
            .validate()
        };
        Config::default().validate().unwrap();
        let longest = MAX_LOCK_SECONDS - CONFIRMATION_BUFFER_SECONDS;
        with(86_400).unwrap();
        with(longest).unwrap();
        assert!(with(86_400 - 1).is_err());
        assert!(with(longest + 1).is_err());
    }
}
