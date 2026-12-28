//! GUI entry point sharing the same core library as the CLI.
use std::collections::{BTreeSet, VecDeque};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;

use eframe::egui;
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use usque_core::vpngate::{ListQuery, LocalProbeProgress, ServerSummary};
use vpn_gate_direct::catalog::Catalogue;
use vpn_gate_direct::{
    DEFAULT_HTTP_ADDR, DEFAULT_SOCKS5_ADDR, Serving, cache_dir, collect_all, probe,
};

const DEFAULT_INFO_PROXY: &str = "http://127.0.0.1:20808";

enum GuiEvent {
    Log(String),
    Status(String),
    Servers(Vec<ServerSummary>),
    Progress(LocalProbeProgress),
    ProbeDone { passed: usize, tested: usize },
    Connected { id: String, ipv4: Ipv4Addr, mtu: u16, http: SocketAddr, socks: SocketAddr },
    Disconnected,
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for path in [
        "C:/Windows/Fonts/msyh.ttc",
        "C:/Windows/Fonts/msyhbd.ttc",
        "C:/Windows/Fonts/simhei.ttf",
        "C:/Windows/Fonts/simsun.ttc",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            let data: egui::FontData = egui::FontData::from_owned(bytes).into();
            fonts
                .families
                .get_mut(&egui::FontFamily::Proportional)
                .unwrap()
                .insert(0, "cjk".to_owned());
            fonts
                .families
                .get_mut(&egui::FontFamily::Monospace)
                .unwrap()
                .insert(0, "cjk".to_owned());
            fonts.font_data.insert("cjk".to_owned(), data.into());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn local_ms(server: &ServerSummary) -> Option<u64> {
    server
        .pool
        .as_ref()
        .and_then(|p| p.local_probe.as_ref())
        .and_then(|r| r.https_ms)
}

struct GuiApp {
    rt: Runtime,
    tx: Sender<GuiEvent>,
    rx: Receiver<GuiEvent>,
    cache: PathBuf,
    catalog: Catalogue,
    info_proxy: String,
    applied_info_proxy: Option<String>,
    tunnel_proxy: String,
    servers: Vec<ServerSummary>,
    countries: Vec<String>,
    country: String,
    verified_only: bool,
    search: String,
    selected: Option<String>,
    target: u32,
    status: String,
    log: VecDeque<String>,
    progress: LocalProbeProgress,
    probe_cancel: Option<CancellationToken>,
    probe_running: bool,
    connect_cancel: Option<CancellationToken>,
    connect_busy: bool,
    http_addr: String,
    socks_addr: String,
    connected: Option<String>,
}

impl GuiApp {
    fn new() -> Self {
        let cache = cache_dir();
        let _ = std::fs::create_dir_all(&cache);
        let info_proxy = DEFAULT_INFO_PROXY.to_owned();
        let applied = Some(info_proxy.clone());
        let catalog = Catalogue::new(&cache, applied.clone());
        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            rt: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
            tx,
            rx,
            cache,
            catalog,
            info_proxy,
            applied_info_proxy: applied,
            tunnel_proxy: String::new(),
            servers: Vec::new(),
            countries: Vec::new(),
            country: "ALL".into(),
            verified_only: false,
            search: String::new(),
            selected: None,
            target: 10,
            status: "就绪".into(),
            log: VecDeque::new(),
            progress: LocalProbeProgress::default(),
            probe_cancel: None,
            probe_running: false,
            connect_cancel: None,
            connect_busy: false,
            http_addr: DEFAULT_HTTP_ADDR.into(),
            socks_addr: DEFAULT_SOCKS5_ADDR.into(),
            connected: None,
        };
        app.push_log(format!("缓存目录: {}", app.cache.display()));
        app.reload_servers();
        app
    }

    fn push_log(&mut self, line: impl Into<String>) {
        self.log.push_back(line.into());
        if self.log.len() > 250 {
            self.log.pop_front();
        }
    }

    fn sync_info_proxy(&mut self) {
        let desired = Some(self.info_proxy.trim().to_owned()).filter(|s| !s.is_empty());
        if desired == self.applied_info_proxy {
            return;
        }
        self.catalog = Catalogue::new(&self.cache, desired.clone());
        self.applied_info_proxy = desired;
        self.push_log(format!("信息代理已更新: {:?}", self.applied_info_proxy));
        self.reload_servers();
    }

    fn reload_servers(&mut self) {
        let catalog = self.catalog.clone();
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            match collect_all(&catalog, &ListQuery::default()) {
                Ok(servers) => {
                    let _ = tx.send(GuiEvent::Servers(servers));
                }
                Err(e) => {
                    let _ = tx.send(GuiEvent::Status(format!("加载目录失败: {e}")));
                }
            }
        });
    }

    fn refresh_catalog(&mut self) {
        self.sync_info_proxy();
        let catalog = self.catalog.clone();
        let tx = self.tx.clone();
        self.status = "正在刷新目录...".into();
        self.rt.spawn(async move {
            match catalog.refresh().await {
                Ok(progress) => {
                    let _ = tx.send(GuiEvent::Log(format!(
                        "refresh: stage={:?} source={:?}",
                        progress.stage, progress.source_url
                    )));
                    let _ = tx.send(GuiEvent::Status("目录刷新完成".into()));
                    match collect_all(&catalog, &ListQuery::default()) {
                        Ok(servers) => {
                            let _ = tx.send(GuiEvent::Servers(servers));
                        }
                        Err(e) => {
                            let _ = tx.send(GuiEvent::Status(format!("加载目录失败: {e}")));
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(GuiEvent::Status(format!("刷新失败: {e:?}")));
                }
            }
        });
    }

    fn start_probe(&mut self) {
        if self.probe_running {
            return;
        }
        self.sync_info_proxy();
        let target = self.target;
        let candidates: Vec<_> = self
            .servers
            .iter()
            .filter(|s| s.unsupported_reason.is_none())
            .filter(|s| self.country == "ALL" || s.country_code.as_deref() == Some(self.country.as_str()))
            .cloned()
            .collect();
        if candidates.is_empty() {
            self.status = "当前筛选下没有可测通的 TCP 节点".into();
            return;
        }
        let catalog = self.catalog.clone();
        let tunnel_proxy = Some(self.tunnel_proxy.trim().to_owned()).filter(|s| !s.is_empty());
        let cancel = CancellationToken::new();
        self.probe_cancel = Some(cancel.clone());
        self.probe_running = true;
        self.status = format!("测通中：目标 {target} 台，候选 {} 台", candidates.len());
        let (progress_tx, mut progress_rx) = watch::channel(LocalProbeProgress::default());
        let tx = self.tx.clone();
        let tx_progress = self.tx.clone();
        self.rt.spawn(async move {
            let reporter = tokio::spawn(async move {
                loop {
                    let p = progress_rx.borrow().clone();
                    let _ = tx_progress.send(GuiEvent::Progress(p.clone()));
                    if matches!(p.stage.as_str(), "complete" | "cancelled" | "failed") {
                        break;
                    }
                    if progress_rx.changed().await.is_err() {
                        break;
                    }
                }
            });
            let tx_sink = tx.clone();
            let sink: probe::ResultSink = std::sync::Arc::new(move |line| {
                let _ = tx_sink.send(GuiEvent::Log(line.to_owned()));
            });
            let run = probe::probe_direct(
                &catalog,
                candidates,
                target,
                &cancel,
                &progress_tx,
                tunnel_proxy,
                Some(sink),
            )
            .await;
            let _ = reporter.await;
            for (server, outcome) in &run.results {
                let _ = catalog.store().record_local_probe(server, outcome);
            }
            let _ = tx.send(GuiEvent::ProbeDone {
                passed: run.passed.len(),
                tested: run.tested,
            });
        });
    }

    fn stop_probe(&mut self) {
        if let Some(cancel) = self.probe_cancel.take() {
            cancel.cancel();
        }
        self.status = "正在取消测通...".into();
    }

    fn start_serve(&mut self) {
        if self.connect_busy || self.connected.is_some() {
            return;
        }
        self.sync_info_proxy();
        let Some(id) = self.selected.clone() else {
            self.status = "请先选择一个节点".into();
            return;
        };
        let Some(server) = self.servers.iter().find(|s| s.id == id).cloned() else {
            self.status = "选中的节点已不在目录中".into();
            return;
        };
        let http_addr: SocketAddr = match self.http_addr.parse() {
            Ok(v) => v,
            Err(_) => {
                self.status = "HTTP 监听地址格式错误".into();
                return;
            }
        };
        let socks_addr: SocketAddr = match self.socks_addr.parse() {
            Ok(v) => v,
            Err(_) => {
                self.status = "SOCKS5 监听地址格式错误".into();
                return;
            }
        };
        let catalog = self.catalog.clone();
        let tunnel_proxy = Some(self.tunnel_proxy.trim().to_owned()).filter(|s| !s.is_empty());
        let cancel = CancellationToken::new();
        self.connect_cancel = Some(cancel.clone());
        self.connect_busy = true;
        self.status = format!("正在连接 {}...", server.ip);
        let tx = self.tx.clone();
        self.rt.spawn(async move {
            let serving = match Serving::start(&catalog, &server, tunnel_proxy, http_addr, socks_addr).await {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(GuiEvent::Log(format!("连接失败: {e}")));
                    let _ = tx.send(GuiEvent::Status(format!("连接失败: {e}")));
                    let _ = tx.send(GuiEvent::Disconnected);
                    return;
                }
            };
            let _ = tx.send(GuiEvent::Connected {
                id: serving.server_id.clone(),
                ipv4: serving.ipv4,
                mtu: serving.mtu,
                http: serving.http_bind,
                socks: serving.socks_bind,
            });
            cancel.cancelled().await;
            serving.shutdown().await;
            let _ = tx.send(GuiEvent::Disconnected);
        });
    }

    fn stop_serve(&mut self) {
        if let Some(cancel) = self.connect_cancel.take() {
            cancel.cancel();
        }
        self.status = "正在断开...".into();
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                GuiEvent::Log(line) => self.push_log(line),
                GuiEvent::Status(status) => self.status = status,
                GuiEvent::Servers(servers) => {
                    let mut countries: BTreeSet<String> = BTreeSet::new();
                    for s in &servers {
                        if let Some(c) = s.country_code.as_deref() {
                            countries.insert(c.to_owned());
                        }
                    }
                    self.countries = countries.into_iter().collect();
                    self.status = format!("目录节点数: {}", servers.len());
                    self.servers = servers;
                }
                GuiEvent::Progress(p) => self.progress = p,
                GuiEvent::ProbeDone { passed, tested } => {
                    self.probe_running = false;
                    self.probe_cancel = None;
                    self.status = format!("测通结束：{passed}/{tested} 台通过");
                    self.reload_servers();
                }
                GuiEvent::Connected { id, ipv4, mtu, http, socks } => {
                    self.connect_busy = false;
                    self.connected = Some(id.clone());
                    self.status = format!("已连接 {id} · 隧道IPv4 {ipv4} · MTU {mtu}");
                    self.push_log(format!("HTTP 代理: {http}  SOCKS5 代理: {socks}"));
                }
                GuiEvent::Disconnected => {
                    self.connect_busy = false;
                    self.connected = None;
                    self.connect_cancel = None;
                    if self.status.starts_with("正在断开") {
                        self.status = "已断开".into();
                    }
                    self.push_log("隧道已断开");
                }
            }
        }
    }
}

impl eframe::App for GuiApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_events();
        ctx.request_repaint_after(Duration::from_millis(300));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::containers::Panel::top("header").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("VPN Gate Direct");
                ui.separator();
                ui.label(&self.status);
                if self.probe_running {
                    ui.spinner();
                    ui.label(format!(
                        "测通 {}/{} 通过 {}",
                        self.progress.tested, self.progress.target, self.progress.passed
                    ));
                }
            });
        });

        egui::containers::Panel::left("controls")
            .default_size(320.0)
            .resizable(true)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.collapsing("网络设置", |ui| {
                    ui.label("信息代理（仅目录与 .ovpn 下载）");
                    ui.text_edit_singleline(&mut self.info_proxy);
                    if ui.button("应用信息代理").clicked() {
                        self.sync_info_proxy();
                    }
                    ui.label("隧道代理（留空 = 直连节点）");
                    ui.text_edit_singleline(&mut self.tunnel_proxy);
                });

                ui.separator();
                if ui.button("刷新目录").clicked() {
                    self.refresh_catalog();
                }
                ui.label(format!("缓存节点: {}", self.servers.len()));

                ui.separator();
                ui.label("筛选");
                ui.horizontal(|ui| {
                    ui.label("国家");
                    egui::ComboBox::from_id_salt("country")
                        .selected_text(&self.country)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.country, "ALL".into(), "ALL");
                            for c in &self.countries {
                                ui.selectable_value(&mut self.country, c.clone(), c.clone());
                            }
                        });
                });
                ui.checkbox(&mut self.verified_only, "只看本机测通通过");
                ui.text_edit_singleline(&mut self.search)
                    .on_hover_text("按节点 ID 或 IP 搜索");

                ui.separator();
                ui.label("本机测通（真实直连 OpenVPN 隧道）");
                ui.horizontal(|ui| {
                    ui.label("目标");
                    egui::ComboBox::from_id_salt("target")
                        .selected_text(format!("{} 台", self.target))
                        .show_ui(ui, |ui| {
                            for t in (10..=100).step_by(10) {
                                ui.selectable_value(&mut self.target, t, format!("{t} 台"));
                            }
                        });
                    if self.probe_running {
                        if ui.button("停止").clicked() {
                            self.stop_probe();
                        }
                    } else if ui.button("开始测通").clicked() {
                        self.start_probe();
                    }
                });
                ui.label(format!(
                    "进度: 已测 {} · 通过 {}/{} · 跳过 {}",
                    self.progress.tested,
                    self.progress.passed,
                    self.progress.target,
                    self.progress.skipped
                ));

                ui.separator();
                ui.label("代理服务");
                ui.horizontal(|ui| {
                    ui.label("HTTP");
                    ui.text_edit_singleline(&mut self.http_addr);
                });
                ui.horizontal(|ui| {
                    ui.label("SOCKS5");
                    ui.text_edit_singleline(&mut self.socks_addr);
                });
                if self.connected.is_some() {
                    if ui.button("断开代理").clicked() {
                        self.stop_serve();
                    }
                } else if ui.button("连接选中节点").clicked() {
                    self.start_serve();
                }
                if let Some(id) = &self.selected {
                    ui.label(format!("选中: {}", &id[..id.len().min(36)]));
                }
            });

        egui::containers::CentralPanel::default().show(ui, |ui| {
            ui.label("节点列表（点击行选中）");
            let rows: Vec<&ServerSummary> = self
                .servers
                .iter()
                .filter(|s| self.country == "ALL" || s.country_code.as_deref() == Some(self.country.as_str()))
                .filter(|s| !self.verified_only || local_ms(s).is_some())
                .filter(|s| {
                    self.search.is_empty()
                        || s.id.contains(&self.search)
                        || s.ip.to_string().contains(&self.search)
                })
                .take(300)
                .collect();
            ui.label(format!("显示 {} / {} 台", rows.len(), self.servers.len()));
            egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Grid::new("nodes")
                    .num_columns(6)
                    .striped(true)
                    .spacing([10.0, 4.0])
                    .show(ui, |ui| {
                        ui.strong("国家");
                        ui.strong("IP");
                        ui.strong("协议");
                        ui.strong("测通(ms)");
                        ui.strong("评分");
                        ui.strong("ID");
                        ui.end_row();
                        for server in rows {
                            let selected = self.selected.as_deref() == Some(server.id.as_str());
                            let is_connected = self.connected.as_deref() == Some(server.id.as_str());
                            let cells = [
                                server.country_code.as_deref().unwrap_or("--").to_owned(),
                                server.ip.to_string(),
                                server.protocol.map(|p| p.as_str().to_owned()).unwrap_or("?".into()),
                                local_ms(server).map(|v| v.to_string()).unwrap_or("-".into()),
                                server.score.map(|v| v.to_string()).unwrap_or("-".into()),
                                format!("{}{}", if is_connected { "● " } else { "" }, &server.id[..server.id.len().min(28)]),
                            ];
                            let mut clicked = false;
                            for cell in &cells {
                                if ui.selectable_label(selected, cell).clicked() {
                                    clicked = true;
                                }
                            }
                            if clicked {
                                self.selected = Some(server.id.clone());
                            }
                            ui.end_row();
                        }
                    });
            });
        });

        egui::containers::Panel::bottom("log")
            .resizable(true)
            .default_size(150.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.strong("日志");
                    if ui.small_button("清空").clicked() {
                        self.log.clear();
                    }
                });
                egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                    for line in &self.log {
                        ui.monospace(line);
                    }
                });
            });
    }
}

fn main() -> Result<(), eframe::Error> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1160.0, 760.0])
            .with_min_inner_size([900.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "VPN Gate Direct",
        options,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            Ok(Box::new(GuiApp::new()))
        }),
    )
}
