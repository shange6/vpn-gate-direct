//! Stage-two local verification: establish a real direct OpenVPN tunnel and
//! open a TCP connection through it, scheduled by usque-core's run_local_probe.
//!
//! Difference from the original app: no WARP underlay, and no HTTPS 204
//! application-layer check yet (connecting to 1.1.1.1:443 proves the tunnel
//! carries TCP end-to-end, not TLS certificate validation).
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Instant;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use usque_core::vpngate::{
    CatalogueStore, LOCAL_PROBE_CONCURRENCY, LOCAL_PROBE_MAX_TESTED, LocalProbeOutcome,
    LocalProbeProgress, LocalProbeRun, Selection, ServerSummary, normalize_local_probe_target,
    run_local_probe,
};

use crate::tunnel::DirectGate;

const TUNNEL_CHECK_TARGET: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443);

pub async fn probe_direct(
    store: &CatalogueStore,
    candidates: Vec<ServerSummary>,
    requested_target: u32,
    cancel: &CancellationToken,
    progress: &watch::Sender<LocalProbeProgress>,
) -> LocalProbeRun {
    let target = normalize_local_probe_target(requested_target);
    progress.send_replace(LocalProbeProgress {
        stage: "running".into(),
        target,
        total: candidates.len(),
        ..Default::default()
    });

    let store = store.clone();
    run_local_probe(
        candidates,
        LOCAL_PROBE_CONCURRENCY,
        target,
        LOCAL_PROBE_MAX_TESTED,
        cancel,
        progress,
        move |server, probe_cancel| {
            let store = store.clone();
            async move {
                let selection = Selection {
                    server_id: server.id.clone(),
                    config_sha256: server.config_sha256.clone(),
                };
                let Ok((_, profile)) = store.load_selection(&selection) else {
                    return LocalProbeOutcome::skipped("unsupported");
                };
                if profile.protocol.requires_udp() {
                    return LocalProbeOutcome::skipped("udp_not_supported_yet");
                }
                let started = Instant::now();
                let gate = tokio::select! {
                    _ = probe_cancel.cancelled() => return LocalProbeOutcome::skipped("cancelled"),
                    result = DirectGate::connect(&store, &selection) => match result {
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
        },
    )
    .await
}
