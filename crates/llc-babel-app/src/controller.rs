use llc_babel_core::domain::HostMapping;
use llc_babel_core::optimization::{
    OptimizationError, OptimizationProgress, OptimizationResult, OptimizationService,
};
use llc_babel_windows::atomic_hosts::{AtomicHostsWriter, HostsWriteOutcome};
use llc_babel_windows::cfst::{CfstError, CfstEvent, CfstResult, CfstRunner};
use llc_babel_windows::elevation::{ElevatedHostsWriter, ElevationError};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use tokio::runtime::Runtime;
use tokio_util::sync::CancellationToken;

pub(crate) enum UiMessage {
    Cfst(CfstEvent),
    CloudflareDone(Option<CfstResult>),
    CloudFrontProgress(OptimizationProgress),
    OptimizationDone(Result<OptimizationResult, OptimizationError>),
    HostsDone(Result<HostsWriteOutcome, &'static str>),
    RestoreDone(Result<HostsWriteOutcome, &'static str>),
}

pub(crate) fn spawn_optimization(
    runtime: &Runtime,
    sender: Sender<UiMessage>,
    cancel: CancellationToken,
    cfst_directory: PathBuf,
) {
    runtime.spawn(async move {
        let (event_sender, mut event_receiver) = tokio::sync::mpsc::channel(64);
        let event_ui = sender.clone();
        let event_forwarder = tokio::spawn(async move {
            while let Some(event) = event_receiver.recv().await {
                let _ = event_ui.send(UiMessage::Cfst(event));
            }
        });
        let cfst = CfstRunner::new(cfst_directory);
        let cfst_result = cfst.run_cloudflare(Some(event_sender), &cancel).await;
        let _ = event_forwarder.await;
        match cfst_result {
            Ok(result) => {
                let _ = sender.send(UiMessage::CloudflareDone(result));
            }
            Err(CfstError::Canceled) => {
                let _ = sender.send(UiMessage::OptimizationDone(Err(
                    OptimizationError::Canceled,
                )));
                return;
            }
            Err(_) => {
                let _ = sender.send(UiMessage::CloudflareDone(None));
            }
        }
        if cancel.is_cancelled() {
            let _ = sender.send(UiMessage::OptimizationDone(Err(
                OptimizationError::Canceled,
            )));
            return;
        }

        let service = match OptimizationService::cloudfront_default() {
            Ok(service) => service,
            Err(error) => {
                let _ = sender.send(UiMessage::OptimizationDone(Err(error)));
                return;
            }
        };
        let (progress_sender, mut progress_receiver) = tokio::sync::mpsc::unbounded_channel();
        let progress_ui = sender.clone();
        let progress_forwarder = tokio::spawn(async move {
            while let Some(progress) = progress_receiver.recv().await {
                let _ = progress_ui.send(UiMessage::CloudFrontProgress(progress));
            }
        });
        let result = service.optimize(Some(progress_sender), &cancel).await;
        let _ = progress_forwarder.await;
        let _ = sender.send(UiMessage::OptimizationDone(result));
    });
}

pub(crate) fn spawn_hosts_update(
    runtime: &Runtime,
    sender: Sender<UiMessage>,
    hosts_path: PathBuf,
    mappings: Vec<HostMapping>,
) {
    let writer = ElevatedHostsWriter::new(AtomicHostsWriter::new(hosts_path));
    runtime.spawn(async move {
        let result = writer.update(&mappings).await.map_err(|error| match error {
            ElevationError::AuthorizationCanceled => "用户取消了管理员授权。",
            _ => "写入 hosts 失败。",
        });
        let _ = sender.send(UiMessage::HostsDone(result));
    });
}

pub(crate) fn spawn_hosts_restore(
    runtime: &Runtime,
    sender: Sender<UiMessage>,
    hosts_path: PathBuf,
) {
    let writer = ElevatedHostsWriter::new(AtomicHostsWriter::new(hosts_path));
    runtime.spawn(async move {
        let result = writer.restore().await.map_err(|error| match error {
            ElevationError::AuthorizationCanceled => "用户取消了管理员授权。",
            _ => "还原 hosts 失败。",
        });
        let _ = sender.send(UiMessage::RestoreDone(result));
    });
}
