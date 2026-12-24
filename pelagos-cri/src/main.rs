//! Kubernetes CRI gRPC server that delegates to the pelagos container runtime.

pub mod cri {
    #![allow(clippy::all)]
    tonic::include_proto!("runtime.v1");
}

mod backend;
mod cni;
mod cri_metrics;
mod grpc_metrics;
mod image;
mod imgvol;
mod invoke;
mod netns_native;
mod orphan_sweep;
mod podnet;
mod runtime;
mod scope;
mod shim;
mod shimrt;
mod state;
mod streaming;

use clap::Parser;
use image::ImageSvc;
use runtime::RuntimeSvc;
use state::AppState;
use tokio::signal::unix::{signal, SignalKind};
use tokio_stream::wrappers::UnixListenerStream;

#[derive(Parser)]
#[clap(name = "pelagos-cri", about = "CRI gRPC server for pelagos", version)]
struct Args {
    /// Unix socket path to listen on.
    #[clap(long, default_value = "/run/pelagos/cri.sock")]
    socket: String,
    /// Path to the pelagos binary.
    #[clap(long, default_value = "pelagos")]
    pelagos_bin: String,
    /// TCP address for the SPDY streaming server (exec/attach/port-forward).
    #[clap(long, default_value = "127.0.0.1:0")]
    streaming_addr: String,
    /// TCP address for the Prometheus /metrics HTTP endpoint. Loopback-only
    /// by default — this is operational telemetry, not meant to be exposed
    /// beyond the node without an explicit operator choice.
    #[clap(long, default_value = "127.0.0.1:9091")]
    metrics_addr: String,
    /// Shim-backed runtime handler as `NAME=SHIM_BINARY`, e.g.
    /// `kata=/opt/kata/runtime-rs/bin/containerd-shim-kata-v2`. Repeatable. Pods whose
    /// RuntimeClass handler is NAME run through that containerd shim v2
    /// binary; everything else stays native (#574).
    #[clap(long = "shim-handler", multiple_occurrences = true)]
    shim_handlers: Vec<String>,
    /// Image whose rootfs the sandbox (pause) task of shim-backed pods runs
    /// from. Must already be pulled into the local store
    /// (`pelagos image pull`). Empty disables it (no sandbox rootfs).
    #[clap(long, default_value = shimrt::DEFAULT_SANDBOX_IMAGE)]
    shim_sandbox_image: String,
    /// Disable the `/dev/shm` free-space check that refuses a Kata sandbox
    /// whose file-backed guest RAM would not fit (#659).
    #[clap(long)]
    no_shim_shm_guard: bool,
    /// Total guest memory the node may promise to live Kata sandboxes, as a
    /// multiple of the `/dev/shm` size (#664). 1.0 is strict; raise it for
    /// density at the risk of filling `/dev/shm`.
    #[clap(long, default_value_t = 1.0)]
    shim_shm_overcommit: f64,
    /// Release `pelagos-sbx-*` pause units that no sandbox record owns and that
    /// have been active at least this many minutes, with their netns and CNI
    /// endpoint (#692). 0 (default) disables the sweep.
    #[clap(long, default_value_t = 0)]
    orphan_sweep_min_age_mins: u64,
    /// With the sweep enabled, only log what it would release.
    #[clap(long)]
    orphan_sweep_dry_run: bool,
}

/// Parse `NAME=BINARY` pairs; rejects empty or reserved names.
fn parse_shim_handlers(
    raw: &[String],
) -> Result<std::collections::HashMap<String, String>, String> {
    let mut m = std::collections::HashMap::new();
    for r in raw {
        let (name, bin) = r
            .split_once('=')
            .ok_or_else(|| format!("--shim-handler {r:?}: expected NAME=BINARY"))?;
        if name.is_empty() || bin.is_empty() {
            return Err(format!(
                "--shim-handler {r:?}: NAME and BINARY must be non-empty"
            ));
        }
        if name == backend::DEFAULT_HANDLER || name == backend::NATIVE_HANDLER {
            return Err(format!(
                "--shim-handler {r:?}: {name:?} is reserved for the native runtime"
            ));
        }
        if m.insert(name.to_string(), bin.to_string()).is_some() {
            return Err(format!("--shim-handler: duplicate handler {name:?}"));
        }
    }
    Ok(m)
}

/// Scan `/run/pelagos/containers/*/state.json` for containers that were
/// `running` when the previous CRI instance died but whose watcher process is
/// now gone.  Such orphans hold OS resources (bound ports, cgroup quota, netns)
/// that block the next pod restart.
///
/// For each orphan found: send SIGKILL to the container process and log it.
/// Runs synchronously before the gRPC server accepts connections so the kubelet
/// never sees a pod fail to start because of an orphan from the last run (#472).
fn kill_orphaned_containers() {
    #[derive(serde::Deserialize)]
    struct State {
        #[serde(default)]
        status: String,
        #[serde(default)]
        pid: i32,
        #[serde(default)]
        watcher_pid: i32,
    }

    let containers_dir = std::path::Path::new("/run/pelagos/containers");
    let Ok(entries) = std::fs::read_dir(containers_dir) else {
        return;
    };

    for entry in entries.flatten() {
        let state_path = entry.path().join("state.json");
        let Ok(data) = std::fs::read_to_string(&state_path) else {
            continue;
        };
        let Ok(s) = serde_json::from_str::<State>(&data) else {
            continue;
        };
        if s.status != "running" {
            continue;
        }
        // watcher_pid == 0 means either a non-detached container or a very old
        // state.json before this field was added — skip rather than guess.
        if s.watcher_pid <= 0 {
            continue;
        }
        let watcher_alive = unsafe { libc::kill(s.watcher_pid, 0) == 0 };
        if watcher_alive {
            continue;
        }
        // Watcher is dead. Check whether the container process is still running.
        if s.pid <= 0 {
            continue;
        }
        let container_alive = unsafe { libc::kill(s.pid, 0) == 0 };
        if !container_alive {
            continue;
        }
        log::warn!(
            "orphaned container process {} (watcher {} dead) — sending SIGKILL (#472)",
            s.pid,
            s.watcher_pid
        );
        unsafe {
            libc::kill(s.pid, libc::SIGKILL);
        }
    }
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    let args = Args::parse();

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    if let Err(e) = rt.block_on(async_run(args)) {
        log::error!("{}", e);
        std::process::exit(1);
    }
}

async fn async_run(args: Args) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    // Create socket directory
    if let Some(parent) = std::path::Path::new(&args.socket).parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    // Remove stale socket
    if std::path::Path::new(&args.socket).exists() {
        std::fs::remove_file(&args.socket)?;
    }

    // Bind streaming TCP listener before starting anything else so we know the
    // assigned port (when streaming_addr uses port 0).
    let streaming_listener = tokio::net::TcpListener::bind(&args.streaming_addr).await?;
    let streaming_base_url = format!("http://{}", streaming_listener.local_addr()?);
    log::info!("pelagos-cri streaming server on {streaming_base_url}");

    let registry = streaming::new_registry();

    cri_metrics::install(args.metrics_addr.parse()?)?;
    // Warm the image size caches in the background so the first ImageFsInfo is fast (#678).
    image::spawn_cache_warmup();
    cni::start_semaphore_gauge_sampler();

    // Before accepting any kubelet requests, kill container processes that were
    // orphaned by a watcher that died during the previous CRI lifetime (e.g. a
    // pelagos upgrade). If the watcher is gone but the container process is still
    // running, it holds resources (ports, cgroup quota) that the next pod restart
    // needs. PR_SET_PDEATHSIG (set since v0.65.62) prevents NEW orphans; this
    // scan recovers PRE-EXISTING ones (#472).
    kill_orphaned_containers();

    let app_state = AppState::new(args.pelagos_bin.clone());

    // Expose in-memory sandbox/container bookkeeping as gauges so internal
    // state drift (#351/#347's root cause class) is visible as a metric
    // instead of only manifesting downstream as a crash loop (#554).
    app_state.start_tracked_state_gauge_sampler();

    // Periodically reap dead-pause ("phantom") sandboxes so we never keep
    // presenting the kubelet an orphaned, un-operable sandbox to garbage-collect
    // — the path that deleted the host /bin (#347). Without this, a phantom
    // lingers in the live listing until the next restart's reconciliation.
    {
        let reaper_state = app_state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(30));
            loop {
                tick.tick().await;
                reaper_state.reconcile_stale_sandboxes().await;
            }
        });
    }

    // Opt-in sweep of orphan pause units left by earlier reaps (#692).
    if args.orphan_sweep_min_age_mins > 0 {
        let sweep_state = app_state.clone();
        let min_age = std::time::Duration::from_secs(args.orphan_sweep_min_age_mins * 60);
        let dry_run = args.orphan_sweep_dry_run;
        tokio::spawn(async move {
            let mut logged = std::collections::HashSet::new();
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            loop {
                orphan_sweep::sweep(&sweep_state, min_age, dry_run, &mut logged).await;
                tokio::time::sleep(std::time::Duration::from_secs(300)).await;
            }
        });
    }

    // Shim handlers: the events sink + exit tracker exist only when at least
    // one is configured, so native-only nodes are untouched (evented PLEG
    // must not see a stream that omits native transitions).
    let shim_handlers = parse_shim_handlers(&args.shim_handlers)?;
    let shim = if shim_handlers.is_empty() {
        None
    } else {
        let names: Vec<String> = shim_handlers.keys().cloned().collect();
        let mut cfg = shimrt::ShimConfig::system(shim_handlers);
        cfg.sandbox_image = Some(args.shim_sandbox_image.clone()).filter(|s| !s.is_empty());
        if args.no_shim_shm_guard {
            cfg.shm_guard = None;
        } else if let Some(g) = cfg.shm_guard.as_mut() {
            g.overcommit_factor = args.shim_shm_overcommit;
        }
        let rt = shimrt::ShimRuntime::start(cfg).await?;
        log::info!("shim runtime handlers enabled: {names:?}");
        Some(std::sync::Arc::new(rt))
    };

    let shim_for_shutdown = shim.clone();
    let shim_for_streaming = shim.clone();
    let runtime_svc = RuntimeSvc {
        state: app_state.clone(),
        streaming_base_url: streaming_base_url.clone(),
        registry: registry.clone(),
        backends: backend::BackendRegistry::new(args.pelagos_bin.clone())
            .with_shim_handlers(shim.iter().flat_map(|s| s.handler_names())),
        shim_exits: shim.as_ref().map(|s| s.exits.clone()),
        shim,
    };
    let image_svc = ImageSvc {
        state: app_state.clone(),
    };

    // Drop staged image volumes (#616) of containers that no longer exist.
    runtime_svc.cleanup_image_volumes().await;

    // Re-adopt shim-backed pods that survived the restart before serving.
    runtime_svc.readopt_shim().await;

    // Spawn the SPDY streaming server.
    let pelagos_bin = args.pelagos_bin.clone();
    tokio::spawn(streaming::serve(
        streaming_listener,
        registry,
        pelagos_bin,
        shim_for_streaming,
    ));

    let uds = tokio::net::UnixListener::bind(&args.socket)?;
    std::fs::set_permissions(&args.socket, std::fs::Permissions::from_mode(0o660))?;
    log::info!("pelagos-cri listening on {}", args.socket);

    let incoming = UnixListenerStream::new(uds);

    let mut sigterm = signal(SignalKind::terminate())?;

    tonic::transport::Server::builder()
        .layer(grpc_metrics::MetricsLayer)
        .add_service(cri::runtime_service_server::RuntimeServiceServer::new(
            runtime_svc,
        ))
        .add_service(cri::image_service_server::ImageServiceServer::new(
            image_svc,
        ))
        .serve_with_incoming_shutdown(incoming, async move {
            sigterm.recv().await;
            log::info!("received SIGTERM, shutting down");
        })
        .await?;

    if let Some(shim) = shim_for_shutdown {
        shim.shutdown().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_shim_handlers;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn shim_handler_flags_parse_and_validate() {
        let m = parse_shim_handlers(&v(&["kata=/opt/kata/bin/shim", "gv=runsc-shim"])).unwrap();
        assert_eq!(m["kata"], "/opt/kata/bin/shim");
        assert_eq!(m.len(), 2);
        assert!(parse_shim_handlers(&v(&["nokata"])).is_err());
        assert!(parse_shim_handlers(&v(&["=bin"])).is_err());
        assert!(parse_shim_handlers(&v(&["kata="])).is_err());
        assert!(
            parse_shim_handlers(&v(&["pelagos=/x"])).is_err(),
            "reserved"
        );
        assert!(
            parse_shim_handlers(&v(&["k=/a", "k=/b"])).is_err(),
            "duplicate"
        );
        assert!(parse_shim_handlers(&[]).unwrap().is_empty());
    }
}
