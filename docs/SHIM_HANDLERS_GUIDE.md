# Running pods in Kata micro-VMs or gVisor (shim handlers)

How-to for operators. Design: `docs/SHIM_V2_CLIENT_DESIGN.md`; behaviour and
validation results: `docs/CRI_COMPLIANCE.md` ("Shim-backed runtime handlers").
Epic #574. Pods without a RuntimeClass keep running natively; nothing here
changes them.

## 0. After installing pelagos: the checklist

Packages (`.deb`/`.rpm`, AUR) and `scripts/install.sh` put every pelagos piece in
place: `pelagos-cri`, `pelagos-cri-shim-handlers`, the `pelagos-cri.service` unit
(packages only), `cri.env.example` and the RuntimeClass manifests. They do not
enable the service or any handler, and they cannot install Kata/gVisor themselves.
Remaining steps, in order:

1. `sudo systemctl enable --now pelagos-cri` (packages; with `install.sh` copy
   `pelagos-cri/pelagos-cri-agent.service` and adjust paths). Point the kubelet at
   `unix:///run/pelagos/cri.sock`.
2. Install the runtime(s): section 1.
3. Enable handlers: section 2 (`pelagos-cri-shim-handlers add ...`).
4. Create RuntimeClasses: section 3.
5. Verify the node: section 4.

## 1. Prerequisites (not installed by pelagos)

| Need | Notes |
|---|---|
| A shim binary per runtime | Kata: `containerd-shim-kata-v2` (runtime-rs 4.x tested). gVisor: `containerd-shim-runsc-v1` **and** `runsc`. |
| Kata location | Kata only accepts its configuration from its shipped paths, so install the release tree at `/opt/kata` (shim at `/opt/kata/runtime-rs/bin/containerd-shim-kata-v2`). |
| gVisor `runsc` | Must be on `pelagos-cri`'s `PATH` (the shim looks it up). Put it in `/usr/local/bin`, or set `PATH=` in `/etc/pelagos/cri.env`. |
| KVM for Kata | `/dev/kvm` must exist on the node. |
| A CNI config | Shim pods get their netns + CNI ADD before the VM starts; nodes without CNI config and `hostNetwork` pods are rejected. |
| `/dev/shm` sizing (Kata) | Kata guest RAM is file-backed on `/dev/shm` (~600 MiB per small pod; the default tmpfs cap is 50% of RAM). When it fills, qemu gets SIGBUS and **existing** sandboxes die with it (#659), and `available` memory still looks fine. `pelagos-cri` refuses a new Kata sandbox when `/dev/shm` free space is below the pod's memory limit (or 640 MiB if none) plus 256 MiB, so the kubelet retries instead of killing running pods (`--no-shim-shm-guard` disables the check), but that only protects running pods: it does not give you more density. It also keeps a **ledger of promised guest memory** (#664): each live Kata sandbox is promised its pod memory limit (or 640 MiB if none), and a new sandbox is admitted only while the total promised stays within `--shim-shm-overcommit` (default 1.0) times the size of `/dev/shm`, so VMs that are still small when admitted cannot later grow past the mount. A refusal is an error to the kubelet (the pod stays Pending and retries), logged at error level, with `pelagos_cri_shm_admission_refusals_total` incremented; `pelagos_cri_shm_promised_bytes` shows the current total. Promises are released when a sandbox stops or is removed, and rebuilt after a CRI restart from a `shm-promise` file kept in each sandbox's bundle (default estimate for sandboxes that predate it). Raise `--shim-shm-overcommit` (for example 1.5) for density at the risk of filling `/dev/shm`; set it below 1.0 to keep headroom. `pelagos-cri-shim-handlers add kata=... [--shm-pods N]` warns when `/dev/shm` is too small for N pods (default 20: N x 640 MiB + 256 MiB), and `--size-dev-shm 70%` (or `24G`) installs a oneshot `shm-size.service` ordered before `pelagos-cri`, k3s and k3s-agent so the size survives reboots. Do **not** use an `/etc/fstab` line: on at least one node systemd-fstab-generator accepted it but generated no `dev-shm.mount`, so the size never applied (#669). tmpfs at a high share of RAM competes with everything else, so pick the share from your pod count. Arcology deployers: see [kata-shm-sizing.md](https://github.com/skeptomai/arcology/blob/main/docs/kata-shm-sizing.md) for the density formula. |
| Pause image | Pulled automatically on first use (`registry.k8s.io/pause:3.10`; `--shim-sandbox-image` to change, empty to disable and pre-pull yourself). |

## 2. Enable on a node

```
sudo pelagos-cri-shim-handlers add \
    kata=/opt/kata/runtime-rs/bin/containerd-shim-kata-v2 \
    gvisor=/usr/local/bin/containerd-shim-runsc-v1
sudo pelagos-cri-shim-handlers list
```

This writes `PELAGOS_CRI_ARGS="--shim-handler kata=... --shim-handler gvisor=..."`
to `/etc/pelagos/cri.env` (read by the shipped `pelagos-cri` units) and restarts
`pelagos-cri`. A restart re-adopts running shim pods; it does not disturb them.
Undo: `pelagos-cri-shim-handlers remove kata gvisor` (no handlers = native only).
`/usr/share/pelagos/cri.env.example` is a commented template.

Cluster installs using `k3s-experiments/scripts/install-pelagos.sh` get the
same `EnvironmentFile` line in the unit it writes.

Which installs can enable handlers (#639): the `.deb`/`.rpm` packages and both
AUR packages ship `pelagos-cri`, `pelagos-cri-shim-handlers`, the
`pelagos-cri.service` unit, `cri.env.example` and the RuntimeClass manifests
(release CI asserts the `.deb` has them); `scripts/install.sh` installs
`pelagos-cri` and the helper to `INSTALL_DIR` (no unit); `install-pelagos.sh`
writes a unit that reads `cri.env` (nodes installed before that change keep
their old unit until the script is re-run).

## 3. Create the RuntimeClasses and run a pod

```
pelagos-cri-shim-handlers runtimeclass kata gvisor     # or kubectl apply -f /usr/share/pelagos/runtimeclass/
```

```yaml
apiVersion: v1
kind: Pod
metadata: {name: secure}
spec:
  runtimeClassName: kata        # or gvisor
  containers: [{name: app, image: busybox, command: [sleep, "3600"]}]
```

Check isolation: `kubectl exec secure -- uname -r` shows the guest kernel
(Kata) or `4.19.0-gvisor`, not the host's. Schedule shim pods only on nodes
that have the handler, e.g. with `scheduling.nodeSelector` on the RuntimeClass.

## 4. Verify a node end to end

CI runs this on every shim-related change and at release time
(`.github/workflows/shim-e2e.yml`, `scripts/ci-shim-e2e.sh`): real Kata and gVisor
on a one-node k3s. To check an actual node by hand:

`scripts/test-shim-runtimeclass-e2e.sh` runs two-container pods per runtime
through the real kubelet: Ready, distinct guest kernel, ConfigMap, service
account token, shared emptyDir, logs, pod IP, cross-runtime ping, clean delete.

```
NODE=<node> KUBECTL="sudo kubectl" RUNTIMES="kata gvisor" scripts/test-shim-runtimeclass-e2e.sh
```

It creates and removes its own namespace and its own uniquely named RuntimeClasses (`<runtime>-e2e-<pid>`); your `kata`/`gvisor` are never touched. Run it on a node
with handlers enabled; see the script header for variables.

## 5. Operating notes

- **Surviving a `pelagos-cri` restart.** Shims are started inside their own systemd
  scope (`pelagos-shim-<id>.scope` in `pelagos.slice`), outside `pelagos-cri.service`,
  so the service's `KillMode=control-group` does not kill them. gVisor's Go shim stays
  in that scope. Kata's shim moves itself (and qemu/virtiofsd) into the pod's kubelet
  cgroup (`/kubepods/.../<sandbox id>`) right after start, so its scope is empty and
  disappears: do not expect `pelagos-shim-*` scopes for Kata pods. Either way the
  shim and VM survive a CRI restart and are re-adopted; `scripts/test-shim-cri-restart.sh`
  checks that (same shim process, sandbox still Ready, no container restart, guest
  uptime keeps counting).
- Shim bundles: `/run/pelagos-cri/shim/k8s.io/<id>/`; per-container logs follow normal CRI
  paths. Leftover check after deleting all shim pods: no `qemu`/`runsc`/shim
  processes and no `pelagos-shim-*` scopes (gVisor).
- **Removing a handler:** delete its pods first and let the kubelet garbage-collect
  them (stopped sandboxes linger until GC). A CRI without the handler can no
  longer manage those sandboxes, and their shim is left running. gVisor: stop
  `pelagos-shim-<id>.scope`. Kata: kill the processes in the pod cgroup
  (`/sys/fs/cgroup/kubepods/.../<sandbox id>/cgroup.kill`) or the shim started with
  `-id <sandbox id>`.
- **A shim or VM that dies unasked** (SIGKILL, OOM, host kill of qemu) makes the
  pod's sandbox report NotReady within seconds; the kubelet then replaces the
  pod (`SandboxChanged`). pelagos-cri kills the VM processes the dead shim left
  behind (found by the sandbox id at the end of their cgroup path), also after a
  `pelagos-cri` restart when a shim cannot be reached (#641, #642). Check with
  `scripts/test-shim-failure-recovery.sh`.
- Wasm via shim handlers is **not supported** (#614).

## 6. Sizing (Kata VM memory and CPU)

The kubelet sends the sum of the pod's container limits plus RuntimeClass
`overhead` in the sandbox config; `pelagos-cri` passes it to Kata as the
sandbox cpu/memory annotations. Observed on a 256Mi/500m pod: a 256 MiB, 1 vCPU
guest; 1Gi/2 CPU: 1011 MiB, 3 vCPUs; no limits at all: Kata's default
(about 2 GiB, 1 vCPU, set by `default_memory`/`default_vcpus` in Kata's own
`configuration.toml`). If any container lacks a limit the kubelet sends zero, and
the default applies. To get predictable sizes, set limits on every container, or
add `overhead` to the RuntimeClass. Limits are also enforced inside the guest,
and Kata hot-plugs resources as containers start. Exact bin-packing accuracy is
not a goal. gVisor has no VM; its pod cgroup limits apply on the host.

## 7. Troubleshooting

| Symptom | Cause |
|---|---|
| Sandbox fails "only shipped Kata configuration files are accepted" | Kata tree is not at `/opt/kata`. |
| Sandbox fails with `/pause was not found` | Pause image missing and auto-pull disabled. |
| gVisor shim exits at start | `runsc` not on `pelagos-cri`'s PATH. |
| `image "busybox:latest" not found in the local store` | Fixed in #630 (short names are expanded). Older releases need a fully-qualified image. |
| Pod stuck, CNI error | Node has no CNI config, or the CNI plugin needs `IgnoreUnknown` (#611). |
