//! `pelagos run` — create and start a container.

use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicI32, Ordering};

/// PID of the container process being watched.  Written once after spawn,
/// read by the watcher's SIGTERM/SIGINT handler to forward the signal.
static WATCHER_CONTAINER_PID: AtomicI32 = AtomicI32::new(0);

/// Signal handler installed in the watcher process.
///
/// Forwards the received signal to the container process so that the normal
/// teardown path (`child.wait()` → `teardown_resources()`) runs.  This
/// ensures that `kill <watcher_pid>` triggers clean resource removal rather
/// than leaving dangling veths and nftables rules.
///
/// # Safety
/// Only async-signal-safe operations: `AtomicI32::load` + `libc::kill`.
#[allow(dead_code)] // used via FFI in watcher child's signal() call
extern "C" fn watcher_forward_signal(signum: libc::c_int) {
    let pid = WATCHER_CONTAINER_PID.load(Ordering::Relaxed);
    if pid > 0 {
        unsafe { libc::kill(pid, signum) };
    }
}

use super::{
    check_liveness, container_dir, containers_dir, generate_name, home_dir_in_layers,
    parse_capability, parse_cpus, parse_memory, parse_ulimit, parse_user_in_layers,
    parse_user_in_rootfs, rootfs_path, write_state, ContainerState, ContainerStatus, HealthConfig,
    HealthStatus, SpawnConfig,
};
use pelagos::container::{self, Capability, Command, Namespace, Stdio, Volume};
use pelagos::network::NetworkMode;
use pelagos::wasm::WasmRuntime;
use std::io::{self, Read, Write};
use std::path::PathBuf;

#[derive(Debug, clap::Args)]
#[clap(trailing_var_arg = true)]
pub struct RunArgs {
    /// Container name (auto-generated if omitted: pelagos-1, pelagos-2, …)
    #[clap(long)]
    pub name: Option<String>,

    /// Run in the background; print container name and exit
    #[clap(long, short = 'd')]
    pub detach: bool,

    /// Automatically remove the container when it exits
    #[clap(long)]
    pub rm: bool,

    /// Allocate a PTY for interactive use (incompatible with --detach)
    #[clap(long, short = 'i')]
    pub interactive: bool,

    /// Allocate a PTY — accepted for Docker CLI compatibility (`-it`), equivalent to `-i`.
    /// Pelagos has no "stdin without PTY" mode; `-t` is a no-op alias. (pelagos#149)
    #[clap(long = "tty", short = 't')]
    pub tty: bool,

    /// Keep the container's stdin open on a persistent FIFO (`--detach` only) so a
    /// later `attach` can deliver input to the running process. Without it a
    /// detached container's stdin is /dev/null. Used by the CRI runtime for
    /// containers created with `stdin: true`.
    #[clap(long = "stdin")]
    pub stdin: bool,

    /// Network mode (repeatable for multi-network): none, loopback, bridge, pasta, or named
    /// First value is primary; additional values attach secondary bridge interfaces.
    #[clap(long)]
    pub network: Vec<String>,

    /// Join an existing pod sandbox (shared net/IPC/UTS namespaces)
    #[clap(long)]
    pub sandbox: Option<String>,

    /// TCP port forward HOST:CONTAINER (repeatable; requires bridge/pasta)
    #[clap(long = "publish", short = 'p')]
    pub publish: Vec<String>,

    /// Enable MASQUERADE NAT (implied when bridge is selected; kept for explicit use)
    #[clap(long)]
    pub nat: bool,

    /// Suppress the NAT masquerade rule when bridge is selected (e.g. for routed prefixes)
    #[clap(long = "no-nat")]
    pub no_nat: bool,

    /// DNS server (repeatable; requires bridge/pasta)
    #[clap(long)]
    pub dns: Vec<String>,

    /// DNS search domain (repeatable)
    #[clap(long = "dns-search", value_name = "DOMAIN")]
    pub dns_search: Vec<String>,

    /// DNS option (repeatable; e.g. ndots:5)
    #[clap(long = "dns-option", value_name = "OPTION")]
    pub dns_option: Vec<String>,

    /// Named volume or bind mount: NAME:/path or /host:/container
    #[clap(long = "volume", short = 'v')]
    pub volume: Vec<String>,

    /// Read-write bind mount /host:/container (repeatable)
    #[clap(long = "bind")]
    pub bind: Vec<String>,

    /// Read-only bind mount /host:/container (repeatable)
    #[clap(long = "bind-ro")]
    pub bind_ro: Vec<String>,

    /// Expose a host device inside the container, OR request a CDI
    /// (Container Device Interface) device.
    ///
    /// Host device form: /host/path[:/container/path] — the host file is
    /// stat'd to obtain device type, major/minor, and mode. container_path
    /// defaults to host_path when omitted.
    ///
    /// CDI form (any value not starting with '/'): a fully-qualified CDI
    /// device name, e.g. `nvidia.com/gpu=0` or `nvidia.com/gpu=all`.
    /// Resolved against CDI spec files in /etc/cdi and /var/run/cdi
    /// (nvidia-ctk cdi generate writes these); the resulting device nodes,
    /// mounts, and env vars are merged into the container. (repeatable)
    #[clap(long = "device")]
    pub device: Vec<String>,

    /// tmpfs mount `/path[:options]` (repeatable)
    #[clap(long = "tmpfs")]
    pub tmpfs: Vec<String>,

    /// Make rootfs read-only
    #[clap(long = "read-only")]
    pub read_only: bool,

    /// Put the container's overlay scratch (writable layer) on the RAM-backed
    /// tmpfs instead of the disk default. Fast + auto-freed, but RAM-capped —
    /// use only for small, short-lived, write-light containers.
    #[clap(long = "overlay-tmpfs")]
    pub overlay_tmpfs: bool,

    /// Environment variable KEY=VALUE (repeatable)
    #[clap(long = "env", short = 'e')]
    pub env: Vec<String>,

    /// Load environment from file (KEY=VALUE lines)
    #[clap(long = "env-file")]
    pub env_file: Option<PathBuf>,

    /// Working directory inside the container
    #[clap(long = "workdir", short = 'w')]
    pub workdir: Option<String>,

    /// `UID[:GID]` to run as (e.g. 1000 or 1000:1000)
    #[clap(long = "user", short = 'u')]
    pub user: Option<String>,

    /// Hostname inside the container
    #[clap(long)]
    pub hostname: Option<String>,

    /// Memory limit (e.g. 256m, 1g)
    #[clap(long)]
    pub memory: Option<String>,

    /// CPU quota (e.g. 0.5 = 50%)
    #[clap(long)]
    pub cpus: Option<String>,

    /// CPU shares / weight
    #[clap(long = "cpu-shares")]
    pub cpu_shares: Option<u64>,

    /// Maximum number of processes
    #[clap(long = "pids-limit")]
    pub pids_limit: Option<u64>,

    /// CPUs this container may use (cpuset string, e.g. "0-3,6")
    #[clap(long = "cpuset-cpus", value_name = "CPUS")]
    pub cpuset_cpus: Option<String>,

    /// Memory nodes this container may use (cpuset string, e.g. "0-1")
    #[clap(long = "cpuset-mems", value_name = "MEMS")]
    pub cpuset_mems: Option<String>,

    /// rlimit RESOURCE=SOFT:HARD (repeatable)
    #[clap(long = "ulimit")]
    pub ulimit: Vec<String>,

    /// Capability to drop from the default set: ALL or a capability name (repeatable)
    #[clap(long = "cap-drop")]
    pub cap_drop: Vec<String>,

    /// Capability to add on top of the default set (repeatable)
    #[clap(long = "cap-add")]
    pub cap_add: Vec<String>,

    /// Security options: seccomp=default|minimal|iouring|none, no-new-privileges
    #[clap(long = "security-opt")]
    pub security_opt: Vec<String>,

    /// AppArmor profile to apply at container exec time (e.g. "pelagos-container")
    #[clap(long = "apparmor-profile", value_name = "PROFILE")]
    pub apparmor_profile: Option<String>,

    /// OOM score adjustment written to /proc/<pid>/oom_score_adj (-1000 to 1000)
    #[clap(
        long = "oom-score-adj",
        value_name = "SCORE",
        allow_hyphen_values = true
    )]
    pub oom_score_adj: Option<i32>,

    /// Combined memory+swap limit in bytes (0 = same as --memory, -1 = unlimited swap)
    #[clap(long = "memory-swap", value_name = "BYTES", allow_hyphen_values = true)]
    pub memory_swap: Option<i64>,

    /// HugePage limit: SIZE=BYTES (e.g. "2MB=1073741824", repeatable)
    #[clap(long = "hugepage-limit", value_name = "SIZE=BYTES")]
    pub hugepage_limit: Vec<String>,

    /// SELinux process label to apply at container exec time
    /// (e.g. "system_u:system_r:container_t:s0")
    #[clap(long = "selinux-label", value_name = "LABEL")]
    pub selinux_label: Option<String>,

    /// Link to another container for /etc/hosts name resolution (repeatable).
    /// Format: NAME or NAME:ALIAS
    #[clap(long = "link")]
    pub link: Vec<String>,

    /// Kernel parameter KEY=VALUE (repeatable)
    #[clap(long = "sysctl")]
    pub sysctl: Vec<String>,

    /// Path to mask inside the container (repeatable)
    #[clap(long = "masked-path")]
    pub masked_path: Vec<String>,

    /// DNS backend: builtin (default) or dnsmasq
    #[clap(long = "dns-backend", value_name = "BACKEND")]
    pub dns_backend: Option<String>,

    /// Label KEY=VALUE (repeatable; stored in state.json and filterable via pelagos ps --filter)
    #[clap(long = "label", short = 'l')]
    pub label: Vec<String>,

    /// Attach to a container stream (STDOUT or STDERR; repeatable).
    /// When combined with --detach, streams the container's output to the caller
    /// while the container runs in the background.
    #[clap(long = "attach", short = 'a', value_name = "STREAM")]
    pub attach: Vec<String>,

    /// Forward signals to the container process (accepted for Docker CLI compatibility; ignored)
    #[clap(long = "sig-proxy", value_name = "BOOL", hide = true)]
    pub sig_proxy: Option<String>,

    /// Additional supplemental GIDs to add to the container process (repeatable).
    /// Accepts numeric GIDs only.
    #[clap(long = "group-add", value_name = "GID")]
    pub group_add: Vec<u64>,

    /// Explicit cgroup path for the container (relative to /sys/fs/cgroup).
    /// Used by pelagos-cri to place containers in the kubelet-assigned kubepods
    /// hierarchy (e.g. kubepods/besteffort/pod<uid>/<container-id>).
    #[clap(long = "cgroup-path", value_name = "PATH")]
    pub cgroup_path: Option<String>,

    /// Run in the host PID namespace instead of an isolated one (hostPID: true).
    /// Used by pelagos-cri when namespace_options.pid == NODE (2) so that the
    /// SPIRE agent can attest workloads via SO_PEERCRED.
    #[clap(long = "no-pid-ns")]
    pub no_pid_ns: bool,

    /// Run in the host IPC namespace instead of an isolated one (hostIPC: true).
    /// Used by pelagos-cri when namespace_options.ipc == NODE (2).
    #[clap(long = "no-ipc-ns")]
    pub no_ipc_ns: bool,

    /// Run in privileged mode: all capabilities, no seccomp filtering, /sys mounted RW.
    /// Matches Kubernetes securityContext.privileged = true.
    #[clap(long)]
    pub privileged: bool,

    /// Signal to send when stopping the container (default: SIGTERM).
    /// Accepts signal names (SIGTERM, SIGQUIT, SIGINT) or numbers (15, 3, 2).
    #[clap(long = "stop-signal", value_name = "SIGNAL")]
    pub stop_signal: Option<String>,

    /// Use a local rootfs instead of an OCI image (advanced)
    #[clap(long)]
    pub rootfs: Option<String>,

    /// Pre-existing overlay upper dir from a previous container run.
    /// Not a CLI flag — set programmatically by `pelagos start` to reuse the
    /// persisted writable layer.
    #[clap(skip)]
    pub upper_dir: Option<PathBuf>,

    /// Apply the default masked-path set unconditionally. Not a CLI flag —
    /// set programmatically by `pelagos start` from a compose-derived
    /// `SpawnConfig` to preserve `pelagos compose up`'s always-on hardening
    /// baseline across restart (#549).
    #[clap(skip)]
    pub masked_paths_default: bool,

    /// Override the subnet used when bootstrapping pelagos0 for the first time.
    /// Has no effect once pelagos0 already exists.  Use CIDR notation,
    /// e.g. `10.88.0.0/24`.
    #[clap(long = "default-subnet", value_name = "CIDR")]
    pub default_subnet: Option<String>,

    /// Image reference (or command when using --rootfs): IMAGE [COMMAND [ARGS...]]
    #[clap(multiple_values = true)]
    pub args: Vec<String>,
}

pub fn cmd_run(mut args: RunArgs) -> Result<(), Box<dyn std::error::Error>> {
    // -t/--tty is a no-op alias for -i/--interactive (pelagos#149).
    if args.tty {
        args.interactive = true;
    }
    if args.detach && args.interactive {
        return Err("--detach and --interactive are mutually exclusive".into());
    }

    // Set DNS backend env var before any DNS calls so active_backend() picks it up.
    if let Some(ref backend) = args.dns_backend {
        // SAFETY: called early in single-threaded CLI startup, before spawning threads.
        unsafe { std::env::set_var("PELAGOS_DNS_BACKEND", backend) };
    }

    // Bootstrap pelagos0 with the configured (or CLI-overridden) default subnet.
    // This is a no-op when the network already exists on disk.
    {
        let cfg = pelagos::config::PelagosConfig::load();
        let subnet = if let Some(ref cidr) = args.default_subnet {
            pelagos::network::Ipv4Net::from_cidr(cidr)
                .map_err(|e| format!("--default-subnet '{}': {}", cidr, e))?
        } else {
            cfg.network.default_subnet_parsed()
        };
        let _ = pelagos::network::bootstrap_default_network(Some(&subnet));
    }

    // Parse network mode early (no filesystem access) so the rootless guard can fire
    // before we touch the state directory.
    let port_forwards = parse_port_forwards(&args.publish)?;
    let network_mode = if !args.network.is_empty() {
        // Explicit --network: always respect it.
        parse_network_mode(args.network.first().unwrap())?
    } else if !port_forwards.is_empty() || args.nat {
        // -p / --nat implies bridge: port forwarding and NAT only work with a kernel
        // bridge (veth + nftables).  Auto-select it so the user doesn't have to know
        // the backend difference.  If rootless, fail now with actionable advice.
        if pelagos::paths::is_rootless() {
            eprintln!(
                "pelagos: port forwarding and NAT require root (CAP_NET_ADMIN / nftables).\n\
                 Run with sudo."
            );
            std::process::exit(1);
        }
        NetworkMode::Bridge
    } else {
        // No network-specific flags: pasta gives full internet (IPv4+IPv6) without
        // kernel forwarding or NAT66 — safe on T-Mobile/home WiFi (no SLAAC breakage).
        if pelagos::network::is_pasta_available() {
            NetworkMode::Pasta
        } else {
            eprintln!(
                "pelagos: pasta not found — using loopback (no internet). \
                 Install pasta for full networking."
            );
            NetworkMode::Loopback
        }
    };
    let additional_networks: Vec<String> = args.network.iter().skip(1).cloned().collect();

    // Resolved once here so register_dns (below) and with_dns() inside
    // apply_cli_options use the same upstream list (#552).
    let dns_upstream = effective_dns(&args, &network_mode);

    // Guard against an explicit --network bridge/--nat from a rootless user.
    // (The -p auto-bridge path above already handled the rootless+ports case.)
    if let Some(msg) =
        super::check_rootless_bridge(pelagos::paths::is_rootless(), &network_mode, args.nat)
    {
        eprintln!("{}", msg);
        std::process::exit(1);
    }

    // Warn if the user explicitly chose pasta but also requested port forwarding —
    // the ports will be silently inoperative.
    if matches!(network_mode, NetworkMode::Pasta) && !port_forwards.is_empty() {
        eprintln!(
            "pelagos: warning: --network pasta does not support host port forwarding (-p).\n\
             Use --network bridge (with root) to expose ports on the host."
        );
    }

    // Generate container name
    let name = match args.name {
        Some(ref n) => n.clone(),
        None => generate_name()?,
    };

    // Validate name is not already in use
    if container_dir(&name).exists() {
        let state = super::read_state(&name).ok();
        if let Some(s) = state {
            if s.status == ContainerStatus::Running && check_liveness(s.pid) {
                return Err(format!("container '{}' already exists and is running", name).into());
            }
        }
    }

    // Validate additional networks exist.
    for net_name in &additional_networks {
        let config = pelagos::paths::network_config_dir(net_name).join("config.json");
        if !config.exists() {
            return Err(format!(
                "additional network '{}' not found — create it first: pelagos network create {} --subnet CIDR",
                net_name, net_name
            ).into());
        }
    }

    // Branch: --rootfs (local rootfs) vs positional args (OCI image, default).
    let (rootfs_label, exe_and_args, cmd, health_config) =
        if let Some(ref rootfs_name) = args.rootfs {
            let exe_and_args: Vec<String> = if args.args.is_empty() {
                vec!["/bin/sh".to_string()]
            } else {
                args.args.clone()
            };
            let rootfs_dir = rootfs_path(rootfs_name)?;
            let cmd = build_command(
                &args,
                &rootfs_dir,
                &exe_and_args,
                &port_forwards,
                network_mode,
                &additional_networks,
                &name,
            )?;
            (rootfs_name.clone(), exe_and_args, cmd, None)
        } else {
            if args.args.is_empty() {
                return Err("an image name is required".into());
            }
            let image_ref = &args.args[0];
            let cmd_args: Vec<String> = args.args[1..].to_vec();
            build_image_run(
                &args,
                image_ref,
                &cmd_args,
                &port_forwards,
                network_mode,
                &additional_networks,
                &name,
            )?
        };

    let labels = parse_labels(&args.label);
    let spawn_config = build_spawn_config(&args, &rootfs_label, &exe_and_args);
    let attach_stdout = args.attach.iter().any(|s| s.eq_ignore_ascii_case("stdout"));
    let attach_stderr = args.attach.iter().any(|s| s.eq_ignore_ascii_case("stderr"));

    // For non-ephemeral containers, set up a persistent overlay upper dir in the
    // container state directory so the writable layer survives stop/start cycles.
    // --rm containers stay ephemeral (auto-created in runtime_dir as before).
    let (cmd, persistent_upper) = if args.rm {
        (cmd, None)
    } else {
        prepare_persistent_upper(&name, cmd, args.upper_dir.as_deref())?
    };

    if args.detach {
        run_detached(DetachedArgs {
            name,
            rootfs: rootfs_label,
            command: exe_and_args,
            cmd,
            health_config,
            spawn_config: Some(spawn_config),
            labels,
            attach_stdout,
            attach_stderr,
            upper_dir: persistent_upper,
            keep_stdin: args.stdin,
            dns_upstream,
        })
    } else if args.interactive {
        run_interactive(
            name,
            rootfs_label,
            exe_and_args,
            cmd,
            args.rm,
            Some(spawn_config),
            labels,
            persistent_upper,
            dns_upstream,
        )
    } else {
        run_foreground(
            name,
            rootfs_label,
            exe_and_args,
            cmd,
            args.rm,
            Some(spawn_config),
            labels,
            persistent_upper,
            dns_upstream,
        )
    }
}

/// Parse "KEY=VALUE" label strings into a HashMap.
fn parse_labels(label_args: &[String]) -> std::collections::HashMap<String, String> {
    label_args
        .iter()
        .filter_map(|s| {
            let (k, v) = s.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

/// Capture RunArgs fields into a SpawnConfig for container restart.
fn build_spawn_config(args: &RunArgs, rootfs_label: &str, exe_and_args: &[String]) -> SpawnConfig {
    // image is None for --rootfs containers; otherwise it's the normalized image reference.
    let image = if args.rootfs.is_none() && !args.args.is_empty() {
        Some(rootfs_label.to_string())
    } else {
        None
    };
    SpawnConfig {
        image,
        exe: exe_and_args.first().cloned().unwrap_or_default(),
        args: exe_and_args.get(1..).unwrap_or(&[]).to_vec(),
        env: args.env.clone(),
        bind: args.bind.clone(),
        bind_ro: args.bind_ro.clone(),
        volume: args.volume.clone(),
        network: args.network.clone(),
        publish: args.publish.clone(),
        dns: args.dns.clone(),
        dns_search: args.dns_search.clone(),
        dns_options: args.dns_option.clone(),
        working_dir: args.workdir.clone(),
        user: args.user.clone(),
        hostname: args.hostname.clone(),
        cap_drop: args.cap_drop.clone(),
        cap_add: args.cap_add.clone(),
        security_opt: args.security_opt.clone(),
        read_only: args.read_only,
        rm: args.rm,
        nat: args.nat,
        no_nat: args.no_nat,
        labels: args.label.clone(),
        tmpfs: args.tmpfs.clone(),
        device: args.device.clone(),
        no_pid_ns: args.no_pid_ns,
        no_ipc_ns: args.no_ipc_ns,
        privileged: args.privileged,
        stop_signal: args.stop_signal.clone(),
        masked_paths_default: args.masked_paths_default,
        cpuset_cpus: args.cpuset_cpus.clone(),
        cpuset_mems: args.cpuset_mems.clone(),
    }
}

/// (rootfs_label, exe_and_args, Command, health_config)
type ImageRunResult = (String, Vec<String>, Command, Option<HealthConfig>);

/// Build a Command from a pulled OCI image.
fn build_image_run(
    args: &RunArgs,
    image_ref: &str,
    cmd_args: &[String],
    port_forwards: &[(u16, u16, pelagos::network::PortProto)],
    network_mode: NetworkMode,
    additional_networks: &[String],
    container_name: &str,
) -> Result<ImageRunResult, Box<dyn std::error::Error>> {
    use pelagos::image;

    // Resolve the image reference: load_image already tries <ref>:latest for
    // bare refs, so fall back directly to the normalised registry form.
    // If neither succeeds, auto-pull then retry (Docker-compatible behaviour).
    let (full_ref, manifest) = if let Ok(m) = image::load_image(image_ref) {
        (image_ref.to_string(), m)
    } else {
        let normalised = normalise_image_reference(image_ref);
        if image::load_image(&normalised).is_err() {
            // Image not found locally — attempt an implicit pull.
            eprintln!("Unable to find image '{}' locally", image_ref);
            super::image::cmd_image_pull(image_ref, None, None, false, false).map_err(|e| {
                let msg = e.to_string();
                if msg.contains("Permission denied") || msg.contains("os error 13") {
                    format!(
                        "pull failed: {}\nhint: the pelagos image store requires write access.\n\
                         Run 'sudo scripts/setup.sh' once, then add yourself to the group:\n\
                         \tsudo usermod -aG pelagos $USER\n\
                         Then log out and back in (or run 'newgrp pelagos' in this shell).",
                        msg
                    )
                } else {
                    format!("pull failed: {}", msg)
                }
            })?;
        }
        // Retry after pull (or if the normalised ref was already present).
        let m = image::load_image(image_ref)
            .or_else(|_| image::load_image(&normalised))
            .map_err(|e| format!("image '{}' not found locally: {}", image_ref, e))?;
        (normalised, m)
    };

    // --- Wasm image fast-path ---
    // If every layer is a Wasm blob, skip overlayfs/namespaces and run via
    // the system Wasm runtime (wasmtime / wasmedge).
    if manifest.is_wasm_image() {
        let wasm_path = manifest
            .wasm_module_path()
            .ok_or("Wasm image has no module.wasm layer — re-pull the image")?;
        let exe_and_args: Vec<String> = if !cmd_args.is_empty() {
            cmd_args.to_vec()
        } else {
            // Default WASI argv[0] is the wasm path itself.
            vec![wasm_path.to_string_lossy().into_owned()]
        };
        let wasm_str = wasm_path.to_string_lossy().into_owned();
        let extra_args = &exe_and_args[1..];

        let mut cmd = Command::new(&wasm_str)
            .args(extra_args)
            .with_wasm_runtime(WasmRuntime::Auto);

        // Pass image env vars as WASI env.
        for env_str in &manifest.config.env {
            if let Some((k, v)) = env_str.split_once('=') {
                cmd = cmd.with_wasi_env(k, v);
            }
        }

        // Extra WASI CLI env vars.
        for env_str in &args.env {
            if let Some((k, v)) = env_str.split_once('=') {
                cmd = cmd.with_wasi_env(k, v);
            }
        }

        // Bind-mount requested dirs become WASI preopened dirs (host→guest mapping).
        for bind_str in &args.bind {
            if let Some((host, guest)) = bind_str.split_once(':') {
                cmd = cmd.with_wasi_preopened_dir_mapped(host, guest);
            }
        }

        let health_config = manifest.config.healthcheck.clone();
        return Ok((full_ref, exe_and_args, cmd, health_config));
    }

    // Resolve layer directories (top-first for overlayfs).
    let layers = image::layer_dirs(&manifest);
    if layers.is_empty() {
        return Err("image has no layers".into());
    }
    let layer_dirs = layers.clone();

    // Determine the command: CLI args override image Entrypoint+Cmd.
    let exe_and_args = if !cmd_args.is_empty() {
        cmd_args.to_vec()
    } else {
        let mut cmd_vec = manifest.config.entrypoint.clone();
        cmd_vec.extend(manifest.config.cmd.clone());
        if cmd_vec.is_empty() {
            vec!["/bin/sh".to_string()]
        } else {
            cmd_vec
        }
    };

    let exe = &exe_and_args[0];
    let rest = &exe_and_args[1..];

    let pid_ns = if args.no_pid_ns {
        Namespace::empty()
    } else {
        Namespace::PID
    };
    let ipc_ns = if args.no_ipc_ns {
        Namespace::empty()
    } else {
        Namespace::IPC
    };
    let mut cmd = Command::new(exe)
        .args(rest)
        .with_image_layers(layers)
        // Add UTS (hostname isolation) + PID + IPC namespaces.  Use add_namespaces so
        // we OR into the flags already set by with_image_layers (MOUNT) rather
        // than replacing them.
        .add_namespaces(Namespace::UTS | pid_ns | ipc_ns | Namespace::CGROUP);
    cmd = cmd.with_overlay_tmpfs(args.overlay_tmpfs);

    // Clear the inherited host environment so the container receives only its
    // explicitly defined variables (image ENV + pod --env).  Without this, the
    // pelagos process environment leaks into the container, which can mask pod
    // env vars that were not stored or passed correctly (#483).  Matches Docker
    // and containerd behaviour: containers never inherit the daemon's environment.
    cmd = cmd.env_clear();

    // Apply image config environment.  This includes any PATH set by Dockerfile
    // ENV instructions.  apply_cli_options no longer injects a fallback PATH
    // (doing so unconditionally would clobber the image's custom PATH — issue #114).
    // Inject the OCI-default PATH here only when the image config omits it.
    if !manifest
        .config
        .env
        .iter()
        .any(|e| e == "PATH" || e.starts_with("PATH="))
    {
        cmd = cmd.env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        );
    }
    for env_str in &manifest.config.env {
        if let Some((k, v)) = env_str.split_once('=') {
            cmd = cmd.env(k, v);
        }
    }

    // Inject a default HOME when the image config omits it, matching
    // containerd/CRI (which pelagos-cri relies on): resolve it from the
    // effective user's /etc/passwd entry, else /root for root and / otherwise.
    // A later `--env HOME=...` (pod env, applied in apply_cli_options) still
    // wins. Without this, images that don't set HOME (e.g. distroless, the
    // Tailscale operator) crash tools that need it (#421).
    if !manifest
        .config
        .env
        .iter()
        .any(|e| e == "HOME" || e.starts_with("HOME="))
    {
        let effective_user = args.user.as_deref().or(if manifest.config.user.is_empty() {
            None
        } else {
            Some(manifest.config.user.as_str())
        });
        let home = home_dir_in_layers(effective_user, &layer_dirs);
        cmd = cmd.env("HOME", home);
    }

    // Apply image config working directory.
    if !manifest.config.working_dir.is_empty() && args.workdir.is_none() {
        cmd = cmd.with_cwd(&manifest.config.working_dir);
    }

    // Apply image config user as default (CLI --user overrides).
    if args.user.is_none() && !manifest.config.user.is_empty() {
        let (uid, gid) = parse_user_in_layers(&manifest.config.user, &layer_dirs)?;
        cmd = cmd.with_uid(uid);
        if let Some(g) = gid {
            cmd = cmd.with_gid(g);
        }
    }

    // Diagnostic: log CLI env vars before applying so RUST_LOG=pelagos=debug
    // shows exactly which vars reach build_image_run (#483 tracing).
    log::debug!(
        "build_image_run {}: {} CLI env var(s): {:?}",
        container_name,
        args.env.len(),
        args.env
    );
    // Apply shared CLI options (network, volumes, security, etc.)
    // Pass layer_dirs so --user NAME is resolved against the image's /etc/passwd.
    cmd = apply_cli_options(
        cmd,
        args,
        port_forwards,
        network_mode,
        additional_networks,
        container_name,
        &layer_dirs,
    )?;

    let health_config = manifest.config.healthcheck.clone();
    Ok((full_ref, exe_and_args, cmd, health_config))
}

fn normalise_image_reference(reference: &str) -> String {
    pelagos::image::normalise_reference(reference)
}

fn build_command(
    args: &RunArgs,
    rootfs_dir: &std::path::Path,
    exe_and_args: &[String],
    port_forwards: &[(u16, u16, pelagos::network::PortProto)],
    network_mode: NetworkMode,
    additional_networks: &[String],
    container_name: &str,
) -> Result<Command, Box<dyn std::error::Error>> {
    let exe = &exe_and_args[0];
    let rest = &exe_and_args[1..];

    let pid_ns = if args.no_pid_ns {
        Namespace::empty()
    } else {
        Namespace::PID
    };
    let ipc_ns = if args.no_ipc_ns {
        Namespace::empty()
    } else {
        Namespace::IPC
    };
    let mut cmd = Command::new(exe)
        .args(rest)
        .with_chroot(rootfs_dir)
        .with_namespaces(Namespace::UTS | Namespace::MOUNT | pid_ns | ipc_ns | Namespace::CGROUP)
        .with_proc_mount()
        .with_sys_mount()
        .with_dev_mount()
        .with_run_mount()
        // Rootfs-based runs have no image config; inject the OCI default PATH
        // so executables in standard locations are always findable.
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        );
    cmd = cmd.with_overlay_tmpfs(args.overlay_tmpfs);

    let rootfs_layers = vec![rootfs_dir.to_path_buf()];

    // Default HOME (containerd/CRI parity, #421); a later `--env HOME=` overrides.
    cmd = cmd.env(
        "HOME",
        home_dir_in_layers(args.user.as_deref(), &rootfs_layers),
    );

    cmd = apply_cli_options(
        cmd,
        args,
        port_forwards,
        network_mode,
        additional_networks,
        container_name,
        &rootfs_layers,
    )?;
    Ok(cmd)
}

/// Resolve the DNS servers for this run: explicit `--dns` always wins; for bridge
/// networks with no explicit `--dns`, fall back to the configured defaults so name
/// resolution works without extra flags. Pasta and loopback are excluded from the
/// fallback — pasta inherits host DNS via the user-mode network stack.
///
/// Used both for the container's `/etc/resolv.conf` (via `with_dns()`, above) and
/// as the embedded per-network DNS proxy's upstream forwarding list (`register_dns`)
/// so the two stay in sync — previously `register_dns` always hardcoded the public
/// defaults regardless of `--dns`, so the proxy never forwarded unknown names to a
/// custom upstream (#552).
fn effective_dns(args: &RunArgs, network_mode: &NetworkMode) -> Vec<String> {
    let is_bridge = matches!(
        network_mode,
        NetworkMode::Bridge | NetworkMode::BridgeNamed(_)
    );
    if !args.dns.is_empty() {
        args.dns.clone()
    } else if is_bridge {
        pelagos::config::PelagosConfig::load()
            .network
            .effective_default_dns()
    } else {
        vec![]
    }
}

/// Apply all CLI options (network, filesystem, env, security, etc.) to a Command.
/// Shared between the rootfs path and the --image path.
///
/// `layer_dirs`: the container's filesystem layers (image layers or a single-element
/// vec containing the rootfs dir). Used to resolve symbolic `--user` names against
/// the container's own `/etc/passwd` rather than the host's.
fn apply_cli_options(
    mut cmd: Command,
    args: &RunArgs,
    port_forwards: &[(u16, u16, pelagos::network::PortProto)],
    network_mode: NetworkMode,
    additional_networks: &[String],
    container_name: &str,
    layer_dirs: &[std::path::PathBuf],
) -> Result<Command, Box<dyn std::error::Error>> {
    // Network
    // Sandbox: when --sandbox is given, join the sandbox's NET/IPC/UTS namespaces
    // instead of setting up independent networking.
    if let Some(ref sandbox_id) = args.sandbox {
        cmd = cmd
            .with_sandbox(sandbox_id)
            .map_err(|e| format!("sandbox '{}': {}", sandbox_id, e))?;
        // Skip standard network setup — the sandbox provides the network namespace.
        // (We still fall through to apply non-network CLI options below.)
    } else {
        // NAT is implied whenever a bridge network is selected (default or explicit),
        // matching Docker's behaviour.  --no-nat suppresses it (e.g. routed IPv6 prefix).
        // --nat is kept as an explicit override for completeness and named-network use.
        let is_bridge = matches!(
            network_mode,
            NetworkMode::Bridge | NetworkMode::BridgeNamed(_)
        );
        // Computed before `network_mode` is potentially moved into with_network()
        // below. Shared with register_dns (outside this function) so the embedded
        // per-network proxy's upstream forwarding list matches what's written to
        // /etc/resolv.conf — see effective_dns() and #552.
        let dns_for_resolv = effective_dns(args, &network_mode);
        if let NetworkMode::Container(ref target_name) = network_mode {
            // Join the target container's named network namespace instead of creating
            // a new one.  The target must have been started with bridge networking so
            // that its network_ns_name is populated in its ContainerState.
            let target_state = super::read_state(target_name).map_err(|_| {
                format!(
                    "container '{}' not found — cannot join its network namespace",
                    target_name
                )
            })?;
            let ns_name = target_state.network_ns_name.ok_or_else(|| {
                format!(
                    "container '{}' has no named network namespace \
                 (must be a bridge-networked container)",
                    target_name
                )
            })?;
            let netns_path = format!("/run/netns/{}", ns_name);
            if !std::path::Path::new(&netns_path).exists() {
                return Err(format!(
                    "network namespace '{}' not found — is container '{}' still running?",
                    netns_path, target_name
                )
                .into());
            }
            cmd = cmd.with_namespace_join(netns_path, Namespace::NET);
        } else if network_mode != NetworkMode::None {
            cmd = cmd.with_network(network_mode);
        }
        for net_name in additional_networks {
            cmd = cmd.with_additional_network(net_name);
        }
        for &(host, container, proto) in port_forwards {
            use pelagos::network::PortProto;
            cmd = match proto {
                PortProto::Tcp => cmd.with_port_forward(host, container),
                PortProto::Udp => cmd.with_port_forward_udp(host, container),
                PortProto::Both => cmd.with_port_forward_both(host, container),
            };
        }
        if (is_bridge && !args.no_nat) || args.nat {
            cmd = cmd.with_nat();
        }
        if !dns_for_resolv.is_empty() {
            cmd = cmd.with_dns(
                &dns_for_resolv
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>(),
            );
        }
    } // end of `else` block for non-sandbox networking

    // DNS search domains and options apply in both sandbox and non-sandbox mode.
    // In sandbox mode (CRI containers), kubelet passes dns_config with search/options
    // that must reach the container even though it shares the sandbox network namespace.
    // Explicit --dns also applies in sandbox mode when provided.
    if args.sandbox.is_some() && !args.dns.is_empty() {
        cmd = cmd.with_dns(&args.dns.iter().map(|s| s.as_str()).collect::<Vec<_>>());
    }
    if !args.dns_search.is_empty() {
        cmd = cmd.with_dns_search(
            &args
                .dns_search
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>(),
        );
    }
    if !args.dns_option.is_empty() {
        cmd = cmd.with_dns_options(
            &args
                .dns_option
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>(),
        );
    }

    for link_spec in &args.link {
        if let Some((name, alias)) = link_spec.split_once(':') {
            cmd = cmd.with_link_alias(name, alias);
        } else {
            cmd = cmd.with_link(link_spec);
        }
    }

    // Filesystem
    if args.read_only {
        cmd = cmd.with_readonly_rootfs(true);
    }
    for v in &args.volume {
        // Format: src:tgt[:opt[:opt...]] where opt ∈ {ro, rw, rprivate, rslave,
        // rshared} (and the non-recursive aliases private/slave/shared). The
        // propagation options (#341) map to CRI MountPropagation: rprivate =
        // PRIVATE, rslave = HOST_TO_CONTAINER, rshared = BIDIRECTIONAL.
        let parts: Vec<&str> = v.split(':').collect();
        if parts.len() < 2 {
            return Err(format!(
                "invalid --volume '{}': expected NAME:/path or \
                 /host:/path[:ro|:rw][:rprivate|:rslave|:rshared]",
                v
            )
            .into());
        }
        let (src, tgt) = (parts[0], parts[1]);
        let mut readonly = false;
        let mut recursive_readonly = false;
        let mut propagation = pelagos::container::MountPropagation::Private;
        for opt in &parts[2..] {
            match *opt {
                "ro" => readonly = true,
                "rw" => readonly = false,
                // `rro` = recursive read-only (#356): readonly applied to all
                // submounts via mount_setattr(AT_RECURSIVE).
                "rro" => {
                    readonly = true;
                    recursive_readonly = true;
                }
                "rprivate" | "private" => {
                    propagation = pelagos::container::MountPropagation::Private
                }
                "rslave" | "slave" => {
                    propagation = pelagos::container::MountPropagation::HostToContainer
                }
                "rshared" | "shared" => {
                    propagation = pelagos::container::MountPropagation::Bidirectional
                }
                other => {
                    return Err(format!("invalid --volume option '{}' in '{}'", other, v).into())
                }
            }
        }
        if src.starts_with('/') {
            cmd =
                cmd.with_bind_mount_propagated(src, tgt, readonly, recursive_readonly, propagation);
        } else {
            let vol = Volume::open(src).or_else(|_| Volume::create(src))?;
            cmd = cmd.with_volume(&vol, tgt);
        }
    }
    for b in &args.bind {
        let (src, tgt) = split_mount_spec(b, "--bind")?;
        cmd = cmd.with_bind_mount(src, tgt);
    }
    for b in &args.bind_ro {
        let (src, tgt) = split_mount_spec(b, "--bind-ro")?;
        cmd = cmd.with_bind_mount_ro(src, tgt);
    }
    for d in &args.device {
        cmd = if d.starts_with('/') {
            add_device(cmd, d)?
        } else {
            add_cdi_device(cmd, d)?
        };
    }
    for t in &args.tmpfs {
        let (path, opts) = t.split_once(':').unwrap_or((t.as_str(), ""));
        cmd = cmd.with_tmpfs(path, opts);
    }

    // Environment
    if let Some(ref ef) = args.env_file {
        let content = std::fs::read_to_string(ef)
            .map_err(|e| format!("--env-file {}: {}", ef.display(), e))?;
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                cmd = cmd.env(k, v);
            }
        }
    }
    for e in &args.env {
        if let Some((k, v)) = e.split_once('=') {
            cmd = cmd.env(k, v);
        } else if let Ok(v) = std::env::var(e) {
            cmd = cmd.env(e, v);
        }
    }
    // Do NOT set a fallback PATH here.  Callers (build_command for rootfs,
    // build_image_run for image runs) are responsible for injecting a default
    // PATH when neither the image config nor --env provides one.  Doing it here
    // unconditionally overwrites Dockerfile `ENV PATH=...` entries that were
    // already applied before apply_cli_options is called (issue #114).

    // User: resolve against the container's own /etc/passwd, not the host's.
    // Stash the resolved UID so the capability block below can decide whether
    // to wire ambient caps (only meaningful for non-root UIDs — root already
    // has full caps and setuid is a no-op in that case).
    let mut resolved_uid: Option<u32> = None;
    if let Some(ref u) = args.user {
        let (uid, gid) = parse_user_in_layers(u, layer_dirs)?;
        resolved_uid = Some(uid);
        cmd = cmd.with_uid(uid);
        if let Some(g) = gid {
            cmd = cmd.with_gid(g);
        }
    }

    // Supplemental groups
    if !args.group_add.is_empty() {
        let gids: Vec<u32> = args.group_add.iter().map(|&g| g as u32).collect();
        cmd = cmd.with_additional_gids(&gids);
    }

    if let Some(ref path) = args.cgroup_path {
        cmd = cmd.with_cgroup_path(path.clone());
    }

    // Workdir
    if let Some(ref w) = args.workdir {
        cmd = cmd.with_cwd(w);
    }

    // Hostname: explicit --hostname wins; otherwise default to the container name
    // so the UTS namespace always shows something meaningful rather than the host's hostname.
    let hostname = args.hostname.as_deref().unwrap_or(container_name);
    cmd = cmd.with_hostname(hostname);

    // Cgroups
    if let Some(ref m) = args.memory {
        let bytes = parse_memory(m)?;
        cmd = cmd.with_cgroup_memory(bytes);
        // Disable swap for the cgroup so the memory limit acts as a hard
        // ceiling and the OOM killer fires instead of paging to swap.
        // (Matches Docker's --memory-only behaviour on systems with swap.)
        // If --memory-swap is also specified it overrides this default.
        if args.memory_swap.is_none() {
            cmd = cmd.with_cgroup_memory_swap(0);
        }
    }
    if let Some(swap) = args.memory_swap {
        let mem = args
            .memory
            .as_deref()
            .and_then(|m| parse_memory(m).ok())
            .unwrap_or(0);
        cmd = cmd.with_cgroup_memory_swap(combined_swap_to_v2_swap_only(swap, mem));
    }
    if let Some(ref c) = args.cpus {
        let (quota, period) = parse_cpus(c)?;
        cmd = cmd.with_cgroup_cpu_quota(quota, period);
    }
    if let Some(shares) = args.cpu_shares {
        cmd = cmd.with_cgroup_cpu_shares(shares);
    }
    if let Some(pids) = args.pids_limit {
        cmd = cmd.with_cgroup_pids_limit(pids);
    }
    if let Some(ref cpus) = args.cpuset_cpus {
        cmd = cmd.with_cgroup_cpuset_cpus(cpus.clone());
    }
    if let Some(ref mems) = args.cpuset_mems {
        cmd = cmd.with_cgroup_cpuset_mems(mems.clone());
    }
    if let Some(score) = args.oom_score_adj {
        cmd = cmd.with_oom_score_adj(score);
    }
    for spec in &args.hugepage_limit {
        if let Some((size, bytes_str)) = spec.split_once('=') {
            if let Ok(bytes) = bytes_str.parse::<u64>() {
                cmd = cmd.with_cgroup_hugepage_limit(size.to_string(), bytes);
            }
        }
    }

    // Ulimits
    for u in &args.ulimit {
        let (res, soft, hard) = parse_ulimit(u)?;
        cmd = cmd.with_rlimit(res, soft, hard);
    }

    // Privileged mode: all capabilities, no seccomp — applied in Command::spawn().
    if args.privileged {
        cmd = cmd.with_privileged();
    }

    // Capabilities: a non-privileged container runs with the DEFAULT_CAPS set
    // (the OCI default 14), modified by --cap-drop then --cap-add — NOT full root
    // caps. Without this a "privileged: false" container could still e.g. create a
    // bridge (CAP_NET_ADMIN). Privileged containers (handled above) keep all caps.
    // --cap-drop ALL zeros the baseline; individual --cap-drop NAME removes one cap.
    if !args.privileged {
        let drop_all = args.cap_drop.iter().any(|c| c.eq_ignore_ascii_case("ALL"));
        let mut effective = if drop_all {
            Capability::empty()
        } else {
            Capability::DEFAULT_CAPS
        };
        if !drop_all {
            for cap_name in &args.cap_drop {
                effective &= !parse_capability(cap_name)?;
            }
        }
        for cap_name in &args.cap_add {
            // CRI/Docker "ALL" means every capability (mirrors `--cap-drop ALL`).
            if cap_name.eq_ignore_ascii_case("ALL") {
                effective |= Capability::all();
            } else {
                effective |= parse_capability(cap_name)?;
            }
        }
        cmd = cmd.with_capabilities(effective);

        // Wire the same caps into the ambient set when the container runs as a
        // non-root UID.  setuid(non-root) clears the ambient set; the pre-exec
        // hook re-raises it at step 8.6 (after setuid, before NNP at step 8.7)
        // so that PR_CAP_AMBIENT_RAISE succeeds.  Without this, child processes
        // that rely on Go's SysProcAttr.AmbientCaps (e.g. KubeVirt
        // virt-launcher-monitor → virt-launcher) get EPERM on the raise
        // because the permitted set is empty and there is nothing to re-raise.
        // This mirrors what src/oci.rs does for OCI-bundle paths.
        let is_nonroot_uid = resolved_uid.is_some_and(|u| u != 0);
        if is_nonroot_uid && !effective.is_empty() {
            for cap_num in 0u8..64u8 {
                if effective.bits() & (1u64 << cap_num) != 0 {
                    cmd = cmd.with_ambient_capability(cap_num);
                }
            }
        }
    }

    // Security options
    for opt in &args.security_opt {
        let (key, val) = opt.split_once('=').unwrap_or((opt.as_str(), ""));
        match key {
            "seccomp" => cmd = super::apply_seccomp_opt(cmd, val)?,
            "no-new-privileges" => cmd = cmd.with_no_new_privileges(true),
            other => return Err(format!("unknown --security-opt '{}'", other).into()),
        }
    }

    // Sysctl
    for s in &args.sysctl {
        if let Some((k, v)) = s.split_once('=') {
            cmd = cmd.with_sysctl(k, v);
        } else {
            return Err(format!("invalid --sysctl '{}': expected KEY=VALUE", s).into());
        }
    }

    // Masked paths
    if args.masked_paths_default {
        cmd = cmd.with_masked_paths_default();
    }
    if !args.masked_path.is_empty() {
        let paths: Vec<&str> = args.masked_path.iter().map(|s| s.as_str()).collect();
        cmd = cmd.with_masked_paths(&paths);
    }

    // MAC: AppArmor profile and SELinux label
    if let Some(ref profile) = args.apparmor_profile {
        cmd = cmd.with_apparmor_profile(profile);
    }
    if let Some(ref label) = args.selinux_label {
        cmd = cmd.with_selinux_label(label);
    }

    Ok(cmd)
}

fn parse_network_mode(s: &str) -> Result<NetworkMode, Box<dyn std::error::Error>> {
    // Handle container:NAME before lowercasing so container names are case-preserved.
    if let Some(target) = s.strip_prefix("container:") {
        if target.is_empty() {
            return Err("--network container: requires a container name".into());
        }
        return Ok(NetworkMode::Container(target.to_string()));
    }
    match s.to_ascii_lowercase().as_str() {
        "none" | "" => Ok(NetworkMode::None),
        "loopback" => Ok(NetworkMode::Loopback),
        "bridge" => Ok(NetworkMode::Bridge),
        "pasta" => Ok(NetworkMode::Pasta),
        name => {
            // Check if it's a named network.
            let config = pelagos::paths::network_config_dir(name).join("config.json");
            if config.exists() {
                Ok(NetworkMode::BridgeNamed(name.to_string()))
            } else {
                Err(format!(
                    "unknown network '{}' — use a mode (none, loopback, bridge, pasta) \
                     or create it first: pelagos network create {} --subnet CIDR",
                    name, name
                )
                .into())
            }
        }
    }
}

#[allow(clippy::type_complexity)]
fn parse_port_forwards(
    specs: &[String],
) -> Result<Vec<(u16, u16, pelagos::network::PortProto)>, Box<dyn std::error::Error>> {
    use pelagos::network::PortProto;
    let mut out = Vec::new();
    for s in specs {
        // Accept HOST:CONTAINER[/tcp|/udp|/both]
        let (ports_part, proto_str) = match s.rsplit_once('/') {
            Some((p, pr)) => (p, pr),
            None => (s.as_str(), "tcp"),
        };
        let (h, c) = ports_part
            .split_once(':')
            .ok_or_else(|| format!("invalid --publish '{}': expected HOST:CONTAINER[/PROTO]", s))?;
        let host = h
            .trim()
            .parse::<u16>()
            .map_err(|e| format!("invalid host port '{}': {}", h, e))?;
        let container = c
            .trim()
            .parse::<u16>()
            .map_err(|e| format!("invalid container port '{}': {}", c, e))?;
        let proto = PortProto::parse(proto_str);
        out.push((host, container, proto));
    }
    Ok(out)
}

fn split_mount_spec<'a>(
    s: &'a str,
    flag: &str,
) -> Result<(&'a str, &'a str), Box<dyn std::error::Error>> {
    s.split_once(':')
        .ok_or_else(|| format!("invalid {} '{}': expected /host:/container", flag, s).into())
}

/// Parse `--device /host/path[:/container/path]`, stat the host file, and call
/// `cmd.with_device()` with the discovered properties.
///
/// Works for character devices (e.g. `/dev/kvm`, `/dev/net/tun`, `/dev/vhost-net`).
/// The container_path defaults to host_path when omitted.
fn add_device(cmd: Command, spec: &str) -> Result<Command, Box<dyn std::error::Error>> {
    let (host_path, container_path) = if let Some((h, c)) = spec.split_once(':') {
        (h, c)
    } else {
        (spec, spec)
    };
    let st =
        nix::sys::stat::stat(host_path).map_err(|e| format!("--device {}: {}", host_path, e))?;
    let kind = if nix::sys::stat::SFlag::from_bits_truncate(st.st_mode as _)
        .contains(nix::sys::stat::SFlag::S_IFBLK)
    {
        'b'
    } else {
        'c' // default to character device
    };
    let major = nix::sys::stat::major(st.st_rdev);
    let minor = nix::sys::stat::minor(st.st_rdev);
    // Use 0666 instead of the host device's mode so that non-root container
    // processes can access CRI-injected devices like /dev/kvm and /dev/vhost-net
    // (which are mode 0660 / GID kvm on the host but need to be world-accessible
    // inside the container, matching containerd/runc behavior).
    let mode = 0o666u32;
    Ok(cmd.with_device(container::DeviceNode {
        path: std::path::PathBuf::from(container_path),
        kind,
        major: major as u64,
        minor: minor as u64,
        mode,
        uid: 0,
        gid: 0,
    }))
}

/// Resolve a fully-qualified CDI device name (`vendor.com/class=name`, e.g.
/// `nvidia.com/gpu=all`) against the on-disk CDI registry (`/etc/cdi`,
/// `/var/run/cdi`, overridable via `PELAGOS_CDI_SPEC_DIRS`) and merge the
/// resulting device nodes, mounts, and env vars into `cmd`.
///
/// Mirrors `apply_cdi_devices()` in `oci.rs` (used by the OCI bundle path,
/// #512) for the everyday `pelagos run` CLI path (#513).
fn add_cdi_device(
    mut cmd: Command,
    qualified_name: &str,
) -> Result<Command, Box<dyn std::error::Error>> {
    let registry = pelagos::cdi::CdiRegistry::load(&pelagos::cdi::spec_dirs())
        .map_err(|e| format!("--device {}: {}", qualified_name, e))?;
    let edits = registry
        .resolve(qualified_name)
        .map_err(|e| format!("--device {}: {}", qualified_name, e))?;

    for dn in &edits.device_nodes {
        let kind = dn.kind.chars().next().unwrap_or('c');
        cmd = cmd.with_device(container::DeviceNode {
            path: std::path::PathBuf::from(&dn.path),
            kind,
            major: dn.major.unwrap_or(0) as u64,
            minor: dn.minor.unwrap_or(0) as u64,
            mode: dn.file_mode.unwrap_or(0o666),
            uid: dn.uid.unwrap_or(0),
            gid: dn.gid.unwrap_or(0),
        });
    }
    for m in &edits.mounts {
        let is_ro = m.options.iter().any(|o| o == "ro");
        cmd = if is_ro {
            cmd.with_bind_mount_ro(&m.host_path, &m.container_path)
        } else {
            cmd.with_bind_mount(&m.host_path, &m.container_path)
        };
    }
    for e in &edits.env {
        if let Some((k, v)) = e.split_once('=') {
            cmd = cmd.env(k, v);
        }
    }
    for hook in &edits.hooks {
        if let Some(pairs) = hook.create_symlinks_pairs() {
            for (target, link_path) in pairs {
                cmd = cmd.with_dev_symlink(link_path, target);
            }
            continue;
        }
        match hook.update_ldcache_folder() {
            Some(folder) => {
                cmd = cmd.with_ldconfig_folder(folder);
            }
            None => {
                // Pelagos does not execute arbitrary CDI hook binaries on the CLI
                // path — see CdiHook::create_symlinks_pairs() for why
                // (chroot already happened by the time a createContainer-equivalent
                // point is reached, so a host-side binary wouldn't be found inside
                // the container). create-symlinks is handled as a native built-in
                // above; anything else is logged and skipped rather than silently
                // pretending to have run it.
                log::warn!(
                    "CDI device '{}' defines a '{}' hook ({}) that pelagos does not \
                     know how to execute natively on the `pelagos run` CLI path — ignoring",
                    qualified_name,
                    hook.hook_name,
                    hook.path
                );
            }
        }
    }
    Ok(cmd)
}

// ---------------------------------------------------------------------------
// Foreground mode
// ---------------------------------------------------------------------------

/// Set up the persistent overlay upper dir for a non-ephemeral container.
///
/// On first run: creates a fresh `upper/` and `work/` under `container_dir(name)`.
/// On restart: reuses the existing `upper/` (if `existing_upper` is provided and
/// the directory exists); always recreates `work/` (must be empty at mount time).
///
/// Returns `(cmd_with_upper_dir_injected, upper_dir_path)`.
fn prepare_persistent_upper(
    name: &str,
    cmd: Command,
    existing_upper: Option<&std::path::Path>,
) -> Result<(Command, Option<PathBuf>), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let container_d = container_dir(name);
    std::fs::create_dir_all(&container_d)?;

    let upper = match existing_upper {
        Some(p) if p.is_dir() => p.to_path_buf(),
        _ => {
            let u = container_d.join("upper");
            std::fs::create_dir_all(&u)?;
            let _ = std::fs::set_permissions(&u, std::fs::Permissions::from_mode(0o755));
            u
        }
    };

    // Work dir must be empty at mount time — recreate it every run.
    let work = container_d.join("work");
    let _ = pelagos::paths::guarded_remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    let _ = std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o755));

    let cmd = cmd.with_upper_dir(&upper, &work);
    Ok((cmd, Some(upper)))
}

#[allow(clippy::too_many_arguments)]
fn run_foreground(
    name: String,
    rootfs: String,
    command: Vec<String>,
    mut cmd: Command,
    auto_remove: bool,
    spawn_config: Option<SpawnConfig>,
    labels: std::collections::HashMap<String, String>,
    upper_dir: Option<PathBuf>,
    dns_upstream: Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Use Piped for stdout/stderr so we can write state with the real PID
    // before any container output reaches the caller (issue #124).
    // stdin stays Inherit so the user's terminal input flows to the container.
    cmd = cmd
        .stdin(Stdio::Inherit)
        .stdout(Stdio::Piped)
        .stderr(Stdio::Piped);

    std::fs::create_dir_all(containers_dir())?;

    let mut child = cmd.spawn().map_err(|e| format!("spawn failed: {}", e))?;
    let pid = child.pid();

    // Gather network info before writing state.
    let mnt_ns_inode = super::read_mnt_ns_inode(pid);
    let bridge_ip = child.container_ip();
    let network_ns_name = child.netns_name().map(|s| s.to_string());
    let cgroup_name = child.cgroup_path();
    let all_ips: Vec<(String, String)> = child
        .container_ips()
        .into_iter()
        .map(|(name, ip)| (name.to_string(), ip))
        .collect();
    let network_ips: std::collections::HashMap<String, String> = all_ips.iter().cloned().collect();

    // Write state with real PID *before* starting the relay threads.
    // Guarantees concurrent `pelagos ps` / exec-into callers see a valid PID
    // before any container output reaches them (issue #124).
    let mut state = ContainerState {
        name: name.clone(),
        rootfs,
        status: ContainerStatus::Running,
        pid,
        watcher_pid: 0,
        started_at: super::now_iso8601(),
        exit_code: None,
        oom_killed: false,
        finished_at_ns: None,
        command: command.clone(),
        stdout_log: None,
        stderr_log: None,
        bridge_ip,
        network_ips,
        health: None,
        health_config: None,
        spawn_config,
        labels,
        mnt_ns_inode,
        upper_dir,
        network_ns_name,
        cgroup_name,
    };
    write_state(&state)?;

    // Register container with embedded DNS daemon for each bridge network.
    register_dns(&name, &all_ips, &dns_upstream);

    // Relay threads: pipe container stdout/stderr to our stdout/stderr.
    // Data only flows after write_state above, satisfying the ordering guarantee.
    let child_stdout = child.take_stdout();
    let child_stderr = child.take_stderr();
    let stdout_relay = std::thread::spawn(move || {
        if let Some(mut src) = child_stdout {
            let mut buf = [0u8; 8192];
            loop {
                match src.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let _ = io::stdout().write_all(&buf[..n]);
                        let _ = io::stdout().flush();
                    }
                }
            }
        }
    });
    let stderr_relay = std::thread::spawn(move || {
        if let Some(mut src) = child_stderr {
            let mut buf = [0u8; 8192];
            loop {
                match src.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let _ = io::stderr().write_all(&buf[..n]);
                        let _ = io::stderr().flush();
                    }
                }
            }
        }
    });

    let exit = child.wait().map_err(|e| format!("wait failed: {}", e))?;
    let code = exit.code().unwrap_or(1);

    // Drain relay threads after container exits.
    let _ = stdout_relay.join();
    let _ = stderr_relay.join();

    // Deregister container from DNS.
    deregister_dns(&name, &all_ips);

    if auto_remove {
        // Remove state directory immediately; ignore errors (best-effort).
        let dir = super::container_dir(&name);
        let _ = pelagos::paths::guarded_remove_dir_all(&dir);
    } else {
        state.status = ContainerStatus::Exited;
        state.exit_code = Some(code);
        state.finished_at_ns = Some(super::now_epoch_ns());
        write_state(&state)?;
    }

    std::process::exit(code);
}

// ---------------------------------------------------------------------------
// Interactive mode
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn run_interactive(
    name: String,
    rootfs: String,
    command: Vec<String>,
    cmd: Command,
    auto_remove: bool,
    spawn_config: Option<SpawnConfig>,
    labels: std::collections::HashMap<String, String>,
    upper_dir: Option<PathBuf>,
    dns_upstream: Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Create the state directory before spawning so that if anything fails
    // after spawn (state write, network info gathering) the container is not
    // left running but invisible to `pelagos ps`.
    std::fs::create_dir_all(containers_dir())?;

    let session = cmd
        .spawn_interactive()
        .map_err(|e| format!("spawn_interactive failed: {}", e))?;

    let pid = session.child.pid();

    // Gather network info and write Running state before the relay starts,
    // so `pelagos ps` sees the container immediately (mirrors run_foreground).
    let mnt_ns_inode = super::read_mnt_ns_inode(pid);
    let bridge_ip = session.child.container_ip();
    let network_ns_name = session.child.netns_name().map(|s| s.to_string());
    let cgroup_name = session.child.cgroup_path();
    let all_ips: Vec<(String, String)> = session
        .child
        .container_ips()
        .into_iter()
        .map(|(n, ip)| (n.to_string(), ip))
        .collect();
    let network_ips: std::collections::HashMap<String, String> = all_ips.iter().cloned().collect();

    let mut state = ContainerState {
        name: name.clone(),
        rootfs,
        status: ContainerStatus::Running,
        pid,
        watcher_pid: 0,
        started_at: super::now_iso8601(),
        exit_code: None,
        oom_killed: false,
        finished_at_ns: None,
        command: command.clone(),
        stdout_log: None,
        stderr_log: None,
        bridge_ip,
        network_ips,
        health: None,
        health_config: None,
        spawn_config,
        labels,
        mnt_ns_inode,
        upper_dir,
        network_ns_name,
        cgroup_name,
    };
    write_state(&state)?;
    register_dns(&name, &all_ips, &dns_upstream);

    let result = session.run();

    deregister_dns(&name, &all_ips);

    let code = match result {
        Ok(status) => status.code().unwrap_or(0),
        Err(e) => {
            eprintln!("interactive session failed: {}", e);
            1
        }
    };

    if auto_remove {
        let dir = super::container_dir(&name);
        let _ = pelagos::paths::guarded_remove_dir_all(&dir);
    } else {
        state.status = ContainerStatus::Exited;
        state.exit_code = Some(code);
        state.finished_at_ns = Some(super::now_epoch_ns());
        write_state(&state)?;
    }

    std::process::exit(code);
}

// ---------------------------------------------------------------------------
// Detached mode
// ---------------------------------------------------------------------------

struct DetachedArgs {
    name: String,
    rootfs: String,
    command: Vec<String>,
    cmd: Command,
    health_config: Option<HealthConfig>,
    spawn_config: Option<SpawnConfig>,
    labels: std::collections::HashMap<String, String>,
    attach_stdout: bool,
    attach_stderr: bool,
    upper_dir: Option<PathBuf>,
    /// Wire the container's stdin to a persistent FIFO (`<dir>/stdin`) instead of
    /// /dev/null so a later `attach` can write to the running process.
    keep_stdin: bool,
    dns_upstream: Vec<String>,
}

fn run_detached(a: DetachedArgs) -> Result<(), Box<dyn std::error::Error>> {
    let DetachedArgs {
        name,
        rootfs,
        command,
        mut cmd,
        health_config,
        spawn_config,
        labels,
        attach_stdout,
        attach_stderr,
        upper_dir,
        keep_stdin,
        dns_upstream,
    } = a;
    // Create container directory before fork so parent and child both see it.
    std::fs::create_dir_all(containers_dir())?;
    let dir = container_dir(&name);
    std::fs::create_dir_all(&dir)?;

    let stdout_log = dir.join("stdout.log");
    let stderr_log = dir.join("stderr.log");
    let stdin_fifo = dir.join("stdin");

    // For an attachable container (`--stdin`), create a FIFO that becomes the
    // container's stdin. The watcher holds an O_RDWR "keeper" fd open for the
    // container's lifetime so the FIFO never reaches EOF (the process keeps
    // waiting for input) and so the container's O_RDONLY open below does not
    // block. A later `attach` opens the FIFO O_WRONLY and writes the client's
    // stdin into the running process.
    if keep_stdin {
        let c = std::ffi::CString::new(stdin_fifo.as_os_str().as_bytes())?;
        // mkfifo; ignore EEXIST so a restart/reuse of the dir is harmless.
        unsafe { libc::mkfifo(c.as_ptr(), 0o600) };
    }

    let state = ContainerState {
        name: name.clone(),
        rootfs,
        status: ContainerStatus::Running,
        pid: 0,
        watcher_pid: 0,
        started_at: super::now_iso8601(),
        exit_code: None,
        oom_killed: false,
        finished_at_ns: None,
        command: command.clone(),
        stdout_log: Some(stdout_log.to_string_lossy().into_owned()),
        stderr_log: Some(stderr_log.to_string_lossy().into_owned()),
        bridge_ip: None,
        network_ips: std::collections::HashMap::new(),
        health: None,
        health_config: None,
        spawn_config,
        labels,
        mnt_ns_inode: None,
        upper_dir,
        network_ns_name: None,
        cgroup_name: None,
    };
    write_state(&state)?;

    // Create attach pipes before fork (O_CLOEXEC so the container grandchild's exec() closes them).
    // Slot 0 = stdout pipe, slot 1 = stderr pipe.  Each: [read_fd, write_fd].
    let mut attach_pipes: [[i32; 2]; 2] = [[-1, -1], [-1, -1]];
    if attach_stdout && unsafe { libc::pipe2(attach_pipes[0].as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    if attach_stderr && unsafe { libc::pipe2(attach_pipes[1].as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error().into());
    }

    // Sync pipe (issue #124): watcher writes 1 byte after write_state(real_pid) so the
    // parent blocks until state is durably visible to concurrent `pelagos ps` / exec-into
    // callers.  O_CLOEXEC closes it in the container grandchild's exec().
    // [0] = read (parent), [1] = write (watcher).
    let mut sync_pipe: [i32; 2] = [-1, -1];
    if unsafe { libc::pipe2(sync_pipe.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error().into());
    }

    // Fork a watcher child; parent either streams output (attach mode) or prints name and exits.
    let fork_result = unsafe { libc::fork() };
    match fork_result {
        -1 => {
            return Err(io::Error::last_os_error().into());
        }
        0 => {
            // We are the watcher child.
            // Close the read ends of attach pipes — only the parent needs those.
            for slot in &attach_pipes {
                if slot[0] >= 0 {
                    unsafe { libc::close(slot[0]) };
                }
            }
            // Close read end of sync pipe — only the parent reads it.
            unsafe { libc::close(sync_pipe[0]) };
            // Detach from parent's session so we're adopted by init when parent exits.
            unsafe { libc::setsid() };

            // Daemon step: redirect the watcher's own stdin/stdout/stderr to /dev/null.
            // This releases the write-end of any pipe or socket the caller holds on those
            // FDs (SSH session, vsock relay, Stdio::piped()), so the caller sees EOF and
            // unblocks as soon as the parent process exits.  All container I/O is already
            // handled through the relay thread writing to log files; the watcher itself
            // does not need its inherited stdio after this point.
            let devnull =
                unsafe { libc::open(b"/dev/null\0".as_ptr() as *const libc::c_char, libc::O_RDWR) };
            if devnull >= 0 {
                unsafe {
                    libc::dup2(devnull, libc::STDIN_FILENO);
                    libc::dup2(devnull, libc::STDOUT_FILENO);
                    libc::dup2(devnull, libc::STDERR_FILENO);
                    if devnull > libc::STDERR_FILENO {
                        libc::close(devnull);
                    }
                }
            }

            // Become a subreaper: any orphaned descendant is re-parented to us
            // instead of host init.  This ensures that if the watcher is killed
            // (e.g. OOM), the container process (C) is re-parented to us rather
            // than to PID 1, so our eventual exit causes C's PR_SET_PDEATHSIG to
            // fire directly — one hop, no fragile two-hop chain.
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) };

            // Record watcher_pid immediately so `pelagos ps` can verify we are alive
            // via check_liveness(watcher_pid) while pid==0 (container not yet spawned).
            // Without this, ps would see pid=0, call check_liveness(0) → false, and
            // permanently mark the container as Exited before the container starts.
            let watcher_pid = unsafe { libc::getpid() };
            {
                let mut early = state.clone();
                early.watcher_pid = watcher_pid;
                let _ = write_state(&early);
            }

            // Set up piped stdout/stderr so we can relay to log files.
            cmd = cmd.stdout(Stdio::Piped).stderr(Stdio::Piped);

            // stdin: /dev/null by default; for an attachable container open the
            // FIFO. The watcher holds an O_RDWR "keeper" fd for the whole
            // container lifetime so the FIFO never EOFs and the container's
            // O_RDONLY open does not block; `_stdin_keeper` keeps it alive until
            // the watcher exits (which closes it). The O_RDONLY read end becomes
            // the container's stdin (fd 0) and must NOT be O_CLOEXEC so it
            // survives the exec into the container.
            let _stdin_keeper = if keep_stdin {
                let c = std::ffi::CString::new(stdin_fifo.as_os_str().as_bytes())
                    .expect("fifo path has no NUL");
                let keeper = unsafe { libc::open(c.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
                let child_stdin = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY) };
                if keeper < 0 || child_stdin < 0 {
                    eprintln!("pelagos watcher: open stdin fifo failed");
                    unsafe { libc::_exit(1) };
                }
                cmd = cmd.stdin(Stdio::Fd(child_stdin));
                keeper
            } else {
                cmd = cmd.stdin(Stdio::Null);
                -1
            };

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    // Remove the state directory so a failed spawn doesn't leave a ghost
                    // container showing as "running" in `pelagos ps`.
                    let _ = pelagos::paths::guarded_remove_dir_all(&dir);
                    // Write the error message to the sync pipe so the parent can surface it,
                    // then close the pipe and exit.  The parent distinguishes success (\x00)
                    // from error (any other bytes) by reading more than 1 byte.
                    let msg = e.to_string();
                    let bytes = msg.as_bytes();
                    unsafe {
                        libc::write(
                            sync_pipe[1],
                            bytes.as_ptr() as *const libc::c_void,
                            bytes.len(),
                        );
                        libc::close(sync_pipe[1]);
                        libc::_exit(1);
                    }
                }
            };
            let pid = child.pid();

            // Store the container PID so the signal handler can forward signals to it,
            // then install SIGTERM/SIGINT handlers.  Any signal sent to the watcher
            // (e.g. `kill <watcher_pid>`) is forwarded to the container, which then
            // exits normally, causing child.wait() to return and teardown to run.
            WATCHER_CONTAINER_PID.store(pid as i32, Ordering::Relaxed);
            unsafe {
                libc::signal(
                    libc::SIGTERM,
                    watcher_forward_signal as *const () as libc::sighandler_t,
                );
                libc::signal(
                    libc::SIGINT,
                    watcher_forward_signal as *const () as libc::sighandler_t,
                );
            }

            // Update state with real PIDs, mount-namespace inode, and network IPs.
            let mut updated = state;
            updated.pid = pid;
            updated.mnt_ns_inode = super::read_mnt_ns_inode(pid);
            updated.watcher_pid = watcher_pid;
            updated.bridge_ip = child.container_ip();
            updated.network_ns_name = child.netns_name().map(|s| s.to_string());
            updated.cgroup_name = child.cgroup_path();
            let all_ips: Vec<(String, String)> = child
                .container_ips()
                .into_iter()
                .map(|(name, ip)| (name.to_string(), ip))
                .collect();
            updated.network_ips = all_ips.iter().cloned().collect();
            updated.health_config = health_config.clone();
            if health_config.is_some() {
                updated.health = Some(HealthStatus::Starting);
            }
            let _ = write_state(&updated);

            // Signal parent: state with real PID is now visible to concurrent
            // readers.  Parent blocks on sync_pipe[0] until this write (issue #124).
            unsafe {
                libc::write(sync_pipe[1], b"\x00".as_ptr() as *const libc::c_void, 1);
                libc::close(sync_pipe[1]);
            }

            // Register container with embedded DNS daemon.
            register_dns(&name, &all_ips, &dns_upstream);

            // Spawn health monitor thread (if the image has a HEALTHCHECK).
            let health_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let health_thread = health_config.map(|hc| {
                let stop = std::sync::Arc::clone(&health_stop);
                let name2 = name.clone();
                std::thread::spawn(move || super::health::run_health_monitor(name2, pid, hc, stop))
            });

            // Single epoll relay thread: multiplexes stdout and stderr into log files,
            // and optionally tees to the attach pipe write-ends (if -a was specified).
            let attach_fds = [
                if attach_pipes[0][1] >= 0 {
                    Some(attach_pipes[0][1])
                } else {
                    None
                },
                if attach_pipes[1][1] >= 0 {
                    Some(attach_pipes[1][1])
                } else {
                    None
                },
            ];
            let t_relay = super::relay::start_tee_relay(
                child.take_stdout(),
                child.take_stderr(),
                stdout_log.clone(),
                stderr_log.clone(),
                attach_fds,
            );

            // Wait for the container to exit.
            let exit = match child.wait() {
                Ok(e) => e,
                Err(e) => {
                    eprintln!("pelagos watcher: wait failed: {}", e);
                    unsafe { libc::_exit(1) };
                }
            };
            // Signal the health monitor to stop; join relay and health threads.
            health_stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = t_relay.join();
            if let Some(t) = health_thread {
                let _ = t.join();
            }

            // Deregister container from DNS.
            deregister_dns(&name, &all_ips);

            // Update final state.
            updated.status = ContainerStatus::Exited;
            updated.finished_at_ns = Some(super::now_epoch_ns());
            updated.oom_killed = exit.oom_killed();
            // A container killed by a signal has no normal exit code. Report the
            // conventional 128+signal value (137 for the SIGKILL the OOM killer
            // sends) so the CRI shim and `pelagos ps` surface 137/OOMKilled (#343)
            // instead of a misleading 0.
            updated.exit_code = exit
                .code()
                .or_else(|| exit.signal().map(|s| 128 + s))
                .or(Some(0));
            let _ = write_state(&updated);

            unsafe { libc::_exit(0) };
        }
        _child_pid => {
            // We are the parent.
            // Close the write ends of attach pipes — only the watcher child needs those.
            for slot in &attach_pipes {
                if slot[1] >= 0 {
                    unsafe { libc::close(slot[1]) };
                }
            }

            // Wait for the watcher to signal that state.json has been written with the
            // real container PID before we return (or relay output) to the caller.
            // This eliminates the race between `pelagos run` returning and concurrent
            // `pelagos ps` / exec-into callers reading a stale pid=0 (issue #124).
            // In attach mode the attach-pipe mechanism already provides ordering, but
            // we also wait here to make the guarantee explicit and to avoid SIGPIPE
            // on the watcher's write end.
            unsafe { libc::close(sync_pipe[1]) };
            // Protocol: watcher writes \x00 (1 byte) on success, or an error string on
            // failure.  Read up to 4096 bytes; n<=0 means unexpected watcher death.
            let mut buf = [0u8; 4096];
            let n =
                unsafe { libc::read(sync_pipe[0], buf.as_mut_ptr() as *mut libc::c_void, 4096) };
            unsafe { libc::close(sync_pipe[0]) };
            if n <= 0 {
                return Err(
                    "container failed to start (watcher exited before writing state)".into(),
                );
            }
            if buf[0] != 0 {
                let msg = String::from_utf8_lossy(&buf[..n as usize]).into_owned();
                return Err(msg.into());
            }

            if attach_stdout || attach_stderr {
                // Attach mode: stream container output to our own stdout/stderr.
                // Container name goes to stderr so callers capturing stdout still get clean output.
                eprintln!("{}", name);

                // Relay each pipe in its own thread so stdout and stderr don't block each other.
                let stdout_thread = if attach_pipes[0][0] >= 0 {
                    let rfd = attach_pipes[0][0];
                    Some(std::thread::spawn(move || {
                        let mut buf = [0u8; 8192];
                        loop {
                            let n = unsafe {
                                libc::read(rfd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                            };
                            if n <= 0 {
                                break;
                            }
                            let _ = io::stdout().write_all(&buf[..n as usize]);
                            let _ = io::stdout().flush();
                        }
                        unsafe { libc::close(rfd) };
                    }))
                } else {
                    None
                };
                let stderr_thread = if attach_pipes[1][0] >= 0 {
                    let rfd = attach_pipes[1][0];
                    Some(std::thread::spawn(move || {
                        let mut buf = [0u8; 8192];
                        loop {
                            let n = unsafe {
                                libc::read(rfd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
                            };
                            if n <= 0 {
                                break;
                            }
                            let _ = io::stderr().write_all(&buf[..n as usize]);
                            let _ = io::stderr().flush();
                        }
                        unsafe { libc::close(rfd) };
                    }))
                } else {
                    None
                };
                if let Some(t) = stdout_thread {
                    let _ = t.join();
                }
                if let Some(t) = stderr_thread {
                    let _ = t.join();
                }
            } else {
                // Normal detach: print the container name to stdout and exit immediately.
                println!("{}", name);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// DNS registration helpers
// ---------------------------------------------------------------------------

/// Register a container with the embedded DNS daemon for each bridge network.
///
/// `dns_upstream`: the effective `--dns` servers (see `effective_dns()`) to merge
/// into the network's upstream forwarding list; falls back to the public defaults
/// when empty (#552).
fn register_dns(container_name: &str, network_ips: &[(String, String)], dns_upstream: &[String]) {
    let default_upstream = ["8.8.8.8".to_string(), "1.1.1.1".to_string()];
    let upstream: &[String] = if dns_upstream.is_empty() {
        &default_upstream
    } else {
        dns_upstream
    };
    for (net_name, ip_str) in network_ips {
        let ip: std::net::Ipv4Addr = match ip_str.parse() {
            Ok(ip) => ip,
            Err(_) => continue,
        };
        let net_def = match pelagos::network::load_network_def(net_name) {
            Ok(d) => d,
            Err(_) => continue,
        };
        if let Err(e) =
            pelagos::dns::dns_add_entry(net_name, container_name, ip, net_def.gateway, upstream)
        {
            log::warn!(
                "dns: failed to register '{}' on {}: {}",
                container_name,
                net_name,
                e
            );
        }
    }
}

/// Deregister a container from the embedded DNS daemon for each bridge network.
fn deregister_dns(container_name: &str, network_ips: &[(String, String)]) {
    for (net_name, _ip_str) in network_ips {
        if let Err(e) = pelagos::dns::dns_remove_entry(net_name, container_name) {
            log::warn!(
                "dns: failed to deregister '{}' from {}: {}",
                container_name,
                net_name,
                e
            );
        }
    }
}

/// Convert a Docker-style **combined** memory+swap limit (`--memory-swap`) into
/// the cgroup v2 swap-ONLY value for `memory.swap.max`.
///
/// Docker/CRI express the limit as memory+swap combined; cgroup v2 wants the
/// swap portion alone (`swap.max = combined - memory`). Kubernetes sets the
/// combined limit equal to the memory limit when swap is disabled (the default),
/// which must yield `swap.max = 0` so the OOM killer fires at the memory limit
/// instead of paging to host swap (#343). `-1` (unlimited swap) passes through.
fn combined_swap_to_v2_swap_only(memory_swap: i64, memory_bytes: i64) -> i64 {
    if memory_swap < 0 {
        memory_swap
    } else {
        (memory_swap - memory_bytes).max(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_combined_swap_to_v2_swap_only() {
        let mb = 1 << 20;
        // Kubernetes swap-disabled: combined == memory -> no swap.
        assert_eq!(combined_swap_to_v2_swap_only(15 * mb, 15 * mb), 0);
        // Combined above memory -> the extra is swap.
        assert_eq!(combined_swap_to_v2_swap_only(30 * mb, 15 * mb), 15 * mb);
        // Unlimited swap passes through unchanged.
        assert_eq!(combined_swap_to_v2_swap_only(-1, 15 * mb), -1);
        // Defensive: combined below memory clamps to 0 (never negative swap.max).
        assert_eq!(combined_swap_to_v2_swap_only(10 * mb, 15 * mb), 0);
        // No memory limit -> treat the value as swap-only.
        assert_eq!(combined_swap_to_v2_swap_only(20 * mb, 0), 20 * mb);
    }

    #[test]
    fn test_parse_port_forwards_tcp_default() {
        let specs = vec!["8080:80".to_string()];
        let fwds = parse_port_forwards(&specs).unwrap();
        assert_eq!(fwds.len(), 1);
        assert_eq!(fwds[0], (8080, 80, pelagos::network::PortProto::Tcp));
    }

    #[test]
    fn test_parse_port_forwards_explicit_tcp() {
        let specs = vec!["8080:80/tcp".to_string()];
        let fwds = parse_port_forwards(&specs).unwrap();
        assert_eq!(fwds[0], (8080, 80, pelagos::network::PortProto::Tcp));
    }

    #[test]
    fn test_parse_port_forwards_udp() {
        let specs = vec!["5353:53/udp".to_string()];
        let fwds = parse_port_forwards(&specs).unwrap();
        assert_eq!(fwds[0], (5353, 53, pelagos::network::PortProto::Udp));
    }

    #[test]
    fn test_parse_port_forwards_both() {
        let specs = vec!["53:53/both".to_string()];
        let fwds = parse_port_forwards(&specs).unwrap();
        assert_eq!(fwds[0], (53, 53, pelagos::network::PortProto::Both));
    }

    #[test]
    fn test_parse_port_forwards_multiple() {
        let specs = vec!["80:80/tcp".to_string(), "5353:53/udp".to_string()];
        let fwds = parse_port_forwards(&specs).unwrap();
        assert_eq!(fwds.len(), 2);
        assert_eq!(fwds[0].2, pelagos::network::PortProto::Tcp);
        assert_eq!(fwds[1].2, pelagos::network::PortProto::Udp);
    }

    #[test]
    fn test_parse_port_forwards_invalid() {
        assert!(parse_port_forwards(&["notaport".to_string()]).is_err());
        assert!(parse_port_forwards(&["abc:80".to_string()]).is_err());
    }
}
