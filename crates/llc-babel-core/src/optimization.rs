use crate::dns::{CandidateDiscovery, CandidateProvider, DnsError};
use crate::probe::{Endpoint, EndpointProbe};
use crate::selector::{EndpointSelection, EndpointSelector, SelectionError, SelectionResult};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq)]
pub struct OptimizationProgress {
    pub percent: f64,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OptimizationResult {
    pub selections: HashMap<Endpoint, SelectionResult>,
    pub timed_out: bool,
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum OptimizationError {
    #[error("optimization configuration is invalid")]
    InvalidConfiguration,
    #[error("optimization was canceled")]
    Canceled,
    #[error("an endpoint canceled without an overall termination signal")]
    EndpointCanceled,
    #[error("optimization task failed")]
    TaskFailed,
}

pub struct OptimizationService {
    discovery: Arc<dyn CandidateDiscovery>,
    selector: Arc<dyn EndpointSelection>,
    overall_timeout: Duration,
}

impl OptimizationService {
    /// Creates the production 45-second `CloudFront` optimizer.
    ///
    /// # Errors
    ///
    /// Returns [`OptimizationError::InvalidConfiguration`] if an embedded
    /// provider, probe, or selector configuration cannot be constructed.
    pub fn cloudfront_default() -> Result<Self, OptimizationError> {
        let discovery = CandidateProvider::cloudfront_default()
            .map_err(|_| OptimizationError::InvalidConfiguration)?;
        let probe = EndpointProbe::new(Duration::from_secs(4))
            .map_err(|_| OptimizationError::InvalidConfiguration)?;
        let selector = EndpointSelector::new(Arc::new(probe), 6, 5, 3)
            .map_err(|_| OptimizationError::InvalidConfiguration)?;
        Self::new(
            Arc::new(discovery),
            Arc::new(selector),
            Duration::from_secs(45),
        )
    }

    /// Creates a two-endpoint optimization service.
    ///
    /// # Errors
    ///
    /// Returns [`OptimizationError::InvalidConfiguration`] for a zero timeout.
    pub fn new(
        discovery: Arc<dyn CandidateDiscovery>,
        selector: Arc<dyn EndpointSelection>,
        overall_timeout: Duration,
    ) -> Result<Self, OptimizationError> {
        if overall_timeout.is_zero() {
            return Err(OptimizationError::InvalidConfiguration);
        }
        Ok(Self {
            discovery,
            selector,
            overall_timeout,
        })
    }

    /// Optimizes both fixed `CloudFront` endpoints independently.
    ///
    /// # Errors
    ///
    /// Returns [`OptimizationError::Canceled`] for caller cancellation and a
    /// task error only when an internal task panics or cancels unexpectedly.
    pub async fn optimize(
        &self,
        progress: Option<mpsc::UnboundedSender<OptimizationProgress>>,
        cancel: &CancellationToken,
    ) -> Result<OptimizationResult, OptimizationError> {
        if cancel.is_cancelled() {
            return Err(OptimizationError::Canceled);
        }
        let deadline = Instant::now() + self.overall_timeout;
        let work_cancel = cancel.child_token();
        let mut tasks = JoinSet::new();
        for endpoint in Endpoint::ALL {
            let discovery = self.discovery.clone();
            let selector = self.selector.clone();
            let endpoint_cancel = work_cancel.clone();
            let progress = progress.clone();
            tasks.spawn(async move {
                optimize_endpoint(discovery, selector, endpoint, progress, &endpoint_cancel).await
            });
        }

        let mut selections = HashMap::new();
        let deadline_sleep = tokio::time::sleep_until(deadline);
        tokio::pin!(deadline_sleep);
        let mut timed_out = false;

        while !tasks.is_empty() {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    work_cancel.cancel();
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    return Err(OptimizationError::Canceled);
                }
                () = &mut deadline_sleep => {
                    timed_out = true;
                    while let Some(joined) = tasks.try_join_next() {
                        collect_outcome(joined, deadline, &mut selections, true)?;
                    }
                    work_cancel.cancel();
                    tasks.abort_all();
                    while tasks.join_next().await.is_some() {}
                    break;
                }
                joined = tasks.join_next() => {
                    let joined = joined.ok_or(OptimizationError::TaskFailed)?;
                    collect_outcome(joined, deadline, &mut selections, false)?;
                }
            }
        }
        Ok(OptimizationResult {
            selections,
            timed_out,
        })
    }
}

struct EndpointOutcome {
    endpoint: Endpoint,
    selection: Option<SelectionResult>,
    completed_at: Instant,
}

async fn optimize_endpoint(
    discovery: Arc<dyn CandidateDiscovery>,
    selector: Arc<dyn EndpointSelection>,
    endpoint: Endpoint,
    progress: Option<mpsc::UnboundedSender<OptimizationProgress>>,
    cancel: &CancellationToken,
) -> Result<EndpointOutcome, OptimizationError> {
    let candidates = match discovery.candidates(endpoint.domain(), cancel).await {
        Ok(candidates) => candidates,
        Err(DnsError::Canceled) if cancel.is_cancelled() => {
            return Err(OptimizationError::Canceled);
        }
        Err(_) => {
            return Ok(EndpointOutcome {
                endpoint,
                selection: None,
                completed_at: Instant::now(),
            });
        }
    };
    if let Some(sender) = &progress {
        let _ = sender.send(OptimizationProgress {
            percent: 5.0,
            message: format!(
                "{}: DNS candidate discovery complete ({} candidates).",
                endpoint.domain(),
                candidates.len()
            ),
        });
    }
    let selection = match selector
        .select_endpoint(endpoint, &candidates, None, cancel)
        .await
    {
        Ok(selection) => selection,
        Err(SelectionError::Canceled) if cancel.is_cancelled() => {
            return Err(OptimizationError::Canceled);
        }
        Err(SelectionError::Canceled) => return Err(OptimizationError::EndpointCanceled),
        Err(_) => None,
    };
    Ok(EndpointOutcome {
        endpoint,
        selection,
        completed_at: Instant::now(),
    })
}

fn collect_outcome(
    joined: Result<Result<EndpointOutcome, OptimizationError>, tokio::task::JoinError>,
    deadline: Instant,
    selections: &mut HashMap<Endpoint, SelectionResult>,
    terminating: bool,
) -> Result<(), OptimizationError> {
    match joined {
        Err(_) | Ok(Err(OptimizationError::Canceled)) if terminating => Ok(()),
        Err(_) => Err(OptimizationError::TaskFailed),
        Ok(Err(error)) => Err(error),
        Ok(Ok(outcome)) => {
            if outcome.completed_at < deadline
                && let Some(selection) = outcome.selection
            {
                selections.insert(outcome.endpoint, selection);
            }
            Ok(())
        }
    }
}
