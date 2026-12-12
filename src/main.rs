//! hl-node-monitor: auto-unjail for a Hyperliquid validator.
//!
//! Every POLL_INTERVAL_SECS it reads `validatorSummaries` from the info API. If our
//! validator is jailed and `unjailableAfter` has passed, it signs
//! `{"type":"CSignerAction","unjailSelf":null}` with the signer key and submits it
//! to `/exchange` — in-process, so the key never appears on a command line.
//!
//! The signer key is read once at startup from the node's own config
//! (`node_config.json`, top-level `key`), so the box keeps a single copy of it.
//!
//! Environment:
//!   CHAIN               required: Mainnet or Testnet (no default, on purpose)
//!   VALIDATOR           required: validator address (0x…)
//!   NODE_CONFIG_PATH    default /home/ubuntu/hl/hyperliquid_data/node_config.json
//!   POLL_INTERVAL_SECS  default 6

mod signing;

use anyhow::{Context, Result, bail};
use hypersdk::hypercore::{self, Chain, PrivateKeySigner};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Minimum gap between unjail submissions, so a rejected attempt isn't retried every poll.
const UNJAIL_RETRY: Duration = Duration::from_secs(60);
/// Log a "still fine" line this often instead of on every poll.
const HEARTBEAT: Duration = Duration::from_secs(3600);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ValidatorSummary {
    validator: String,
    signer: Option<String>,
    name: Option<String>,
    is_jailed: bool,
    unjailable_after: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Status {
    Ok,
    Jailed,
    NotFound,
}

struct Monitor {
    chain: Chain,
    validator: String,
    signer: PrivateKeySigner,
    info_url: String,
    exchange_url: String,
    client: reqwest::Client,
    last_status: Option<Status>,
    last_heartbeat: Instant,
    last_unjail_attempt: Option<Instant>,
    signer_checked: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let chain = match std::env::var("CHAIN").as_deref() {
        Ok("Mainnet") => Chain::Mainnet,
        Ok("Testnet") => Chain::Testnet,
        other => bail!("CHAIN must be Mainnet or Testnet (got {other:?})"),
    };
    let validator = std::env::var("VALIDATOR")
        .context("VALIDATOR is required")?
        .trim()
        .to_lowercase();
    if !(validator.len() == 42 && validator.starts_with("0x")) {
        bail!("VALIDATOR must be a 0x address (got {validator:?})");
    }
    let node_config = std::env::var("NODE_CONFIG_PATH")
        .unwrap_or_else(|_| "/home/ubuntu/hl/hyperliquid_data/node_config.json".to_string());
    let interval = Duration::from_secs(
        std::env::var("POLL_INTERVAL_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(6),
    );

    let signer: PrivateKeySigner = read_key(&node_config)
        .with_context(|| format!("reading signer key from {node_config}"))?
        .parse()
        .context("key in node_config.json is not a valid private key")?;

    let base = match chain {
        Chain::Mainnet => hypercore::mainnet_url(),
        Chain::Testnet => hypercore::testnet_url(),
    };
    let (mut info_url, mut exchange_url) = (base.clone(), base);
    info_url.set_path("/info");
    exchange_url.set_path("/exchange");

    println!(
        "Monitoring {validator} on {chain:?}, signer {:?}, every {}s",
        signer.address(),
        interval.as_secs()
    );

    let mut monitor = Monitor {
        chain,
        validator,
        signer,
        info_url: info_url.to_string(),
        exchange_url: exchange_url.to_string(),
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?,
        last_status: None,
        last_heartbeat: Instant::now(),
        last_unjail_attempt: None,
        signer_checked: false,
    };

    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if let Err(e) = monitor.check().await {
                    eprintln!("check failed: {e:#}");
                }
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    Ok(())
}

impl Monitor {
    async fn check(&mut self) -> Result<()> {
        let summaries: Vec<ValidatorSummary> = self
            .client
            .post(&self.info_url)
            .json(&json!({ "type": "validatorSummaries" }))
            .send()
            .await
            .context("fetching validatorSummaries")?
            .error_for_status()?
            .json()
            .await
            .context("parsing validatorSummaries")?;

        let Some(me) = summaries
            .iter()
            .find(|s| s.validator.to_lowercase() == self.validator)
        else {
            let msg = format!(
                "Validator {} not found in validatorSummaries",
                self.validator
            );
            self.report(Status::NotFound, msg);
            return Ok(());
        };

        if !self.signer_checked {
            self.signer_checked = true;
            let ours = format!("{:?}", self.signer.address()).to_lowercase();
            match &me.signer {
                Some(s) if s.to_lowercase() == ours => println!(
                    "Signer key matches on-chain signer for {}",
                    me.name.as_deref().unwrap_or(&me.validator)
                ),
                other => eprintln!(
                    "WARNING: key in node_config.json ({ours}) is not this validator's \
                     on-chain signer ({other:?}); unjail would be rejected"
                ),
            }
        }

        if !me.is_jailed {
            self.report(Status::Ok, "Validator is purring.".to_string());
            return Ok(());
        }

        let Some(unjailable_after) = me.unjailable_after else {
            self.report(
                Status::Jailed,
                "Validator is jailed but unjailableAfter is not set".to_string(),
            );
            return Ok(());
        };
        let now_ms = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
        if now_ms < unjailable_after {
            let msg = format!(
                "Validator is jailed; unjailable in {}s",
                (unjailable_after - now_ms) / 1000
            );
            self.report(Status::Jailed, msg);
            return Ok(());
        }

        if self
            .last_unjail_attempt
            .is_some_and(|t| t.elapsed() < UNJAIL_RETRY)
        {
            return Ok(());
        }
        self.last_unjail_attempt = Some(Instant::now());
        self.last_status = Some(Status::Jailed);
        println!("Validator is jailed and unjailable: submitting unjailSelf");
        self.unjail().await
    }

    async fn unjail(&self) -> Result<()> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64;
        let signed = signing::sign_action(
            &self.signer,
            signing::unjail_self_action(),
            nonce,
            self.chain,
        )
        .await?;
        let resp = self
            .client
            .post(&self.exchange_url)
            .json(&signed)
            .send()
            .await
            .context("posting unjail to /exchange")?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        let ok = status.is_success()
            && serde_json::from_str::<Value>(&body)
                .is_ok_and(|v| v.get("status").and_then(Value::as_str) == Some("ok"));
        if ok {
            println!("Unjail submitted: {body}");
            Ok(())
        } else {
            bail!("unjail rejected ({status}): {body}")
        }
    }

    /// Logs on status changes, plus an hourly heartbeat, instead of every poll.
    fn report(&mut self, status: Status, msg: String) {
        if self.last_status != Some(status) || self.last_heartbeat.elapsed() >= HEARTBEAT {
            println!("{msg}");
            self.last_status = Some(status);
            self.last_heartbeat = Instant::now();
        }
    }
}

fn read_key(path: &str) -> Result<String> {
    let raw = std::fs::read_to_string(path)?;
    let config: Value = serde_json::from_str(&raw).context("node_config.json is not valid JSON")?;
    let key = config
        .get("key")
        .and_then(Value::as_str)
        .context(r#"node_config.json has no string "key" field"#)?;
    Ok(key.trim().to_string())
}
