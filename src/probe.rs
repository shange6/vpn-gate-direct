//! Stage-two local verification: establish a real direct OpenVPN tunnel and
//! open a TCP connection through it, scheduled by usque-core's run_local_probe.
//!
//! Difference from the original app: no WARP underlay, and no HTTPS 204
//! application-layer check yet (connecting to 1.1.1.1:443 proves the tunnel
//! carries TCP end-to-end, not TLS certificate validation).
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use usque_core::vpngate::{
    LOCAL_PROBE_CONCURRENCY, LOCAL_PROBE_MAX_TESTED, LocalProbeOutcome, LocalProbeProgress,
    LocalProbeRun, Selection, ServerSummary, normalize_local_probe_target, run_local_probe,
};

use crate::catalog::Catalogue;
use crate::tunnel::DirectGate;

const TUNNEL_CHECK_TARGET: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443);

pub type ResultSink = Arc<dyn Fn(&str) + Send + Sync>;

pub async fn probe_direct(
    catalog: &Catalogue,
    candidates: Vec<ServerSummary>,
    requested_target: u32,
    cancel: &CancellationToken,
    progress: &watch::Sender<LocalProbeProgress>,
    tunnel_proxy: Option<String>,
    on_result: Option<ResultSink>,
) -> LocalProbeRun {
    let target = normalize_local_probe_target(requested_target);
    progress.send_replace(LocalProbeProgress {
        stage: "running".into(),
        target,
        total: candidates.len(),
        ..Default::default()
    });

    let seq = Arc::new(AtomicUsize::new(0));
    let run_started = Instant::now();
    run_local_probe(
        candidates,
        LOCAL_PROBE_CONCURRENCY,
        target,
        LOCAL_PROBE_MAX_TESTED,
        cancel,
        progress,
        move |server, probe_cancel| {
            let catalog = catalog.clone();
            let seq = seq.clone();
            let tunnel_proxy = tunnel_proxy.clone();
            let on_result = on_result.clone();
            async move {
                let n = seq.fetch_add(1, Ordering::Relaxed) + 1;
                let started = Instant::now();
                let outcome = async {
                    let selection = Selection {
                        server_id: server.id.clone(),
                        config_sha256: server.config_sha256.clone(),
                    };
                    let (_, profile) = match catalog.profile(&selection, &probe_cancel).await {
                        Ok(resolved) => resolved,
                        Err(_) => return LocalProbeOutcome::failed("config_fetch"),
                    };
                    if profile.protocol.requires_udp() {
                        return LocalProbeOutcome::skipped("udp_not_supported_yet");
                    }
                    let gate = tokio::select! {
                        _ = probe_cancel.cancelled() => return LocalProbeOutcome::skipped("cancelled"),
                        result = DirectGate::connect(profile, tunnel_proxy) => match result {
                            Ok(gate) => gate,
                            Err(_) => return LocalProbeOutcome::failed("openvpn_handshake"),
                        },
                    };
                    let result = tokio::select! {
                        _ = probe_cancel.cancelled() => {
                            gate.shutdown().await;
                            return LocalProbeOutcome::skipped("cancelled");
                        }
                        result = gate.tcp_connect(TUNNEL_CHECK_TARGET, 40_000) => result,
                    };
                    gate.shutdown().await;
                    match result {
                        Ok(_) => LocalProbeOutcome::verified(started.elapsed().as_millis() as u64),
                        Err(_) => LocalProbeOutcome::failed("tunnel_tcp"),
                    }
                }
                .await;
                let elapsed = started.elapsed().as_millis();
                let detail = match &outcome {
                    LocalProbeOutcome::Verified { https_ms } => format!("PASS {https_ms}ms"),
                    LocalProbeOutcome::Failed { stage } => format!("FAIL {stage}"),
                    LocalProbeOutcome::Skipped { reason } => format!("SKIP {reason}"),
                    LocalProbeOutcome::Environment { stage } => format!("ENV {stage}"),
                };
                let line = format!(
                    "RESULT #{n:<4} {detail:<32} {} {} {} elapsed={elapsed}ms total={}ms",
                    server.id,
                    server.ip,
                    server.country_code.as_deref().unwrap_or("--"),
                    run_started.elapsed().as_millis()
                );
                if let Some(sink) = &on_result {
                    sink(&line);
                }
                outcome
            }
        },
    )
    .await
}
