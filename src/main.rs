mod catalog;
mod probe;
mod proxy;
mod tunnel;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use usque_core::vpngate::{
    LOCAL_PROBE_TARGET, ListQuery, ListSort, LocalProbeOutcome, LocalProbeProgress, Selection,
    ServerSummary,
};

use crate::proxy::ProxyServer;
use crate::tunnel::DirectGate;

fn cache_dir() -> PathBuf {
    std::env::var_os("VPN_GATE_DIRECT_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let base = std::env::var_os("LOCALAPPDATA")
                .or_else(|| std::env::var_os("XDG_DATA_HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            base.join("vpn-gate-direct")
        })
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

/// The core list API caps one page at 100 rows; walk offsets for full runs.
fn collect_all(
    catalog: &catalog::Catalogue,
    query: &ListQuery,
) -> Result<Vec<ServerSummary>, Box<dyn std::error::Error>> {
    let mut all = Vec::new();
    loop {
        let mut page = query.clone();
        page.offset = all.len();
        page.limit = 100;
        let list = catalog.list(&page)?;
        if list.servers.is_empty() {
            break;
        }
        all.extend(list.servers);
        if all.len() >= list.total {
            break;
        }
    }
    Ok(all)
}

fn print_help() {
    println!("vpn-gate-direct (direct VPN Gate catalogue, local tunnel verification, proxy)");
    println!();
    println!("Usage:");
    println!("  refresh                          Fetch and validate the VPN Gate directory");
    println!("  list [--country CC] [--limit N] [--verified]");
    println!("                                    List supported nodes (--verified: local only)");
    println!("  probe [--target 10..100] [--country CC]");
    println!("                                    Verify nodes with a real direct tunnel");
    println!("  select <server_id>               Export the selected node's OpenVPN config");
    println!("  serve <server_id> [--http ADDR] [--socks5 ADDR]");
    println!("                                    Start HTTP CONNECT and SOCKS5 proxies");
    println!();
    println!("Cache: VPN_GATE_DIRECT_CACHE or %LOCALAPPDATA%/vpn-gate-direct");
    println!("Info HTTP(S) proxy (optional): VPN_GATE_DIRECT_HTTP_PROXY=http://host:port (directory + .ovpn only)");
    println!("Tunnel stays direct; opt-in tunnel proxy: VPN_GATE_DIRECT_TUNNEL_PROXY=http://host:port");
}

async fn run_refresh(catalog: &catalog::Catalogue) -> Result<(), Box<dyn std::error::Error>> {
    let progress = catalog.refresh().await?;
    let list = catalog.list(&ListQuery::default())?;
    println!("stage={:?}", progress.stage);
    println!("source={:?}", progress.source_url);
    println!("nodes={}", list.source_server_count);
    for failure in &progress.failures {
        println!("attempt_failed: {:?} {}", failure.stage, failure.error);
    }
    Ok(())
}

async fn run_list(
    catalog: &catalog::Catalogue,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let verified = has_flag(args, "--verified");
    let limit = flag_value(args, "--limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(30);
    let query = ListQuery {
        country_code: flag_value(args, "--country"),
        limit,
        local_verified_only: verified,
        sort: if verified {
            ListSort::Latency
        } else {
            ListSort::Score
        },
        ..Default::default()
    };
    let list = catalog.list(&query)?;
    println!("total={} shown={}", list.total, list.servers.len());
    for server in &list.servers {
        let protocol = server
            .protocol
            .map(|p| p.as_str())
            .unwrap_or("unknown");
        let local_ms = server
            .pool
            .as_ref()
            .and_then(|p| p.local_probe.as_ref())
            .and_then(|r| r.https_ms);
        println!(
            "{}  {}  {}  {:<12} score={:?} local_ms={:?}",
            server.id,
            server.country_code.as_deref().unwrap_or("--"),
            server.ip,
            protocol,
            server.score,
            local_ms
        );
    }
    Ok(())
}

async fn run_probe(
    catalog: &catalog::Catalogue,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let target = flag_value(args, "--target")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(LOCAL_PROBE_TARGET as u32);
    let query = ListQuery {
        country_code: flag_value(args, "--country"),
        limit: 0,
        local_verified_only: false,
        ..Default::default()
    };
    let candidates: Vec<_> = collect_all(catalog, &query)?
        .into_iter()
        .filter(|s| s.unsupported_reason.is_none())
        .collect();
    println!("candidates={}", candidates.len());

    let (progress_tx, mut progress_rx) = watch::channel(LocalProbeProgress::default());
    let printer = tokio::spawn(async move {
        let started = std::time::Instant::now();
        let mut last_tested = usize::MAX;
        let mut last_passed = usize::MAX;
        let mut last_skipped_bucket = usize::MAX;
        let mut last_stage = String::new();
        loop {
            let p = progress_rx.borrow().clone();
            let skipped_bucket = p.skipped / 50;
            let final_stage = matches!(p.stage.as_str(), "complete" | "cancelled" | "failed");
            if final_stage
                || p.tested != last_tested
                || p.passed != last_passed
                || skipped_bucket != last_skipped_bucket
                || p.stage != last_stage
            {
                println!(
                    "PROGRESS stage={} tested={} passed={}/{} skipped={} elapsed={}s",
                    p.stage,
                    p.tested,
                    p.passed,
                    p.target,
                    p.skipped,
                    started.elapsed().as_secs()
                );
                let _ = std::io::Write::flush(&mut std::io::stdout());
                last_tested = p.tested;
                last_passed = p.passed;
                last_skipped_bucket = skipped_bucket;
                last_stage = p.stage.clone();
            }
            if final_stage {
                break;
            }
            if progress_rx.changed().await.is_err() {
                break;
            }
        }
    });

    let store = catalog.store();
    let run = probe::probe_direct(
        catalog,
        candidates,
        target,
        &CancellationToken::new(),
        &progress_tx,
    )
    .await;
    let _ = printer.await;

    let mut by_stage: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (server, outcome) in &run.results {
        store.record_local_probe(server, outcome)?;
        match outcome {
            LocalProbeOutcome::Verified { https_ms } => {
                println!("PASS {} {} {}ms", server.id, server.ip, https_ms);
            }
            LocalProbeOutcome::Failed { stage } => {
                *by_stage.entry(format!("fail:{stage}")).or_default() += 1;
            }
            LocalProbeOutcome::Skipped { reason } => {
                *by_stage.entry(format!("skip:{reason}")).or_default() += 1;
            }
            LocalProbeOutcome::Environment { stage } => {
                *by_stage.entry(format!("env:{stage}")).or_default() += 1;
            }
        }
    }
    println!(
        "done: tested={} passed={} skipped={} exhausted={}",
        run.tested,
        run.passed.len(),
        run.skipped,
        run.exhausted
    );
    if !by_stage.is_empty() {
        println!(
            "breakdown: {}",
            by_stage
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    Ok(())
}

async fn run_select(
    catalog: &catalog::Catalogue,
    cache: &Path,
    server_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let all = collect_all(catalog, &ListQuery::default())?;
    let Some(server) = all.iter().find(|s| s.id == server_id) else {
        println!("server not found: {server_id}");
        return Ok(());
    };
    let selection = Selection {
        server_id: server.id.clone(),
        config_sha256: server.config_sha256.clone(),
    };
    let (summary, profile) = catalog
        .profile(&selection, &CancellationToken::new())
        .await?;
    let out = cache.join("selected.ovpn");
    std::fs::write(&out, profile.content())?;
    println!("selected: {} {} {:?}", summary.id, summary.ip, profile.protocol);
    println!("remote={}", profile.remote);
    println!("config={}", out.display());
    Ok(())
}

async fn run_serve(
    catalog: &catalog::Catalogue,
    args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(id) = args.get(2) else {
        print_help();
        return Ok(());
    };
    let all = collect_all(catalog, &ListQuery::default())?;
    let Some(server) = all.iter().find(|s| s.id == *id) else {
        println!("server not found: {id}");
        return Ok(());
    };
    let selection = Selection {
        server_id: server.id.clone(),
        config_sha256: server.config_sha256.clone(),
    };
    let (_, profile) = catalog
        .profile(&selection, &CancellationToken::new())
        .await?;
    let gate = Arc::new(DirectGate::connect(profile).await?);
    println!(
        "connected: {} {} ipv4={} mtu={} dns={:?}",
        server.id, server.ip, gate.ipv4, gate.mtu, gate.dns
    );

    let http_addr = flag_value(args, "--http")
        .unwrap_or_else(|| "127.0.0.1:10809".into())
        .parse()?;
    let socks_addr = flag_value(args, "--socks5")
        .unwrap_or_else(|| "127.0.0.1:10808".into())
        .parse()?;
    let cancel = CancellationToken::new();
    let http = ProxyServer::start(http_addr, gate.clone(), cancel.clone()).await?;
    let socks = ProxyServer::start(socks_addr, gate.clone(), cancel.clone()).await?;
    println!("http proxy: {}", http.bind);
    println!("socks5 proxy: {}", socks.bind);
    println!("note: target hostnames are resolved locally (DNS not tunneled yet)");
    println!("press Ctrl+C to stop");

    tokio::signal::ctrl_c().await?;
    http.shutdown().await;
    socks.shutdown().await;
    gate.shutdown().await;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let command = args.get(1).map(String::as_str).unwrap_or("help");
    let cache = cache_dir();
    std::fs::create_dir_all(&cache)?;
    let catalog = catalog::Catalogue::new(&cache);

    match command {
        "refresh" => run_refresh(&catalog).await?,
        "list" => run_list(&catalog, &args).await?,
        "probe" => run_probe(&catalog, &args).await?,
        "select" => {
            let Some(id) = args.get(2) else {
                print_help();
                return Ok(());
            };
            run_select(&catalog, &cache, id).await?;
        }
        "serve" => run_serve(&catalog, &args).await?,
        _ => print_help(),
    }
    Ok(())
}
