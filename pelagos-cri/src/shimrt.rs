//! Shim-backed runtime handlers (epic #574, #599).
//!
//! [`ShimRuntime`] owns everything the CRI needs to run pods through a
//! containerd shim v2 binary (Kata, runsc, runwasi): the events sink and exit
//! tracker, one shim per pod sandbox, and per-container task state (bundle,
//! rootfs plan, stdio pump). It is deliberately independent of CRI protobufs
//! and of root: `runtime.rs` prepares the pod network (`podnet`) and calls in.
//!
//! Container-to-shim strategy: a container first tries the **sandbox's shim
//! address** (how a pod's containers share one VM). If that shim rejects the
//! container's `Create`, we fall back to running the shim `start` bootstrap
//! for the container and using the address it returns. Kata validation
//! (epic item) decides which is canonical; both are tested.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use containerd_shim_protos::api;

use crate::shim::bootstrap::{self, StartParams};
use crate::shim::bundle::Bundle;
use crate::shim::client::ShimClient;
use crate::shim::diag;
use crate::shim::events::{placeholder_publish_binary, EventsSink};
use crate::shim::exec::{self, ExecLimits, ExecOutcome, ExecRequest, ExecSession};
use crate::shim::exit::{ContainerExit, ExitTracker};
use crate::shim::rootfs::{self, LayeredUsers, RootfsPlan, StoreLayout};
use crate::shim::spec::{
    self, ContainerSpecInput, ImageDefaults, SandboxResources, SandboxSpecInput,
};
use crate::shim::stdio::{Chunk, CriLogWriter, Pump, Sink, StdinWriter, Stdio};
use crate::state::{CriContainer, CriMount, CriSandbox};

/// containerd namespace used for all pelagos-cri tasks.
pub const NAMESPACE: &str = "k8s.io";
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(30);
/// Grace for an exit event to arrive after the Wait RPC failed.
const EXIT_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ShimError {
    #[error("no shim configured for runtime handler {0:?}")]
    UnknownHandler(String),
    #[error("unknown sandbox {0}")]
    UnknownSandbox(String),
    #[error("unknown container {0}")]
    UnknownContainer(String),
    #[error("{0}")]
    Spec(String),
    #[error("rootfs: {0}")]
    Rootfs(#[from] rootfs::RootfsError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("shim bootstrap: {0}")]
    Bootstrap(#[from] bootstrap::BootstrapError),
    #[error("shim: {0}")]
    Rpc(#[from] containerd_shim_protos::ttrpc::Error),
    #[error("exec: {0}")]
    Exec(#[from] exec::ExecError),
}

/// Static configuration.
#[derive(Debug, Clone)]
pub struct ShimConfig {
    /// runtime handler name -> shim binary.
    pub handlers: HashMap<String, String>,
    /// Bundles, events socket and FIFOs live under here.
    pub root: PathBuf,
    pub store: StoreLayout,
    /// Image whose rootfs the pod sandbox ("pause") task runs from, resolved
    /// in the local image store (so it must already be pulled). VM runtimes
    /// need it: the guest agent execs `/pause` from the task's rootfs and
    /// fails with "the file /pause was not found" otherwise (#609). `None`
    /// sends no rootfs (shims whose sandbox needs none, and unit mocks).
    pub sandbox_image: Option<String>,
    /// Admission guard for VM runtimes whose guest RAM is file-backed on
    /// `/dev/shm` (Kata). `None` disables it (#659).
    pub shm_guard: Option<ShmGuard>,
}

/// Refuse a Kata sandbox when `/dev/shm` cannot hold its guest RAM (#659).
///
/// Kata's guest memory is `memory-backend-file` on `/dev/shm`, a tmpfs capped
/// at 50% of RAM by default. When it fills, qemu takes SIGBUS and *existing*
/// sandboxes die with it, so a new pod is refused up front instead.
#[derive(Debug, Clone)]
pub struct ShmGuard {
    pub path: PathBuf,
    /// Guest RAM assumed when the pod carries no memory limit (observed
    /// ~590 MiB of shm per control-plane pod).
    pub default_guest_bytes: u64,
    /// Headroom kept free on top of the guest RAM.
    pub margin_bytes: u64,
    /// Total guest memory the node may promise to live Kata sandboxes, as a
    /// multiple of the shm mount's size. 1.0 is strict; above 1.0 trades safety
    /// for density (#664).
    pub overcommit_factor: f64,
}

impl Default for ShmGuard {
    fn default() -> Self {
        Self {
            path: "/dev/shm".into(),
            default_guest_bytes: 640 << 20,
            margin_bytes: 256 << 20,
            overcommit_factor: 1.0,
        }
    }
}

impl ShmGuard {
    /// Guest memory this sandbox is *promised*, recorded in the [`ShmLedger`]:
    /// its pod memory limit, or the default estimate when it has none (#664).
    pub fn promised(&self, memory_limit: i64) -> u64 {
        if memory_limit > 0 {
            memory_limit as u64
        } else {
            self.default_guest_bytes
        }
    }

    /// Total size of the shm mount in bytes.
    pub fn total_bytes(&self) -> std::io::Result<u64> {
        let c = std::ffi::CString::new(self.path.as_os_str().as_encoded_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((st.f_blocks as u64).saturating_mul(st.f_frsize as u64))
    }

    /// Bytes this sandbox needs free in the shm mount.
    pub fn required(&self, memory_limit: i64) -> u64 {
        let guest = if memory_limit > 0 {
            memory_limit as u64
        } else {
            self.default_guest_bytes
        };
        guest.saturating_add(self.margin_bytes)
    }

    /// `Err(message)` when `free` is below what the sandbox needs.
    pub fn check(&self, free: u64, memory_limit: i64) -> Result<(), String> {
        let need = self.required(memory_limit);
        if free >= need {
            return Ok(());
        }
        Err(format!(
            "{} has {} MiB free but the sandbox needs {} MiB (guest RAM is file-backed there); \
             enlarge it (e.g. `mount -o remount,size=70% /dev/shm`) or reduce Kata pod density (#659)",
            self.path.display(),
            free >> 20,
            need >> 20
        ))
    }

    /// Free bytes available to unprivileged writers on the mount.
    pub fn free_bytes(&self) -> std::io::Result<u64> {
        let c = std::ffi::CString::new(self.path.as_os_str().as_encoded_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }
}

/// Guest memory promised to each live Kata sandbox (#664). A free-space check
/// alone admits every VM while it is still small and the node fills later; the
/// ledger counts what was promised, so admission accounts for growth.
#[derive(Debug, Default)]
pub struct ShmLedger {
    promised: HashMap<String, u64>,
}

impl ShmLedger {
    /// Sum of all promises.
    pub fn total(&self) -> u64 {
        self.promised
            .values()
            .fold(0u64, |a, b| a.saturating_add(*b))
    }

    /// Record `promise` for sandbox `id` if the total stays within
    /// `factor * cap`. Idempotent per id. Check and insert happen in one call so
    /// concurrent starts cannot both pass.
    pub fn try_reserve(
        &mut self,
        id: &str,
        promise: u64,
        cap: u64,
        factor: f64,
        path: &std::path::Path,
    ) -> Result<(), String> {
        if self.promised.contains_key(id) {
            return Ok(());
        }
        let allowed = (cap as f64 * factor) as u64;
        let total = self.total();
        if total.saturating_add(promise) > allowed {
            return Err(format!(
                "{}: Kata sandboxes already hold promises of {} MiB of the {} MiB allowed \
                 ({} MiB x overcommit {}); this sandbox needs {} MiB. Stop pods, enlarge the \
                 mount, or raise --shim-shm-overcommit (#664)",
                path.display(),
                total >> 20,
                allowed >> 20,
                cap >> 20,
                factor,
                promise >> 20
            ));
        }
        self.promised.insert(id.to_string(), promise);
        Ok(())
    }

    /// Record a promise without checking (re-adopting a sandbox that is
    /// already running after a CRI restart).
    pub fn adopt(&mut self, id: &str, promise: u64) {
        self.promised.insert(id.to_string(), promise);
    }

    /// Drop a sandbox's promise; returns it if there was one.
    pub fn release(&mut self, id: &str) -> Option<u64> {
        self.promised.remove(id)
    }
}

/// File in a sandbox's bundle recording its ledger promise in bytes (#664).
const SHM_PROMISE_FILE: &str = "shm-promise";

/// Default pause image for shim-backed pods (`--shim-sandbox-image`).
pub const DEFAULT_SANDBOX_IMAGE: &str = "registry.k8s.io/pause:3.10";

impl ShimConfig {
    pub fn system(handlers: HashMap<String, String>) -> Self {
        Self {
            handlers,
            root: "/run/pelagos-cri/shim".into(),
            store: StoreLayout::system(),
            sandbox_image: Some(DEFAULT_SANDBOX_IMAGE.into()),
            shm_guard: Some(ShmGuard::default()),
        }
    }
}

struct SandboxShim {
    client: Arc<ShimClient>,
    binary: String,
    bundle: Bundle,
    /// Host-side overlay scratch for the pause rootfs; cleaned after Delete.
    plan: Option<RootfsPlan>,
    /// Set by the sandbox watch when the shim died (or the sandbox task
    /// exited) without us asking: the pod is gone even though nothing said so
    /// (#641). Reported as NotReady; its containers read as exited (137).
    lost: std::sync::atomic::AtomicBool,
    /// Set before a deliberate stop/remove so the watch does not mistake our
    /// own teardown for a loss.
    stopping: std::sync::atomic::AtomicBool,
    /// Consecutive container Creates this sandbox's shim has rejected (reset by any success).
    /// Drives the escalating log and the diagnostics bundle (#659).
    create_failures: std::sync::atomic::AtomicU32,
    /// Set once this sandbox has been recycled for repeated Create failures (#660).
    recycled: std::sync::atomic::AtomicBool,
    /// Why the sandbox was declared lost by us (recycling), for `PodSandboxStatus` info.
    lost_reason: Mutex<Option<String>>,
}

impl SandboxShim {
    fn new(
        client: Arc<ShimClient>,
        binary: String,
        bundle: Bundle,
        plan: Option<RootfsPlan>,
    ) -> Self {
        Self {
            client,
            binary,
            bundle,
            plan,
            lost: Default::default(),
            stopping: Default::default(),
            create_failures: Default::default(),
            recycled: Default::default(),
            lost_reason: Default::default(),
        }
    }
    fn is_lost(&self) -> bool {
        self.lost.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl ShimRuntime {
    /// Layers of the configured sandbox image, top-first.
    fn sandbox_layers(&self) -> Result<Option<Vec<PathBuf>>, ShimError> {
        let Some(image) = self.cfg.sandbox_image.as_deref() else {
            return Ok(None);
        };
        let store = &self.cfg.store;
        let manifest = rootfs::find_manifest(store, image)?;
        Ok(Some(rootfs::layers_top_first(store, image, &manifest)?))
    }
}

struct TaskCtx {
    sandbox_id: String,
    client: Arc<ShimClient>,
    bundle: Bundle,
    plan: RootfsPlan,
    stdio: Stdio,
    pump: tokio::sync::Mutex<Option<Pump>>,
    stdin: Option<StdinWriter>,
}

/// What re-adoption found for a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readopted {
    /// Task alive; log pump, stdin and exit watch re-attached.
    Running,
    /// Task finished while we were down (exit recorded).
    Exited(u32),
    /// The shim or task is gone; recorded as exit 137.
    Lost,
}

/// A started streaming exec (CRI `Exec`).
pub struct ExecStream {
    pub session: ExecSession,
    /// Live output; subscribed before the process started.
    pub output: tokio::sync::broadcast::Receiver<Chunk>,
    pub client: Arc<ShimClient>,
}

/// A streaming attach (CRI `Attach`) to a running container's stdio.
pub struct AttachStream {
    pub output: tokio::sync::broadcast::Receiver<Chunk>,
    pub stdin: Option<StdinWriter>,
}

#[derive(Debug, Default)]
pub struct ReadoptReport {
    /// Sandboxes whose shim could not be reached.
    pub sandboxes_lost: Vec<String>,
    pub containers: Vec<(String, Readopted)>,
}

pub struct ShimRuntime {
    cfg: ShimConfig,
    events_addr: String,
    pub exits: ExitTracker,
    sink: tokio::sync::Mutex<EventsSink>,
    sandboxes: Mutex<HashMap<String, Arc<SandboxShim>>>,
    tasks: Mutex<HashMap<String, Arc<TaskCtx>>>,
    /// Serialises pause-image pulls so concurrent pods pull it once.
    pull_lock: tokio::sync::Mutex<()>,
    /// Caps sandbox recycling per pod (#660).
    recycles: Mutex<diag::RecycleLimiter>,
    /// Guest memory promised to live Kata sandboxes (#664).
    shm_ledger: Mutex<ShmLedger>,
}

/// Releases a sandbox's shm promise when dropped, so every exit path of
/// `stop_sandbox` frees it (#664).
struct ShmRelease<'a> {
    rt: &'a ShimRuntime,
    id: &'a str,
}

impl Drop for ShmRelease<'_> {
    fn drop(&mut self) {
        self.rt.release_shm(self.id);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ShimRuntime {
    /// Start the events sink and exit tracker.
    pub async fn start(cfg: ShimConfig) -> std::io::Result<Self> {
        std::fs::create_dir_all(&cfg.root)?;
        let (sink, rx) = EventsSink::start(&cfg.root.join("events.sock")).await?;
        Ok(Self {
            events_addr: sink.address(),
            exits: ExitTracker::spawn(rx),
            sink: tokio::sync::Mutex::new(sink),
            cfg,
            sandboxes: Mutex::new(HashMap::new()),
            tasks: Mutex::new(HashMap::new()),
            pull_lock: tokio::sync::Mutex::new(()),
            recycles: Mutex::new(diag::RecycleLimiter::default()),
            shm_ledger: Mutex::new(ShmLedger::default()),
        })
    }

    /// The configured sandbox image if it is absent from the local store.
    pub fn missing_sandbox_image(&self) -> Option<String> {
        let image = self.cfg.sandbox_image.as_deref()?;
        match rootfs::find_manifest(&self.cfg.store, image) {
            Err(rootfs::RootfsError::ImageNotFound(_)) => Some(image.to_string()),
            _ => None,
        }
    }

    /// Make sure the sandbox (pause) image is in the local store, pulling it
    /// with `<bin> image pull` when it is not (#619). VM runtimes cannot start
    /// a pod without it, and nothing else pulls it: the kubelet only pulls
    /// workload images. Concurrent callers pull once.
    pub async fn ensure_sandbox_image(&self, bin: &str) -> Result<(), String> {
        if self.missing_sandbox_image().is_none() {
            return Ok(());
        }
        let _guard = self.pull_lock.lock().await;
        let Some(image) = self.missing_sandbox_image() else {
            return Ok(());
        };
        log::info!("pulling sandbox image {image}");
        match crate::invoke::run_pelagos(bin, &["image", "pull", &image]).await {
            Ok(o) if o.success => Ok(()),
            Ok(o) => Err(format!("pull sandbox image {image}: {}", o.stderr.trim())),
            Err(e) => Err(format!("pull sandbox image {image}: {e}")),
        }
    }

    pub async fn shutdown(&self) {
        self.sink.lock().await.shutdown().await;
    }

    pub fn handles(&self, handler: &str) -> bool {
        self.cfg.handlers.contains_key(handler)
    }

    pub fn handler_names(&self) -> Vec<String> {
        let mut v: Vec<_> = self.cfg.handlers.keys().cloned().collect();
        v.sort();
        v
    }

    fn start_params(&self, binary: &str, id: &str, bundle: &Bundle) -> StartParams {
        StartParams {
            binary: binary.to_string(),
            namespace: NAMESPACE.into(),
            id: id.into(),
            address: self
                .cfg
                .root
                .join("containerd.sock")
                .to_string_lossy()
                .into(),
            ttrpc_address: self.events_addr.clone(),
            publish_binary: placeholder_publish_binary(),
            bundle: bundle.dir().to_path_buf(),
        }
    }

    fn sandbox(&self, id: &str) -> Result<Arc<SandboxShim>, ShimError> {
        lock(&self.sandboxes)
            .get(id)
            .cloned()
            .ok_or_else(|| ShimError::UnknownSandbox(id.into()))
    }

    fn task(&self, id: &str) -> Result<Arc<TaskCtx>, ShimError> {
        lock(&self.tasks)
            .get(id)
            .cloned()
            .ok_or_else(|| ShimError::UnknownContainer(id.into()))
    }

    // ── sandbox ──────────────────────────────────────────────────────────

    /// Bootstrap the pod's shim and run the sandbox (pause) task in it. The
    /// pod netns (CNI applied) must already exist.
    pub async fn start_sandbox(
        &self,
        handler: &str,
        sb: &CriSandbox,
        netns_path: &str,
        hostname: Option<&str>,
        resources: Option<SandboxResources>,
    ) -> Result<(), ShimError> {
        let limit = resources.as_ref().map_or(0, |r| r.memory_limit);
        let reserved = self.reserve_shm(handler, &sb.id, limit)?;
        let result = self
            .start_sandbox_inner(handler, sb, netns_path, hostname, resources)
            .await;
        match (&result, reserved) {
            (Err(_), Some(_)) => self.release_shm(&sb.id),
            (Ok(()), Some(promise)) => self.persist_shm_promise(&sb.id, promise),
            _ => {}
        }
        result
    }

    /// Reserve this Kata sandbox's guest memory in the ledger (#664). `Ok(None)`
    /// when no guard applies (disabled, not Kata, unknown handler).
    fn reserve_shm(
        &self,
        handler: &str,
        id: &str,
        memory_limit: i64,
    ) -> Result<Option<u64>, ShimError> {
        let Some(g) = self.cfg.shm_guard.as_ref() else {
            return Ok(None);
        };
        if !self
            .cfg
            .handlers
            .get(handler)
            .is_some_and(|b| b.contains("kata"))
        {
            return Ok(None);
        }
        let cap = match g.total_bytes() {
            Ok(c) => c,
            Err(e) => {
                log::warn!(
                    "shm ledger: cannot stat {}: {e}; not enforcing",
                    g.path.display()
                );
                return Ok(None);
            }
        };
        let promise = g.promised(memory_limit);
        let mut ledger = lock(&self.shm_ledger);
        match ledger.try_reserve(id, promise, cap, g.overcommit_factor, &g.path) {
            Ok(()) => {
                metrics::gauge!("pelagos_cri_shm_promised_bytes").set(ledger.total() as f64);
                Ok(Some(promise))
            }
            Err(msg) => {
                metrics::counter!("pelagos_cri_shm_admission_refusals_total").increment(1);
                log::error!("refusing Kata sandbox {id}: {msg}");
                Err(ShimError::Spec(msg))
            }
        }
    }

    fn release_shm(&self, id: &str) {
        let mut ledger = lock(&self.shm_ledger);
        if ledger.release(id).is_some() {
            metrics::gauge!("pelagos_cri_shm_promised_bytes").set(ledger.total() as f64);
        }
    }

    /// Keep the promise next to the bundle so a restarted CRI can rebuild the
    /// ledger with the real figure.
    fn persist_shm_promise(&self, id: &str, promise: u64) {
        if let Ok(sb) = self.sandbox(id) {
            if let Err(e) =
                std::fs::write(sb.bundle.dir().join(SHM_PROMISE_FILE), promise.to_string())
            {
                log::warn!("shm ledger: cannot persist promise for {id}: {e}");
            }
        }
    }

    async fn start_sandbox_inner(
        &self,
        handler: &str,
        sb: &CriSandbox,
        netns_path: &str,
        hostname: Option<&str>,
        resources: Option<SandboxResources>,
    ) -> Result<(), ShimError> {
        let binary = self
            .cfg
            .handlers
            .get(handler)
            .ok_or_else(|| ShimError::UnknownHandler(handler.into()))?
            .clone();
        if let Some(g) = self
            .cfg
            .shm_guard
            .as_ref()
            .filter(|_| binary.contains("kata"))
        {
            let limit = resources.as_ref().map_or(0, |r| r.memory_limit);
            match g.free_bytes() {
                Ok(free) => g.check(free, limit).map_err(ShimError::Spec)?,
                Err(e) => log::warn!(
                    "shm guard: cannot stat {}: {e}; not enforcing",
                    g.path.display()
                ),
            }
        }
        let sbspec = spec::build_sandbox_spec(&SandboxSpecInput {
            sandbox: sb,
            netns_path: Some(netns_path),
            resources,
            hostname,
            pause_args: &[],
        })
        .map_err(|e| ShimError::Spec(e.to_string()))?;
        let plan = match self.sandbox_layers()? {
            Some(layers) => Some(rootfs::plan_rootfs(&self.cfg.store, &sb.id, layers)?),
            None => None,
        };
        let cleanup_plan = |plan: &Option<RootfsPlan>| {
            if let Some(p) = plan {
                let _ = p.cleanup();
            }
        };
        let bundle = Bundle::create(&self.cfg.root.join("bundles"), NAMESPACE, &sb.id)
            .inspect_err(|_| cleanup_plan(&plan))?;
        let prepared = async {
            bundle.write_config(
                &spec::to_config_json(&sbspec).map_err(|e| ShimError::Spec(e.to_string()))?,
            )?;
            let params = self.start_params(&binary, &sb.id, &bundle);
            let addr = bootstrap::start(&params, BOOTSTRAP_TIMEOUT).await?;
            bundle.persist_shim(&binary, &addr)?;
            Ok::<_, ShimError>(Arc::new(ShimClient::connect(&addr.address).await?))
        }
        .await;
        let client = match prepared {
            Ok(c) => c,
            Err(e) => {
                cleanup_plan(&plan);
                let _ = bundle.remove();
                return Err(e);
            }
        };

        let run = async {
            let mut req = api::CreateTaskRequest::new();
            req.id = sb.id.clone();
            req.bundle = bundle.dir().to_string_lossy().into_owned();
            if let Some(p) = &plan {
                req.rootfs = vec![p.to_api_mount()];
            }
            client.create(req).await?;
            client.start(&sb.id).await?;
            Ok::<_, ShimError>(())
        }
        .await;
        if let Err(e) = run {
            // Do not leave a half-started VM behind.
            let _ = client.shutdown(&sb.id).await;
            let _ = client.delete(&sb.id).await;
            cleanup_plan(&plan);
            let _ = bundle.remove();
            return Err(e);
        }
        let shim = Arc::new(SandboxShim::new(client, binary, bundle, plan));
        lock(&self.sandboxes).insert(sb.id.clone(), shim.clone());
        self.spawn_sandbox_watch(&sb.id, shim);
        Ok(())
    }

    /// Stop the sandbox task and shim. Best effort past the first error: the
    /// caller goes on to CNI DEL / netns removal, which must happen after the
    /// VM is gone (`podnet::teardown_after_shim_stop`).
    pub async fn stop_sandbox(&self, id: &str) {
        let Ok(sb) = self.sandbox(id) else { return };
        // The VM is going away: its shm promise is no longer needed (#664).
        let _release = ShmRelease { rt: self, id };
        sb.stopping
            .store(true, std::sync::atomic::Ordering::Release);
        if sb.is_lost() {
            // The shim is already gone; there is nobody to send Kill/Delete/
            // Shutdown to. Make sure the VM is gone before the caller tears the
            // netns down.
            reap_lost_sandbox(id).await;
            return;
        }
        if let Err(e) = sb.client.kill(id, 9, true).await {
            log::debug!("stop_sandbox {id}: kill: {e}");
        }
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            self.exits.wait_exit_or_poll(id, &sb.client, EXIT_GRACE),
        )
        .await;
        if let Err(e) = sb.client.delete(id).await {
            log::debug!("stop_sandbox {id}: delete: {e}");
        }
        if let Err(e) = sb.client.shutdown(id).await {
            log::debug!("stop_sandbox {id}: shutdown: {e}");
        }
    }

    /// Forget a stopped sandbox and clean up after it. Sends the shim a second
    /// `Shutdown`: the kubelet stops the pod sandbox first and only garbage-
    /// collects its containers afterwards, and gVisor's shim ignores `Shutdown`
    /// while container tasks still exist, so the one sent by `stop_sandbox` can
    /// be a no-op. By the time the kubelet removes the sandbox the tasks are
    /// gone and this one lets the shim exit (#625).
    pub async fn remove_sandbox(&self, id: &str) {
        self.release_shm(id);
        let removed = lock(&self.sandboxes).remove(id);
        if let Some(sb) = removed {
            sb.stopping
                .store(true, std::sync::atomic::Ordering::Release);
            let _ = tokio::time::timeout(Duration::from_secs(5), sb.client.shutdown(id)).await;
            if let Some(p) = &sb.plan {
                if let Err(e) = p.cleanup() {
                    log::warn!("remove_sandbox {id}: rootfs cleanup: {e}");
                }
            }
            let _ = sb.bundle.remove();
        }
        self.exits.forget(id);
    }

    // ── re-adoption ─────────────────────────────────────────────────────

    /// Rebuild runtime state for pods created before a CRI restart. `containers`
    /// pairs each CRI container (of a shim sandbox) with its CRI log path.
    /// Unreachable shims/tasks are *reported*, never silently dropped, and
    /// their bundles are left on disk (a dead shim may leave mounts; deleting
    /// the tree blindly could reach through them).
    pub async fn readopt(
        &self,
        sandboxes: &[CriSandbox],
        containers: &[(CriContainer, String)],
    ) -> ReadoptReport {
        let mut report = ReadoptReport::default();
        let bundles = self.cfg.root.join("bundles");
        for sb in sandboxes
            .iter()
            .filter(|s| self.handles(&s.runtime_handler))
        {
            match self.reconnect_sandbox(&bundles, sb).await {
                Ok(()) => {}
                Err(e) => {
                    log::warn!("readopt: sandbox {} unreachable: {e}", sb.id);
                    // Its containers are reported lost below and the kubelet
                    // replaces the pod, so a VM still running without a shim
                    // we can talk to is only a leak (#641).
                    reap_lost_sandbox(&sb.id).await;
                    report.sandboxes_lost.push(sb.id.clone());
                }
            }
        }
        for (c, log_path) in containers {
            let outcome = if report.sandboxes_lost.contains(&c.sandbox_id) {
                None
            } else {
                self.readopt_container(&bundles, c, log_path).await
            };
            let outcome = outcome.unwrap_or_else(|| {
                self.exits
                    .apply(crate::shim::exit::TaskEvent::Exit(ContainerExit {
                        container_id: c.id.clone(),
                        exec_id: None,
                        pid: 0,
                        exit_status: 137,
                        exited_at: None,
                    }));
                Readopted::Lost
            });
            report.containers.push((c.id.clone(), outcome));
        }
        report
    }

    async fn reconnect_sandbox(
        &self,
        bundles: &std::path::Path,
        sb: &CriSandbox,
    ) -> Result<(), ShimError> {
        let bundle = Bundle::open(bundles, NAMESPACE, &sb.id)?;
        let rec = bundle.load_shim()?;
        let client = Arc::new(ShimClient::connect(&rec.address).await?);
        client.connect_task(&sb.id).await?;
        let plan = self
            .sandbox_layers()
            .ok()
            .flatten()
            .map(|layers| rootfs::reattach_rootfs(&self.cfg.store, &sb.id, layers));
        if let Some(g) = self
            .cfg
            .shm_guard
            .as_ref()
            .filter(|_| rec.binary.contains("kata"))
        {
            let promise = std::fs::read_to_string(bundle.dir().join(SHM_PROMISE_FILE))
                .ok()
                .and_then(|t| t.trim().parse::<u64>().ok())
                .unwrap_or(g.default_guest_bytes);
            let mut ledger = lock(&self.shm_ledger);
            ledger.adopt(&sb.id, promise);
            metrics::gauge!("pelagos_cri_shm_promised_bytes").set(ledger.total() as f64);
        }
        let shim = Arc::new(SandboxShim::new(client, rec.binary, bundle, plan));
        lock(&self.sandboxes).insert(sb.id.clone(), shim.clone());
        self.spawn_sandbox_watch(&sb.id, shim);
        Ok(())
    }

    /// `None` = lost.
    async fn readopt_container(
        &self,
        bundles: &std::path::Path,
        c: &CriContainer,
        cri_log_path: &str,
    ) -> Option<Readopted> {
        let sandbox = self.sandbox(&c.sandbox_id).ok()?;
        let bundle = Bundle::open(bundles, NAMESPACE, &c.id).ok()?;
        // A container that needed the per-container fallback has its own shim.
        let client = match bundle.load_shim() {
            Ok(rec) => Arc::new(ShimClient::connect(&rec.address).await.ok()?),
            Err(_) => sandbox.client.clone(),
        };
        let st = match client.state(&c.id).await {
            Ok(st) => st,
            Err(e) => {
                log::warn!("readopt: container {}: {e}", c.id);
                return None;
            }
        };
        let store = &self.cfg.store;
        let layers = rootfs::find_manifest(store, &c.image)
            .ok()
            .and_then(|m| rootfs::layers_top_first(store, &c.image, &m).ok())
            .unwrap_or_default();
        let plan = rootfs::reattach_rootfs(store, &c.id, layers);
        let opt = |s: &str| (!s.is_empty()).then(|| PathBuf::from(s));
        let stdio = Stdio {
            stdin: opt(&st.stdin),
            stdout: PathBuf::from(&st.stdout),
            stderr: opt(&st.stderr),
            terminal: st.terminal,
        };
        use containerd_shim_protos::api::Status as S;
        let stopped = matches!(st.status.enum_value(), Ok(S::STOPPED));
        let (pump, stdin) = if stopped {
            (None, None)
        } else {
            let w = match CriLogWriter::open(cri_log_path.as_ref()) {
                Ok(w) => w,
                Err(e) => {
                    log::warn!("readopt: container {}: log {cri_log_path}: {e}", c.id);
                    return None;
                }
            };
            let pump = Pump::spawn(&stdio, Sink::Log(w)).ok()?;
            let stdin = stdio
                .stdin
                .as_deref()
                .and_then(|p| StdinWriter::open(p).ok());
            (Some(pump), stdin)
        };
        let ctx = Arc::new(TaskCtx {
            sandbox_id: c.sandbox_id.clone(),
            client,
            bundle,
            plan,
            stdio,
            pump: tokio::sync::Mutex::new(pump),
            stdin,
        });
        lock(&self.tasks).insert(c.id.clone(), ctx.clone());
        if stopped {
            self.exits
                .apply(crate::shim::exit::TaskEvent::Exit(ContainerExit {
                    container_id: c.id.clone(),
                    exec_id: None,
                    pid: st.pid,
                    exit_status: st.exit_status,
                    exited_at: st.exited_at.as_ref().map(|t| (t.seconds, t.nanos)),
                }));
            Some(Readopted::Exited(st.exit_status))
        } else {
            self.spawn_exit_watch(&c.id, ctx);
            Some(Readopted::Running)
        }
    }

    // ── containers ───────────────────────────────────────────────────────

    /// Create and start a container's task in its pod's VM. Returns the pid.
    pub async fn start_container(
        &self,
        sb: &CriSandbox,
        c: &CriContainer,
        cri_log_path: &str,
        netns_path: &str,
    ) -> Result<u32, ShimError> {
        let sandbox = self.sandbox(&sb.id)?;
        let store = &self.cfg.store;
        let manifest = rootfs::find_manifest(store, &c.image)?;
        let image = ImageDefaults::from_manifest(&manifest);
        let layers = rootfs::layers_top_first(store, &c.image, &manifest)?;
        let plan = rootfs::plan_rootfs(store, &c.id, layers.clone())?;
        let users = LayeredUsers::new(layers);

        let bundle_root = self.cfg.root.join("bundles");
        let bundle = Bundle::create(&bundle_root, NAMESPACE, &c.id)?;
        let built = self
            .prepare_container(sb, c, &image, &users, netns_path, &sandbox, &bundle)
            .await;
        let stdio = match built {
            Ok(s) => s,
            Err(e) => {
                let _ = plan.cleanup();
                let _ = bundle.remove();
                return Err(e);
            }
        };

        let result = self
            .create_and_start(sb, c, &plan, &bundle, &stdio, cri_log_path, &sandbox)
            .await;
        match result {
            Ok((pid, ctx)) => {
                self.spawn_exit_watch(&c.id, ctx.clone());
                lock(&self.tasks).insert(c.id.clone(), ctx);
                Ok(pid)
            }
            Err(e) => {
                stdio.remove();
                let _ = plan.cleanup();
                let _ = bundle.remove();
                Err(e)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_container(
        &self,
        sb: &CriSandbox,
        c: &CriContainer,
        image: &ImageDefaults,
        users: &LayeredUsers,
        netns_path: &str,
        sandbox: &SandboxShim,
        bundle: &Bundle,
    ) -> Result<Stdio, ShimError> {
        let devices = c
            .devices
            .iter()
            .map(spec::resolve_device)
            .collect::<Result<Vec<_>, _>>()?;
        let seccomp = if c.seccomp_profile_type == 2 && !c.privileged {
            Some(spec::load_seccomp_profile(&c.seccomp_profile_path)?)
        } else {
            None
        };
        // Pod DNS: the guest has no host resolver config, so hand it the
        // sandbox's as a bind mount (the shim shares it into the VM).
        let mut extra_mounts: Vec<CriMount> = Vec::new();
        if !sb.dns_servers.is_empty() {
            let p = sandbox.bundle.dir().join("resolv.conf");
            std::fs::write(&p, resolv_conf(sb))?;
            extra_mounts.push(CriMount {
                host_path: p.to_string_lossy().into_owned(),
                container_path: "/etc/resolv.conf".into(),
                readonly: true,
                recursive_read_only: false,
                propagation: 0,
                ..Default::default()
            });
        }
        let cspec = spec::build_container_spec(&ContainerSpecInput {
            container: c,
            sandbox: sb,
            image,
            netns_path: Some(netns_path),
            extra_mounts: &extra_mounts,
            devices: &devices,
            seccomp,
            hostname: None,
            users: Some(users),
        })
        .map_err(|e| ShimError::Spec(e.to_string()))?;
        bundle.write_config(
            &spec::to_config_json(&cspec).map_err(|e| ShimError::Spec(e.to_string()))?,
        )?;
        Ok(Stdio::create(
            &self.cfg.root.join("io"),
            &c.id,
            c.stdin,
            c.tty,
        )?)
    }

    /// A container Create the sandbox's shim rejected, even after the fallback (#659). Counts
    /// consecutive failures; at the escalation points logs the cause at `error` level and
    /// writes a diagnostics bundle naming missing mount sources. Never changes the outcome:
    /// the error still goes back to the kubelet, so the failure stays visible.
    async fn note_create_failure(
        &self,
        sb: &CriSandbox,
        c: &CriContainer,
        bundle: &Bundle,
        sandbox: &SandboxShim,
        err: &ShimError,
    ) {
        metrics::counter!("pelagos_cri_shim_create_failures_total").increment(1);
        let n = sandbox
            .create_failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let text = err.to_string();
        if !diag::is_escalation_point(n) {
            self.maybe_recycle(sb, c, bundle, sandbox, &text, n).await;
            return;
        }
        let bundle_dir = diag::capture(
            &self.cfg.root.join("diag"),
            &sb.id,
            &c.id,
            bundle.dir(),
            &text,
            n,
        )
        .await;
        let config = std::fs::read(bundle.dir().join("config.json")).unwrap_or_default();
        let missing = diag::missing_mount_sources(&config, |p| p.exists());
        log::error!(
            "sandbox {}: its shim has rejected {n} consecutive container Creates (latest {}): {}; \
             missing host mount sources: {}; diagnostics: {}",
            sb.id,
            c.id,
            diag::root_cause(&text),
            if missing.is_empty() {
                "none".to_string()
            } else {
                missing.join(", ")
            },
            bundle_dir
                .map(|d| d.display().to_string())
                .unwrap_or_else(|| "not written".into())
        );
        self.maybe_recycle(sb, c, bundle, sandbox, &text, n).await;
    }

    /// After `RECYCLE_AFTER_FAILURES` consecutive Create failures, declare the sandbox lost so
    /// the kubelet recreates the pod instead of retrying into it forever (#660). Capped per
    /// pod, and loud on both outcomes: past the cap it refuses and fails exactly as before.
    /// The evidence bundle is written before anything is torn down.
    async fn maybe_recycle(
        &self,
        sb: &CriSandbox,
        c: &CriContainer,
        bundle: &Bundle,
        sandbox: &SandboxShim,
        text: &str,
        n: u32,
    ) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
        if n < diag::RECYCLE_AFTER_FAILURES || sandbox.is_lost() {
            return;
        }
        let pod = format!("{}/{}/{}", sb.namespace, sb.name, sb.uid);
        let verdict = lock(&self.recycles).try_acquire(&pod, std::time::Instant::now());
        let nth = match verdict {
            Ok(nth) => nth,
            Err(done) => {
                // Once per escalation point, not on every failure.
                if n == diag::RECYCLE_AFTER_FAILURES || diag::is_escalation_point(n) {
                    metrics::counter!("pelagos_cri_sandbox_recycle_refused_total").increment(1);
                    log::error!(
                        "sandbox {}: NOT recycling: pod {pod} has already had its sandbox recycled \
                         {done} time(s) in the last hour (cap {}); {n} consecutive Create failures, \
                         still failing as before: {}",
                        sb.id,
                        diag::RECYCLE_CAP,
                        diag::root_cause(text)
                    );
                }
                return;
            }
        };
        if sandbox
            .recycled
            .compare_exchange(false, true, AcqRel, Acquire)
            .is_err()
        {
            return; // another failure of this sandbox got here first
        }
        let dir = diag::capture(
            &self.cfg.root.join("diag"),
            &sb.id,
            &c.id,
            bundle.dir(),
            text,
            n,
        )
        .await;
        let reason = format!(
            "recycled after {n} consecutive container Create failures: {}",
            diag::root_cause(text)
        );
        log::error!(
            "sandbox {}: RECYCLING it (recycle {nth} of {} for pod {pod} this hour): {reason}; \
             the kubelet will recreate the pod; evidence: {}",
            sb.id,
            diag::RECYCLE_CAP,
            dir.map(|d| d.display().to_string())
                .unwrap_or_else(|| "not written".into())
        );
        metrics::counter!("pelagos_cri_sandbox_recycled_total", "reason" => "create-failures")
            .increment(1);
        *lock(&sandbox.lost_reason) = Some(reason);
        sandbox.lost.store(true, Release);
        reap_lost_sandbox(&sb.id).await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_and_start(
        &self,
        sb: &CriSandbox,
        c: &CriContainer,
        plan: &RootfsPlan,
        bundle: &Bundle,
        stdio: &Stdio,
        cri_log_path: &str,
        sandbox: &SandboxShim,
    ) -> Result<(u32, Arc<TaskCtx>), ShimError> {
        let pump = Pump::spawn(stdio, Sink::Log(CriLogWriter::open(cri_log_path.as_ref())?))?;
        let stdin = match &stdio.stdin {
            Some(p) => StdinWriter::open(p).ok(),
            None => None,
        };
        let make_req = || {
            let mut r = api::CreateTaskRequest::new();
            r.id = c.id.clone();
            r.bundle = bundle.dir().to_string_lossy().into_owned();
            r.rootfs = vec![plan.to_api_mount()];
            stdio.fill_create(&mut r);
            r
        };

        // Preferred: the pod's own shim.
        let mut client = sandbox.client.clone();
        if let Err(e) = client.create(make_req()).await {
            // Fallback: ask the shim binary to bootstrap this container.
            log::warn!(
                "container {}: sandbox shim rejected Create ({}); falling back to shim start",
                c.id,
                diag::root_cause(&e.to_string())
            );
            log::debug!("container {}: full Create error: {e}", c.id);
            let params = self.start_params(&sandbox.binary, &c.id, bundle);
            // Once `start` has launched a dedicated shim, every later failure
            // must stop it again: it lives in its own systemd scope, so nothing
            // else would (#624).
            let launched = std::sync::atomic::AtomicBool::new(false);
            let started = async {
                let addr = bootstrap::start(&params, BOOTSTRAP_TIMEOUT).await?;
                launched.store(true, std::sync::atomic::Ordering::Relaxed);
                bundle.persist_shim(&sandbox.binary, &addr)?;
                let cl = Arc::new(ShimClient::connect(&addr.address).await?);
                if let Err(e) = cl.create(make_req()).await {
                    let _ = cl.shutdown(&c.id).await;
                    return Err(e.into());
                }
                Ok::<_, ShimError>(cl)
            }
            .await;
            match started {
                Ok(cl) => client = cl,
                Err(e2) => {
                    if launched.load(std::sync::atomic::Ordering::Relaxed) {
                        // Covers a shim we could not even connect to.
                        let _ = bootstrap::delete(&params, BOOTSTRAP_TIMEOUT).await;
                    }
                    pump.finish().await;
                    self.note_create_failure(sb, c, bundle, sandbox, &e2).await;
                    return Err(e2);
                }
            }
        }
        sandbox
            .create_failures
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let dedicated = !Arc::ptr_eq(&client, &sandbox.client);
        let pid = match client.start(&c.id).await {
            Ok(r) => r.pid,
            Err(e) => {
                let _ = client.delete(&c.id).await;
                if dedicated {
                    let _ = client.shutdown(&c.id).await;
                }
                pump.finish().await;
                return Err(e.into());
            }
        };
        let ctx = Arc::new(TaskCtx {
            sandbox_id: sb.id.clone(),
            client,
            bundle: bundle.clone(),
            plan: plan.clone(),
            stdio: stdio.clone(),
            pump: tokio::sync::Mutex::new(Some(pump)),
            stdin,
        });
        Ok((pid, ctx))
    }

    /// Feed the exit tracker from the Wait RPC as well as events, so a shim
    /// that never publishes still reports exits.
    /// When the task exits the log pump is drained and closed right away, so
    /// the CRI log is complete by the time the exit is visible.
    fn spawn_exit_watch(&self, id: &str, ctx: Arc<TaskCtx>) {
        let exits = self.exits.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            match exits.wait_exit_or_poll(&id, &ctx.client, EXIT_GRACE).await {
                Ok(_) => finish_task_io(&ctx).await,
                Err(e) => log::warn!("container {id}: {e}"),
            }
        });
    }

    /// Drain and close a container's log pump (idempotent).
    pub async fn flush_logs(&self, id: &str) {
        if let Ok(t) = self.task(id) {
            finish_task_io(&t).await;
        }
    }

    pub fn container_exit(&self, id: &str) -> Option<ContainerExit> {
        if let Some(x) = self.exits.exit_of(id) {
            return Some(x);
        }
        // A container whose pod's shim died never reports an exit of its own:
        // record the loss as SIGKILL (137) so the kubelet sees it exited (#641).
        let sandbox_id = lock(&self.tasks).get(id)?.sandbox_id.clone();
        if !self.sandbox_lost(&sandbox_id) {
            return None;
        }
        self.exits
            .apply(crate::shim::exit::TaskEvent::Exit(ContainerExit {
                container_id: id.to_string(),
                exec_id: None,
                pid: 0,
                exit_status: 137,
                exited_at: None,
            }));
        self.exits.exit_of(id)
    }

    /// Why we declared `sandbox_id` lost ourselves (recycling, #660), if we did.
    pub fn sandbox_lost_reason(&self, sandbox_id: &str) -> Option<String> {
        lock(&self.sandboxes)
            .get(sandbox_id)
            .and_then(|sb| lock(&sb.lost_reason).clone())
    }

    /// Whether the shim of `sandbox_id` died without being asked to (#641).
    pub fn sandbox_lost(&self, sandbox_id: &str) -> bool {
        lock(&self.sandboxes)
            .get(sandbox_id)
            .is_some_and(|sb| sb.is_lost())
    }

    /// Ids of the sandboxes whose shim died unasked (#641).
    pub fn lost_sandboxes(&self) -> Vec<String> {
        lock(&self.sandboxes)
            .iter()
            .filter(|(_, sb)| sb.is_lost())
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Watch the sandbox (pause) task. It only ever ends when the pod is torn
    /// down by us (flagged `stopping`) or when the shim/VM dies underneath us.
    /// In the second case no other signal reaches the CRI: the pod would stay
    /// Ready and then stick in Terminating while the orphaned VMM runs on
    /// (#641). Mark it lost and stop the shim's systemd scope, which holds the
    /// whole VM (qemu, virtiofsd, ...), so nothing leaks.
    fn spawn_sandbox_watch(&self, id: &str, sb: Arc<SandboxShim>) {
        let exits = self.exits.clone();
        let id = id.to_string();
        tokio::spawn(async move {
            let ended = exits.wait_exit_or_poll(&id, &sb.client, EXIT_GRACE).await;
            if sb.stopping.load(std::sync::atomic::Ordering::Acquire) {
                return;
            }
            match ended {
                Ok(x) => log::warn!(
                    "sandbox {id}: sandbox task exited (status {}) without a stop request; \
                     treating the pod as lost",
                    x.exit_status
                ),
                Err(e) => log::warn!("sandbox {id}: {e}; treating the pod as lost"),
            }
            sb.lost.store(true, std::sync::atomic::Ordering::Release);
            reap_lost_sandbox(&id).await;
        });
    }

    #[cfg(test)]
    pub fn is_running(&self, id: &str) -> bool {
        lock(&self.tasks).contains_key(id) && self.exits.exit_of(id).is_none()
    }

    /// Stop a container: `signal`, wait up to `timeout`, then SIGKILL. Returns
    /// the exit, or `None` if the shim was lost.
    pub async fn stop_container(
        &self,
        id: &str,
        signal: u32,
        timeout: Duration,
    ) -> Option<ContainerExit> {
        let t = self.task(id).ok()?;
        if self.exits.exit_of(id).is_none() {
            if let Err(e) = t.client.kill(id, signal, false).await {
                log::debug!("stop_container {id}: kill {signal}: {e}");
            }
            let waited = tokio::time::timeout(
                timeout,
                self.exits.wait_exit_or_poll(id, &t.client, EXIT_GRACE),
            )
            .await;
            if waited.is_err() {
                log::info!("container {id}: SIGKILL after {timeout:?}");
                let _ = t.client.kill(id, 9, true).await;
                let _ = tokio::time::timeout(
                    Duration::from_secs(10),
                    self.exits.wait_exit_or_poll(id, &t.client, EXIT_GRACE),
                )
                .await;
            }
        }
        finish_task_io(&t).await;
        self.exits.exit_of(id)
    }

    /// Delete the task and clean up host-side state. Idempotent.
    pub async fn remove_container(&self, id: &str) {
        let Some(t) = lock(&self.tasks).remove(id) else {
            return;
        };
        finish_task_io(&t).await;
        if let Err(e) = t.client.delete(id).await {
            log::debug!("remove_container {id}: delete: {e}");
        }
        // A container that needed the per-container fallback owns its shim
        // (it has its own shim.json); stop it with the task (#624).
        if t.bundle.load_shim().is_ok() {
            let _ = t.client.shutdown(id).await;
        }
        t.stdio.remove();
        if let Err(e) = t.plan.cleanup() {
            log::warn!("remove_container {id}: rootfs cleanup: {e}");
        }
        let _ = t.bundle.remove();
        self.exits.forget(id);
    }

    /// Current CPU/memory of a running container, from the shim's `Stats`.
    /// `None` when the container is unknown, exited, or the shim cannot answer
    /// (stats must never fail a CRI list call).
    pub async fn usage(&self, id: &str) -> Option<crate::shim::stats::TaskUsage> {
        let t = self.task(id).ok()?;
        if self.exits.exit_of(id).is_some() {
            return None;
        }
        let resp = tokio::time::timeout(Duration::from_secs(5), t.client.stats(id))
            .await
            .ok()?
            .map_err(|e| log::debug!("stats {id}: {e}"))
            .ok()?;
        crate::shim::stats::decode_usage(resp.stats.as_ref()?)
            .map_err(|e| log::warn!("stats {id}: {e}"))
            .ok()
    }

    /// Containers of a sandbox this runtime currently tracks.
    pub fn container_ids_of(&self, sandbox_id: &str) -> Vec<String> {
        lock(&self.tasks)
            .iter()
            .filter(|(_, t)| t.sandbox_id == sandbox_id)
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Start a streaming exec in a container.
    pub async fn start_exec(
        &self,
        container_id: &str,
        req: ExecRequest,
    ) -> Result<ExecStream, ShimError> {
        let t = self.task(container_id)?;
        let base = exec::base_process(t.bundle.dir())?;
        let exec_id = format!("exec-{}", uuid_like());
        let mut output = None;
        let session = ExecSession::start_with(
            &t.client,
            container_id,
            &exec_id,
            &base,
            &req,
            &self.cfg.root.join("io"),
            |p| output = Some(p.subscribe()),
        )
        .await?;
        Ok(ExecStream {
            session,
            output: output.expect("before_start ran"),
            client: t.client.clone(),
        })
    }

    /// Attach to a running container: follow its live output and write to its
    /// stdin. Output before the attach point is not replayed.
    pub async fn attach(&self, container_id: &str) -> Result<AttachStream, ShimError> {
        let t = self.task(container_id)?;
        let guard = t.pump.lock().await;
        let pump = guard
            .as_ref()
            .ok_or_else(|| ShimError::UnknownContainer(container_id.into()))?;
        Ok(AttachStream {
            output: pump.subscribe(),
            stdin: t.stdin.clone(),
        })
    }

    /// Reopen a container's CRI log after rotation (`ReopenContainerLog`).
    pub async fn reopen_log(&self, container_id: &str) {
        if let Ok(t) = self.task(container_id) {
            if let Some(p) = t.pump.lock().await.as_ref() {
                if let Err(e) = p.reopen_log() {
                    log::warn!("reopen log {container_id}: {e}");
                }
            }
        }
    }

    pub async fn exec_sync(
        &self,
        container_id: &str,
        args: Vec<String>,
        timeout: Option<Duration>,
    ) -> Result<ExecOutcome, ShimError> {
        let t = self.task(container_id)?;
        let base = exec::base_process(t.bundle.dir())?;
        let exec_id = format!("exec-{}", uuid_like());
        Ok(exec::exec_sync(
            &t.client,
            container_id,
            &exec_id,
            &base,
            &ExecRequest {
                args,
                ..Default::default()
            },
            &self.cfg.root.join("io"),
            ExecLimits {
                timeout,
                ..Default::default()
            },
        )
        .await?)
    }
}

async fn finish_task_io(t: &TaskCtx) {
    if let Some(w) = &t.stdin {
        w.close().await;
    }
    if let Some(p) = t.pump.lock().await.take() {
        p.finish().await;
    }
}

/// PIDs of a sandbox's VM: cgroup path ending in `/<sandbox_id>`, or a shim
/// invoked with `-id <sandbox_id>`, per `<proc_root>/<pid>/{cgroup,cmdline}`.
///
/// Kata puts qemu and virtiofsd in the pod's kubelet cgroup
/// (`.../pod<uid>/<sandbox id>`), not in the shim's systemd scope, so stopping
/// the scope of a dead shim leaves the VM running (#641). The sandbox id is a
/// 64-hex container id, so matching its last path component cannot hit
/// unrelated processes; anything else is refused.
fn sandbox_cgroup_pids(proc_root: &std::path::Path, sandbox_id: &str) -> Vec<i32> {
    if sandbox_id.len() < 32 || !sandbox_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Vec::new();
    }
    let suffix = format!("/{sandbox_id}");
    let Ok(rd) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            let dir = proc_root.join(pid.to_string());
            // The VMM and virtiofsd: last component of the cgroup path.
            let in_cgroup = std::fs::read_to_string(dir.join("cgroup"))
                .is_ok_and(|c| c.lines().any(|l| l.ends_with(&suffix)));
            // The shim itself, which survives a dead VMM and need not be in a
            // scope or in that cgroup: `<shim> -id <sandbox id> ...`.
            let is_shim = std::fs::read(dir.join("cmdline")).is_ok_and(|raw| {
                let args: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
                args.windows(2)
                    .any(|w| w[0] == b"-id" && w[1] == sandbox_id.as_bytes())
            });
            in_cgroup || is_shim
        })
        .collect()
}

/// Stop a lost sandbox's shim scope and kill the VM processes Kata moved out
/// of it (#641). Idempotent.
async fn reap_lost_sandbox(id: &str) {
    if bootstrap::use_scope() {
        // The shim has lost its VM and has nothing to shut down gracefully:
        // SIGKILL it (stop would wait out TimeoutStopSec), then let the scope go.
        let unit = crate::scope::shim_unit(id);
        crate::scope::kill_unit(&unit).await;
        crate::scope::stop_unit(&unit).await;
    }
    let sid = id.to_string();
    let killed = tokio::task::spawn_blocking(move || {
        let n = reap_sandbox_processes(&sid);
        if n > 0 {
            // Give the kernel a moment to tear the killed processes down so
            // their mounts and files are released before we look at the dirs.
            std::thread::sleep(Duration::from_millis(300));
        }
        remove_stale_kata_dirs(&sid);
        n
    })
    .await
    .unwrap_or(0);
    if killed > 0 {
        log::warn!("sandbox {id}: killed {killed} leftover VM process(es) of the lost shim");
    }
}

/// Where Kata keeps per-sandbox state that a killed shim never cleans up.
const KATA_SANDBOX_DIRS: [&str; 2] = ["/run/kata", "/run/kata-containers/shared/sandboxes"];

/// The stale per-sandbox directories of `sandbox_id` that are safe to delete:
/// they exist and nothing is mounted at or under them. The shared dir holds
/// bind mounts of host volumes, and removing a tree through a live mount would
/// delete host data, so any mount under it means "leave it" (the caller logs).
fn removable_kata_dirs(
    bases: &[&str],
    sandbox_id: &str,
    mountinfo: &str,
) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    let mut ok = Vec::new();
    let mut mounted = Vec::new();
    if sandbox_id.len() < 32 || !sandbox_id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return (ok, mounted);
    }
    // mountinfo field 5 is the mount point (octal-escaped; ids contain none).
    let points: Vec<&str> = mountinfo
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .collect();
    for b in bases {
        let dir = std::path::Path::new(b).join(sandbox_id);
        if !dir.is_dir() {
            continue;
        }
        let prefix = format!("{}/", dir.display());
        if points
            .iter()
            .any(|m| *m == dir.to_string_lossy() || m.starts_with(&prefix))
        {
            mounted.push(dir);
        } else {
            ok.push(dir);
        }
    }
    (ok, mounted)
}

fn remove_stale_kata_dirs(sandbox_id: &str) {
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let (ok, mounted) = removable_kata_dirs(&KATA_SANDBOX_DIRS, sandbox_id, &mountinfo);
    for d in mounted {
        log::warn!(
            "sandbox {sandbox_id}: leaving {} (still has mounts)",
            d.display()
        );
    }
    for d in ok {
        match std::fs::remove_dir_all(&d) {
            Ok(()) => log::info!("sandbox {sandbox_id}: removed stale {}", d.display()),
            Err(e) => log::warn!("sandbox {sandbox_id}: remove {}: {e}", d.display()),
        }
    }
}

/// SIGKILL what is left of a lost sandbox's VM. Returns how many were killed.
fn reap_sandbox_processes(sandbox_id: &str) -> usize {
    let pids = sandbox_cgroup_pids(std::path::Path::new("/proc"), sandbox_id);
    for pid in &pids {
        // SAFETY: plain kill(2) on a pid we just found.
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
    pids.len()
}

fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}-{:x}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )
}

fn resolv_conf(sb: &CriSandbox) -> String {
    let mut s = String::new();
    for n in &sb.dns_servers {
        s.push_str(&format!("nameserver {n}\n"));
    }
    if !sb.dns_searches.is_empty() {
        s.push_str(&format!("search {}\n", sb.dns_searches.join(" ")));
    }
    if !sb.dns_options.is_empty() {
        s.push_str(&format!("options {}\n", sb.dns_options.join(" ")));
    }
    s
}

#[cfg(test)]
pub(crate) mod tests;
