//! Hyperliquid L1 action signing (shared scheme with hl-outcome-voter-publisher).
//!
//! Signs actions in-process instead of shelling out to
//! `hl-node --key <KEY> send-signed-action`, so the key never appears in a
//! command line.
//!
//! The scheme matches the reference Python SDK's `sign_l1_action`:
//!
//! 1. `connection_id = keccak( msgpack(action) ++ nonce_be8 ++ vault_flag ++ [expires] )`
//! 2. EIP-712 "Agent" phantom agent (`source` "a" mainnet / "b" testnet) under the
//!    `Exchange` domain, ECDSA-signed — done by [`sign_l1_action`].
//!
//! Step 1 is reproduced in [`action_hash`] because hypersdk's own helper is private
//! and its `Action` enum has no `CSignerAction` variant.

use alloy::primitives::{B256, keccak256};
use anyhow::Result;
use hypersdk::hypercore::{Chain, PrivateKeySigner, signing::sign_l1_action, types::Signature};
use serde::Serialize;
use serde_json::{Value, json};

/// A signed L1 action, serialized as the `/exchange` request body.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedAction {
    pub action: Value,
    pub nonce: u64,
    pub signature: Signature,
    pub vault_address: Option<String>,
}

/// `{"type": "CSignerAction", "unjailSelf": null}` — what the Python SDK's
/// `c_signer_unjail_self` and `hl-node send-signed-action` submit.
pub fn unjail_self_action() -> Value {
    json!({ "type": "CSignerAction", "unjailSelf": null })
}

/// The L1 `action_hash` (EIP-712 Agent `connectionId`), byte-for-byte as the Python SDK:
/// `msgpack(action) ++ nonce.to_bytes(8, "big") ++ b"\x00"` (no vault), plus
/// `b"\x00" ++ expires.to_bytes(8, "big")` only when `expires_after` is set.
fn action_hash(action: &Value, nonce: u64, expires_after: Option<u64>) -> Result<B256> {
    let mut bytes = rmp_serde::to_vec_named(action)?;
    bytes.extend(nonce.to_be_bytes());
    bytes.push(0);
    if let Some(expires) = expires_after {
        bytes.push(0);
        bytes.extend(expires.to_be_bytes());
    }
    Ok(keccak256(bytes))
}

pub async fn sign_action(
    signer: &PrivateKeySigner,
    action: Value,
    nonce: u64,
    chain: Chain,
) -> Result<SignedAction> {
    let connection_id = action_hash(&action, nonce, None)?;
    let signature = sign_l1_action(signer, chain, connection_id).await?;
    Ok(SignedAction {
        action,
        nonce,
        signature,
        vault_address: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Throwaway key from the hypersdk test-suite — never a real validator key.
    const TEST_KEY: &str = "e908f86dbb4d55ac876378565aafeabc187f6690f046459397b17d9b9a19688e";
    const NONCE: u64 = 1_749_619_038_542;

    #[test]
    fn unjail_action_msgpack_matches_python() {
        // Python: msgpack.packb({"type": "CSignerAction", "unjailSelf": None}).hex()
        let bytes = rmp_serde::to_vec_named(&unjail_self_action()).unwrap();
        assert_eq!(
            alloy::hex::encode(bytes),
            "82a474797065ad435369676e6572416374696f6eaa756e6a61696c53656c66c0"
        );
    }

    /// Expected values from the official Python SDK:
    /// `sign_l1_action(wallet, {"type": "CSignerAction", "unjailSelf": None},
    ///  None, 1749619038542, None, is_mainnet)` (hyperliquid-python-sdk, Dec 2026).
    #[tokio::test]
    async fn unjail_signature_matches_python_sdk() {
        let signer: PrivateKeySigner = TEST_KEY.parse().unwrap();
        for (chain, r, s) in [
            (
                Chain::Mainnet,
                "0xac4eff273ddbe0e9b223a9eb90e1183040344137ee000961e7b2d4227a955690",
                "0x5ebcab1fd65d48cce9cd4e3e67b6c768b689a8768f7be7ac9d7c7829bbd32864",
            ),
            (
                Chain::Testnet,
                "0x2f48d2915af8f008e3b811d775bd28cefabb54b6d82e2fd08d503b8fb91a84ba",
                "0x10af15210c52934681df66c7fde457a29ea0e8514cd5a868877cc2be433b66d3",
            ),
        ] {
            let signed = sign_action(&signer, unjail_self_action(), NONCE, chain)
                .await
                .unwrap();
            let sig = serde_json::to_value(&signed.signature).unwrap();
            let norm = |k: &str| sig[k].as_str().unwrap().to_lowercase();
            assert_eq!(norm("r"), r, "{chain:?} r");
            assert_eq!(norm("s"), s, "{chain:?} s");
            assert_eq!(sig["v"], 27, "{chain:?} v");
            assert_eq!(signed.action, unjail_self_action());
        }
    }
}
