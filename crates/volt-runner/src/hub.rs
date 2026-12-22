//! Hub client: the JSON protocol between runner and hub (see README).

use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Secret;

#[derive(Debug, Clone, Deserialize)]
pub struct Item {
    pub id: String,
    /// "chat" (default), "completions", "embeddings", "rerank"
    #[serde(default)]
    pub kind: Option<String>,
    /// Explicit engine path, must start with /v1/. Overrides `kind`.
    #[serde(default)]
    pub path: Option<String>,
    /// OpenAI-style request body, forwarded as-is (stream forced to false).
    pub request: Value,
}

pub enum Next {
    Item(Item),
    /// Queue finished for this runner.
    Done,
    /// Nothing right now, ask again later.
    Wait(Duration),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResultMsg {
    pub runner_id: String,
    pub item_id: String,
    /// "ok" | "error"
    pub status: String,
    /// HTTP status returned by the engine (0 = transport error).
    pub engine_status: u16,
    /// Raw engine response body (UTF-8 text, normally JSON). The hub hashes
    /// exactly these bytes to verify `output_sha256`.
    pub output: String,
    pub output_sha256: String,
    pub error: Option<String>,
    pub usage: Usage,
    pub started_at_unix_ms: u64,
    pub duration_ms: u64,
    pub cost_estimate: Option<f64>,
}

#[derive(Debug, Deserialize)]
pub struct Ack {
    pub item_id: String,
    pub sha256: String,
}

#[derive(Debug, Default, Deserialize)]
pub struct HeartbeatReply {
    /// Hub asks the runner to stop (finish -> report -> wipe -> delete).
    #[serde(default)]
    pub stop: bool,
}

#[derive(Clone)]
pub struct Hub {
    client: reqwest::Client,
    base: String,
    batch: String,
    token: Secret,
}

impl Hub {
    pub fn new(client: reqwest::Client, base: &str, batch: &str, token: Secret) -> Self {
        Hub {
            client,
            base: base.trim_end_matches('/').to_string(),
            batch: batch.to_string(),
            token,
        }
    }

    fn url(&self, what: &str) -> String {
        format!("{}/v1/runner/{}/{}", self.base, self.batch, what)
    }

    async fn post(&self, what: &str, body: &impl Serialize) -> Result<reqwest::Response> {
        self.client
            .post(self.url(what))
            .bearer_auth(self.token.expose())
            .timeout(Duration::from_secs(30))
            .json(body)
            .send()
            .await
            .with_context(|| format!("POST {what}"))
    }

    pub async fn next(&self, runner_id: &str, worker: usize) -> Result<Next> {
        let r = self
            .post(
                "next",
                &serde_json::json!({"runner_id": runner_id, "worker": worker}),
            )
            .await?;
        let status = r.status().as_u16();
        let retry_after = r
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<f64>().ok())
            .map(Duration::from_secs_f64);
        match status {
            200 => {
                let text = r.text().await?;
                if text.trim().is_empty() || text.trim() == "null" || text.trim() == "{}" {
                    return Ok(Next::Done);
                }
                let item: Item = serde_json::from_str(&text).context("parsing item")?;
                Ok(Next::Item(item))
            }
            204 => Ok(Next::Done),
            202 | 429 | 503 => Ok(Next::Wait(retry_after.unwrap_or(Duration::from_secs(2)))),
            other => bail!("hub /next returned HTTP {other}"),
        }
    }

    /// Post one result. Ok only when the hub acknowledged this exact output.
    pub async fn result(&self, msg: &ResultMsg) -> Result<()> {
        let r = self.post("results", msg).await?;
        if !r.status().is_success() {
            bail!("hub /results returned HTTP {}", r.status());
        }
        let ack: Ack = r.json().await.context("parsing ack")?;
        if ack.item_id != msg.item_id || !ack.sha256.eq_ignore_ascii_case(&msg.output_sha256) {
            bail!(
                "ack mismatch for {}: got item {} sha {}",
                msg.item_id,
                ack.item_id,
                ack.sha256
            );
        }
        Ok(())
    }

    pub async fn heartbeat(&self, body: &Value) -> Result<HeartbeatReply> {
        let r = self.post("heartbeat", body).await?;
        if !r.status().is_success() {
            bail!("hub /heartbeat returned HTTP {}", r.status());
        }
        let text = r.text().await.unwrap_or_default();
        Ok(serde_json::from_str(&text).unwrap_or_default())
    }

    pub async fn final_report(&self, body: &Value) -> Result<()> {
        let r = self.post("final", body).await?;
        if !r.status().is_success() {
            bail!("hub /final returned HTTP {}", r.status());
        }
        Ok(())
    }
}
