use crate::controller::{self, UiMessage};
use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, RichText};
use llc_babel_core::domain::{HostMapping, ManagedTarget};
use llc_babel_core::optimization::OptimizationError;
use llc_babel_core::probe::Endpoint;
use llc_babel_core::selector::SelectionResult;
use llc_babel_windows::atomic_hosts::default_hosts_path;
use llc_babel_windows::cfst::CfstEvent;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;

const MAX_LOG_LINES: usize = 1000;

pub struct LlcBabelApp {
    runtime: Runtime,
    sender: Sender<UiMessage>,
    receiver: Receiver<UiMessage>,
    cancel: Option<CancellationToken>,
    busy: bool,
    status: String,
    progress: f32,
    progress_text: String,
    cloudflare_result: String,
    cloudfront_result: String,
    cloudflare_ip: Option<String>,
    cloudfront: HashMap<Endpoint, SelectionResult>,
    pending_hosts: bool,
    confirm_write: bool,
    logs: VecDeque<String>,
    hosts_path: PathBuf,
}

impl LlcBabelApp {
    pub fn new(creation: &eframe::CreationContext<'_>) -> Result<Self, std::io::Error> {
        install_chinese_font(&creation.egui_ctx);
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .thread_name("llc-babel-worker")
            .build()?;
        let (sender, receiver) = mpsc::channel();
        Ok(Self {
            runtime,
            sender,
            receiver,
            cancel: None,
            busy: false,
            status: "就绪。点击「开始优选」测速 Cloudflare 与 CloudFront。".to_owned(),
            progress: 0.0,
            progress_text: "等待开始".to_owned(),
            cloudflare_result: "—".to_owned(),
            cloudfront_result: "—".to_owned(),
            cloudflare_ip: None,
            cloudfront: HashMap::new(),
            pending_hosts: false,
            confirm_write: false,
            logs: VecDeque::new(),
            hosts_path: default_hosts_path().unwrap_or_else(|| PathBuf::from("hosts")),
        })
    }

    fn start_optimization(&mut self) {
        self.busy = true;
        self.pending_hosts = false;
        self.cloudflare_ip = None;
        self.cloudfront.clear();
        self.logs.clear();
        self.progress = 0.02;
        "Cloudflare 准备中".clone_into(&mut self.progress_text);
        "正在测速 Cloudflare（下载速度）…".clone_into(&mut self.status);
        "测速中…".clone_into(&mut self.cloudflare_result);
        "等待中…".clone_into(&mut self.cloudfront_result);
        self.push_log("=== 开始 Cloudflare 下载测速 ===");

        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        controller::spawn_optimization(
            &self.runtime,
            self.sender.clone(),
            cancel,
            locate_cfst_directory(),
        );
    }

    fn apply_hosts(&mut self) {
        let mappings = self.pending_mappings();
        self.confirm_write = false;
        self.busy = true;
        "正在写入 hosts…".clone_into(&mut self.status);
        self.push_log("=== 写入 hosts ===");
        controller::spawn_hosts_update(
            &self.runtime,
            self.sender.clone(),
            self.hosts_path.clone(),
            mappings,
        );
    }

    fn restore_hosts(&mut self) {
        self.busy = true;
        "正在还原 hosts…".clone_into(&mut self.status);
        self.push_log("=== 还原 hosts ===");
        controller::spawn_hosts_restore(
            &self.runtime,
            self.sender.clone(),
            self.hosts_path.clone(),
        );
    }

    fn pending_mappings(&self) -> Vec<HostMapping> {
        build_pending_mappings(self.cloudflare_ip.as_deref(), &self.cloudfront)
    }

    fn drain_messages(&mut self) {
        while let Ok(message) = self.receiver.try_recv() {
            self.handle_message(message);
        }
    }

    fn handle_message(&mut self, message: UiMessage) {
        match message {
            UiMessage::Cfst(CfstEvent::Progress(progress)) => {
                self.progress = progress_fraction(0.02 + 0.43 * (progress.percent() / 100.0));
                self.progress_text = format!("Cloudflare {}/{}", progress.current, progress.total);
            }
            UiMessage::Cfst(CfstEvent::Log(message)) => self.push_log(message),
            UiMessage::CloudflareDone(Some(result)) => {
                self.cloudflare_ip = Some(result.ip.clone());
                self.cloudflare_result = format!(
                    "{} ({:.2} MB/s, {:.0} ms)",
                    result.ip, result.download_megabytes_per_second, result.average_latency_ms
                );
                self.push_log(format!("Cloudflare 最优 IP：{}", result.ip));
                self.progress = 0.5;
                "CloudFront 准备中".clone_into(&mut self.progress_text);
                "正在优选 CloudFront（逐域名验证）…".clone_into(&mut self.status);
                "优选中…".clone_into(&mut self.cloudfront_result);
                self.push_log("=== 开始 CloudFront 逐域名优选 ===");
            }
            UiMessage::CloudflareDone(None) => {
                "未测到可用 IP".clone_into(&mut self.cloudflare_result);
                self.push_log("Cloudflare 未测到可用 IP，继续 CloudFront。 ");
                self.progress = 0.5;
                "正在优选 CloudFront（逐域名验证）…".clone_into(&mut self.status);
                "优选中…".clone_into(&mut self.cloudfront_result);
            }
            UiMessage::CloudFrontProgress(progress) => {
                self.progress = progress_fraction(0.5 + 0.45 * (progress.percent / 100.0));
                self.progress_text = format!("CloudFront {}", progress.message);
            }
            UiMessage::OptimizationDone(Ok(result)) => {
                self.cloudfront = result.selections;
                self.cloudfront_result = format_cloudfront(&self.cloudfront);
                self.progress = 1.0;
                "测速完成".clone_into(&mut self.progress_text);
                self.busy = false;
                self.cancel = None;
                self.pending_hosts = true;
                "优选完成。请检查结果后点击「写入 hosts」。".clone_into(&mut self.status);
                self.push_log(if result.timed_out {
                    "CloudFront 达到总体期限，已保留截止前的部分结果。"
                } else {
                    "=== 优选完成：可应用成功映射并清理失败域名旧映射 ==="
                });
            }
            UiMessage::OptimizationDone(Err(OptimizationError::Canceled)) => {
                self.busy = false;
                self.cancel = None;
                "操作已取消。".clone_into(&mut self.status);
                "已取消".clone_into(&mut self.progress_text);
                self.push_log("操作已取消。");
            }
            UiMessage::OptimizationDone(Err(_)) => {
                self.busy = false;
                self.cancel = None;
                "优选过程中出错，请查看日志。".clone_into(&mut self.status);
                self.push_log("优选失败：内部网络任务未完成。");
            }
            UiMessage::HostsDone(Ok(outcome)) => {
                self.busy = false;
                self.pending_hosts = false;
                self.status = if outcome.changed {
                    "hosts 已安全更新。".to_owned()
                } else {
                    "hosts 已是目标状态，无需改动。".to_owned()
                };
                self.push_log(self.status.clone());
            }
            UiMessage::HostsDone(Err(message)) | UiMessage::RestoreDone(Err(message)) => {
                self.busy = false;
                message.clone_into(&mut self.status);
                self.push_log(message);
            }
            UiMessage::RestoreDone(Ok(_)) => {
                self.busy = false;
                "已从最近一次备份还原 hosts。".clone_into(&mut self.status);
                self.push_log(self.status.clone());
            }
        }
    }

    fn push_log(&mut self, message: impl Into<String>) {
        self.logs.push_back(message.into());
        while self.logs.len() > MAX_LOG_LINES {
            self.logs.pop_front();
        }
    }

    fn render_confirmation(&mut self, context: &egui::Context) {
        if !self.confirm_write {
            return;
        }
        egui::Window::new("确认写入 hosts")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(context, |ui| {
                ui.label("将把本次成功优选结果写入系统 hosts，并清理失败域名的旧受管映射。");
                ui.label("此操作需要管理员授权，写入前会自动创建备份。");
                ui.horizontal(|ui| {
                    if ui.button("确认写入").clicked() {
                        self.apply_hosts();
                    }
                    if ui.button("取消").clicked() {
                        self.confirm_write = false;
                    }
                });
            });
    }
}

impl eframe::App for LlcBabelApp {
    fn update(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_messages();
        if self.busy {
            context.request_repaint_after(std::time::Duration::from_millis(100));
        }

        egui::TopBottomPanel::top("actions").show(context, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!self.busy, egui::Button::new("开始优选"))
                    .clicked()
                {
                    self.start_optimization();
                }
                if ui
                    .add_enabled(
                        !self.busy && self.pending_hosts,
                        egui::Button::new("写入 hosts"),
                    )
                    .clicked()
                {
                    self.confirm_write = true;
                }
                if ui
                    .add_enabled(!self.busy, egui::Button::new("还原 hosts"))
                    .clicked()
                {
                    self.restore_hosts();
                }
                if self.busy
                    && ui
                        .button(RichText::new("取消").color(Color32::LIGHT_RED))
                        .clicked()
                    && let Some(cancel) = &self.cancel
                {
                    cancel.cancel();
                }
                ui.add(egui::ProgressBar::new(self.progress).desired_width(180.0));
                ui.small(&self.progress_text);
            });
            ui.small("开始优选只进行测速，不会修改 hosts。写入和还原均会单独请求管理员授权。");
            ui.colored_label(
                Color32::LIGHT_RED,
                "若应用后遇到问题，请点击「还原 hosts」恢复最近一次备份。",
            );
            ui.add_space(8.0);
        });

        egui::CentralPanel::default().show(context, |ui| {
            ui.label(RichText::new(&self.status).strong());
            ui.add_space(8.0);
            ui.columns(2, |columns| {
                columns[0].group(|ui| {
                    ui.heading("Cloudflare（下载 CDN）");
                    ui.small("download / downloadcommon / downloadfmod");
                    ui.label(&self.cloudflare_result);
                });
                columns[1].group(|ui| {
                    ui.heading("CloudFront（API）");
                    ui.small("www / notice .limbuscompanyapi.com");
                    ui.label(&self.cloudfront_result);
                });
            });
            ui.add_space(10.0);
            ui.separator();
            ui.label("运行日志");
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    for line in &self.logs {
                        ui.monospace(line);
                    }
                });
        });

        egui::TopBottomPanel::bottom("hosts_path").show(context, |ui| {
            ui.small(format!("hosts: {}", self.hosts_path.display()));
        });
        self.render_confirmation(context);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }
}

fn build_pending_mappings(
    cloudflare_ip: Option<&str>,
    cloudfront: &HashMap<Endpoint, SelectionResult>,
) -> Vec<HostMapping> {
    let mut mappings = Vec::new();
    if let Some(ip) = cloudflare_ip {
        for domain in ManagedTarget::Cloudflare.domains() {
            if let Ok(mapping) = HostMapping::parse(ManagedTarget::Cloudflare, domain.as_str(), ip)
            {
                mappings.push(mapping);
            }
        }
    }
    for endpoint in Endpoint::ALL {
        if let Some(selection) = cloudfront.get(&endpoint)
            && let Ok(mapping) = HostMapping::parse(
                ManagedTarget::CloudFront,
                endpoint.domain(),
                &selection.ip.to_string(),
            )
        {
            mappings.push(mapping);
        }
    }
    mappings
}

fn format_cloudfront(selections: &HashMap<Endpoint, SelectionResult>) -> String {
    Endpoint::ALL
        .iter()
        .map(|endpoint| {
            selections.get(endpoint).map_or_else(
                || format!("{}：回退 DNS", endpoint.label()),
                |selection| {
                    format!(
                        "{}：{}（{:.0} ms）",
                        endpoint.label(),
                        selection.ip,
                        selection.median_latency.as_secs_f64() * 1000.0
                    )
                },
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[allow(clippy::cast_possible_truncation)]
fn progress_fraction(value: f64) -> f32 {
    value.clamp(0.0, 1.0) as f32
}

fn locate_cfst_directory() -> PathBuf {
    let beside_executable = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|parent| parent.join("CFST")));
    if let Some(path) = beside_executable.filter(|path| path.join("cfst.exe").is_file()) {
        return path;
    }
    std::env::current_dir().unwrap_or_default().join("CFST")
}

fn install_chinese_font(context: &egui::Context) {
    let candidates = [
        PathBuf::from(r"C:\Windows\Fonts\msyh.ttc"),
        PathBuf::from(r"C:\Windows\Fonts\simhei.ttf"),
    ];
    let Some(bytes) = candidates.iter().find_map(|path| std::fs::read(path).ok()) else {
        return;
    };
    let mut fonts = FontDefinitions::default();
    fonts
        .font_data
        .insert("llc-cjk".to_owned(), FontData::from_owned(bytes).into());
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .insert(0, "llc-cjk".to_owned());
    }
    context.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::{build_pending_mappings, format_cloudfront};
    use llc_babel_core::probe::Endpoint;
    use llc_babel_core::selector::SelectionResult;
    use std::collections::HashMap;
    use std::net::Ipv4Addr;
    use std::time::Duration;

    fn selection(endpoint: Endpoint, ip: [u8; 4], latency_ms: u64) -> SelectionResult {
        SelectionResult {
            endpoint,
            ip: Ipv4Addr::from(ip),
            median_latency: Duration::from_millis(latency_ms),
            worst_latency: Duration::from_millis(latency_ms + 5),
            success_count: 3,
        }
    }

    #[test]
    fn build_pending_mappings_expands_cloudflare_to_three_domains() {
        let mappings = build_pending_mappings(Some("1.1.1.1"), &HashMap::new());

        assert_eq!(mappings.len(), 3);
        assert_eq!(
            mappings
                .iter()
                .map(llc_babel_core::domain::HostMapping::domain_name)
                .collect::<Vec<_>>(),
            vec![
                "download.limbuscompanycdn.org",
                "downloadcommon.limbuscompanycdn.org",
                "downloadfmod.limbuscompanycdn.org",
            ]
        );
    }

    #[test]
    fn build_pending_mappings_omits_missing_cloudfront_domain() {
        let selections = HashMap::from([(
            Endpoint::Notice,
            selection(Endpoint::Notice, [18, 65, 25, 42], 40),
        )]);

        let mappings = build_pending_mappings(None, &selections);

        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].domain_name(), "notice.limbuscompanyapi.com");
        assert_eq!(mappings[0].ip().to_string(), "18.65.25.42");
    }

    #[test]
    fn two_cloudfront_results_are_formatted_and_mapped_independently() {
        let selections = HashMap::from([
            (
                Endpoint::Api,
                selection(Endpoint::Api, [18, 65, 25, 42], 31),
            ),
            (
                Endpoint::Notice,
                selection(Endpoint::Notice, [3, 167, 227, 5], 47),
            ),
        ]);

        let mappings = build_pending_mappings(None, &selections);
        let display = format_cloudfront(&selections);

        assert_eq!(mappings.len(), 2);
        assert!(display.contains("www：18.65.25.42（31 ms）"));
        assert!(display.contains("notice：3.167.227.5（47 ms）"));
    }
}
