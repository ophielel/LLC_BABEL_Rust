use crate::probe::{Endpoint, Probe, ProbeError, ProbeResult};
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

#[async_trait::async_trait]
pub trait EndpointSelection: Send + Sync {
    async fn select_endpoint(
        &self,
        endpoint: Endpoint,
        candidates: &[Ipv4Addr],
        progress: Option<mpsc::UnboundedSender<SelectionProgress>>,
        cancel: &CancellationToken,
    ) -> Result<Option<SelectionResult>, SelectionError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectionStage {
    Qualification,
    Finals,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SelectionProgress {
    pub endpoint: Endpoint,
    pub stage: SelectionStage,
    pub completed: usize,
    pub total: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SelectionResult {
    pub endpoint: Endpoint,
    pub ip: Ipv4Addr,
    pub median_latency: Duration,
    pub worst_latency: Duration,
    pub success_count: usize,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum SelectionError {
    #[error("selector configuration is invalid")]
    InvalidConfiguration,
    #[error("selection was canceled")]
    Canceled,
    #[error("probe task failed")]
    TaskFailed,
    #[error("latency set is empty")]
    EmptyLatencySet,
    #[error("latency value exceeded supported duration")]
    DurationOverflow,
}

pub struct EndpointSelector {
    probe: Arc<dyn Probe>,
    probe_gate: Arc<Semaphore>,
    finalist_count: usize,
    final_attempts: usize,
    required_final_successes: usize,
}

impl EndpointSelector {
    /// Creates a selector whose concurrency gate is shared by all selections.
    ///
    /// # Errors
    ///
    /// Returns [`SelectionError::InvalidConfiguration`] for zero limits or
    /// fewer than two final attempts.
    pub fn new(
        probe: Arc<dyn Probe>,
        max_concurrency: usize,
        finalist_count: usize,
        final_attempts: usize,
    ) -> Result<Self, SelectionError> {
        if max_concurrency == 0 || finalist_count == 0 || final_attempts < 2 {
            return Err(SelectionError::InvalidConfiguration);
        }
        Ok(Self {
            probe,
            probe_gate: Arc::new(Semaphore::new(max_concurrency)),
            finalist_count,
            final_attempts,
            required_final_successes: 2.min(final_attempts),
        })
    }

    /// Selects the most stable low-latency candidate for one endpoint.
    ///
    /// # Errors
    ///
    /// Returns [`SelectionError::Canceled`] for caller cancellation, or
    /// [`SelectionError::TaskFailed`] if an internal probe task panics.
    pub async fn select(
        &self,
        endpoint: Endpoint,
        candidates: &[Ipv4Addr],
        progress: Option<mpsc::UnboundedSender<SelectionProgress>>,
        cancel: &CancellationToken,
    ) -> Result<Option<SelectionResult>, SelectionError> {
        if cancel.is_cancelled() {
            return Err(SelectionError::Canceled);
        }
        let candidates = stable_distinct(candidates);
        if candidates.is_empty() {
            return Ok(None);
        }

        let qualification = self
            .run_probe_batch(
                endpoint,
                &candidates,
                SelectionStage::Qualification,
                progress.clone(),
                cancel,
            )
            .await?;
        let mut finalists = qualification
            .iter()
            .filter(|result| result.success)
            .map(|result| (result.ip, result.elapsed))
            .collect::<Vec<_>>();
        finalists.sort_by(|left, right| {
            left.1
                .cmp(&right.1)
                .then_with(|| left.0.to_string().cmp(&right.0.to_string()))
        });
        finalists.truncate(self.finalist_count);
        if finalists.is_empty() {
            return Ok(None);
        }

        let final_ips = finalists
            .iter()
            .flat_map(|(ip, _)| std::iter::repeat_n(*ip, self.final_attempts))
            .collect::<Vec<_>>();
        let final_results = self
            .run_probe_batch(
                endpoint,
                &final_ips,
                SelectionStage::Finals,
                progress,
                cancel,
            )
            .await?;
        let mut eligible = Vec::with_capacity(finalists.len());
        for (finalist_index, (ip, _)) in finalists.iter().enumerate() {
            let offset = finalist_index * self.final_attempts;
            let mut successful = final_results[offset..offset + self.final_attempts]
                .iter()
                .filter(|result| result.success)
                .map(|result| result.elapsed)
                .collect::<Vec<_>>();
            successful.sort_unstable();
            if successful.len() < self.required_final_successes {
                continue;
            }
            eligible.push(SelectionResult {
                endpoint,
                ip: *ip,
                median_latency: median(&successful)?,
                worst_latency: *successful.last().ok_or(SelectionError::EmptyLatencySet)?,
                success_count: successful.len(),
            });
        }
        eligible.sort_by(|left, right| {
            left.median_latency
                .cmp(&right.median_latency)
                .then_with(|| left.worst_latency.cmp(&right.worst_latency))
                .then_with(|| right.success_count.cmp(&left.success_count))
                .then_with(|| left.ip.to_string().cmp(&right.ip.to_string()))
        });
        Ok(eligible.into_iter().next())
    }

    async fn run_probe_batch(
        &self,
        endpoint: Endpoint,
        ips: &[Ipv4Addr],
        stage: SelectionStage,
        progress: Option<mpsc::UnboundedSender<SelectionProgress>>,
        cancel: &CancellationToken,
    ) -> Result<Vec<ProbeResult>, SelectionError> {
        let mut tasks = JoinSet::new();
        for (index, ip) in ips.iter().copied().enumerate() {
            let probe = self.probe.clone();
            let gate = self.probe_gate.clone();
            let task_cancel = cancel.clone();
            tasks.spawn(async move {
                let permit = tokio::select! {
                    () = task_cancel.cancelled() => {
                        return (index, Err(SelectionError::Canceled));
                    }
                    result = gate.acquire_owned() => match result {
                        Ok(permit) => permit,
                        Err(_) => return (index, Err(SelectionError::TaskFailed)),
                    },
                };
                let result = probe
                    .probe(endpoint, ip, &task_cancel)
                    .await
                    .map_err(|error| match error {
                        ProbeError::Canceled => SelectionError::Canceled,
                        ProbeError::InvalidTimeout => SelectionError::TaskFailed,
                    });
                drop(permit);
                (index, result)
            });
        }

        let mut ordered = Vec::with_capacity(ips.len());
        ordered.resize_with(ips.len(), || None);
        let mut completed = 0;
        while let Some(joined) = tasks.join_next().await {
            let (index, result) = joined.map_err(|_| SelectionError::TaskFailed)?;
            let result = result?;
            ordered[index] = Some(result);
            completed += 1;
            if let Some(sender) = &progress {
                let _ = sender.send(SelectionProgress {
                    endpoint,
                    stage,
                    completed,
                    total: ips.len(),
                });
            }
        }
        ordered
            .into_iter()
            .map(|result| result.ok_or(SelectionError::TaskFailed))
            .collect()
    }
}

#[async_trait::async_trait]
impl EndpointSelection for EndpointSelector {
    async fn select_endpoint(
        &self,
        endpoint: Endpoint,
        candidates: &[Ipv4Addr],
        progress: Option<mpsc::UnboundedSender<SelectionProgress>>,
        cancel: &CancellationToken,
    ) -> Result<Option<SelectionResult>, SelectionError> {
        self.select(endpoint, candidates, progress, cancel).await
    }
}

fn stable_distinct(candidates: &[Ipv4Addr]) -> Vec<Ipv4Addr> {
    let mut seen = HashSet::new();
    candidates
        .iter()
        .copied()
        .filter(|candidate| seen.insert(*candidate))
        .collect()
}

/// Computes the exact integer midpoint for a sorted latency slice.
///
/// # Errors
///
/// Returns [`SelectionError::EmptyLatencySet`] for an empty slice, or
/// [`SelectionError::DurationOverflow`] if the midpoint cannot fit in a
/// [`Duration`].
pub fn median(sorted: &[Duration]) -> Result<Duration, SelectionError> {
    if sorted.is_empty() {
        return Err(SelectionError::EmptyLatencySet);
    }
    let middle = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        return Ok(sorted[middle]);
    }
    let lower = sorted[middle - 1].as_nanos();
    let upper = sorted[middle].as_nanos();
    let midpoint = lower + ((upper - lower) / 2);
    u64::try_from(midpoint)
        .map(Duration::from_nanos)
        .map_err(|_| SelectionError::DurationOverflow)
}
