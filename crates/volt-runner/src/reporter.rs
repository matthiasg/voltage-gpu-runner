//! Result reporter: posts every result immediately, keeps unacknowledged
//! results in memory and retries them with exponential backoff. A result
//! that still has no ack after REPORT_RETRIES retries (or the total retry
//! budget) is declared lost.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::hub::{Hub, ResultMsg};
use crate::telemetry::{kv_i64, kv_str, Telemetry};

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    pub retries: u32,
    pub base: Duration,
    pub max_delay: Duration,
    pub budget: Duration,
}

impl RetryPolicy {
    /// Delay before retry number `n` (1-based).
    pub fn delay(&self, n: u32) -> Duration {
        let factor = 1u64 << (n.saturating_sub(1)).min(30);
        self.base
            .checked_mul(factor as u32)
            .unwrap_or(self.max_delay)
            .min(self.max_delay)
    }
}

#[derive(Debug, Default)]
pub struct Summary {
    pub acked: u64,
    pub lost: Vec<String>,
}

#[derive(Default)]
pub struct Counters {
    pub unacked: AtomicU64,
    pub acked: AtomicU64,
    pub lost: AtomicU64,
}

struct Pending {
    msg: ResultMsg,
    attempts: u32,
    first: Instant,
    next_at: Instant,
}

pub struct Reporter {
    tx: Option<mpsc::UnboundedSender<ResultMsg>>,
    stop_tx: Option<oneshot::Sender<Instant>>,
    handle: tokio::task::JoinHandle<Summary>,
    pub counters: Arc<Counters>,
}

impl Reporter {
    pub fn start(hub: Hub, policy: RetryPolicy, tel: Telemetry) -> Reporter {
        let (tx, rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let counters = Arc::new(Counters::default());
        let handle = tokio::spawn(run(hub, policy, tel, rx, stop_rx, counters.clone()));
        Reporter {
            tx: Some(tx),
            stop_tx: Some(stop_tx),
            handle,
            counters,
        }
    }

    pub fn sender(&self) -> mpsc::UnboundedSender<ResultMsg> {
        self.tx.clone().expect("reporter open")
    }

    /// Close the input and wait until everything is acked or lost. Results
    /// still pending at `deadline` are declared lost.
    pub async fn finish(mut self, deadline: Instant) -> Summary {
        self.tx.take();
        if let Some(s) = self.stop_tx.take() {
            let _ = s.send(deadline);
        }
        self.handle.await.unwrap_or_default()
    }
}

async fn run(
    hub: Hub,
    policy: RetryPolicy,
    tel: Telemetry,
    mut rx: mpsc::UnboundedReceiver<ResultMsg>,
    mut stop_rx: oneshot::Receiver<Instant>,
    counters: Arc<Counters>,
) -> Summary {
    let mut pending: Vec<Pending> = Vec::new();
    let mut summary = Summary::default();
    let mut input_open = true;
    let mut deadline: Option<Instant> = None;

    loop {
        // Try everything that is due.
        let now = Instant::now();
        let mut i = 0;
        while i < pending.len() {
            if pending[i].next_at > now {
                i += 1;
                continue;
            }
            let p = &mut pending[i];
            let mut span = tel.span("report");
            span.attr(kv_str("item.id", p.msg.item_id.clone()));
            span.attr(kv_i64("report.attempt", p.attempts as i64 + 1));
            match hub.result(&p.msg).await {
                Ok(()) => {
                    drop(span);
                    summary.acked += 1;
                    counters.acked.fetch_add(1, Ordering::Relaxed);
                    counters.unacked.fetch_sub(1, Ordering::Relaxed);
                    pending.swap_remove(i);
                    continue;
                }
                Err(e) => {
                    span.error(format!("{e:#}"));
                    drop(span);
                    p.attempts += 1;
                    let over_budget = p.first.elapsed() >= policy.budget;
                    if p.attempts > policy.retries || over_budget {
                        tracing::error!(
                            target: "volt_runner",
                            item = %p.msg.item_id,
                            attempts = p.attempts,
                            "RESULT LOST: hub did not acknowledge result after all retries: {e:#}"
                        );
                        summary.lost.push(p.msg.item_id.clone());
                        counters.lost.fetch_add(1, Ordering::Relaxed);
                        counters.unacked.fetch_sub(1, Ordering::Relaxed);
                        pending.swap_remove(i);
                        continue;
                    }
                    let d = policy.delay(p.attempts);
                    tracing::warn!(
                        target: "volt_runner",
                        item = %p.msg.item_id,
                        attempt = p.attempts,
                        retry_in_ms = d.as_millis() as u64,
                        "result not acknowledged, will retry: {e:#}"
                    );
                    p.next_at = Instant::now() + d;
                    i += 1;
                }
            }
        }

        if !input_open && pending.is_empty() {
            break;
        }
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                for p in pending.drain(..) {
                    tracing::error!(target: "volt_runner", item = %p.msg.item_id, "RESULT LOST: shutdown deadline reached before ack");
                    summary.lost.push(p.msg.item_id);
                    counters.lost.fetch_add(1, Ordering::Relaxed);
                    counters.unacked.fetch_sub(1, Ordering::Relaxed);
                }
                break;
            }
        }

        let wake = pending
            .iter()
            .map(|p| p.next_at)
            .min()
            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
        let wake = match deadline {
            Some(dl) => wake.min(dl),
            None => wake,
        };
        tokio::select! {
            m = rx.recv(), if input_open => match m {
                Some(msg) => {
                    counters.unacked.fetch_add(1, Ordering::Relaxed);
                    let now = Instant::now();
                    pending.push(Pending { msg, attempts: 0, first: now, next_at: now });
                }
                None => input_open = false,
            },
            d = &mut stop_rx, if deadline.is_none() => {
                deadline = Some(d.unwrap_or_else(|_| Instant::now()));
            }
            _ = tokio::time::sleep_until(wake) => {}
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff() {
        let p = RetryPolicy {
            retries: 5,
            base: Duration::from_secs(2),
            max_delay: Duration::from_secs(20),
            budget: Duration::from_secs(600),
        };
        assert_eq!(p.delay(1), Duration::from_secs(2));
        assert_eq!(p.delay(2), Duration::from_secs(4));
        assert_eq!(p.delay(3), Duration::from_secs(8));
        assert_eq!(p.delay(4), Duration::from_secs(16));
        assert_eq!(p.delay(5), Duration::from_secs(20));
        assert_eq!(p.delay(40), Duration::from_secs(20));
    }
}
